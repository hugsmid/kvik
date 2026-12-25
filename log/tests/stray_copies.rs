//! Starts and runs of a writer beside identical copies of its sealed segments (`format.md` A.12).
mod dirs_rig;

use dirs_rig::*;
use kvik_log::block::encode_block;
use kvik_log::fs::{FaultOp, OpenMode, aside_name};
use kvik_log::manifest::{RECORD_RESIDENCE, RECORD_SEALED};
use kvik_log::reader::{LogReader, ReadEvent, ReaderConfig};
use kvik_log::store::StoreError;
use kvik_log::writer::OpenError;
use sha2::{Digest, Sha256};

fn path(n: SegmentName) -> PathBuf {
    dir().join("log").join(n.to_string())
}

fn names(r: &Rig) -> Vec<SegmentName> {
    let mut v: Vec<_> =
        r.fs.paths()
            .iter()
            .filter_map(|p| SegmentName::parse(p.file_name()?.to_str()?))
            .collect();
    v.sort();
    v
}

fn first_sealed(r: &Rig) -> SegmentName {
    names(r).into_iter().find(|n| n.sealed).unwrap()
}

fn put(r: &Rig, n: SegmentName, bytes: &[u8]) {
    let f = r.fs.open(&path(n), OpenMode::CreateNew).unwrap();
    f.write_at(bytes, 0).unwrap();
    f.sync_all().unwrap();
}

/// Records segment `n` listed, then released, and unlinks it.
fn release(r: &Rig, n: SegmentName) {
    let at = dir().join("MANIFEST");
    let bytes = r.fs.read(&path(n)).unwrap();
    let mut d = [0u8; 80];
    d[0] = 1;
    d[4..8].copy_from_slice(&n.generation.to_le_bytes());
    d[8..16].copy_from_slice(&n.file_id.to_le_bytes());
    d[40..72].copy_from_slice(&Sha256::digest(&bytes));
    for (t, more) in [
        (RECORD_SEALED, &[][..]),
        (RECORD_RESIDENCE, &[2, 0, 1, 0, 1, 0, 0, 0][..]),
    ] {
        let mut manifest = r.fs.read(&at).unwrap();
        let end = manifest.len();
        let epoch = read_manifest(&manifest, &STORE_ID).unwrap().last_epoch() + 1;
        let mut body = epoch.to_le_bytes().to_vec();
        body.resize(24, 0);
        body.extend_from_slice(&[1, 0, 80, 0]);
        body.extend_from_slice(&d);
        body.extend_from_slice(more);
        encode_block(t, 0, &body, &mut manifest).unwrap();
        let f = r.fs.open(&at, OpenMode::ReadWrite).unwrap();
        f.write_at(&manifest[end..], end as u64).unwrap();
        f.sync_all().unwrap();
    }
    r.fs.remove_file(&path(n)).unwrap();
}

/// A store with sealed segments, its writer stopped.
fn stopped() -> Rig {
    let mut r = Rig::new(cfg());
    ingest(&mut r, 200, 0);
    r.settle();
    let now = r.clock.monotonic();
    r.w.as_mut().unwrap().shutdown(now).unwrap();
    r.w = None;
    r
}

/// Starts the writer, the copies it found left out of the log directory; their names.
fn start(r: &mut Rig) -> Vec<SegmentName> {
    r.open();
    let w = r.w.as_ref().unwrap();
    let strays = w.start_report().strays.clone();
    r.dirs = Some(
        Directories::new(
            Arc::new(r.fs.clone()),
            &dir(),
            STORE_ID,
            w.directory_start(),
            DirectoryOptions::default(),
        )
        .leaving_out(&strays),
    );
    strays
}

fn starts_beside(copies: u64, generation: u32, released: bool) {
    let mut r = stopped();
    let original = first_sealed(&r);
    let bytes = r.fs.read(&path(original)).unwrap();
    let top = names(&r).iter().map(|n| n.file_id).max().unwrap();
    let strays: Vec<_> = (top + 1..=top + copies)
        .map(|file_id| SegmentName {
            generation,
            file_id,
            sealed: true,
        })
        .collect();
    for &n in &strays {
        put(&r, n, &bytes);
    }
    if released {
        release(&r, original);
    }
    for round in 0..2 {
        let before = names(&r);
        assert_eq!(start(&mut r), strays);
        ingest(&mut r, 200, 1_000_000 * (round + 1));
        r.settle();
        let issued: Vec<_> = names(&r)
            .into_iter()
            .filter(|n| !before.iter().any(|b| b.file_id == n.file_id))
            .collect();
        assert!(issued.iter().filter(|n| n.sealed).count() > 1);
        assert!(
            issued.iter().all(|n| n.file_id > top + copies),
            "{issued:?}"
        );
        for &n in &strays {
            assert_eq!(r.fs.read(&path(n)).unwrap(), bytes, "{n}");
        }
        let stats = r.dirs.as_ref().unwrap().stats();
        assert_eq!(stats.unlisted, 0);
        // With no copy either, the log directory lists nothing past a segment gone from the front.
        if !released {
            assert_eq!(stats.described, 0, "no copy is hashed");
            let listed: Vec<_> = r.load().unwrap().segments().cloned().collect();
            assert_eq!(listed, r.sealed(), "every segment but the copies");
        }
    }
}

#[test]
fn a_writer_starts_and_seals_beside_copies_of_a_segment_present() {
    starts_beside(1, 0, false);
    starts_beside(3, 0, false);
}

#[test]
fn a_writer_starts_and_seals_beside_copies_of_a_released_segment() {
    starts_beside(1, 0, true);
    starts_beside(3, 0, true);
}

#[test]
fn a_copy_named_in_a_later_generation_does_not_refuse_the_start() {
    starts_beside(1, 3, false);
    starts_beside(1, 3, true);
}

fn opened(r: &Rig) -> Result<LogWriter, OpenError> {
    let store = StoreDir::open(Arc::new(r.fs.clone()), &dir(), None).unwrap();
    LogWriter::open(
        store,
        cfg(),
        Some([1; 16]),
        r.clock.monotonic(),
        r.clock.wall(),
    )
}

#[test]
fn an_open_segment_of_a_later_generation_beside_a_copy_of_its_name_still_refuses_the_start() {
    let r = stopped();
    let bytes = r.fs.read(&path(first_sealed(&r))).unwrap();
    for sealed in [true, false] {
        put(
            &r,
            SegmentName {
                generation: 3,
                file_id: 1_000,
                sealed,
            },
            &bytes,
        );
        match opened(&r) {
            Ok(_) => assert!(sealed),
            Err(OpenError::Store(StoreError::Generation { found: 3, .. })) => assert!(!sealed),
            Err(e) => panic!("{e:?}"),
        }
    }
}

#[test]
fn a_copy_under_a_released_segments_name_is_named_by_the_start_and_kept() {
    let mut r = stopped();
    let sealed: Vec<_> = names(&r).into_iter().filter(|n| n.sealed).collect();
    let bytes = r.fs.read(&path(sealed[1])).unwrap();
    release(&r, sealed[0]);
    put(&r, sealed[0], &bytes);
    assert_eq!(start(&mut r), [sealed[0]]);
    ingest(&mut r, 200, 1_000_000);
    r.settle();
    assert_eq!(r.fs.read(&path(sealed[0])).unwrap(), bytes);
}

#[test]
fn a_changed_copy_refuses_the_start_with_its_original_present_or_released() {
    let r = stopped();
    let original = first_sealed(&r);
    let mut bytes = r.fs.read(&path(original)).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    let copy = SegmentName {
        file_id: 1_000,
        ..original
    };
    put(&r, copy, &bytes);
    for released in [false, true] {
        if released {
            release(&r, original);
        }
        match opened(&r) {
            Err(OpenError::Store(StoreError::SegmentMisnamed { file, .. })) => {
                assert_eq!(file, copy.to_string())
            }
            other => panic!("{:?}", other.map(|_| ())),
        }
    }
}

/// A store whose writer stopped with one full segment not sealed, and that segment's name when it is.
fn stopped_before_a_seal() -> (Rig, SegmentName) {
    let mut r = Rig::new(cfg());
    ingest(&mut r, 100, 0);
    r.fs.fail_nth(FaultOp::Rename, ".kvl", 0, std::io::ErrorKind::ResourceBusy);
    ingest(&mut r, 200, 1_000_000);
    r.dirs = None;
    r.w = None;
    let all = names(&r);
    let full = all
        .iter()
        .find(|n| !n.sealed && all.iter().any(|m| m.sealed && m.file_id > n.file_id));
    let full = SegmentName {
        sealed: true,
        ..*full.expect("a segment left unsealed")
    };
    (r, full)
}

/// Files that are not the segment whose name they lie under.
fn foreign(r: &Rig) -> Vec<(&'static str, Vec<u8>)> {
    let copy = r.fs.read(&path(first_sealed(r))).unwrap();
    let mut changed = copy.clone();
    *changed.last_mut().unwrap() ^= 1;
    let mut later = copy.clone();
    later[200] ^= 1;
    vec![
        ("a copy", copy),
        ("a copy with its last byte changed", changed),
        ("a copy with a block changed", later),
        ("garbage", vec![0xEE; 900]),
        ("an empty file", Vec::new()),
    ]
}

fn aside(r: &Rig, n: SegmentName, k: u32) -> Option<Vec<u8>> {
    r.fs.read(&dir().join("log").join(aside_name(&n.to_string(), k)))
}

/// Every fact in the segments under their own names.
fn facts(r: &Rig) -> usize {
    batches(&r.fs).iter().map(|b| facts_of(&b.2).count()).sum()
}

#[test]
fn a_start_that_finishes_a_seal_keeps_the_file_under_the_sealed_name() {
    let (r, _) = stopped_before_a_seal();
    for (what, bytes) in foreign(&r) {
        let (mut r, n) = stopped_before_a_seal();
        let before = facts(&r);
        put(&r, n, &bytes);
        assert_eq!(start(&mut r), [n], "{what}");
        let report = r.w.as_ref().unwrap().start_report().clone();
        assert!(report.to_seal.contains(&n.file_id), "{what}");
        assert_eq!(report.losses, [], "{what}");
        assert_eq!(report.aside, [""; 0], "{what}");
        ingest(&mut r, 100, 2_000_000);
        r.settle();
        assert_eq!(aside(&r, n, 0).as_ref(), Some(&bytes), "{what}");
        assert_eq!(
            facts(&r),
            before + (0..100).map(|k| 1 + k % 3).sum::<usize>()
        );
        let sealed = r.sealed();
        assert!(sealed.iter().any(|s| s.file_id == n.file_id), "{what}");
        let listed: Vec<_> = r.load().unwrap().segments().cloned().collect();
        assert_eq!(listed, sealed, "{what}");
        // The next start names the file and passes it over.
        assert_eq!(start(&mut r), [], "{what}");
        let report = r.w.as_ref().unwrap().start_report();
        assert_eq!(report.aside, [aside_name(&n.to_string(), 0)], "{what}");
    }
}

#[test]
fn a_segment_sealed_at_a_strays_name_before_the_directories_list_the_log_is_listed() {
    let (mut r, n) = stopped_before_a_seal();
    let bytes = foreign(&r).swap_remove(1).1;
    put(&r, n, &bytes);
    assert_eq!(start(&mut r), [n]);
    assert_eq!(aside(&r, n, 0), Some(bytes));
    // The listing alone finds the segment.
    r.sealed_records.clear();
    r.settle();
    let listed: Vec<_> = r.load().unwrap().segments().cloned().collect();
    assert!(listed.iter().any(|s| s.file_id == n.file_id));
    assert_eq!(listed, r.sealed());
}

/// The highest sealed name the writer has yet to take: the segment created ahead of use.
fn next_name(r: &Rig) -> SegmentName {
    let top = names(r).into_iter().filter(|n| !n.sealed).max().unwrap();
    SegmentName {
        sealed: true,
        ..top
    }
}

#[test]
fn a_running_writer_keeps_every_file_put_at_its_next_names() {
    let mut r = stopped();
    let foreign = foreign(&r);
    start(&mut r);
    let mut put_at = Vec::new();
    for (k, (what, bytes)) in foreign.iter().enumerate() {
        ingest(&mut r, 1, 1_000_000);
        let first = next_name(&r);
        for up in [0, 2] {
            let n = SegmentName {
                file_id: first.file_id + up,
                ..first
            };
            put(&r, n, bytes);
            put_at.push((n, *what, bytes));
        }
        ingest(&mut r, 100, 2_000_000 + k as i64 * 1_000_000);
    }
    r.settle();
    for (n, what, bytes) in put_at {
        assert_eq!(aside(&r, n, 0).as_ref(), Some(bytes), "{what} at {n}");
        let segment = r.fs.read(&path(n)).unwrap();
        assert_ne!(&segment, bytes, "{what} at {n}");
    }
    let listed: Vec<_> = r.load().unwrap().segments().cloned().collect();
    assert_eq!(listed, r.sealed());
}

/// With the `.open` gone the file would refuse every start from then on.
#[test]
fn a_start_that_removes_an_unused_segment_keeps_the_file_beside_it_aside() {
    let all = foreign(&stopped());
    for (what, bytes) in all {
        for blocked in [false, true] {
            let mut r = stopped();
            let n = next_name(&r);
            let open = SegmentName { sealed: false, ..n };
            put(&r, n, &bytes);
            r.cfg.segment_size *= 2;
            if blocked {
                let denied = std::io::ErrorKind::PermissionDenied;
                r.fs.fail_nth(FaultOp::Rename, ".aside-", 0, denied);
            }
            let strays = start(&mut r);
            let report = r.w.as_ref().unwrap().start_report().clone();
            assert_eq!(r.w.as_ref().unwrap().fault(), None, "{what}");
            if blocked {
                assert_eq!((strays, report.aside), (vec![n], vec![]), "{what}");
                assert!(names(&r).contains(&open) && names(&r).contains(&n));
                let now = r.clock.monotonic();
                r.w.as_mut().unwrap().shutdown(now).unwrap();
                r.w = None;
                start(&mut r);
            } else {
                let kept = aside_name(&n.to_string(), 0);
                assert_eq!((strays, report.aside), (vec![], vec![kept]), "{what}");
                assert_eq!(report.deleted, [n.file_id], "{what}");
            }
            assert!(!names(&r).contains(&open) && !names(&r).contains(&n));
            assert_eq!(aside(&r, n, 0).as_ref(), Some(&bytes), "{what}");
            ingest(&mut r, 100, 2_000_000);
            r.settle();
            assert_eq!(start(&mut r), [], "{what}");
        }
    }
}

/// The segment holds bytes the mark must not pass while it is there.
#[test]
fn a_start_that_cannot_keep_aside_the_file_beside_an_unused_segment_with_bytes_is_read_only() {
    for (what, bytes) in foreign(&stopped()) {
        let mut r = stopped();
        let n = next_name(&r);
        let open = SegmentName { sealed: false, ..n };
        let f = r.fs.open(&path(open), OpenMode::ReadWrite).unwrap();
        f.write_at(&[0xEE; 40], 300).unwrap();
        f.sync_all().unwrap();
        put(&r, n, &bytes);
        let held = r.fs.read(&path(open));
        let mark = dir().join("log").join("MARK");
        let before = r.fs.read(&mark).unwrap();
        let busy = std::io::ErrorKind::PermissionDenied;
        r.fs.fail_nth(FaultOp::Rename, ".aside-", 0, busy);
        r.open();
        let fault = r.w.as_ref().unwrap().fault().cloned().expect(what);
        assert_eq!(fault.path, path(open), "{what}");
        assert_eq!(fault.kind, std::io::ErrorKind::ResourceBusy, "{what}");
        assert_eq!(r.fs.read(&path(open)), held, "{what}");
        assert_eq!(r.fs.read(&path(n)).as_ref(), Some(&bytes), "{what}");
        assert_eq!(r.fs.read(&mark).unwrap(), before, "{what}");
        r.w = None;
        start(&mut r);
        assert_eq!(r.w.as_ref().unwrap().fault(), None, "{what}");
        assert_eq!(aside(&r, n, 0).as_ref(), Some(&bytes), "{what}");
    }
}

#[test]
fn a_file_that_cannot_be_moved_holds_its_seal_back_and_no_commit() {
    let mut r = stopped();
    let bytes = r.fs.read(&path(first_sealed(&r))).unwrap();
    start(&mut r);
    ingest(&mut r, 1, 1_000_000);
    let n = next_name(&r);
    put(&r, n, &bytes);
    r.fs.fail_nth(
        FaultOp::Rename,
        ".aside-",
        0,
        std::io::ErrorKind::PermissionDenied,
    );
    let before = facts(&r);
    ingest(&mut r, 100, 2_000_000);
    let w = r.w.as_ref().unwrap();
    assert_eq!(w.fault(), None);
    let held = kvik_log::writer::Reason::SealBlocked { file_id: n.file_id };
    assert!(w.reasons().contains(&held));
    assert!(r.q.is_empty() && facts(&r) > before + 100);
    assert_eq!(r.fs.read(&path(n)).unwrap(), bytes);
    r.clock.advance(kvik_log::writer::SEAL_RETRY_INTERVAL);
    r.settle();
    assert_eq!(aside(&r, n, 0), Some(bytes));
    assert!(r.sealed().iter().any(|s| s.file_id == n.file_id));
}

fn at(r: &Rig, file_id: u64) -> SegmentName {
    SegmentName {
        file_id,
        ..first_sealed(r)
    }
}

fn read_all(reader: &mut LogReader) -> Vec<u64> {
    let events = reader.refresh().unwrap().events;
    events
        .iter()
        .filter_map(|e| match e {
            ReadEvent::Batch(b) => Some(b.last.sequence),
            _ => None,
        })
        .collect()
}

#[test]
fn a_copy_at_the_last_file_id_is_passed_over() {
    for file_ids in [&[u64::MAX][..], &[u64::MAX - 1], &[u64::MAX - 1, u64::MAX]] {
        let mut r = stopped();
        let bytes = r.fs.read(&path(first_sealed(&r))).unwrap();
        let top = names(&r).iter().map(|n| n.file_id).max().unwrap();
        let strays: Vec<_> = file_ids.iter().map(|&id| at(&r, id)).collect();
        for &n in &strays {
            put(&r, n, &bytes);
        }
        for round in 0..2 {
            assert_eq!(start(&mut r), strays);
            ingest(&mut r, 100, 1_000_000 * (round + 1));
            r.settle();
            assert_eq!(r.w.as_ref().unwrap().fault(), None);
            let mut reader = LogReader::open(ReaderConfig::new(
                dir(),
                Arc::new(r.fs.clone()),
                r.clock.clone(),
                Some([1; 16]),
                [3; 16],
            ))
            .unwrap();
            let last: Vec<u64> = batches(&r.fs).iter().map(|b| b.1).collect();
            assert_eq!(read_all(&mut reader), last);
            ingest(&mut r, 100, 5_000_000 * (round + 1));
            r.settle();
            assert!(!read_all(&mut reader).is_empty());
            kvik_log::sealed_check::check_near(&r.fs, &dir()).unwrap();
        }
        let own = names(&r).into_iter().filter(|n| !strays.contains(n));
        assert!(own.map(|n| n.file_id).max().unwrap() < top + 1_000);
        for n in strays {
            assert_eq!(r.fs.read(&path(n)).unwrap(), bytes);
        }
    }
}

#[test]
fn a_segment_name_that_leaves_no_file_id_is_a_named_error() {
    for (file_id, sealed) in [
        (u64::MAX, true),
        (u64::MAX - 1, true),
        (u64::MAX, false),
        (u64::MAX - (1 << 32) + 1, false),
    ] {
        let r = stopped();
        let n = SegmentName {
            sealed,
            ..at(&r, file_id)
        };
        put(&r, n, &[0xEE; 900]);
        let files = |r: &Rig| -> Vec<_> {
            let read = |p: PathBuf| (r.fs.read(&p), p);
            r.fs.paths().into_iter().map(read).collect()
        };
        let before = files(&r);
        match opened(&r) {
            Err(OpenError::Store(e @ StoreError::FileIds { file_id: found })) => {
                assert_eq!(found, file_id);
                assert!(e.to_string().contains(&format!("{file_id:016x}")));
            }
            other => panic!("{n}: {:?}", other.map(|_| ())),
        }
        assert!(before == files(&r), "{n}: nothing is written");
    }
    let r = stopped();
    let n = SegmentName {
        sealed: false,
        ..at(&r, u64::MAX - (1 << 32))
    };
    put(&r, n, &[]);
    assert!(opened(&r).is_ok(), "{n}");
}

/// Q-13837.
#[test]
fn a_stray_far_above_the_log_does_not_raise_the_next_id() {
    for (above, counts) in [(1 << 16, true), ((1 << 16) + 1, false)] {
        let mut r = stopped();
        let bytes = r.fs.read(&path(first_sealed(&r))).unwrap();
        let top = names(&r).iter().map(|n| n.file_id).max().unwrap();
        let stray = at(&r, top + above);
        put(&r, stray, &bytes);
        assert_eq!(start(&mut r), [stray]);
        ingest(&mut r, 100, 1_000_000);
        r.settle();
        let raised = names(&r).iter().any(|n| n.file_id > stray.file_id);
        assert_eq!(raised, counts);
        assert_eq!(r.fs.read(&path(stray)).unwrap(), bytes);
    }
}
