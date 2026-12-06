//! A manifest cut inside the last record's trailing padding (`format.md` A.2, Q-4451): both readers keep the
//! record, the start writes the padding again, and a cut inside the body is a torn tail in both.

mod support;

use kvik_files::appender::{Appender, Opened};
use kvik_files::image::read;
use kvik_files::record::{Body, Record};
use kvik_log::fs::Fs;
use kvik_log::manifest::{LossCause, read_manifest};
use support::*;

/// A manifest whose last record leaves padding after its body; its bytes and that record's offset, unaligned end
/// and aligned end.
fn ending_in_padding() -> (Vec<u8>, u64, u64, u64) {
    let first = manifest_bytes(&[Record::new(1, 0, T0, Body::Empty)]);
    // The extends field is 4 bytes, so one of the two bodies leaves 4 bytes of padding.
    for extends in [false, true] {
        let last = Record::new(
            2,
            0,
            T0,
            Body::LostRange(lost(1, 1, 1, LossCause::Corruption, extends)),
        );
        let enc = last.encode().unwrap();
        let body_len = u64::from(u32::from_le_bytes(enc[4..8].try_into().unwrap()));
        if (16 + body_len) % 8 != 0 {
            let offset = first.len() as u64;
            let mut all = first;
            all.extend(enc);
            return (
                all.clone(),
                offset,
                offset + 16 + body_len,
                all.len() as u64,
            );
        }
    }
    panic!("no record leaves padding");
}

#[test]
fn both_readers_agree_on_every_cut_of_the_last_record() {
    let (full, offset, unaligned, aligned) = ending_in_padding();
    for cut in offset..=aligned {
        let b = &full[..cut as usize];
        let start = read(b, &STORE_ID).unwrap();
        let other = read_manifest(b, &STORE_ID).unwrap();
        let kept = |o: &[(u64, u64)]| o.iter().any(|&(at, end)| at == offset && end == aligned);
        let a: Vec<_> = start.records.iter().map(|p| (p.offset, p.end)).collect();
        let o: Vec<_> = other.records.iter().map(|r| (r.offset, r.end)).collect();
        assert_eq!(a, o, "cut {cut}");
        assert_eq!(
            (start.valid_end, start.torn),
            (other.valid_end, other.torn),
            "cut {cut}"
        );
        assert_eq!(kept(&a), cut >= unaligned, "cut {cut}");
        assert_eq!(start.torn, cut > offset && cut < unaligned, "cut {cut}");
    }
}

#[test]
fn appender_start_rewrites_padding_cut_from_the_last_record() {
    let (full, _, unaligned, aligned) = ending_in_padding();
    for cut in unaligned..aligned {
        let fs = fs_with(&full[..cut as usize]);
        let Opened::Ready(a) = Appender::open(&fs, &dir(), STORE_ID, 0).unwrap() else {
            panic!("corrupt at cut {cut}");
        };
        drop(a);
        assert_eq!(fs.read(&manifest_path()).unwrap(), full, "cut {cut}");
    }
}
