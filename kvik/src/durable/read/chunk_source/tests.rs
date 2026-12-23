use std::sync::Arc;

use kvik_files::compaction::compacted_through;

use super::super::chunk_rig::{ChunkRig, SEAL, T0};
use super::super::log_source::LogTail;
use super::super::view::View;
use super::*;
use crate::durable::reader::DurableReader;
use crate::health::{Health, Reason};

const H: i64 = 3_600_000_000_000;

mod announce;

/// A row as the tests compare it.
type Key = (LogPos, i64, u32, i64, FactRow);

fn key_of(s: &Stored) -> Key {
    (
        s.position,
        s.row.t,
        s.row.series_id,
        s.received_at,
        s.row.clone(),
    )
}

fn whole<'a>(series: &'a [u32], v: &View) -> Pass<'a> {
    Pass {
        series,
        from: i64::MIN,
        to: i64::MAX,
        above: None,
        upto: v.cut().durable,
        revisions: false,
    }
}

fn chunk_rows(r: &DurableReader, v: &View, pass: &Pass<'_>) -> Result<Vec<Stored>, QueryError> {
    let mut src = r.chunk_source(v, false);
    match src.read(pass, u64::MAX / 4, 0)? {
        Read::Rows(rows) => Ok(rows),
        Read::TooMany => panic!("within the budget"),
    }
}

fn log_rows(r: &DurableReader, v: &View, pass: &Pass<'_>) -> Vec<Stored> {
    let mut tail = LogTail {
        reader: r,
        view: v,
        listed: Vec::new(),
    };
    match tail.read(pass, u64::MAX / 4, 0).unwrap() {
        Read::Rows(rows) => rows,
        Read::TooMany => panic!("within the budget"),
    }
}

/// Three series over three segments, the first two compacted, and a tail.
fn three_segments(name: &str) -> ChunkRig {
    let mut rig = ChunkRig::new(name, 3);
    rig.emit(&[(0, 0, 1.0), (1, 0, 2.0), (2, 5, 3.0)]);
    rig.emit(&[(0, H / 2, 1.5), (1, H / 3, 2.5)]);
    rig.seal_then(&[(0, H, 4.0), (2, H + 7, 5.0), (1, H + 1, -0.0)]);
    rig.seal_then(&[(0, 3 * H, 6.0), (1, 2 * H, 7.0)]);
    assert!(rig.compact() > 0);
    rig.emit(&[(0, 4 * H, 8.0), (2, 4 * H, 9.0)]);
    rig
}

fn ids(rig: &ChunkRig) -> Vec<u32> {
    rig.ids.iter().map(|s| s.0).collect()
}

#[test]
fn the_chunk_source_alone_gives_the_logs_rows_at_or_below_c_g() {
    let rig = three_segments("alone");
    let r = rig.reader();
    let v = r.snapshot().unwrap();
    assert!(!v.chunks().through().is_empty() && !v.chunks().files().is_empty());
    let series = ids(&rig);
    for (from, to) in [
        (i64::MIN, i64::MAX),
        (T0, T0 + H),
        (T0 + H + 1, T0 + 3 * H),
        (T0 + 5, T0 + 5),
    ] {
        for s in [&series[..], &series[..1], &series[1..]] {
            let pass = Pass {
                from,
                to,
                ..whole(s, &v)
            };
            let chunks: Vec<_> = chunk_rows(&r, &v, &pass)
                .unwrap()
                .iter()
                .map(key_of)
                .collect();
            let log: Vec<_> = log_rows(&r, &v, &pass)
                .iter()
                .filter(|s| v.chunks().compacted(s.position))
                .map(key_of)
                .collect();
            assert_eq!(chunks, log, "{from} {to} {s:?}");
        }
    }
    let all = chunk_rows(&r, &v, &whole(&series, &v)).unwrap();
    assert!(all.len() >= 8 && all.iter().all(|s| v.chunks().compacted(s.position)));
}

#[test]
fn the_chunk_source_keeps_above_and_upto() {
    let rig = three_segments("bounds");
    let r = rig.reader();
    let v = r.snapshot().unwrap();
    let series = ids(&rig);
    let all = chunk_rows(&r, &v, &whole(&series, &v)).unwrap();
    let mut positions: Vec<LogPos> = all.iter().map(|s| s.position).collect();
    positions.sort();
    let (lo, hi) = (positions[1], positions[positions.len() - 2]);
    let pass = Pass {
        above: Some(lo),
        upto: hi,
        ..whole(&series, &v)
    };
    let got: Vec<LogPos> = chunk_rows(&r, &v, &pass)
        .unwrap()
        .iter()
        .map(|s| s.position)
        .collect();
    let want: Vec<LogPos> = all
        .iter()
        .map(|s| s.position)
        .filter(|p| *p > lo && *p <= hi)
        .collect();
    assert_eq!(got, want);
}

#[test]
fn a_pass_past_the_budget_is_too_many() {
    let rig = three_segments("budget");
    let r = rig.reader();
    let v = r.snapshot().unwrap();
    let series = ids(&rig);
    let mut src = r.chunk_source(&v, false);
    assert!(matches!(
        src.read(&whole(&series, &v), 100, 0).unwrap(),
        Read::TooMany
    ));
}

/// The catalogue's C(g) at `epoch`, replayed from the manifest on disk.
fn c_g_at(rig: &ChunkRig, epoch: u64) -> std::collections::BTreeMap<u32, u64> {
    let bytes = rig
        .fs
        .read(&rig.path().join(kvik_log::store::MANIFEST))
        .unwrap();
    let image = kvik_files::image::read(&bytes, &rig.w.store_id).unwrap();
    let c = kvik_files::catalogue::Catalogue::replay(image.records().filter(|r| r.epoch <= epoch))
        .unwrap();
    compacted_through(&c)
}

#[test]
fn c_g_at_a_cut_equals_compacted_through_at_its_epoch_in_both_kinds_of_reader() {
    let mut rig = ChunkRig::new("both-readers", 3);
    let own = rig.w.reader().unwrap();
    rig.emit(&[(0, 0, 1.0), (1, 0, 2.0), (2, 5, 3.0)]);
    own.refresh().unwrap();
    rig.seal_then(&[(0, H, 4.0), (2, H + 7, 5.0)]);
    rig.seal_then(&[(0, 3 * H, 6.0), (1, 2 * H, 7.0)]);
    own.refresh().unwrap();
    assert!(rig.compact() > 0);
    let other = rig.reader();
    own.refresh().unwrap();
    for r in [&other, &*own] {
        let v = r.snapshot().unwrap();
        assert_eq!(v.chunks().epoch(), v.cut().epoch);
        assert_eq!(v.chunks().through(), &c_g_at(&rig, v.cut().epoch));
        assert_eq!(
            v.chunks().through(),
            &c_g_at(&rig, u64::MAX),
            "C(g) after the publish"
        );
        assert!(!v.chunks().through().is_empty());
    }
}

#[test]
fn a_view_taken_before_a_publish_keeps_its_files_and_c_g() {
    let mut rig = three_segments("held-cut");
    let r = rig.reader();
    let before = r.snapshot().unwrap();
    let series = ids(&rig);
    let rows_before = chunk_rows(&r, &before, &whole(&series, &before))
        .unwrap()
        .len();
    rig.seal_then(&[(0, 5 * H, 10.0)]);
    assert!(rig.compact() > 0);
    rig.clock.advance(SEAL);
    r.refresh().unwrap();
    let after = r.snapshot().unwrap();
    assert!(after.chunks().files().len() > before.chunks().files().len());
    assert_ne!(after.chunks().through(), before.chunks().through());
    assert_eq!(
        chunk_rows(&r, &before, &whole(&series, &before))
            .unwrap()
            .len(),
        rows_before
    );
    assert!(
        chunk_rows(&r, &after, &whole(&series, &after))
            .unwrap()
            .len()
            > rows_before
    );
}

#[test]
fn a_catalogue_that_cannot_be_judged_or_has_no_files_gives_c_g_at_the_origin() {
    let c = kvik_files::catalogue::Catalogue::new();
    assert_eq!(Chunks::of(&c, 3), Ok(Chunks::origin(3)));
    let rig = ChunkRig::new("no-manifest-records", 1);
    rig.emit(&[(0, 0, 1.0)]);
    let r = rig.reader();
    let v = r.snapshot().unwrap();
    assert!(v.chunks().through().is_empty() && v.chunks().files().is_empty());
}

/// Flips one byte of the first compacted file, `at` bytes from its end.
fn flip(rig: &ChunkRig, at: usize) -> (u32, u64) {
    let (key, path) = rig.files().into_iter().next().unwrap();
    let bytes = rig.fs.read(&path).unwrap();
    let i = bytes.len() - at;
    rig.fs.poke(&path, i, &[bytes[i] ^ 0x40]);
    key
}

fn damage_reasons(h: Health) -> Vec<(u32, u64)> {
    let reasons = match h {
        Health::Degraded { reasons } | Health::ReadOnly { reasons, .. } => reasons,
        _ => Vec::new(),
    };
    reasons
        .into_iter()
        .filter_map(|r| match r {
            Reason::CompactedFileDamaged {
                generation,
                file_id,
                ..
            } => Some((generation, file_id)),
            _ => None,
        })
        .collect()
}

#[test]
fn a_damaged_file_is_an_error_naming_it_its_mark_holds_for_the_run_and_health_names_it() {
    let rig = three_segments("damaged");
    let own = rig.shared_latch_reader();
    let v = own.snapshot().unwrap();
    let series = ids(&rig);
    let pass = whole(&series, &v);
    assert!(chunk_rows(&own, &v, &pass).is_ok());
    assert!(damage_reasons(rig.w.health()).is_empty());
    let key = flip(&rig, 200);
    let path = final_path(rig.path(), key.0, key.1);
    for _ in 0..2 {
        match chunk_rows(&own, &v, &pass) {
            Err(QueryError::Corrupt { file }) => assert_eq!(file, path),
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(damage_reasons(rig.w.health()), vec![key]);
}

#[test]
fn a_marked_file_stays_an_error_after_its_bytes_are_mended() {
    let rig = three_segments("mended");
    let own = rig.shared_latch_reader();
    let v = own.snapshot().unwrap();
    let series = ids(&rig);
    let pass = whole(&series, &v);
    let (_, path) = rig.files().into_iter().next().unwrap();
    let good = rig.fs.read(&path).unwrap();
    flip(&rig, 200);
    assert!(chunk_rows(&own, &v, &pass).is_err());
    rig.fs.poke(&path, 0, &good);
    assert!(matches!(
        chunk_rows(&own, &v, &pass),
        Err(QueryError::Corrupt { .. })
    ));
    assert!(chunk_rows(&rig.reader(), &v, &pass).is_ok());
}

#[test]
fn a_missing_file_is_an_error_never_fewer_rows() {
    let rig = three_segments("missing");
    let r = rig.reader();
    let v = r.snapshot().unwrap();
    let series = ids(&rig);
    let (_, path) = rig.files().into_iter().next().unwrap();
    rig.fs.remove_file(&path).unwrap();
    assert!(
        matches!(chunk_rows(&r, &v, &whole(&series, &v)), Err(QueryError::Corrupt { file }) if file == path)
    );
}

#[test]
fn a_restarted_reader_finds_the_damage_again() {
    let rig = three_segments("restart");
    let series = ids(&rig);
    flip(&rig, 200);
    for _ in 0..2 {
        let r = Arc::new(rig.reader());
        let v = r.snapshot().unwrap();
        assert!(matches!(
            chunk_rows(&r, &v, &whole(&series, &v)),
            Err(QueryError::Corrupt { .. })
        ));
    }
}

#[test]
fn the_catalogue_at_an_epoch_before_a_publish_holds_none_of_its_files() {
    let rig = three_segments("earlier-epoch");
    let v = rig.reader().snapshot().unwrap();
    let now = v.chunks().epoch();
    assert!(!v.chunks().files().is_empty());
    let read = |e| Chunks::try_read(&rig.fs, rig.path(), &rig.w.store_id, e).unwrap();
    assert_eq!(
        &read(now).under(v.chunks().witness().unwrap()),
        &**v.chunks()
    );
    assert!(read(1).files().is_empty() && read(1).through().is_empty());
}

#[test]
fn a_failed_read_of_a_compacted_file_is_io_naming_it_and_leaves_no_mark() {
    let rig = three_segments("read-fails");
    let own = rig.shared_latch_reader();
    let v = own.snapshot().unwrap();
    let series = ids(&rig);
    let pass = whole(&series, &v);
    let want = chunk_rows(&own, &v, &pass).unwrap();
    let (key, path) = rig.files().into_iter().next().unwrap();
    let name = path.file_name().unwrap().to_str().unwrap().to_owned();
    rig.fs.fail_nth(
        kvik_log::fs::FaultOp::Read,
        &name,
        1,
        std::io::ErrorKind::Other,
    );
    match chunk_rows(&own, &v, &pass) {
        Err(QueryError::Io { path: p, .. }) => assert_eq!(p, path),
        other => panic!("{other:?}"),
    }
    assert_eq!(rig.w.latch.damage(key), None);
    let again: Vec<_> = chunk_rows(&own, &v, &pass)
        .unwrap()
        .iter()
        .map(key_of)
        .collect();
    assert_eq!(again, want.iter().map(key_of).collect::<Vec<_>>());
    let len = rig.fs.read(&path).unwrap().len() as u64;
    rig.fs
        .open(&path, OpenMode::ReadWrite)
        .unwrap()
        .set_len(len / 2)
        .unwrap();
    match chunk_rows(&own, &v, &pass) {
        Err(QueryError::Corrupt { file }) => assert_eq!(file, path),
        other => panic!("{other:?}"),
    }
    assert!(rig.w.latch.damage(key).is_some());
}

#[test]
fn a_separate_process_readers_health_names_a_damaged_file_it_found() {
    let rig = three_segments("public-health");
    let reader =
        crate::Reader::open(crate::ReaderConfig::new(rig.path()).env(rig.config.env.clone()))
            .unwrap();
    assert!(damage_reasons(reader.health()).is_empty());
    let key = flip(&rig, 200);
    let all = crate::time::TimeRange::new(
        crate::time::Timestamp(i64::MIN),
        crate::time::Timestamp(i64::MAX),
    );
    let read = reader
        .facts_of(&rig.ids, all, crate::read::View::Current)
        .and_then(|f| f.into_iter().collect::<Result<Vec<_>, _>>());
    assert!(matches!(read, Err(QueryError::Corrupt { .. })), "{read:?}");
    assert_eq!(damage_reasons(reader.health()), vec![key]);
}

#[test]
fn the_catalogue_one_epoch_before_the_publish_holds_neither_its_file_nor_its_c_g() {
    let rig = three_segments("publish-epoch");
    let read = |e| Chunks::try_read(&rig.fs, rig.path(), &rig.w.store_id, e).unwrap();
    let now = rig.reader().snapshot().unwrap().chunks().epoch();
    let e = (1..=now).find(|&e| !read(e).files().is_empty()).unwrap();
    assert!(read(e - 1).files().is_empty() && read(e - 1).through().is_empty());
    assert!(!read(e).through().is_empty());
}

#[test]
fn a_file_whose_layout_differs_from_its_record_is_corrupt_and_marked() {
    let rig = three_segments("layout");
    let r = rig.shared_latch_reader();
    let v = r.snapshot().unwrap();
    let mut files = v.chunks().files().to_vec();
    files[0].layout.period_start += 1;
    let key = (files[0].generation, files[0].file_id);
    let chunks = v.chunks().with_files(files);
    let mut src = ChunkSource {
        chunks: &chunks,
        ..r.chunk_source(&v, false)
    };
    let series = ids(&rig);
    let pass = Pass {
        from: i64::MIN,
        to: i64::MAX,
        ..whole(&series, &v)
    };
    match src.read(&pass, u64::MAX / 4, 0) {
        Err(QueryError::Corrupt { file }) => assert_eq!(file, final_path(rig.path(), key.0, key.1)),
        other => panic!("{other:?}"),
    }
    assert!(rig.w.latch.damage(key).is_some());
}

/// Two facts at one (series, t), compacted: the later is current, the earlier goes to a revision file.
fn revised_once(name: &str) -> ChunkRig {
    let mut rig = ChunkRig::new(name, 1);
    rig.emit(&[(0, 0, 1.0)]);
    rig.emit(&[(0, 0, 2.0)]);
    rig.seal_then(&[(0, H, 3.0)]);
    assert!(rig.compact() > 0);
    rig
}

#[test]
fn revision_files_are_read_for_history_only() {
    let rig = revised_once("revision-class");
    let r = rig.reader();
    let v = r.snapshot().unwrap();
    assert!(
        v.chunks()
            .files()
            .iter()
            .any(|f| f.class == FileClass::Revision)
    );
    let series = ids(&rig);
    let pass = Pass {
        from: T0,
        to: T0,
        ..whole(&series, &v)
    };
    let read = |history| match r.chunk_source(&v, history).read(&pass, u64::MAX / 4, 0) {
        Ok(Read::Rows(rows)) => rows,
        other => panic!("{other:?}"),
    };
    let current = read(false);
    assert_eq!(current.len(), 1);
    assert_eq!(read(true).len(), 2);
    let log: Vec<_> = log_rows(&r, &v, &pass).iter().map(key_of).collect();
    assert!(log.contains(&key_of(&current[0])));
}

#[test]
fn a_set_aside_batch_is_skipped_by_the_chunk_source() {
    let mut rig = ChunkRig::new("set-aside", 2);
    rig.emit(&[(0, 0, 1.0), (1, 0, 2.0)]);
    let first = {
        let r = rig.reader();
        let v = r.snapshot().unwrap();
        let series = ids(&rig);
        log_rows(&r, &v, &whole(&series, &v))
            .last()
            .unwrap()
            .position
    };
    rig.emit(&[(0, H, 3.0), (1, H, 4.0)]);
    let end = kvik_log::setaside::RestoredEnd {
        generation: 1,
        end: (first.generation, first.sequence),
    };
    rig.set_aside = kvik_log::setaside::SetAside::new(vec![end]);
    rig.seal_then(&[(0, 2 * H, 5.0)]);
    assert!(rig.compact() > 0);
    let r = rig.reader();
    let v = r.snapshot().unwrap();
    let series = ids(&rig);
    let pass = whole(&series, &v);
    let chunks: Vec<_> = chunk_rows(&r, &v, &pass)
        .unwrap()
        .iter()
        .map(key_of)
        .collect();
    let log: Vec<_> = log_rows(&r, &v, &pass)
        .iter()
        .filter(|s| {
            v.chunks().compacted(s.position)
                && !rig
                    .set_aside
                    .holds((s.position.generation, s.position.sequence))
        })
        .map(key_of)
        .collect();
    assert!(!chunks.is_empty());
    assert_eq!(chunks, log);
}

#[test]
fn a_short_read_anywhere_in_a_compacted_file_is_corrupt_and_marks_it() {
    let rig = three_segments("short-read");
    let series = ids(&rig);
    let (key, path) = rig.files().into_iter().next().unwrap();
    let name = path.file_name().unwrap().to_str().unwrap().to_owned();
    let mut failed = 0;
    for skip in 0.. {
        let r = rig.reader();
        let v = r.snapshot().unwrap();
        rig.fs.fail_nth(
            kvik_log::fs::FaultOp::Read,
            &name,
            skip,
            std::io::ErrorKind::UnexpectedEof,
        );
        match chunk_rows(&r, &v, &whole(&series, &v)) {
            Ok(_) => break,
            Err(QueryError::Corrupt { file }) => assert_eq!(file, path),
            Err(e) => panic!("read {skip}: {e:?}"),
        }
        assert_eq!(
            damage_reasons(Health::Degraded {
                reasons: r.damage_reasons()
            }),
            vec![key]
        );
        failed += 1;
    }
    assert!(
        failed > 2,
        "the open, the index and a data block each read the file"
    );
}

fn blocks_for(r: &DurableReader, v: &View, passes: &[Pass<'_>]) -> (u64, Vec<Key>) {
    let mut blocks = 0;
    let mut rows = Vec::new();
    for pass in passes {
        let mut src = r.chunk_source(v, false);
        match src.read(pass, u64::MAX / 4, 0).unwrap() {
            Read::Rows(got) => rows.extend(got.iter().map(key_of)),
            Read::TooMany => panic!("within the budget"),
        }
        blocks += src.blocks;
    }
    (blocks, rows)
}

#[test]
fn parts_that_split_a_block_decode_it_once_and_give_the_whole_reads_rows() {
    let rig = three_segments("carried");
    let series = ids(&rig);
    let whole_read = {
        let r = rig.reader();
        let v = r.snapshot().unwrap();
        blocks_for(&r, &v, &[whole(&series, &v)])
    };
    let r = rig.reader();
    let v = r.snapshot().unwrap();
    let mid = T0 + H / 3;
    let parts = [
        Pass {
            from: i64::MIN,
            to: mid,
            ..whole(&series, &v)
        },
        Pass {
            from: mid + 1,
            to: i64::MAX,
            ..whole(&series, &v)
        },
    ];
    let split = blocks_for(&r, &v, &parts);
    assert_eq!(split.0, whole_read.0, "a straddling block decoded twice");
    let mut rows = split.1;
    rows.sort_by_key(|k| (k.1, k.2, k.0));
    assert_eq!(rows, whole_read.1);
}

#[test]
fn the_chunk_sources_rows_come_in_the_merges_order_across_files_and_series() {
    let rig = three_segments("order");
    let r = rig.reader();
    let v = r.snapshot().unwrap();
    let series = ids(&rig);
    let rows = chunk_rows(&r, &v, &whole(&series, &v)).unwrap();
    let keys: Vec<_> = rows
        .iter()
        .map(|s| (s.row.t, s.row.series_id, s.position))
        .collect();
    let mut sorted = keys.clone();
    sorted.sort();
    assert!(keys.len() >= 8);
    assert_eq!(keys, sorted);
}

/// Each kind of version refusal a compacted file can give (`format-compacted.md` B.1; the chunk crate's goldens pin
/// which files give which).
fn refusals() -> Vec<FileError> {
    let at = |offset, element| FileError::Unsupported { offset, element };
    vec![
        at(0, FileElement::FormatMajor(kvik_log::FORMAT_MAJOR + 1)),
        at(64, FileElement::DescriptionField(14)),
        at(128, FileElement::Data(kvik_chunk::Element::Column(0x12))),
        at(192, FileElement::IndexFlags(1 << 4)),
        at(256, FileElement::Entries(kvik_log::Element::EntryType(99))),
    ]
}

#[test]
fn an_unsupported_compacted_file_fails_the_read_as_unsupported_and_is_not_marked_damaged() {
    for e in refusals() {
        let (offset, major) = match &e {
            FileError::Unsupported {
                offset,
                element: FileElement::FormatMajor(v),
            } => (*offset, u32::from(*v)),
            FileError::Unsupported { offset, .. } => (*offset, u32::from(kvik_log::FORMAT_MAJOR)),
            _ => unreachable!(),
        };
        let detail = e.to_string();
        // Where the log has the element, its words.
        let words = match offset {
            0 => "format major version 2 (supported: 1), at offset 0",
            256 => "entry type 99, at offset 256",
            _ => &detail,
        };
        let Fail::Unsupported(e) = Fail::from(e) else {
            panic!("{detail}: not a version refusal");
        };
        match unsupported(PathBuf::from("f.kvc"), &e) {
            QueryError::UnsupportedFormat {
                file,
                found,
                supported,
                offset: at,
                detail: text,
            } => {
                assert_eq!(text, format!("{} ({words})", kvik_log::NEWER_VERSION));
                assert_eq!(file, PathBuf::from("f.kvc"));
                assert_eq!(found, major, "{detail}");
                assert_eq!(supported, u32::from(kvik_log::FORMAT_MAJOR));
                assert_eq!(at, Some(offset));
            }
            other => panic!("{other:?}"),
        }
    }
    let rig = three_segments("unsupported");
    let own = rig.shared_latch_reader();
    let v = own.snapshot().unwrap();
    let series = ids(&rig);
    let pass = whole(&series, &v);
    let (key, path) = rig.files().into_iter().next().unwrap();
    let bytes = rig.fs.read(&path).unwrap();
    let mut h = kvik_log::header::FileHeader::decode(&bytes).unwrap();
    h.format_major = kvik_log::FORMAT_MAJOR + 1;
    rig.fs.poke(&path, 0, &h.encode());
    for _ in 0..2 {
        match chunk_rows(&own, &v, &pass) {
            Err(QueryError::UnsupportedFormat {
                file,
                found,
                offset,
                ..
            }) => {
                assert_eq!(file, path);
                assert_eq!(found, u32::from(kvik_log::FORMAT_MAJOR) + 1);
                assert_eq!(offset, Some(0));
            }
            other => panic!("{other:?}"),
        }
    }
    assert!(damage_reasons(rig.w.health()).is_empty());
    assert_eq!(rig.w.latch.unsupported(), vec![key]);
}
