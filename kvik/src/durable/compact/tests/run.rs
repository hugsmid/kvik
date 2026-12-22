use std::collections::BTreeSet;

use kvik_log::content::Item;
use kvik_log::entries::Entry;
use kvik_log::facts::{FactFlags, FactRow, Quality, Value};
use kvik_log::setaside::SetAside;

use super::super::run::run;
use super::super::{Cause, RunError, entry_digest};
use super::{
    DAY, batch, cause, check_lossless, failure, failure_with, input, put_segment, reading,
    segment_bytes, temp_dir,
};

#[test]
fn a_failed_write_removes_the_outputs_written_before_it() {
    let dir = temp_dir("leak");
    let segs = [batch(
        1,
        30 * DAY,
        vec![
            reading(1, 29 * DAY, Value::F64(1)),
            reading(1, 28 * DAY, Value::F64(2)),
        ],
    )];
    let c = put_segment(&dir, 0, 1, &segment_bytes(0, 1, &segs));
    let data = dir.join("data");
    // A directory under the second output's `.tmp` name makes its write fail.
    std::fs::create_dir_all(data.join(format!("{:08x}-{:016x}.kvc.tmp", 1, 101))).unwrap();
    let (sa, weeks) = (SetAside::new(vec![]), BTreeSet::new());
    let e = run(&input(&dir, &sa, &weeks), &[c]).unwrap_err();
    assert!(matches!(e, RunError::Io(_)), "{e:?}");
    let first = data.join(format!("{:08x}-{:016x}.kvc.tmp", 1, 100));
    assert!(!first.exists(), "the first output is left behind");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Runs over `bytes` twice and checks the same stall comes back each time and is named permanent (Q-1520, Q-1521).
fn permanent_stall(segs: Vec<(u32, u64, Vec<u8>)>, expected: (Cause, u64)) {
    for _ in 0..2 {
        let e = failure_with(
            segs.clone(),
            &SetAside::new(vec![]),
            expected.0 != Cause::PeriodOutOfRange,
        );
        assert_eq!(cause(&e), Some(expected), "{e:?}");
        assert!(e.to_string().contains("permanent"), "{e}");
    }
}

#[test]
fn a_time_whose_period_leaves_i64_stalls_permanently() {
    let a = segment_bytes(
        0,
        1,
        &[batch(
            1,
            30 * DAY,
            vec![reading(1, i64::MAX, Value::F64(1))],
        )],
    );
    permanent_stall(vec![(0, 1, a)], (Cause::PeriodOutOfRange, 1));
}

#[test]
fn commit_times_that_decrease_inside_one_segment_stall_permanently() {
    let a = segment_bytes(
        0,
        1,
        &[
            batch(1, 30 * DAY, vec![reading(1, 5, Value::F64(1))]),
            batch(2, 29 * DAY, vec![reading(1, 6, Value::F64(1))]),
        ],
    );
    permanent_stall(vec![(0, 1, a)], (Cause::CommitTimeDecreases, 1));
}

#[test]
fn a_damaged_segment_is_not_named_a_permanent_stall() {
    let mut a = segment_bytes(
        0,
        1,
        &[batch(1, 30 * DAY, vec![reading(1, 5, Value::F64(1))])],
    );
    a[200] ^= 0xFF;
    let e = failure(vec![(0, 1, a)], &SetAside::new(vec![]));
    assert!(!e.to_string().contains("permanent"), "{e}");
}

fn changed(series_id: u32, t: i64, changed_at: u64, v: u64) -> Item {
    Item::Fact(FactRow {
        series_id,
        t,
        quality: Quality::Good,
        flags: FactFlags::default(),
        value: Value::F64(v),
        changed_at: Some(changed_at),
    })
}

#[test]
fn the_earlier_position_with_the_higher_changed_at_is_the_current_row() {
    let segs = vec![(
        0,
        vec![
            batch(1, 30 * DAY, vec![changed(1, 29 * DAY, 9, 1)]),
            batch(2, 30 * DAY, vec![changed(1, 29 * DAY, 3, 2)]),
        ],
    )];
    check_lossless(&segs, &SetAside::new(vec![]), &BTreeSet::new());
}

#[test]
fn a_segment_whose_file_checksum_disagrees_with_its_seal_stalls() {
    let mut a = segment_bytes(
        0,
        1,
        &[batch(1, 30 * DAY, vec![reading(1, 5, Value::F64(1))])],
    );
    // A byte the file checksum covers and no block checksum does, found by flipping each byte of this segment.
    a[270] ^= 1;
    let e = failure(vec![(0, 1, a)], &SetAside::new(vec![]));
    assert_eq!(
        cause(&e),
        Some((Cause::Unreadable("not sealed whole"), 1)),
        "{e:?}"
    );
}

#[test]
fn a_sealed_segment_with_bytes_after_its_seal_stalls() {
    let mut a = segment_bytes(
        0,
        1,
        &[batch(1, 30 * DAY, vec![reading(1, 5, Value::F64(1))])],
    );
    a.extend_from_slice(&[0x5a; 64]);
    let e = failure(vec![(0, 1, a)], &SetAside::new(vec![]));
    assert_eq!(
        cause(&e),
        Some((Cause::Unreadable("not sealed whole"), 1)),
        "{e:?}"
    );
}

#[test]
fn the_entry_digest_covers_the_commit_time() {
    let e = Entry::Tzdata {
        version: "2026a".into(),
    };
    assert_ne!(
        entry_digest((0, 1), &e, 5, 10).unwrap(),
        entry_digest((0, 1), &e, 5, 11).unwrap()
    );
}

/// Counts the opens of each path, so a test can tell the run read a segment once.
#[derive(Debug)]
struct Opens(std::sync::Mutex<std::collections::BTreeMap<std::path::PathBuf, usize>>);

impl kvik_log::fs::Fs for Opens {
    fn open(
        &self,
        path: &std::path::Path,
        mode: kvik_log::fs::OpenMode,
    ) -> std::io::Result<Box<dyn kvik_log::fs::FsFile>> {
        *self
            .0
            .lock()
            .unwrap()
            .entry(path.to_path_buf())
            .or_default() += 1;
        kvik_log::fs::StdFs.open(path, mode)
    }
    fn create_dir_all(&self, path: &std::path::Path) -> std::io::Result<()> {
        kvik_log::fs::StdFs.create_dir_all(path)
    }
    fn read_dir(&self, path: &std::path::Path) -> std::io::Result<Vec<kvik_log::fs::DirEntry>> {
        kvik_log::fs::StdFs.read_dir(path)
    }
    fn rename(&self, from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
        kvik_log::fs::StdFs.rename(from, to)
    }
    fn remove_file(&self, path: &std::path::Path) -> std::io::Result<()> {
        kvik_log::fs::StdFs.remove_file(path)
    }
    fn sync_dir(&self, path: &std::path::Path) -> std::io::Result<()> {
        kvik_log::fs::StdFs.sync_dir(path)
    }
    fn space(&self, path: &std::path::Path) -> std::io::Result<kvik_log::fs::Space> {
        kvik_log::fs::StdFs.space(path)
    }
}

#[test]
fn j2_a_segment_whose_bytes_are_not_the_described_file_stalls_and_the_hash_is_of_the_one_read() {
    use sha2::{Digest, Sha256};
    let segs = [batch(
        1,
        30 * DAY,
        vec![reading(1, 29 * DAY, Value::F64(1))],
    )];
    let bytes = segment_bytes(0, 1, &segs);
    let (sa, weeks) = (SetAside::new(vec![]), BTreeSet::new());
    // The catalogue describes other bytes: the run and the reference both stall, writing nothing.
    let dir = temp_dir("j2-other");
    let mut c = put_segment(&dir, 0, 1, &bytes);
    c.gaps = super::super::gap::Gaps::expecting([0xAB; 32]);
    for e in [
        run(&input(&dir, &sa, &weeks), std::slice::from_ref(&c)).unwrap_err(),
        super::super::reference_takes(&input(&dir, &sa, &weeks), std::slice::from_ref(&c))
            .unwrap_err(),
    ] {
        assert_eq!(
            cause(&e),
            Some((Cause::Unreadable("not the file the catalogue describes"), 1)),
            "{e:?}"
        );
    }
    assert!(!dir.join("data").exists());
    std::fs::remove_dir_all(&dir).unwrap();
    // The described bytes: taken, with no open of the segment beyond a run that asks no hash.
    let opens = |expect: bool| {
        let dir = temp_dir(if expect { "j2-same" } else { "j2-none" });
        let mut c = put_segment(&dir, 0, 1, &bytes);
        if expect {
            c.gaps = super::super::gap::Gaps::expecting(Sha256::digest(&bytes).into());
        }
        let fs = Opens(Default::default());
        let i = super::super::run::RunInput {
            fs: &fs,
            ..input(&dir, &sa, &weeks)
        };
        assert!(!run(&i, std::slice::from_ref(&c)).unwrap().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
        fs.0.lock().unwrap().get(&c.path).copied()
    };
    assert_eq!(opens(true), opens(false));
}
