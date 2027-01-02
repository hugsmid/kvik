//! A reader's file access: the mark, the lease and the segments.

use std::io;
use std::sync::atomic::Ordering;

use super::{Fingerprint, LogReader, MARK_RETRIES, ReaderError, io_err};
use crate::crc::crc32c;
use crate::fs::{FsFile, OpenMode};
use crate::header::HEADER_LEN;
use crate::mark::{MARK_LEN, MarkSlot, read_mark};
use crate::name::SegmentName;
use crate::store::MARK;

/// A segment opened by name, under the extension it was found with.
pub(super) type OpenSegment = (SegmentName, Box<dyn FsFile>);

/// The followed segment's descriptor, kept between refreshes (Q-3282): positional reads through it still read the
/// file after a seal renames it.
#[derive(Debug)]
pub(super) struct HeldSegment {
    pub(super) name: SegmentName,
    pub(super) file: Box<dyn FsFile>,
}

impl LogReader {
    /// Reads the mark opened by path, and keeps the handle for [`LogReader::read_mark_held`] where it can tell that its
    /// file was removed.
    pub(super) fn read_mark(&self) -> Result<MarkSlot, ReaderError> {
        self.of_generation(self.read_mark_any()?)
    }

    /// [`LogReader::read_mark`] whatever the mark's generation.
    pub(super) fn read_mark_any(&self) -> Result<MarkSlot, ReaderError> {
        self.not_older(|| self.read_mark_tries(MARK_RETRIES + 1))
    }

    /// `m`, unless it is of another generation than the reader's restored ends were read for.
    fn of_generation(&self, m: MarkSlot) -> Result<MarkSlot, ReaderError> {
        match self.cfg.generation {
            Some(held) if held != m.generation => Err(ReaderError::OtherGeneration {
                held,
                found: m.generation,
            }),
            _ => Ok(m),
        }
    }

    /// [`LogReader::read_mark`] with at most `tries` reads (`format.md` A.10: 8 more after the first).
    fn read_mark_tries(&self, tries: u32) -> Result<MarkSlot, ReaderError> {
        let path = self.log_dir.join(MARK);
        for _ in 0..tries {
            let bytes = match self.cfg.fs.open(&path, OpenMode::Read) {
                Ok(f) => {
                    let b = read_upto(&*f, MARK_LEN).map_err(io_err(&path))?;
                    let told = *self.tells_removed.get_or_init(|| f.linked().is_ok());
                    let kept = told.then_some(f);
                    *self.mark_file.lock().unwrap_or_else(|e| e.into_inner()) = kept;
                    b
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
                Err(e) => return Err(io_err(&path)(e)),
            };
            match read_mark(&bytes, &self.store_id) {
                Ok(Some((_, m))) => return Ok(m),
                Ok(None) => std::thread::yield_now(),
                Err(error) => return Err(ReaderError::Unsupported { path, error }),
            }
        }
        Err(ReaderError::MarkUnreadable)
    }

    /// Reads the mark through the handle the last [`LogReader::read_mark`] opened, one positioned read (the query
    /// design's section 3.1; the mark is written in place, `format.md` A.10); by path when there is none or it does
    /// not give a valid mark. A full refresh opens it by path again, so a replaced file is followed within one.
    pub(super) fn read_mark_held(&self) -> Result<MarkSlot, ReaderError> {
        self.of_generation(self.read_mark_held_any()?)
    }

    /// [`LogReader::read_mark_held`] whatever the mark's generation.
    pub(super) fn read_mark_held_any(&self) -> Result<MarkSlot, ReaderError> {
        self.not_older(|| {
            let bytes = {
                let held = self.mark_file.lock().unwrap_or_else(|e| e.into_inner());
                held.as_deref().and_then(|f| read_upto(f, MARK_LEN).ok())
            };
            match bytes.map(|b| read_mark(&b, &self.store_id)) {
                Some(Ok(Some((_, m)))) => Ok(m),
                Some(_) => self.read_mark_tries(MARK_RETRIES),
                None => self.read_mark_tries(MARK_RETRIES + 1),
            }
        })
    }

    /// A mark below the highest counter this reader has returned is the older slot met during an in-place update
    /// (spec §3 Durable mark): read again, within `MARK_RETRIES`, and accept it when it stays lower, as after a
    /// restore or a rebuilt mark (design reader-cuts 3.6; RC-12, Q-4601).
    pub(super) fn not_older(
        &self,
        read: impl Fn() -> Result<MarkSlot, ReaderError>,
    ) -> Result<MarkSlot, ReaderError> {
        let seen = self.mark_seen.load(Ordering::Relaxed);
        let mut m = read()?;
        for _ in 0..MARK_RETRIES {
            if m.counter >= seen {
                break;
            }
            std::thread::yield_now();
            m = read()?;
        }
        // Q-7767: concurrent lookups may finish out of order; only a reader whose retries were all used up may lower
        // the mark, and only if no other caller moved it meanwhile.
        if m.counter >= seen {
            self.mark_seen.fetch_max(m.counter, Ordering::Relaxed);
        } else {
            let _ = self.mark_seen.compare_exchange(
                seen,
                m.counter,
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
        }
        Ok(m)
    }

    /// Whether the mark's kept handle is of a file that no longer has a name, or there is none.
    pub(super) fn mark_unlinked(&self) -> bool {
        let held = self.mark_file.lock().unwrap_or_else(|e| e.into_inner());
        held.as_deref().is_none_or(|f| !f.linked().unwrap_or(false))
    }

    /// The bytes of the sealed segments the reader reads from where it starts. Placed by [`LogReader::start_after`]:
    /// from that segment to the mark's, by name in the mark's generation, the only one it starts in. Otherwise every
    /// sealed segment, by a listing. By a listing too where the mark's segment lies past the names a pass looks for
    /// (Q-13159); without that segment it is `GapTooLong`.
    pub fn sealed_bytes_ahead(&self) -> Result<u64, ReaderError> {
        if self.view.generation.is_none() {
            return Ok(self.sealed_lens()?.fold(0, u64::saturating_add));
        }
        let mark = self.read_mark_held()?;
        let first = self.view.file_id;
        if self.far(first, mark.segment())? {
            return Ok(self
                .sealed_named()?
                .filter(|(n, _)| {
                    n.generation == mark.generation && (first..=mark.file_id).contains(&n.file_id)
                })
                .fold(0, |sum, (_, len)| sum.saturating_add(len)));
        }
        let mut bytes = 0u64;
        let mut absent: Option<(u64, u64)> = None;
        for file_id in self.view.file_id..=mark.file_id {
            let name = SegmentName {
                generation: mark.generation,
                file_id,
                sealed: true,
            };
            let path = self.log_dir.join(name.to_string());
            match self.cfg.fs.file_len(&path) {
                Ok(len) => bytes = bytes.saturating_add(len),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    let (from, n) = absent.map_or((file_id, 1), |(f, n)| (f, n + 1));
                    if n > self.probe_limit {
                        return Err(ReaderError::GapTooLong { from, to: file_id });
                    }
                    absent = Some((from, n));
                }
                Err(e) => return Err(io_err(&path)(e)),
            }
        }
        Ok(bytes)
    }

    /// The length of the longest sealed segment in the log, by a listing; 0 with none.
    pub fn longest_sealed(&self) -> Result<u64, ReaderError> {
        Ok(self.sealed_lens()?.max().unwrap_or(0))
    }

    fn sealed_lens(&self) -> Result<impl Iterator<Item = u64>, ReaderError> {
        Ok(self.sealed_named()?.map(|(_, len)| len))
    }

    fn sealed_named(&self) -> Result<impl Iterator<Item = (SegmentName, u64)>, ReaderError> {
        Ok(crate::fs::read_dir_or_absent(&*self.cfg.fs, &self.log_dir)
            .map_err(io_err(&self.log_dir))?
            .unwrap_or_default()
            .into_iter()
            .filter_map(|e| Some((SegmentName::parse(&e.name).filter(|n| n.sealed)?, e.len))))
    }

    /// The segments of the log by file id, under either extension; none for a missing directory.
    pub(super) fn segments(&self) -> Result<Vec<SegmentName>, ReaderError> {
        let mut v: Vec<SegmentName> = crate::fs::read_names_or_absent(&*self.cfg.fs, &self.log_dir)
            .map_err(io_err(&self.log_dir))?
            .unwrap_or_default()
            .iter()
            .filter_map(|n| SegmentName::parse(n))
            .collect();
        v.sort_by_key(|n| (n.file_id, n.sealed));
        Ok(self.one_name_an_id(v))
    }

    /// Opens a segment by name under either extension ([`LogReader::probe`]); `None` if it is gone.
    pub(super) fn open_segment(
        &self,
        name: SegmentName,
    ) -> Result<Option<OpenSegment>, ReaderError> {
        self.probe(name.file_id, name.generation)
    }

    /// Whether the batch at `fp` still reads the same: the same bytes at the same place, in the segment it was read
    /// from under either extension.
    /// Through `held` when it is that segment.
    pub(super) fn still_reads(
        &self,
        fp: &Fingerprint,
        held: Option<&HeldSegment>,
    ) -> Result<bool, ReaderError> {
        let opened;
        let (n, f): (SegmentName, &dyn FsFile) = match held {
            Some(h)
                if (h.name.file_id, h.name.generation) == (fp.file_id, fp.segment.generation) =>
            {
                (h.name, &*h.file)
            }
            _ => match self.open_segment(fp.segment)? {
                Some(o) => {
                    opened = o;
                    (opened.0, &*opened.1)
                }
                None => return Ok(false),
            },
        };
        let path = self.log_dir.join(n.to_string());
        let len =
            usize::try_from(fp.end - fp.offset).map_err(|e| io_err(&path)(io::Error::other(e)))?;
        let mut b = vec![0u8; len];
        let got = read_at_full(f, &mut b, fp.offset).map_err(io_err(&path))?;
        Ok(Some(crc32c(&b[..got])) == fp.crc)
    }
}

/// Reads up to `n` bytes from the start of `f`.
pub(super) fn read_upto(f: &dyn FsFile, n: usize) -> io::Result<Vec<u8>> {
    let mut b = vec![0u8; n];
    let got = read_at_full(f, &mut b, 0)?;
    b.truncate(got);
    Ok(b)
}

/// Fills `buf` from `offset` until the end of the file; returns the bytes read.
pub(super) fn read_at_full(f: &dyn FsFile, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    let mut at = 0;
    while at < buf.len() {
        let n = f.read_at(&mut buf[at..], offset + at as u64)?;
        if n == 0 {
            break;
        }
        at += n;
    }
    Ok(at)
}

/// Makes `b` the file's first `len` bytes as a scan resumed at `from` reads them: the header and the bytes from
/// `from`, `b` ending where the file does: a byte the file does not hold completes no batch. The bytes between keep what `b` held unless `whole`: a scan to the mark reads
/// only forward from `from`; one to the end looks for seal blocks backwards from the last non-zero byte. `head_held`:
/// `b` already holds this file's header.
pub(super) fn read_part(
    b: &mut Vec<u8>,
    f: &dyn FsFile,
    from: u64,
    len: u64,
    whole: bool,
    head_held: bool,
) -> io::Result<()> {
    let len = usize::try_from(len).map_err(io::Error::other)?;
    let from = usize::try_from(from).map_err(io::Error::other)?.min(len);
    b.resize(len, 0);
    let head = len.min(HEADER_LEN);
    if !head_held {
        let got = read_at_full(f, &mut b[..head], 0)?;
        b[got..head].fill(0);
    }
    if whole {
        b[head..from.max(head)].fill(0);
    }
    if from < len {
        let got = read_at_full(f, &mut b[from..], from as u64)?;
        b.truncate(from + got);
    }
    Ok(())
}
