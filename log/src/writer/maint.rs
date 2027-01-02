//! The work of the `kvik-maint` thread for the log: creating a segment ahead of use, sealing one (`format.md` A.4),
//! and describing a sealed one by its length and plaintext SHA-256 (`format.md` A.9, A.14). Each function only
//! performs file operations; the writer decides when they run and what their results mean.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use sha2::{Digest, Sha256};

use crate::batch::SegmentIdentity;
use crate::block::{BLOCK_HEADER_LEN, block_type, read_block};
use crate::body::{
    END_MARKER_LEN, IndexRecord, SegmentIndex, TRAILER_LEN, Trailer, decode_end_marker,
};
use crate::bytes::u64_at;
use crate::crc::Crc32c;
use crate::directory::logdir::SegmentRecord;
use crate::fs::{Fs, FsFile, OpenMode, is_sharing_error};
use crate::header::{FileHeader, HEADER_LEN, kind};
use crate::name::SegmentName;
use crate::segment::{SealSummary, SealedFile, encode_seal_streamed};

use super::aside::{is_gone, keep_aside};
use super::{Fault, FaultOp, Halt};

/// Bytes written per call while zero-filling a new segment. Longer writes leave the file cached in large folios
/// where the file system uses them, and every later small batch write then walks all the buffers of its folio.
const FILL_CHUNK: usize = 64 << 10;
/// Bytes read per call while a seal computes `file_crc32c`.
const SEAL_READ: usize = 1 << 20;
/// Files moved from a segment's sealed name in one try of its seal.
const MOVES: u32 = 16;

/// A segment the writer wants created ahead of use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SegmentRequest {
    /// Its identity.
    pub id: SegmentIdentity,
    /// The log directory.
    pub log_dir: PathBuf,
    /// Its length: at most `segment_size` ([`super::fit::created_len`]).
    pub len: u64,
    /// Its header's `created_at`.
    pub created_at: i64,
    /// A segment created ahead that was too short for a batch, deleted before this one is created (Q-3600 (c)).
    pub discard: Option<PathBuf>,
}

impl SegmentRequest {
    /// Its path: `<log>/<generation>-<file_id>.open`.
    pub fn path(&self) -> PathBuf {
        segment_path(&self.log_dir, &self.id, false)
    }
}

pub(crate) fn segment_path(log_dir: &Path, id: &SegmentIdentity, sealed: bool) -> PathBuf {
    log_dir.join(
        SegmentName {
            generation: id.generation,
            file_id: id.file_id,
            sealed,
        }
        .to_string(),
    )
}

/// A segment created ahead of use: zero-filled, its header written with `base_sequence = 0`, synced, and its
/// directory synced.
#[derive(Debug)]
pub struct AheadSegment {
    pub(crate) file: Box<dyn FsFile>,
    pub(crate) id: SegmentIdentity,
    pub(crate) path: PathBuf,
    pub(crate) len: u64,
    pub(crate) created_at: i64,
}

impl AheadSegment {
    /// Its identity.
    pub fn id(&self) -> SegmentIdentity {
        self.id
    }
}

/// Why a segment could not be created.
#[derive(Debug)]
pub enum CreateError {
    /// Lack of space: the partial file was deleted; the writer retries when a free-space check passes
    /// (`spec.md` §3 Segments).
    NoSpace {
        /// A file was created under the id, so the id is spent (`format.md` A.12).
        made: bool,
    },
    /// Any other failure, a failed sync included: a write or sync failure on the log (`spec.md` §3).
    Fault(Fault),
    /// Stopped before its next file operation because the store became read-only.
    Halted,
}

pub(super) fn fault(op: FaultOp, path: &Path, e: &io::Error) -> Fault {
    Fault {
        op,
        path: path.to_path_buf(),
        kind: e.kind(),
        message: e.to_string(),
    }
}

/// Creates the segment `req` names (`format.md` A.4 Creation): created new under its `.open` name, zero-filled to
/// its length by ordinary writes, header written with `base_sequence = 0`, then `sync_all` and a directory sync.
///
/// `halt` is the writer's read-only flag ([`super::LogWriter::halt`]): checked before every file operation,
/// and set here on a write or sync failure, so no file operation follows a fault on either thread.
pub fn create_segment(
    fs: &dyn Fs,
    req: &SegmentRequest,
    halt: &Halt,
) -> Result<AheadSegment, CreateError> {
    let r = create_inner(fs, req, halt);
    if let Err(CreateError::Fault(f)) = &r {
        halt.set(f.clone());
    }
    r
}

fn create_inner(
    fs: &dyn Fs,
    req: &SegmentRequest,
    halt: &Halt,
) -> Result<AheadSegment, CreateError> {
    let halted = || halt.is_set();
    if halted() {
        return Err(CreateError::Halted);
    }
    let path = req.path();
    let no_space = |e: &io::Error| e.kind() == io::ErrorKind::StorageFull;
    // A crash after this removal leaves no segment ahead, which recovery handles as an unfinished creation.
    if let Some(d) = &req.discard {
        let sealed = d.with_extension("kvl");
        // As at a start (`remove_unused`); one that cannot be moved leaves both files for the next start.
        let kept = is_gone(fs, &sealed)
            || match keep_aside(fs, &req.log_dir, &sealed, halt) {
                Ok(_) => true,
                Err(SealError::Blocked(_)) => false,
                Err(SealError::Fault(f)) => return Err(CreateError::Fault(f)),
                Err(SealError::Halted) => return Err(CreateError::Halted),
            };
        match if kept { fs.remove_file(d) } else { Ok(()) } {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(CreateError::Fault(fault(FaultOp::Create, d, &e))),
        }
        if halted() {
            return Err(CreateError::Halted);
        }
    }
    let file = match fs.open(&path, OpenMode::CreateNew) {
        Ok(f) => f,
        Err(e) if no_space(&e) => {
            let left = fs.remove_file(&path);
            let made = !left.is_err_and(|e| e.kind() == io::ErrorKind::NotFound);
            return Err(CreateError::NoSpace { made });
        }
        Err(e) => return Err(CreateError::Fault(fault(FaultOp::Create, &path, &e))),
    };
    let header = FileHeader::new(
        kind::LOG_SEGMENT,
        req.id.generation,
        req.id.file_id,
        req.created_at,
        req.id.store_id,
    )
    .encode();
    let mut chunk = vec![0u8; FILL_CHUNK.min(req.len as usize)];
    chunk[..HEADER_LEN].copy_from_slice(&header);
    let mut at = 0u64;
    while at < req.len {
        if halted() {
            return Err(CreateError::Halted);
        }
        let n = (req.len - at).min(chunk.len() as u64) as usize;
        if let Err(e) = file.write_at(&chunk[..n], at) {
            if no_space(&e) {
                drop(file);
                // The partial file is deleted; if even that fails, the next start removes it (A.4 table).
                let _ = fs.remove_file(&path);
                return Err(CreateError::NoSpace { made: true });
            }
            return Err(CreateError::Fault(fault(FaultOp::Write, &path, &e)));
        }
        if at == 0 {
            chunk[..HEADER_LEN].fill(0);
        }
        at += n as u64;
    }
    if halted() {
        return Err(CreateError::Halted);
    }
    if let Err(e) = file.sync_all() {
        return Err(CreateError::Fault(fault(FaultOp::Sync, &path, &e)));
    }
    if halted() {
        return Err(CreateError::Halted);
    }
    if let Err(e) = fs.sync_dir(&req.log_dir) {
        return Err(CreateError::Fault(fault(FaultOp::Sync, &req.log_dir, &e)));
    }
    Ok(AheadSegment {
        file,
        id: req.id,
        path,
        len: req.len,
        created_at: req.created_at,
    })
}

/// A full or timed-out segment to seal; the next segment is in use and synced.
#[derive(Debug)]
pub struct SealJob {
    pub(crate) file: Box<dyn FsFile>,
    pub(crate) id: SegmentIdentity,
    pub(crate) log_dir: PathBuf,
    /// Just past the last complete batch.
    pub(crate) end: u64,
    pub(crate) summary: SealSummary,
    pub(crate) records: Vec<IndexRecord>,
    /// The series batches block's lists, when the segment carries one (A.8a).
    pub(crate) lists: Option<crate::series_batches::SeriesBatches>,
    pub(crate) has_entries: bool,
    /// A.8 bit 1; set only with `has_entries`.
    pub(crate) has_labels: bool,
    /// Kept across a blocked seal's retries, so the segment is read and hashed once per seal (Q-220 (c)).
    pub(crate) prepared: OnceLock<Prepared>,
}

/// The A.8 flags of a sealed segment.
#[derive(Debug)]
pub(crate) struct Prepared {
    seal: Vec<u8>,
    sha256: [u8; 32],
}

impl SealJob {
    /// The segment's file id.
    pub fn file_id(&self) -> u64 {
        self.id.file_id
    }
}

/// Why a seal did not finish.
#[derive(Debug)]
pub enum SealError {
    /// A length change or rename failed with a sharing error (another program holding the file, `format.md` A.13),
    /// the rename for lack of space, or a file under the sealed name could not be moved aside: retried later; the
    /// segment stays a complete `.open` file and health is degraded (`SealBlocked`).
    Blocked(io::ErrorKind),
    /// A write, sync or read failed: a write or sync failure on the log (`spec.md` §3; a read, Q-221 (a)).
    Fault(Fault),
    /// Stopped before its next file operation because the store became read-only.
    Halted,
}

/// Seals a segment (`format.md` A.4 Sealing) as [`seal_segment_described`] does, without handing out its description.
pub fn seal_segment(fs: &dyn Fs, job: &SealJob, halt: &Halt) -> Result<(), SealError> {
    seal_segment_described(fs, job, halt).map(drop)
}

/// The log directory record of `job`'s segment, sealed as `sealed` (`format.md` A.18); with `hash`, its SHA-256
/// (zero otherwise).
pub fn directory_record(job: &SealJob, sealed: &SealedFile, hash: bool) -> SegmentRecord {
    let file_crc32c = job.prepared.get().map_or(0, |p| {
        let trailer_offset = u64_at(&p.seal, p.seal.len() - 16);
        let at = (trailer_offset - job.end) as usize + BLOCK_HEADER_LEN;
        Trailer::decode(&p.seal[at..at + TRAILER_LEN]).map_or(0, |t| t.file_crc32c)
    });
    SegmentRecord {
        file_id: job.id.file_id,
        generation: job.id.generation,
        has_entries: job.has_entries,
        has_labels: job.has_labels,
        first_sequence: job.summary.first_sequence,
        last_sequence: job.summary.last_sequence,
        first_commit_time: job.summary.first_commit_time,
        last_commit_time: job.summary.last_commit_time,
        fact_count: job.records.iter().map(|r| u64::from(r.fact_count)).sum(),
        len: sealed.len,
        file_crc32c,
        sha256: if hash { sealed.sha256 } else { [0; 32] },
    }
}

/// Seals a segment (`format.md` A.4 Sealing) and returns its description, the hash taken in the pass that computes
/// `file_crc32c`, on the calling thread (Q-220): (1) writes the segment index, the trailer and the end marker just
/// past the last complete batch; (2) sets the length to the end marker's end; (3) `sync_all`; (4) renames `.open` to
/// `.kvl`; (5) syncs the directory. It replaces no file: one found under the `.kvl` name is moved to an
/// [`crate::fs::aside_name`] and the directory synced before step 4 is tried again (A.12). Run again from step 1
/// after [`SealError::Blocked`]. `halt` is checked before every step and set on a failure, as for [`create_segment`].
///
/// A failed length change is blocked only for a sharing error ([`crate::fs::is_sharing_error`]); a failed rename
/// for a sharing error, lack of space or a file it cannot move aside. Any other failure of either is a write failure
/// on the log. A rename that failed although the `.open` name is gone and the `.kvl` name exists took effect and then failed its flush
/// (`StdFs` on Windows): a failed sync, never retried (`format.md` A.13).
pub fn seal_segment_described(
    fs: &dyn Fs,
    job: &SealJob,
    halt: &Halt,
) -> Result<SealedFile, SealError> {
    let r = seal_inner(fs, job, halt);
    if let Err(SealError::Fault(f)) = &r {
        halt.set(f.clone());
    }
    r
}

/// Reads `file` from 0 to `end`, `SEAL_READ` bytes at a time, so memory does not grow with `segment_size`
/// (Q-115 (l)); `each` gets every piece with its offset. `Err(None)` once `stop` holds before a read.
fn read_through(
    file: &dyn FsFile,
    end: u64,
    stop: &dyn Fn() -> bool,
    mut each: impl FnMut(u64, &[u8]),
) -> Result<(), Option<io::Error>> {
    let mut buf = vec![0u8; SEAL_READ.min(usize::try_from(end).unwrap_or(SEAL_READ))];
    let mut at = 0u64;
    while at < end {
        if stop() {
            return Err(None);
        }
        let want = usize::try_from(end - at).map_or(buf.len(), |n| n.min(buf.len()));
        match file.read_at(&mut buf[..want], at) {
            Ok(0) => return Err(Some(io::ErrorKind::UnexpectedEof.into())),
            Ok(n) => {
                each(at, &buf[..n]);
                at += n as u64;
            }
            Err(e) => return Err(Some(e)),
        }
    }
    Ok(())
}

fn prepare(job: &SealJob, path: &Path, halt: &Halt) -> Result<Prepared, SealError> {
    let mut crc = Crc32c::new();
    let mut sha = Sha256::new();
    read_through(&*job.file, job.end, &|| halt.is_set(), |_, b| {
        crc.update(b);
        sha.update(b);
    })
    .map_err(|e| match e {
        None => SealError::Halted,
        Some(e) => SealError::Fault(fault(FaultOp::Seal, path, &e)),
    })?;
    let index = SegmentIndex {
        flags: crate::body::index_flags(job.has_entries, job.has_labels),
        records: job.records.clone(),
    };
    let seal = encode_seal_streamed(crc, job.end, &job.summary, &index, job.lists.as_ref())
        .map_err(|e| {
            SealError::Fault(Fault {
                op: FaultOp::Seal,
                path: path.to_path_buf(),
                kind: io::ErrorKind::InvalidData,
                message: e.to_string(),
            })
        })?;
    sha.update(&seal);
    Ok(Prepared {
        seal,
        sha256: sha.finalize().into(),
    })
}

fn seal_inner(fs: &dyn Fs, job: &SealJob, halt: &Halt) -> Result<SealedFile, SealError> {
    let go = || {
        if halt.is_set() {
            Err(SealError::Halted)
        } else {
            Ok(())
        }
    };
    go()?;
    let path = segment_path(&job.log_dir, &job.id, false);
    let f = |op, e: &io::Error| SealError::Fault(fault(op, &path, e));
    let p = match job.prepared.get() {
        Some(p) => p,
        None => {
            let p = prepare(job, &path, halt)?;
            job.prepared.get_or_init(|| p)
        }
    };
    go()?;
    job.file
        .write_at(&p.seal, job.end)
        .map_err(|e| f(FaultOp::Write, &e))?;
    go()?;
    let len = job.end + p.seal.len() as u64;
    job.file.set_len(len).map_err(|e| {
        if is_sharing_error(&e) {
            SealError::Blocked(e.kind())
        } else {
            f(FaultOp::Write, &e)
        }
    })?;
    go()?;
    job.file.sync_all().map_err(|e| f(FaultOp::Sync, &e))?;
    go()?;
    let sealed = segment_path(&job.log_dir, &job.id, true);
    let mut moves = 0;
    while let Err(e) = fs.rename_new(&path, &sealed) {
        let there = |p: &Path| fs.open(p, OpenMode::Read).is_ok();
        if is_gone(fs, &path) && there(&sealed) {
            return Err(SealError::Fault(fault(FaultOp::Sync, &sealed, &e)));
        }
        if e.kind() == io::ErrorKind::AlreadyExists && moves < MOVES {
            moves += 1;
            go()?;
            keep_aside(fs, &job.log_dir, &sealed, halt)?;
            go()?;
            continue;
        }
        return Err(
            if is_sharing_error(&e)
                || matches!(
                    e.kind(),
                    io::ErrorKind::StorageFull | io::ErrorKind::AlreadyExists
                )
            {
                SealError::Blocked(e.kind())
            } else {
                f(FaultOp::Write, &e)
            },
        );
    }
    go()?;
    fs.sync_dir(&job.log_dir)
        .map_err(|e| SealError::Fault(fault(FaultOp::Sync, &job.log_dir, &e)))?;
    let s = &job.summary;
    Ok(SealedFile {
        id: job.id,
        len,
        sha256: p.sha256,
        sequences: (s.batch_count > 0).then_some((s.first_sequence, s.last_sequence)),
        commit_times: (s.batch_count > 0).then_some((s.first_commit_time, s.last_commit_time)),
    })
}

/// Why [`describe_sealed`] gave no description (Q-221 (c)).
#[derive(Debug, thiserror::Error)]
pub enum DescribeError {
    /// The file could not be opened or read whole; the writer tries again later (Q-221 (c)).
    #[error("the segment could not be read: {0}")]
    Io(io::Error),
    /// Its last bytes are not a valid trailer block and end marker naming the trailer's offset.
    #[error("not a sealed segment")]
    NotSealed,
    /// It ends as a sealed segment but its header, trailer or `file_crc32c` does not agree.
    #[error("invalid sealed segment: {0}")]
    Invalid(&'static str),
}

/// The trailer block and the end marker: the last bytes of a sealed segment (A.9).
const TAIL_LEN: usize = BLOCK_HEADER_LEN + TRAILER_LEN + END_MARKER_LEN;

fn read_exact(file: &dyn FsFile, buf: &mut [u8], at: u64) -> io::Result<()> {
    let mut done = 0;
    while done < buf.len() {
        match file.read_at(&mut buf[done..], at + done as u64)? {
            0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            n => done += n,
        }
    }
    Ok(())
}

/// Describes the sealed segment `id` in `log_dir` from its own bytes, for a start's segments that no record lists
/// (`spec.md` §7 Manifest, Q-221): its header must agree with its name, its last bytes must be a valid trailer and end
/// marker, and `file_crc32c` must match, so a damaged file's hash is never taken as the hash at seal.
pub fn describe_sealed(
    fs: &dyn Fs,
    log_dir: &Path,
    id: &SegmentIdentity,
) -> Result<SealedFile, DescribeError> {
    describe_sealed_until(fs, log_dir, id, &|| false)
        .unwrap_or_else(|| Err(DescribeError::Io(io::ErrorKind::Interrupted.into())))
}

/// [`describe_sealed`], abandoned with `None` before its next file operation once `stop` holds (Q-221 (b)).
pub(crate) fn describe_sealed_until(
    fs: &dyn Fs,
    log_dir: &Path,
    id: &SegmentIdentity,
    stop: &dyn Fn() -> bool,
) -> Option<Result<SealedFile, DescribeError>> {
    match describe_inner(fs, log_dir, id, stop) {
        Ok(f) => Some(Ok(f)),
        Err(e) => e.map(Err),
    }
}

fn describe_inner(
    fs: &dyn Fs,
    log_dir: &Path,
    id: &SegmentIdentity,
    stop: &dyn Fn() -> bool,
) -> Result<SealedFile, Option<DescribeError>> {
    let go = || if stop() { Err(None) } else { Ok(()) };
    let io = |e| Some(DescribeError::Io(e));
    go()?;
    let path = segment_path(log_dir, id, true);
    let file = fs.open(&path, OpenMode::Read).map_err(io)?;
    let len = file.len().map_err(io)?;
    let trailer_offset = len
        .checked_sub(TAIL_LEN as u64)
        .filter(|&o| o >= HEADER_LEN as u64)
        .ok_or(Some(DescribeError::NotSealed))?;
    let mut head = [0u8; HEADER_LEN];
    let mut tail = [0u8; TAIL_LEN];
    go()?;
    read_exact(&*file, &mut head, 0).map_err(io)?;
    go()?;
    read_exact(&*file, &mut tail, trailer_offset).map_err(io)?;
    let marker_at = BLOCK_HEADER_LEN + TRAILER_LEN;
    if decode_end_marker(&tail[marker_at..]) != Some(trailer_offset) {
        return Err(Some(DescribeError::NotSealed));
    }
    let trailer = read_block(&tail, 0, marker_at as u64)
        .ok()
        .filter(|b| b.header.block_type == block_type::TRAILER)
        .and_then(|b| Trailer::decode(b.body).ok())
        .ok_or(Some(DescribeError::NotSealed))?;
    let header_agrees = FileHeader::decode(&head).is_some_and(|h| {
        h.kind == kind::LOG_SEGMENT
            && h.store_id == id.store_id
            && h.generation == id.generation
            && h.file_id == id.file_id
    });
    if !header_agrees {
        return Err(Some(DescribeError::Invalid(
            "header disagrees with the name",
        )));
    }
    if trailer.batch_count == 0 || trailer.first_sequence > trailer.last_sequence {
        return Err(Some(DescribeError::Invalid("trailer names no batches")));
    }
    let mut crc = Crc32c::new();
    let mut sha = Sha256::new();
    read_through(&*file, len, stop, |at, b| {
        let below =
            usize::try_from(trailer_offset.saturating_sub(at)).map_or(b.len(), |n| n.min(b.len()));
        crc.update(&b[..below]);
        sha.update(b);
    })
    .map_err(|e| e.map(DescribeError::Io))?;
    if crc.finish() != trailer.file_crc32c {
        return Err(Some(DescribeError::Invalid("file_crc32c does not match")));
    }
    Ok(SealedFile {
        id: *id,
        len,
        sha256: sha.finalize().into(),
        sequences: Some((trailer.first_sequence, trailer.last_sequence)),
        commit_times: Some((trailer.first_commit_time, trailer.last_commit_time)),
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::fs::{DirEntry, FaultOp as MemOp, MemFs, Space};
    use crate::scan::{ScanLimit, scan};
    use crate::segment::SegmentImage;

    fn new_segment(len: u64) -> SegmentRequest {
        SegmentRequest {
            id: SegmentIdentity {
                store_id: [0x5a; 16],
                file_id: 3,
                generation: 2,
            },
            log_dir: PathBuf::from("store/log"),
            len,
            created_at: 1_767_225_600_000_000_000,
            discard: None,
        }
    }

    #[test]
    fn a_new_segment_is_filled_in_writes_of_at_most_64_kib_and_holds_the_same_bytes() {
        for len in [4096, 64 << 10, (64 << 10) + 4096, (1 << 20) + 8, 4 << 20] {
            let fs = MemFs::new();
            let req = new_segment(len);
            create_segment(&fs, &req, &Halt::default()).unwrap();
            let ops = fs.ops();
            assert!(ops.iter().all(|o| o.ok));
            let (create, rest) = ops.split_first().unwrap();
            assert_eq!((create.op, &create.path), (MemOp::Create, &req.path()));
            let (fill, end) = rest.split_at(rest.len() - 2);
            let mut at = 0;
            for o in fill {
                assert_eq!(
                    (o.op, &o.path, o.offset),
                    (MemOp::Write, &req.path(), at),
                    "{len}"
                );
                assert!((1..=64 << 10).contains(&o.len), "{} of {len}", o.len);
                at += o.len;
            }
            assert_eq!(at, len);
            assert_eq!((end[0].op, &end[0].path), (MemOp::Sync, &req.path()));
            assert_eq!((end[1].op, &end[1].path), (MemOp::SyncDir, &req.log_dir));
            let want = SegmentImage::create_ahead(req.id, req.created_at, len).unwrap();
            assert!(
                fs.read(&req.path()).unwrap() == want.bytes(),
                "the bytes of {len}"
            );
        }
    }

    #[test]
    fn a_fill_that_runs_out_of_space_part_way_deletes_the_partial_file() {
        let fs = MemFs::new();
        fs.set_free_space(100 << 10);
        let (req, halt) = (new_segment(256 << 10), Halt::default());
        let r = create_segment(&fs, &req, &halt);
        assert!(
            matches!(r, Err(CreateError::NoSpace { made: true })),
            "{r:?}"
        );
        assert!(fs.ops().iter().any(|o| o.op == MemOp::Write && o.ok));
        assert!(fs.read(&req.path()).is_none());
        assert!(!halt.is_set());
    }

    /// Records a halt in `halt` once `left` writes have succeeded; only what a creation calls is there.
    #[derive(Clone, Debug)]
    struct Halting {
        fs: MemFs,
        halt: Arc<Halt>,
        left: Arc<AtomicUsize>,
    }

    impl Fs for Halting {
        fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
            let file = self.fs.open(path, mode)?;
            Ok(Box::new(HaltingFile(file, self.clone())))
        }
        fn create_dir_all(&self, _: &Path) -> io::Result<()> {
            unreachable!()
        }
        fn read_dir(&self, _: &Path) -> io::Result<Vec<DirEntry>> {
            unreachable!()
        }
        fn rename(&self, _: &Path, _: &Path) -> io::Result<()> {
            unreachable!()
        }
        fn remove_file(&self, path: &Path) -> io::Result<()> {
            self.fs.remove_file(path)
        }
        fn sync_dir(&self, path: &Path) -> io::Result<()> {
            self.fs.sync_dir(path)
        }
        fn space(&self, path: &Path) -> io::Result<Space> {
            self.fs.space(path)
        }
    }

    #[derive(Debug)]
    struct HaltingFile(Box<dyn FsFile>, Halting);

    impl FsFile for HaltingFile {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
            self.0.read_at(buf, offset)
        }
        fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
            self.0.write_at(buf, offset)?;
            if self.1.left.fetch_sub(1, Ordering::SeqCst) == 1 {
                let e = io::Error::other("a fault on another thread");
                self.1
                    .halt
                    .set(fault(FaultOp::Write, Path::new("MARK"), &e));
            }
            Ok(())
        }
        fn sync_data(&self) -> io::Result<()> {
            unreachable!("a new segment's length is synced with its data")
        }
        fn sync_all(&self) -> io::Result<()> {
            self.0.sync_all()
        }
        fn set_len(&self, len: u64) -> io::Result<()> {
            self.0.set_len(len)
        }
        fn len(&self) -> io::Result<u64> {
            self.0.len()
        }
        fn try_lock_exclusive(&self) -> io::Result<bool> {
            self.0.try_lock_exclusive()
        }
    }

    #[test]
    fn a_new_segment_is_synced_with_its_metadata() {
        let fs = Halting {
            fs: MemFs::new(),
            halt: Arc::default(),
            left: Arc::new(AtomicUsize::new(usize::MAX)),
        };
        create_segment(&fs, &new_segment(256 << 10), &fs.halt).unwrap();
        let syncs = fs.fs.ops().iter().filter(|o| o.op == MemOp::Sync).count();
        assert_eq!(syncs, 1);
    }

    #[test]
    fn a_halt_set_during_the_fill_stops_before_the_next_write() {
        for k in 1..=4 {
            let fs = Halting {
                fs: MemFs::new(),
                halt: Arc::default(),
                left: Arc::new(AtomicUsize::new(k)),
            };
            let r = create_segment(&fs, &new_segment(256 << 10), &fs.halt);
            assert!(matches!(r, Err(CreateError::Halted)), "{r:?}");
            let ops: Vec<_> = fs.fs.ops().iter().map(|o| o.op).collect();
            assert_eq!(ops[0], MemOp::Create);
            assert_eq!(ops[1..], vec![MemOp::Write; k]);
        }
    }

    /// A file that refuses reads of more than 1 MiB.
    #[derive(Debug)]
    struct Small(Box<dyn FsFile>);

    impl FsFile for Small {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
            if buf.len() > SEAL_READ {
                return Err(io::Error::other("a read over 1 MiB"));
            }
            self.0.read_at(buf, offset)
        }
        fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
            self.0.write_at(buf, offset)
        }
        fn sync_data(&self) -> io::Result<()> {
            self.0.sync_data()
        }
        fn sync_all(&self) -> io::Result<()> {
            self.0.sync_all()
        }
        fn set_len(&self, len: u64) -> io::Result<()> {
            self.0.set_len(len)
        }
        fn len(&self) -> io::Result<u64> {
            self.0.len()
        }
        fn try_lock_exclusive(&self) -> io::Result<bool> {
            self.0.try_lock_exclusive()
        }
    }

    #[test]
    fn sealing_reads_at_most_1_mib_at_a_time() {
        let fs = MemFs::new();
        let log_dir = PathBuf::from("store/log");
        let id = SegmentIdentity {
            store_id: [7; 16],
            file_id: 1,
            generation: 0,
        };
        let req = SegmentRequest {
            id,
            log_dir: log_dir.clone(),
            len: 4 << 20,
            created_at: 0,
            discard: None,
        };
        let halt = Halt::default();
        let ahead = create_segment(&fs, &req, &halt).unwrap();
        // Bytes past the header that the checksum must cover, over more than three reads.
        let end = (3 << 20) + 4096;
        let body: Vec<u8> = (0..end - HEADER_LEN as u64).map(|i| i as u8).collect();
        ahead.file.write_at(&body, HEADER_LEN as u64).unwrap();
        let summary = SealSummary {
            entry_count: 1,
            first_sequence: 1,
            last_sequence: 1,
            first_commit_time: 0,
            last_commit_time: 0,
            batch_count: 1,
        };
        let job = SealJob {
            file: Box::new(Small(ahead.file)),
            id,
            log_dir: log_dir.clone(),
            end,
            summary,
            records: Vec::new(),
            lists: None,
            has_entries: false,
            has_labels: false,
            prepared: Default::default(),
        };
        let sealed = seal_segment_described(&fs, &job, &halt).unwrap();
        let record = directory_record(&job, &sealed, true);
        let bytes = fs.read(&segment_path(&log_dir, &id, true)).unwrap();
        let seal = scan(&bytes, &id, ScanLimit::End).unwrap().seal.unwrap();
        assert_eq!(seal.start, end);
        assert!(seal.file_crc_matches(&bytes));
        let described = SegmentRecord {
            sha256: Sha256::digest(&bytes).into(),
            len: bytes.len() as u64,
            file_crc32c: seal.trailer.file_crc32c,
            ..record.clone()
        };
        assert_eq!(
            record, described,
            "the record's hash and checksum are the file's"
        );
    }
}
