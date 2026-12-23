//! A store whose restore record is in parts (`format.md` A.14 `0x25` field 19) opens as one whose record is whole, and
//! with one part damaged is refused where the whole record damaged is.

use super::*;
use kvik_files::image::read;
use kvik_files::rebuild::encode_manifest;
use kvik_files::record::{Record, record_type};
use kvik_files::restore::{RestoreRecord, whole_restores};

fn manifest() -> std::path::PathBuf {
    Path::new(DST).join(kvik_files::MANIFEST)
}

/// The offsets of the restore records in `DST`'s manifest.
fn offsets(r: &Rig) -> Vec<usize> {
    let id = read_descriptor(&r.fs, Path::new(DST)).unwrap().store_id;
    read(&r.fs.read(&manifest()).unwrap(), &id)
        .unwrap()
        .records
        .iter()
        .filter(|p| p.record.body.record_type() == record_type::RESTORE)
        .map(|p| p.offset as usize)
        .collect()
}

/// Writes `DST`'s restore record in parts of one item each, the records after it at the epochs that follow.
fn split(r: &Rig) -> usize {
    let id = read_descriptor(&r.fs, Path::new(DST)).unwrap().store_id;
    let image = read(&r.fs.read(&manifest()).unwrap(), &id).unwrap();
    let first = &image.records[0].record;
    let whole = RestoreRecord::from_body(&first.body).unwrap().unwrap();
    let bodies = whole
        .to_bodies(100)
        .into_iter()
        .chain(image.records().skip(1).map(|x| x.body.clone()));
    let records: Vec<Record> = (1..)
        .zip(bodies)
        .map(|(e, b)| Record::new(e, first.generation, first.written_at, b))
        .collect();
    assert_eq!(whole_restores(&records), [first.generation].into());
    let bytes = encode_manifest(&records, id, image.header.generation, 0).unwrap();
    r.fs.remove_file(&manifest()).unwrap();
    let f =
        r.fs.open(&manifest(), kvik_log::fs::OpenMode::CreateNew)
            .unwrap();
    f.write_at(&bytes, 0).unwrap();
    f.sync_all().unwrap();
    offsets(r).len()
}

fn dst_files(r: &Rig) -> Vec<(std::path::PathBuf, Option<Vec<u8>>)> {
    let kept = |p: &std::path::PathBuf| {
        p.starts_with(DST) && !p.ends_with("LOCK") && !p.to_string_lossy().contains("leases")
    };
    let paths = r.fs.paths().into_iter().filter(kept);
    paths.map(|p| (p.clone(), r.fs.read(&p))).collect()
}

/// `r` as it is now, apart from it.
fn copy(r: &Rig) -> Rig {
    Rig {
        fs: r.fs.snapshot(),
        clock: r.clock.clone(),
    }
}

/// A restore of `mode` with set-aside positions, and the same with its record in parts.
fn restored(mode: &RestoreMode) -> (Rig, Rig, SeriesId, Position, Vec<Position>) {
    let (whole, a, end, past) = set_aside_of(mode.clone(), 12);
    let parts = copy(&whole);
    assert!(split(&parts) >= 3);
    (whole, parts, a, end, past)
}

#[test]
fn a_store_whose_restore_record_is_in_parts_serves_and_sets_aside_what_the_whole_record_does() {
    for mode in [RestoreMode::Full, RestoreMode::Drill] {
        let (whole, parts, a, end, past) = restored(&mode);
        let seen = |r: &Rig| {
            let s = r.open(DST).unwrap();
            let served: Vec<Position> = history(&s, a).iter().map(|f| f.position).collect();
            assert!(!served.is_empty() && served.iter().all(|p| *p <= end));
            let reports = set_aside_reports(&s);
            assert_eq!(reports.len(), 1);
            assert_eq!(reports[0].first, past[0]);
            let report = s.stats().restore;
            shut(s);
            (served, reports, format!("{report:?}"))
        };
        assert_eq!(seen(&parts), seen(&whole), "{mode:?}");
    }
}

/// What a writer, a writer that may create a store and a reader apart from both are refused with; `None` where one
/// opens.
fn opened(r: &Rig) -> [Option<OpenError>; 3] {
    let before = dst_files(r);
    let writer = |create| block_on(Store::open(r.config(DST).create_if_missing(create))).err();
    let reader = crate::Reader::open(crate::ReaderConfig::new(DST).env(r.env()));
    let out = [writer(false), writer(true), reader.err()];
    assert!(dst_files(r) == before, "an open changed a file");
    out
}

fn corrupt(e: &Option<OpenError>) -> bool {
    matches!(e, Some(OpenError::Corrupt { .. }))
}

/// A drill's record has nothing after it, so damaged whole it reads as a torn tail and only the writers' refusal is
/// pinned (Q-10435); a damaged part is refused by the reader as well.
#[test]
fn a_store_with_one_part_damaged_opens_as_one_with_its_whole_restore_record_damaged() {
    for mode in [RestoreMode::Full, RestoreMode::Drill] {
        let (whole, parts, ..) = restored(&mode);
        let damaged = |r: &Rig, at: usize| {
            let r = copy(r);
            r.fs.poke(&manifest(), at + 20, b"\xff\xff");
            opened(&r)
        };
        let [a, b, reader] = damaged(&whole, offsets(&whole)[0]);
        match mode {
            RestoreMode::Drill => {
                for e in [&a, &b] {
                    assert!(matches!(e, Some(OpenError::Io { .. })), "{e:?}");
                }
            }
            _ => assert!([&a, &b, &reader].into_iter().all(corrupt)),
        }
        for (i, at) in offsets(&parts).into_iter().enumerate() {
            let part = damaged(&parts, at);
            assert!(part.iter().all(corrupt), "{mode:?}: part {i}: {part:?}");
        }
    }
}
