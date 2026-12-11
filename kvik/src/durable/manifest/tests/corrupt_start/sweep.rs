//! Each manifest record corrupted in turn (restore design B.6, I-15, I-16, I-19; Q-8510, Q-8511).

use kvik_files::rebuild::FLOOR_MARGIN;
use kvik_files::record::Body as RecordBody;
use kvik_log::mark::read_mark;
use kvik_log::store::MARK;

use super::super::released_start::{compact_and_release, descriptor_id_of, released_store};
use super::*;
use crate::config::ReaderConfig;
use crate::error::OpenError;
use crate::read::View;
use crate::store::Reader;
use crate::time::TimeRange;

pub(super) fn rows(fs: &MemFs, r: &Rig) -> Vec<String> {
    let env = config_on(fs, &r.clock, &r.dir, true).env;
    let reader = Reader::open(ReaderConfig::new(&r.dir).env(env)).unwrap();
    let all = TimeRange {
        from: Timestamp(i64::MIN),
        to: Timestamp(i64::MAX),
    };
    let mut out = Vec::new();
    for id in 1..=4 {
        if let Ok(it) = reader.facts(SeriesId(id), all, View::History) {
            out.extend(it.map(|f| format!("{id} {:?}", f.unwrap())));
        }
    }
    out
}

fn compacted_files(fs: &MemFs, dir: &Path) -> Vec<PathBuf> {
    fs.paths()
        .into_iter()
        .filter(|p| p.starts_with(dir.join("data")) && !p.to_string_lossy().ends_with(".tmp"))
        .collect()
}

fn poke_record(fs: &MemFs, dir: &Path, store_id: &[u8; 16], i: usize) {
    let image = read_image(&manifest_bytes(fs, dir), store_id).unwrap();
    fs.poke(
        &dir.join(MANIFEST),
        image.records[i].offset as usize + 20,
        b"\xff\xff",
    );
}

/// I-15 and I-19 over every record of `r`: the open refuses (only where `refusable`) with the manifest as found, or every row reads as before
/// (or a loss is listed), on the open and the next, and an open that rebuilt removes no compacted file.
fn sweep(r: &Rig, store_id: [u8; 16], refusable: fn(&RecordBody) -> bool) {
    let before = rows(&r.fs, r);
    assert!(!before.is_empty());
    let records = read_image(&manifest_bytes(&r.fs, &r.dir), &store_id)
        .unwrap()
        .records;
    for (i, placed) in records.iter().enumerate() {
        let fs = r.fs.snapshot();
        poke_record(&fs, &r.dir, &store_id, i);
        let found = manifest_bytes(&fs, &r.dir);
        let kept = compacted_files(&fs, &r.dir);
        let config = config_on(&fs, &r.clock, &r.dir, true);
        let w = match Writer::open(&config) {
            Ok(w) => w,
            Err(e) => {
                assert!(refusable(&placed.record.body), "record {i} refused: {e}");
                assert_eq!(manifest_bytes(&fs, &r.dir), found, "record {i}");
                continue;
            }
        };
        let lost = !w.losses().is_empty();
        let rebuilt = rebuilt_reason(&w).is_some();
        w.shutdown().unwrap();
        drop(w);
        if rebuilt {
            for p in &kept {
                assert!(fs.read(p).is_some(), "record {i}: {p:?} removed");
            }
        }
        for open in 0..2 {
            let now = rows(&fs, r);
            if lost {
                assert!(
                    now.iter().all(|x| before.contains(x)),
                    "record {i} open {open}"
                );
            } else {
                assert_eq!(now, before, "record {i} open {open}");
            }
            if open == 0 {
                Writer::open(&config).unwrap().shutdown().unwrap();
            }
        }
    }
}

#[test]
fn a_corrupt_sealed_record_over_a_released_prefix_refuses_the_open_and_leaves_the_manifest() {
    let r = released_store("b1");
    let store_id = descriptor_id_of(&r);
    let image = read_image(&manifest_bytes(&r.fs, &r.dir), &store_id).unwrap();
    let i = image
        .records
        .iter()
        .position(|p| matches!(p.record.body, RecordBody::Sealed(_)))
        .unwrap();
    poke_record(&r.fs, &r.dir, &store_id, i);
    let found = manifest_bytes(&r.fs, &r.dir);
    assert!(matches!(
        Writer::open(&r.config),
        Err(OpenError::Corrupt { .. })
    ));
    assert_eq!(manifest_bytes(&r.fs, &r.dir), found);
}

#[test]
fn every_record_of_a_released_store_corrupted_in_turn_answers_every_row_or_refuses() {
    let r = released_store("sweep-released");
    let store_id = descriptor_id_of(&r);
    sweep(&r, store_id, |b| matches!(b, RecordBody::Sealed(_)));
}

#[test]
fn every_record_of_a_store_with_an_unnamed_run_corrupted_in_turn_answers_every_row_or_refuses() {
    let (r, store_id, _) = unnamed_run_store_intact("sweep-unnamed");
    sweep(&r, store_id, |_| false);
}

#[test]
fn the_rebuild_floor_for_log_segments_is_above_the_marks_segment() {
    let (r, store_id, _) = unnamed_run_store("mark-floor");
    let mark = r.fs.read(&r.dir.join(LOG_DIR).join(MARK)).unwrap();
    let marked = read_mark(&mark, &store_id).unwrap().unwrap().1.file_id;
    let top = sealed_names(&r).last().unwrap().file_id;
    assert!(marked > top, "the mark names the open segment");
    rebuild_if_corrupt(&r.fs, &r.dir, store_id, 1)
        .unwrap()
        .unwrap();
    let image = read_image(&manifest_bytes(&r.fs, &r.dir), &store_id).unwrap();
    let floor = image
        .records()
        .find_map(|rec| match &rec.body {
            RecordBody::Rebuild(b) => b
                .floors
                .iter()
                .find(|(k, _)| *k == kind::LOG_SEGMENT)
                .map(|f| f.1),
            _ => None,
        })
        .unwrap();
    assert!(floor >= marked + FLOOR_MARGIN, "{floor} {marked}");
}

#[test]
fn a_read_error_in_the_local_scan_fails_the_open_and_leaves_the_manifest_as_found() {
    let (r, _, finals) = unnamed_run_store("scan-io");
    let seg = sealed_names(&r)[0].to_string();
    let out = finals[0]
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    for name in [seg, out] {
        let fs = r.fs.snapshot();
        let found = manifest_bytes(&fs, &r.dir);
        fs.fail_nth(FaultOp::Read, &name, 0, std::io::ErrorKind::Other);
        let config = config_on(&fs, &r.clock, &r.dir, true);
        assert!(
            matches!(Writer::open(&config), Err(OpenError::Io { .. })),
            "{name}"
        );
        assert_eq!(manifest_bytes(&fs, &r.dir), found, "{name}");
        assert!(
            Writer::open(&config).is_ok(),
            "{name}: the next open tries again"
        );
    }
}

#[test]
fn a_manifest_with_a_bad_header_or_an_unsupported_version_is_left_to_the_log_start() {
    let (r, store_id) = corrupt_store("header");
    let bytes = manifest_bytes(&r.fs, &r.dir);
    let mut h = kvik_log::header::FileHeader::decode(&bytes).unwrap();
    h.format_major += 1;
    for poke in [b"XXXX".to_vec(), h.encode().to_vec()] {
        let fs = r.fs.snapshot();
        fs.poke(&r.dir.join(MANIFEST), 0, &poke);
        fs.clear_ops();
        assert!(
            rebuild_if_corrupt(&fs, &r.dir, store_id, 1)
                .unwrap()
                .is_none()
        );
        assert!(fs.ops().is_empty());
    }
}

#[test]
fn a_reader_across_a_rebuild_errors_or_answers_and_never_answers_wrongly() {
    let r = rig("i16", true);
    let w = Writer::open(&r.config).unwrap();
    let id = define(&w);
    emit(&w, id, 1, "ONE");
    emit(&w, id, 2, "TWO");
    let mut d = slot(&w).drive().unwrap();
    d.append(Body::Empty, 6).unwrap();
    d.append(Body::Empty, 7).unwrap();
    let store_id = w.store_id;
    drop(d);
    w.shutdown().unwrap();
    drop(w);
    let before = rows(&r.fs, &r);
    let env = r.config.env.clone();
    let reader = Reader::open(ReaderConfig::new(&r.dir).env(env)).unwrap();
    let all = TimeRange {
        from: Timestamp(i64::MIN),
        to: Timestamp(i64::MAX),
    };
    let read = |want: &[String]| {
        if reader.refresh().is_ok()
            && let Ok(it) = reader.facts(id, all, View::History)
        {
            let got: Vec<String> = it.map(|f| format!("{} {:?}", id.0, f.unwrap())).collect();
            assert_eq!(got, want);
        }
    };
    corrupt(&r.fs, &r.dir, &store_id);
    read(&before);
    let w = Writer::open(&r.config).unwrap();
    assert!(rebuilt_reason(&w).is_some());
    read(&before);
    emit(&w, id, 3, "THREE");
    w.shutdown().unwrap();
    drop(w);
    read(&rows(&r.fs, &r));
    assert_eq!(rows(&r.fs, &r).len(), before.len() + 1);
}

#[test]
fn every_record_of_a_store_compacted_with_its_inputs_still_local_corrupted_in_turn_answers_every_row()
 {
    let (r, w, id) = sealed_store("sweep-local", 3);
    compact_and_release(&r, &w, 2, false);
    emit(&w, id, 1_000, "ABOVE");
    let store_id = w.store_id;
    w.shutdown().unwrap();
    drop(w);
    sweep(&r, store_id, |_| false);
}
