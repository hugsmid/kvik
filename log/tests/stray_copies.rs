//! Starts and runs of a writer beside identical copies of its sealed segments (`format.md` A.12).
mod dirs_rig;

use dirs_rig::*;
use kvik_log::block::encode_block;
use kvik_log::fs::OpenMode;
use kvik_log::manifest::{RECORD_RESIDENCE, RECORD_SEALED};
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
