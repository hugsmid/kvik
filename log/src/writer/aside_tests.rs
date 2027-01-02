use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use sha2::{Digest, Sha256};

use super::maint::{SealError, SealJob, SegmentRequest, create_segment, seal_segment_described};
use super::{Fault, FaultOp as LogOp, Halt};
use crate::batch::SegmentIdentity;
use crate::fs::{DirEntry, FaultOp, Fs, FsFile, MemFs, OpenMode, Space, aside_name};
use crate::header::HEADER_LEN;
use crate::name::SegmentName;
use crate::segment::SealSummary;

const LOG: &str = "store/log";

fn at(file_id: u64, sealed: bool) -> PathBuf {
    let n = SegmentName {
        generation: 0,
        file_id,
        sealed,
    };
    Path::new(LOG).join(n.to_string())
}

fn aside(file_id: u64, n: u32) -> PathBuf {
    let name = at(file_id, true);
    Path::new(LOG).join(aside_name(name.file_name().unwrap().to_str().unwrap(), n))
}

fn put(fs: &MemFs, p: &Path, b: &[u8]) {
    let f = fs.open(p, OpenMode::CreateNew).unwrap();
    f.write_at(b, 0).unwrap();
    f.sync_all().unwrap();
}

/// A segment of `store` in use, ready to be sealed.
fn job(fs: &MemFs, store: u8, file_id: u64) -> SealJob {
    let id = SegmentIdentity {
        store_id: [store; 16],
        file_id,
        generation: 0,
    };
    let req = SegmentRequest {
        id,
        log_dir: LOG.into(),
        len: 8 << 10,
        created_at: 0,
        discard: None,
    };
    let ahead = create_segment(fs, &req, &Halt::default()).unwrap();
    ahead.file.write_at(&[5; 128], HEADER_LEN as u64).unwrap();
    SealJob {
        file: ahead.file,
        id,
        log_dir: LOG.into(),
        end: HEADER_LEN as u64 + 128,
        summary: SealSummary {
            entry_count: 1,
            first_sequence: 1,
            last_sequence: 1,
            first_commit_time: 0,
            last_commit_time: 0,
            batch_count: 1,
        },
        records: Vec::new(),
        lists: None,
        has_entries: false,
        has_labels: false,
        prepared: Default::default(),
    }
}

fn sealed_bytes(store: u8, file_id: u64) -> Vec<u8> {
    let fs = MemFs::new();
    seal_segment_described(&fs, &job(&fs, store, file_id), &Halt::default()).unwrap();
    fs.read(&at(file_id, true)).unwrap()
}

/// What may lie under a segment's name.
fn foreign() -> Vec<(&'static str, Vec<u8>)> {
    let copy = sealed_bytes(7, 1);
    let mut changed = copy.clone();
    *changed.last_mut().unwrap() ^= 1;
    vec![
        ("an identical copy", copy),
        ("a changed copy", changed),
        ("garbage", vec![0xEE; 300]),
        ("another store's segment", sealed_bytes(8, 2)),
        ("an empty file", Vec::new()),
    ]
}

/// The names in the log directory.
fn names(fs: &MemFs) -> Vec<PathBuf> {
    fs.paths()
}

/// Acts at the renames to an aside name, and counts opens for reading.
struct Hooked<'a> {
    fs: MemFs,
    after_move: &'a (dyn Fn(usize) + Send + Sync),
    moves: AtomicUsize,
    opens: AtomicUsize,
}

impl std::fmt::Debug for Hooked<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.fs.fmt(f)
    }
}

impl<'a> Hooked<'a> {
    fn new(fs: &MemFs, after_move: &'a (dyn Fn(usize) + Send + Sync)) -> Self {
        Hooked {
            fs: fs.clone(),
            after_move,
            moves: AtomicUsize::new(0),
            opens: AtomicUsize::new(0),
        }
    }
}

impl Fs for Hooked<'_> {
    fn open(&self, p: &Path, m: OpenMode) -> io::Result<Box<dyn FsFile>> {
        self.opens.fetch_add(1, Ordering::Relaxed);
        self.fs.open(p, m)
    }
    fn create_dir_all(&self, p: &Path) -> io::Result<()> {
        self.fs.create_dir_all(p)
    }
    fn read_dir(&self, p: &Path) -> io::Result<Vec<DirEntry>> {
        self.fs.read_dir(p)
    }
    fn rename(&self, a: &Path, b: &Path) -> io::Result<()> {
        self.fs.rename(a, b)
    }
    fn rename_new(&self, a: &Path, b: &Path) -> io::Result<()> {
        self.fs.rename_new(a, b)?;
        if b.to_string_lossy().contains(".aside-") {
            (self.after_move)(self.moves.fetch_add(1, Ordering::Relaxed));
        }
        Ok(())
    }
    fn remove_file(&self, p: &Path) -> io::Result<()> {
        self.fs.remove_file(p)
    }
    fn sync_dir(&self, p: &Path) -> io::Result<()> {
        self.fs.sync_dir(p)
    }
    fn space(&self, p: &Path) -> io::Result<Space> {
        self.fs.space(p)
    }
}

#[test]
fn a_seal_keeps_a_file_under_its_sealed_name_aside() {
    for (what, bytes) in foreign() {
        let fs = MemFs::new();
        let job = job(&fs, 7, 2);
        put(&fs, &at(2, true), &bytes);
        fs.clear_ops();
        let sealed = seal_segment_described(&fs, &job, &Halt::default()).unwrap();
        assert_eq!(names(&fs), [at(2, true), aside(2, 0)], "{what}");
        assert_eq!(fs.read(&aside(2, 0)).unwrap(), bytes, "{what}");
        let segment = fs.read(&at(2, true)).unwrap();
        assert_eq!(Sha256::digest(&segment)[..], sealed.sha256, "{what}");
        // The move is durable before the segment takes the name.
        let ops: Vec<_> = fs.ops().into_iter().map(|o| (o.op, o.path)).collect();
        assert_eq!(
            ops[ops.len() - 4..],
            [
                (FaultOp::Rename, aside(2, 0)),
                (FaultOp::SyncDir, LOG.into()),
                (FaultOp::Rename, at(2, true)),
                (FaultOp::SyncDir, LOG.into()),
            ],
            "{what}"
        );
    }
}

#[test]
fn a_second_file_takes_the_next_aside_name() {
    let fs = MemFs::new();
    let job = job(&fs, 7, 2);
    put(&fs, &aside(2, 0), b"first");
    put(&fs, &aside(2, 1), b"second");
    put(&fs, &at(2, true), b"third");
    seal_segment_described(&fs, &job, &Halt::default()).unwrap();
    for (n, b) in [b"first".as_slice(), b"second", b"third"]
        .into_iter()
        .enumerate()
    {
        assert_eq!(fs.read(&aside(2, n as u32)).unwrap(), b);
    }
    assert_eq!(names(&fs).len(), 4);
}

#[test]
fn a_file_put_between_the_move_and_the_rename_is_kept_too() {
    let fs = MemFs::new();
    let job = job(&fs, 7, 2);
    put(&fs, &at(2, true), b"first");
    let again = |n| {
        if n == 0 {
            put(&fs, &at(2, true), b"second");
        }
    };
    seal_segment_described(&Hooked::new(&fs, &again), &job, &Halt::default()).unwrap();
    assert_eq!(fs.read(&aside(2, 0)).unwrap(), b"first");
    assert_eq!(fs.read(&aside(2, 1)).unwrap(), b"second");
    assert_eq!(names(&fs).len(), 3);
}

#[test]
fn files_that_keep_coming_block_the_seal_and_are_all_kept() {
    let fs = MemFs::new();
    let job = job(&fs, 7, 2);
    put(&fs, &at(2, true), &[0]);
    let halt = Halt::default();
    let again = |n| put(&fs, &at(2, true), &[n as u8 + 1]);
    let r = seal_segment_described(&Hooked::new(&fs, &again), &job, &halt);
    assert!(matches!(
        r,
        Err(SealError::Blocked(io::ErrorKind::AlreadyExists))
    ));
    assert!(!halt.is_set());
    seal_segment_described(&fs, &job, &halt).unwrap();
    for n in 0..17 {
        assert_eq!(fs.read(&aside(2, n)).unwrap(), [n as u8]);
    }
    assert_eq!(names(&fs).len(), 18);
}

#[test]
fn a_failed_move_aside_blocks_the_seal_and_the_next_try_seals() {
    for kind in [
        io::ErrorKind::PermissionDenied,
        io::ErrorKind::StorageFull,
        io::ErrorKind::Other,
    ] {
        let fs = MemFs::new();
        let job = job(&fs, 7, 2);
        put(&fs, &at(2, true), b"kept");
        fs.fail_nth(FaultOp::Rename, ".aside-", 0, kind);
        let halt = Halt::default();
        match seal_segment_described(&fs, &job, &halt) {
            Err(SealError::Blocked(k)) => assert_eq!(k, kind),
            r => panic!("{r:?}"),
        }
        assert!(!halt.is_set(), "the store stays writable");
        assert_eq!(names(&fs), [at(2, true), at(2, false)]);
        assert_eq!(fs.read(&at(2, true)).unwrap(), b"kept");
        seal_segment_described(&fs, &job, &halt).unwrap();
        assert_eq!(fs.read(&aside(2, 0)).unwrap(), b"kept");
        assert_eq!(names(&fs), [at(2, true), aside(2, 0)]);
    }
}

#[test]
fn a_move_that_only_failed_its_flush_and_a_file_gone_by_itself_hold_no_seal() {
    let fs = MemFs::new();
    let first = job(&fs, 7, 2);
    put(&fs, &at(2, true), b"kept");
    fs.fail_nth(FaultOp::RenameFlush, ".aside-", 0, io::ErrorKind::Other);
    seal_segment_described(&fs, &first, &Halt::default()).unwrap();
    assert_eq!(fs.read(&aside(2, 0)).unwrap(), b"kept");

    // `NotFound`, the file still there: blocked, never replaced.
    let second = job(&fs, 7, 3);
    put(&fs, &at(3, true), b"kept");
    fs.fail_nth(FaultOp::Rename, ".aside-", 0, io::ErrorKind::NotFound);
    let r = seal_segment_described(&fs, &second, &Halt::default());
    assert!(matches!(r, Err(SealError::Blocked(_))), "{r:?}");
    assert_eq!(fs.read(&at(3, true)).unwrap(), b"kept");
}

#[test]
fn a_failed_sync_of_the_move_is_a_fault_and_the_name_is_not_taken() {
    let fs = MemFs::new();
    let job = job(&fs, 7, 2);
    put(&fs, &at(2, true), b"kept");
    fs.fail_nth(FaultOp::SyncDir, LOG, 0, io::ErrorKind::Other);
    let halt = Halt::default();
    let r = seal_segment_described(&fs, &job, &halt);
    let want = |f: &Fault| f.op == LogOp::Sync && f.path == Path::new(LOG);
    assert!(
        matches!(&r, Err(SealError::Fault(f)) if want(f)) && halt.is_set(),
        "{r:?}"
    );
    assert_eq!(names(&fs), [aside(2, 0), at(2, false)]);
}

#[test]
fn a_store_that_turns_read_only_during_the_move_gets_no_further_operation() {
    let fs = MemFs::new();
    let job = job(&fs, 7, 2);
    put(&fs, &at(2, true), b"kept");
    let halt = Halt::default();
    let stop = |_| {
        fs.clear_ops();
        halt.set(Fault {
            op: LogOp::Write,
            path: PathBuf::new(),
            kind: io::ErrorKind::Other,
            message: String::new(),
        });
    };
    let r = seal_segment_described(&Hooked::new(&fs, &stop), &job, &halt);
    assert!(matches!(r, Err(SealError::Halted)), "{r:?}");
    assert_eq!(fs.ops(), []);
}

#[test]
fn a_file_beside_an_unused_segment_that_is_replaced_is_kept_aside_and_left_when_it_cannot_be() {
    for blocked in [false, true] {
        let fs = MemFs::new();
        let bytes = sealed_bytes(7, 9);
        let request = |file_id, discard| SegmentRequest {
            id: SegmentIdentity {
                store_id: [7; 16],
                file_id,
                generation: 0,
            },
            log_dir: LOG.into(),
            len: 8 << 10,
            created_at: 0,
            discard,
        };
        create_segment(&fs, &request(3, None), &Halt::default()).unwrap();
        put(&fs, &at(3, true), &bytes);
        if blocked {
            let denied = io::ErrorKind::PermissionDenied;
            fs.fail_nth(FaultOp::Rename, ".aside-", 0, denied);
        }
        let discard = Some(at(3, false));
        create_segment(&fs, &request(4, discard), &Halt::default()).unwrap();
        let there = [at(3, false), at(3, true), aside(3, 0)].map(|p| fs.read(&p).is_some());
        assert_eq!(there, [blocked, blocked, !blocked]);
        let kept = if blocked { at(3, true) } else { aside(3, 0) };
        assert_eq!(fs.read(&kept), Some(bytes));
        assert!(fs.read(&at(4, false)).is_some());
    }
}

#[test]
fn a_seal_with_its_name_free_makes_the_same_file_operations_as_before() {
    let fs = MemFs::new();
    let job = job(&fs, 7, 2);
    fs.clear_ops();
    let counted = Hooked::new(&fs, &|_| {});
    seal_segment_described(&counted, &job, &Halt::default()).unwrap();
    let ops: Vec<_> = fs.ops().into_iter().map(|o| (o.op, o.path)).collect();
    assert_eq!(
        ops,
        [
            (FaultOp::Write, at(2, false)),
            (FaultOp::SetLen, at(2, false)),
            (FaultOp::Sync, at(2, false)),
            (FaultOp::Rename, at(2, true)),
            (FaultOp::SyncDir, LOG.into()),
        ]
    );
    assert_eq!(counted.opens.into_inner(), 0);
}
