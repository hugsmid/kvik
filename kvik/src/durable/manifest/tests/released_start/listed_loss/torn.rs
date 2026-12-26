//! A torn manifest tail beside a damaged segment whose file is still in `log/` (Q-13861).

use super::*;
use crate::LossReport;
use crate::config::ReaderConfig;
use crate::read::View;
use crate::store::Reader;
use crate::time::TimeRange;

/// Three sealed segments listed, the lowest `compacted` of them compacted and named by a residence record, none
/// unlinked; then the first batch of segment `damaged` spoiled.
fn damaged_store(name: &str, compacted: usize, damaged: usize) -> (Rig, SeriesId) {
    let (r, w, id) = sealed_store(name, 3);
    compact_and_release(&r, &w, compacted, true);
    let (store_id, n) = (w.store_id, sealed_names(&r)[damaged]);
    w.shutdown().unwrap();
    drop(w);
    let path = r.dir.join(LOG_DIR).join(n.to_string());
    let identity = SegmentIdentity {
        store_id,
        file_id: n.file_id,
        generation: n.generation,
    };
    let bytes = r.fs.read(&path).unwrap();
    let s = kvik_log::scan::scan(&bytes, &identity, kvik_log::scan::ScanLimit::End).unwrap();
    r.fs.poke(&path, s.batches[0].offset as usize, &[0; 16]);
    (r, id)
}

/// Every fact of `id`, or why it is not answered: a start with the defining segment damaged may not know the series.
fn answer(r: &Rig, id: SeriesId) -> Vec<String> {
    let reader = Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap();
    let all = TimeRange {
        from: Timestamp(i64::MIN),
        to: Timestamp(i64::MAX),
    };
    match reader.facts(id, all, View::History) {
        Ok(it) => it.map(|f| format!("{f:?}")).collect(),
        Err(e) => vec![format!("{e:?}")],
    }
}

/// The rows and losses of two starts in turn over `r` with the manifest cut to `len` bytes.
fn starts(r: &Rig, id: SeriesId, len: u64, what: &str) -> Vec<(Vec<String>, Vec<LossReport>)> {
    let fs = r.fs.snapshot();
    let run = Rig {
        config: super::super::super::config_on(&fs, &r.clock, &r.dir, true),
        fs,
        clock: r.clock.clone(),
        dir: r.dir.clone(),
    };
    let f = run
        .fs
        .open(&run.dir.join(MANIFEST), OpenMode::ReadWrite)
        .unwrap();
    f.set_len(len).unwrap();
    f.sync_all().unwrap();
    (0..2)
        .map(|k| {
            let w = Writer::open(&run.config).unwrap_or_else(|e| panic!("{what}, start {k}: {e}"));
            w.wait_scan();
            let losses = w.losses();
            w.shutdown().unwrap();
            drop(w);
            (answer(&run, id), losses)
        })
        .collect()
}

#[test]
fn a_kill_at_each_manifest_append_beside_a_damaged_segment_starts_as_with_the_record_never_begun() {
    for damaged in 0..3 {
        let (r, id) = damaged_store(&format!("torn-damaged-{damaged}"), 2, damaged);
        let image = read_image(&manifest_bytes(&r.fs, &r.dir), &descriptor_id_of(&r)).unwrap();
        let ends = image.records.iter().map(|p| p.offset).skip(1);
        let mut lossy = 0;
        for at in ends {
            let what = format!("segment {damaged} damaged, record at {at}");
            let plain = starts(&r, id, at, &what);
            lossy += usize::from(!plain[0].1.is_empty());
            for torn in [1, 20] {
                assert_eq!(starts(&r, id, at + torn, &what), plain, "{what}, {torn}");
            }
        }
        assert!(lossy > 0, "{damaged}: the damage is met");
    }
}

/// As above over a store that recorded the loss.
#[test]
fn a_kill_at_each_manifest_append_after_a_listed_segment_is_recorded_lost_in_part_or_whole_opens_with_the_loss()
 {
    for part in [true, false] {
        let (r, id, loss, _) = super::recorded(&format!("torn-recorded-{part}"), part);
        let image = read_image(&manifest_bytes(&r.fs, &r.dir), &descriptor_id_of(&r)).unwrap();
        let recorded = image
            .records
            .iter()
            .position(|p| matches!(p.record.body, Body::LostRange(_)))
            .unwrap();
        for (i, p) in image.records.iter().enumerate().skip(1) {
            let what = format!("record {i}");
            let plain = starts(&r, id, p.offset, &what);
            if i > recorded {
                let first = plain[0].1.iter().map(|l| l.first).collect::<Vec<_>>();
                let at = crate::Position {
                    generation: loss.first.0,
                    sequence: loss.first.1,
                };
                assert_eq!(first, [Some(at)], "{what}");
            }
            for torn in [1, 20] {
                assert_eq!(
                    starts(&r, id, p.offset + torn, &what),
                    plain,
                    "{what}, {torn}"
                );
            }
        }
        assert!(recorded + 1 < image.records.len());
    }
}

/// A segment listed and gone keeps the refusal over a torn tail (Q-8640).
#[test]
fn a_torn_tail_beside_a_listed_segment_with_no_file_still_refuses() {
    let (r, _) = damaged_store("torn-gone", 1, 2);
    let n = sealed_names(&r)[2];
    r.fs.remove_file(&r.dir.join(LOG_DIR).join(n.to_string()))
        .unwrap();
    let len = manifest_bytes(&r.fs, &r.dir).len() as u64;
    let f =
        r.fs.open(&r.dir.join(MANIFEST), OpenMode::ReadWrite)
            .unwrap();
    f.set_len(len - 5).unwrap();
    let e = Writer::open(&r.config).err();
    assert!(matches!(e, Some(crate::OpenError::Corrupt { .. })), "{e:?}");
}
