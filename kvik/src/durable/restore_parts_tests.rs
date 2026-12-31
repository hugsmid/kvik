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
        envs: r.envs.clone(),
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

/// The bucket of `r`'s source restored into `DST` of a copy of `r`, with a record of at most `limit` bytes a body.
fn restored_with(r: &Rig, objects: &MemSink, limit: usize) -> Rig {
    let to = copy(r);
    let sink = MemSink::new();
    for (k, v) in objects.objects() {
        sink.set(&k, &v);
    }
    let mut n = 0x5eed;
    let driver = kvik_backup::restore::Restorer::new(
        Arc::new(sink),
        Box::new(|id| ChunkedXChaCha::new(KEY, id)),
        LocalStore {
            fs: Arc::new(to.fs.clone()),
            dir: DST.into(),
        },
        plan::plan,
        Box::new(move || {
            n += 1;
            n
        }),
        config(PlanMode::Full, None),
    )
    .with_part_limit(limit);
    block_on(restore_with(
        Box::new(driver),
        DST.into(),
        &to.env(),
        &ThreadPause,
    ))
    .unwrap();
    to
}

/// Every fact and hour bucket of `ids`, by the store's own reader and by one apart from it.
fn reads(r: &Rig, dir: &str, s: &Store, ids: &[SeriesId]) -> String {
    use crate::Resolution;
    let apart = crate::Reader::open(crate::ReaderConfig::new(dir).env(r.env())).unwrap();
    apart.refresh().unwrap();
    let at = |secs: i64| Timestamp(1_767_225_600_000_000_000 + secs * 1_000_000_000);
    let all = |reader: &crate::Reader| {
        let of = |id: &SeriesId| {
            let facts: Vec<Fact> = reader
                .facts(*id, at(0)..at(7_200), View::History)
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert!(!facts.is_empty());
            let step = Resolution::Step(Duration::from_secs(900));
            let buckets = reader.buckets(*id, at(0)..at(7_200), step).unwrap();
            format!("{facts:?} {buckets:?}")
        };
        ids.iter().map(of).collect::<Vec<_>>().join("\n")
    };
    let own = all(&s.reader());
    assert_eq!(all(&apart), own);
    own
}

#[test]
fn a_store_restored_in_parts_reads_the_same_as_its_source() {
    let r = Rig::new();
    let (a, b) = source(&r, 24, 4);
    let sink = MemSink::new();
    let sink = Arc::new(sink);
    r.upload(SRC, &sink);
    let parts = restored_with(&r, &sink, 300);
    let whole = restored_with(&r, &sink, 1 << 20);
    assert!(offsets(&parts).len() >= 6);
    assert_eq!(offsets(&whole).len(), 1);

    // Everything of the source was sealed and copied, so the restored stores hold all of it.
    let (src, p, w) = (
        r.open(SRC).unwrap(),
        parts.open(DST).unwrap(),
        whole.open(DST).unwrap(),
    );
    let ids = [a, b];
    let before = reads(&r, SRC, &src, &ids);
    shut(src);
    assert_eq!(reads(&parts, DST, &p, &ids), before);
    assert_eq!(reads(&whole, DST, &w, &ids), before);
    for s in [&p, &w] {
        for i in 24..40 {
            emit(s, a, i * 60, i as f64);
            emit(s, b, i, 0.5);
        }
    }
    let after = reads(&parts, DST, &p, &ids);
    assert_eq!(after, reads(&whole, DST, &w, &ids));
    shut(p);
    shut(w);
    let (p, w) = (parts.open(DST).unwrap(), whole.open(DST).unwrap());
    assert_eq!(reads(&parts, DST, &p, &ids), after);
    assert_eq!(reads(&whole, DST, &w, &ids), after);
    shut(p);
    shut(w);
}
