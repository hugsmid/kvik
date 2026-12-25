//! The start's roll-forward by identity (restore-83 4.3, A.4 S3) and crashes at every file operation of the swap
//! (I-8 to I-10).

use sha2::{Digest, Sha256};

use super::*;
use crate::config::ReaderConfig;
use crate::durable::compact::run::DATA_DIR;
use crate::read::View;
use crate::store::Reader;
use crate::time::TimeRange;

/// The epoch of the file's quarantine record, written by a step that finds the bucket unreachable; shut down.
fn quarantined(r: &Rig, plain: &[u8], f: &FileDescription) -> u64 {
    let source = Fake::new(plain.to_vec());
    source.set(Answer::Unreachable);
    let w = open_with(r, &source);
    assert!(matches!(step(&w), CopyStep::Waiting { .. }));
    let e = quarantine_epoch(&w, f).unwrap();
    w.shutdown().unwrap();
    e
}

pub(super) fn write(r: &Rig, p: &Path, bytes: &[u8]) {
    let f = r.fs.open(p, OpenMode::CreateNew).unwrap();
    f.write_at(bytes, 0).unwrap();
    f.sync_all().unwrap();
}

pub(super) fn sync_data(r: &Rig) {
    r.fs.sync_dir(&r.dir.join(DATA_DIR)).unwrap();
}

/// S4 and S5 by hand: the link, then `bytes` renamed over `N`.
pub(super) fn link_and_replace(r: &Rig, f: &FileDescription, e: u64, bytes: Option<&[u8]>) {
    r.fs.hard_link(&n_path(r, f), &kept(r, f, e)).unwrap();
    if let Some(b) = bytes {
        write(r, &tmp(r, f), b);
        r.fs.rename(&tmp(r, f), &n_path(r, f)).unwrap();
    }
    sync_data(r);
}

fn side_files(r: &Rig) -> Vec<PathBuf> {
    r.fs.paths()
        .into_iter()
        .filter(|p| p.to_str().is_some_and(|s| s.ends_with(".copy.tmp")))
        .collect()
}

#[test]
fn a_start_after_a_crash_in_phase_2_removes_every_copy_and_the_file_is_a_candidate_again() {
    let (r, f, plain) = copy_store("copy-start-s2");
    let e = quarantined(&r, &plain, &f);
    write(&r, &tmp(&r, &f), &plain[..plain.len() / 3]);
    let seg = r.dir.join(kvik_log::store::LOG_DIR).join("left.copy.tmp");
    write(&r, &seg, b"torn");
    sync_data(&r);
    r.fs.sync_dir(&r.dir.join(kvik_log::store::LOG_DIR))
        .unwrap();
    let source = Fake::new(plain.clone());
    let w = open_with(&r, &source);
    assert_eq!(side_files(&r), Vec::<PathBuf>::new(), "I-9, Q-10861");
    assert_eq!(quarantine_epoch(&w, &f), Some(e));
    assert!(matches!(swap(&w), CopyStep::Swapped { .. }));
    assert_eq!(r.fs.read(&n_path(&r, &f)), Some(plain));
    w.shutdown().unwrap();
}

#[test]
fn a_start_after_a_crash_at_s4_keeps_the_link_and_the_next_swap_reuses_it() {
    let (r, f, plain) = copy_store("copy-start-s4");
    let damaged = r.fs.read(&n_path(&r, &f)).unwrap();
    let e = quarantined(&r, &plain, &f);
    link_and_replace(&r, &f, e, None);
    write(&r, &tmp(&r, &f), &plain);
    let source = Fake::new(plain.clone());
    let w = open_with(&r, &source);
    assert!(side_files(&r).is_empty());
    assert_eq!(quarantine_epoch(&w, &f), Some(e), "still a candidate");
    assert_eq!(r.fs.read(&kept(&r, &f, e)).as_ref(), Some(&damaged));
    assert!(matches!(swap(&w), CopyStep::Swapped { .. }));
    assert_eq!(r.fs.read(&kept(&r, &f, e)), Some(damaged));
    assert_eq!(r.fs.read(&n_path(&r, &f)), Some(plain));
    assert_eq!(cleared_by(&w, &f, e), Some(5));
    w.shutdown().unwrap();
}

#[test]
fn a_swap_interrupted_after_the_rename_is_recorded_as_a_repair_not_as_read_back_clean() {
    let (r, f, plain) = copy_store("copy-start-s5");
    let e = quarantined(&r, &plain, &f);
    link_and_replace(&r, &f, e, Some(&plain));
    let w = Writer::open(&r.config).unwrap();
    assert_eq!(cleared_by(&w, &f, e), Some(5), "I-10");
    let alert = repaired_alert(&w, &f).unwrap();
    assert!(alert.repaired && alert.kept.is_some());
    assert!(r.fs.read(&kept(&r, &f, e)).is_some());
    w.shutdown().unwrap();
    drop(w);
    let w = Writer::open(&r.config).unwrap();
    assert_eq!(
        cleared_by(&w, &f, e),
        Some(5),
        "nothing more at the next start"
    );
    w.shutdown().unwrap();
}

#[test]
fn a_link_beside_a_clean_file_of_the_same_identity_is_removed_and_the_finding_read_back_clean() {
    let (r, f, plain) = copy_store("copy-start-same-clean");
    let e = quarantined(&r, &plain, &f);
    link_and_replace(&r, &f, e, None);
    r.fs.poke(&n_path(&r, &f), 0, &plain);
    let w = Writer::open(&r.config).unwrap();
    assert_eq!(cleared_by(&w, &f, e), Some(4));
    r.fs.power_loss();
    assert_eq!(r.fs.read(&kept(&r, &f, e)), None, "removed and synced");
    drop(w);
}

#[test]
fn a_damaged_copy_swapped_in_keeps_the_first_evidence_and_the_file_a_candidate() {
    let (r, f, plain) = copy_store("copy-start-bad-copy");
    let damaged = r.fs.read(&n_path(&r, &f)).unwrap();
    let e = quarantined(&r, &plain, &f);
    let mut bad = plain.clone();
    bad[100] ^= 1;
    link_and_replace(&r, &f, e, Some(&bad));
    let source = Fake::new(plain.clone());
    let w = open_with(&r, &source);
    assert_eq!(cleared_by(&w, &f, e), None);
    assert_eq!(quarantine_epoch(&w, &f), Some(e));
    assert!(matches!(swap(&w), CopyStep::Swapped { .. }));
    assert_eq!(
        r.fs.read(&kept(&r, &f, e)),
        Some(damaged),
        "the first evidence"
    );
    assert_eq!(r.fs.read(&n_path(&r, &f)), Some(plain));
    w.shutdown().unwrap();
}

#[test]
fn a_start_without_file_identity_never_writes_outcome_5() {
    let (r, f, plain) = copy_store("copy-start-no-identity");
    let e = quarantined(&r, &plain, &f);
    link_and_replace(&r, &f, e, Some(&plain));
    let mut config = r.config.clone();
    config.env.fs = Arc::new(NoIdentity(r.fs.clone()));
    let w = Writer::open(&config).unwrap();
    assert_eq!(
        cleared_by(&w, &f, e),
        Some(4),
        "Q-8210: taken as the same file"
    );
    drop(w);
}

fn sha(b: &[u8]) -> [u8; 32] {
    Sha256::digest(b).into()
}

/// I-8 to I-10: a crash at every file operation of the swap, then a power loss (whole on even schedules, partial on
/// odd ones; ending after [`super::super::lost_file::QUIET`] schedules with no crash). `N` is never absent and holds
/// the damaged or the described bytes; after the start no copy is left, a clean `N` beside its kept file is cleared by
/// outcome 5 only, and the next swap ends with `N` clean.
#[test]
fn a_crash_at_any_file_operation_of_the_swap_leaves_the_name_whole_and_rolls_forward() {
    let (r, f, plain) = copy_store("copy-crash");
    let damaged = sha(&r.fs.read(&n_path(&r, &f)).unwrap());
    let clean = r.fs.snapshot();
    let (mut swapped, mut kept_back) = (0, 0);
    let mut quiet = 0;
    for n in 0..1_024 {
        if quiet == super::super::lost_file::QUIET {
            break;
        }
        let fs = clean.snapshot();
        let run = Rig {
            config: crate::durable::manifest::tests::config_on(&fs, &r.clock, &r.dir, true),
            fs,
            clock: r.clock.clone(),
            dir: r.dir.clone(),
        };
        let source = Fake::new(plain.clone());
        let w = open_with(&run, &source);
        run.fs.crash_after(n);
        for _ in 0..3 {
            let _ = step(&w);
        }
        drop(w);
        quiet = if run.fs.crashed() { 0 } else { quiet + 1 };
        if n % 2 == 0 {
            run.fs.power_loss();
        } else {
            run.fs.power_loss_partial(n as u64);
        }
        let now = run.fs.read(&n_path(&run, &f)).map(|b| sha(&b));
        assert!(
            now == Some(damaged) || now == Some(f.hash),
            "{n}: I-8, N is {now:?}"
        );
        let w = Writer::open(&run.config).unwrap_or_else(|e| panic!("{n}: {e}"));
        assert!(side_files(&run).is_empty(), "{n}: I-9");
        let e = {
            let s = slot(&w);
            let d = s.wait().unwrap();
            d.appender()
                .catalogue()
                .findings()
                .filter_map(|c| match c {
                    Corruption::File { file, epoch } if file == f.file_ref() => Some(epoch),
                    _ => None,
                })
                .max()
        };
        if now == Some(f.hash) {
            swapped += 1;
            let e = e.unwrap_or_else(|| panic!("{n}: a swap without a finding"));
            assert_eq!(cleared_by(&w, &f, e), Some(5), "{n}: I-10");
        } else {
            kept_back += 1;
            if let Some(e) = e {
                assert_eq!(cleared_by(&w, &f, e), None, "{n}");
            }
        }
        w.set_copy_source(source.clone(), COPY_WAIT);
        let s = swap(&w);
        assert!(
            matches!(s, CopyStep::Swapped { .. } | CopyStep::Idle),
            "{n}: {s:?}"
        );
        assert_eq!(run.fs.read(&n_path(&run, &f)), Some(plain.clone()), "{n}");
        w.shutdown().unwrap();
    }
    assert!(
        swapped > 0 && kept_back > 0,
        "swapped {swapped}, kept {kept_back}"
    );
}

fn read_all(r: &Rig, reader: &Reader) -> Result<Vec<String>, String> {
    let all = TimeRange {
        from: Timestamp(i64::MIN),
        to: Timestamp(i64::MAX),
    };
    let mut out = Vec::new();
    for id in 0..8 {
        match reader.facts(SeriesId(id), all, View::Current) {
            Ok(it) => {
                for f in it {
                    out.push(format!("{:?}", f.map_err(|e| e.to_string())?));
                }
            }
            Err(e) if e.to_string() == "unknown series" => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    let _ = r;
    Ok(out)
}

/// 4.3, concurrent readers in process: a reader open across the swap returns an error or the facts, never other
/// values; a reader opened after it reads the whole store.
#[test]
fn a_reader_open_across_a_swap_returns_an_error_or_the_facts_and_never_a_wrong_value() {
    let (r, f, plain) = copy_store("copy-reader");
    let whole = {
        let fs = r.fs.snapshot();
        fs.poke(&n_path(&r, &f), 0, &plain);
        let mut c = r.config.clone();
        c.env.fs = Arc::new(fs);
        let w = Writer::open(&c).unwrap();
        let reader = Reader::open(ReaderConfig::new(&r.dir).env(c.env.clone())).unwrap();
        let all = read_all(&r, &reader).unwrap();
        w.shutdown().unwrap();
        all
    };
    let source = Fake::new(plain);
    let w = open_with(&r, &source);
    let reader = Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap();
    assert!(read_all(&r, &reader).is_err(), "the damage is found");
    assert!(matches!(swap(&w), CopyStep::Swapped { .. }));
    if let Ok(got) = read_all(&r, &reader) {
        assert_eq!(got, whole);
    }
    let fresh = Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap();
    assert_eq!(read_all(&r, &fresh).unwrap(), whole);
    w.shutdown().unwrap();
}
