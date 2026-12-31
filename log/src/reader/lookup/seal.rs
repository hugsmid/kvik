//! A sealed segment's seal blocks as lookups read them: the trailer, the segment index (`format.md` A.8, A.9) and
//! where the series batches block lies (A.8a).

use super::*;
use crate::header::FileHeader;
use crate::reader::named::Refused;
use crate::reader::spans::{Read, Sealed as Summarised, trusted};
use crate::sealed_check::Named;

/// A sealed segment's index as the lookup uses it: `None` when the segment has none that reads and may be trusted to
/// rule it out (Q-12939).
pub(super) type SealIndex = Option<Sealed>;

/// A sealed segment's index records, with where its series batches block lies (A.8a), read again when a lookup uses
/// it rather than kept, so that the cache keeps every segment's records within its bound.
#[derive(Debug)]
pub(super) struct Sealed {
    /// Ascending by series id; one may repeat.
    pub(super) records: Vec<IndexRecord>,
    /// The block's offset and length, header included.
    pub(super) lists: Option<(u64, u64)>,
    /// The bytes of the segment's batches: from the header's end to the index.
    pub(super) batch_bytes: u64,
}

/// The records of `series_id` in `records`, ascending by series id.
pub(super) fn of(records: &[IndexRecord], series_id: u32) -> &[IndexRecord] {
    let from = records.partition_point(|r| r.series_id < series_id);
    let n = records[from..].partition_point(|r| r.series_id == series_id);
    &records[from..from + n]
}

/// What the summary takes of a sealed segment, read in one open.
#[derive(Debug, Default)]
pub(in crate::reader) struct Seal {
    /// 0 if its header gives none.
    pub(super) base: u64,
    /// `None` if its trailer does not read, and so its first commit time is not known either.
    pub(in crate::reader) last: Option<u64>,
    pub(super) first_commit_time: i64,
    pub(super) index: SealIndex,
}

impl Seal {
    /// It as the summary takes it, under `n`.
    pub(super) fn of(&self, n: SegmentName) -> Summarised<'_> {
        Summarised {
            generation: n.generation,
            file_id: n.file_id,
            base_sequence: self.base,
            last_sequence: self.last,
            read: self.index.as_ref().map(|s| Read {
                first_commit_time: self.first_commit_time,
                records: &s.records,
            }),
        }
    }
}

type OpenTrailer = (Box<dyn crate::fs::FsFile>, Trailer, u64);

impl LogReader {
    /// A sealed segment's index, read from its seal blocks once its header agrees with its name.
    pub(super) fn read_seal_index(&self, name: SegmentName) -> Result<Sealed, Refused> {
        let (f, trailer, trailer_offset) = self.read_trailer(name)?;
        index_at(&*f, trailer.index_offset, trailer_offset).ok_or(Refused::Unreadable)
    }

    /// A sealed segment's trailer with the open file and the trailer's offset. Its header is judged against its name
    /// first (A.12): nothing is taken from another segment's trailer.
    pub(in crate::reader) fn read_trailer(
        &self,
        name: SegmentName,
    ) -> Result<OpenTrailer, Refused> {
        let Some((n, f)) = self
            .open_segment(name)
            .ok()
            .flatten()
            .filter(|o| o.0.sealed)
        else {
            return Err(Refused::Unreadable);
        };
        let head = self.own_head(n, &*f)?;
        self.keep_base(n, &head);
        let (trailer, trailer_offset) = trailer_of(&*f).ok_or(Refused::Unreadable)?;
        self.verified
            .set_last((n.generation, n.file_id), trailer.last_sequence);
        Ok((f, trailer, trailer_offset))
    }

    /// Opens the sealed segment `n` under its sealed name only; `None` if it is absent.
    pub(super) fn open_sealed(
        &self,
        n: SegmentName,
    ) -> std::io::Result<Option<Box<dyn crate::fs::FsFile>>> {
        let path = self.log_dir.join(n.to_string());
        match self.cfg.fs.open(&path, crate::fs::OpenMode::Read) {
            Ok(f) => Ok(Some(f)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// What the summary takes of the sealed segment `n`, its index only if `whole`; `None` if it is absent. Nothing is
    /// kept: a store's worth of bases and last sequences is what the summary is there to spare.
    pub(in crate::reader) fn read_seal(
        &self,
        n: SegmentName,
        whole: bool,
    ) -> Result<Option<Seal>, Refused> {
        match self.open_sealed(n) {
            Ok(Some(f)) => self.seal_of(n, &*f, whole).map(Some),
            Ok(None) => Ok(None),
            Err(_) => Err(Refused::Unreadable),
        }
    }

    /// [`LogReader::read_seal`] of the open file `f`.
    pub(super) fn seal_of(
        &self,
        n: SegmentName,
        f: &dyn crate::fs::FsFile,
        whole: bool,
    ) -> Result<Seal, Refused> {
        let head = match self.own_head(n, f) {
            // Its trailer still gives its last sequence, so that a hole after it is seen (Q-12818).
            Err(Refused::Undecodable) => {
                return Ok(Seal {
                    last: trailer_of(f).map(|(t, _)| t.last_sequence),
                    ..Seal::default()
                });
            }
            head => head?,
        };
        let mut seal = Seal {
            base: FileHeader::decode(&head).map_or(0, |h| h.base_sequence),
            ..Seal::default()
        };
        if let Some((t, offset)) = trailer_of(f) {
            self.verified.drop_scanned((n.generation, n.file_id));
            seal.last = Some(t.last_sequence);
            seal.first_commit_time = t.first_commit_time;
            if whole {
                seal.index = index_at(f, t.index_offset, offset);
            }
        }
        Ok(seal)
    }

    /// The header of the sealed segment `n`, once it agrees with its name.
    fn own_head(
        &self,
        n: SegmentName,
        f: &dyn crate::fs::FsFile,
    ) -> Result<[u8; HEADER_LEN], Refused> {
        let mut head = [0u8; HEADER_LEN];
        let got = read_at_full(f, &mut head, 0).map_err(|_| Refused::Unreadable)?;
        match self.named(n, &head[..got]).map_err(Refused::Error)? {
            Named::Own => Ok(head),
            Named::Copy | Named::Beside(_) => Err(Refused::Copy),
            Named::Unreadable if FileHeader::decode(&head).is_none() => Err(Refused::Undecodable),
            Named::Unreadable | Named::Refused(_) => Err(Refused::Unreadable),
        }
    }
}

/// The index at `at`, below the trailer at `trailer_offset`; `None` if it does not read or is not trusted.
fn index_at(f: &dyn crate::fs::FsFile, at: u64, trailer_offset: u64) -> Option<Sealed> {
    if at < HEADER_LEN as u64 || at >= trailer_offset {
        return None;
    }
    let head = read_header_at(f, at, trailer_offset)?;
    let mut b = vec![0u8; usize::try_from(head.block_len()).ok()?];
    if read_at_full(f, &mut b, at).ok()? != b.len() {
        return None;
    }
    let block = read_block(&b, 0, b.len() as u64).ok()?;
    if block.header.block_type != block_type::SEGMENT_INDEX {
        return None;
    }
    let records = SegmentIndex::decode(block.body)
        .ok()
        .map(|i| i.records)
        .filter(|r| trusted(r))?;
    let next = at + head.block_len();
    let lists = read_header_at(f, next, trailer_offset)
        .filter(|h| h.block_type == block_type::SERIES_BATCHES)
        .map(|h| (next, h.block_len()));
    Some(Sealed {
        records,
        lists,
        batch_bytes: at - HEADER_LEN as u64,
    })
}

/// Where the seal blocks of `f` start (A.9); `None` if its trailer does not read.
pub(super) fn seal_start(f: &dyn crate::fs::FsFile) -> Option<u64> {
    let (trailer, offset) = trailer_of(f)?;
    Some(match trailer.index_offset {
        0 => offset,
        at => at,
    })
}

/// The trailer at the end of `f` and its offset; `None` if it does not read.
pub(in crate::reader) fn trailer_of(f: &dyn crate::fs::FsFile) -> Option<(Trailer, u64)> {
    let len = f.len().ok()?;
    let tail = (BLOCK_HEADER_LEN + TRAILER_LEN + END_MARKER_LEN) as u64;
    let start = len.checked_sub(tail)?;
    let mut b = vec![0u8; tail as usize];
    if read_at_full(f, &mut b, start).ok()? != b.len() {
        return None;
    }
    let trailer_offset = decode_end_marker(&b[b.len() - END_MARKER_LEN..])?;
    if trailer_offset != start {
        return None;
    }
    let block = read_block(&b, 0, (BLOCK_HEADER_LEN + TRAILER_LEN) as u64).ok()?;
    if block.header.block_type != block_type::TRAILER {
        return None;
    }
    Some((Trailer::decode(block.body).ok()?, trailer_offset))
}

/// The block header at `at`, if its body is within [`MAX_BODY_LEN`](crate::block::MAX_BODY_LEN) and the block ends by
/// `limit`.
fn read_header_at(
    f: &dyn crate::fs::FsFile,
    at: u64,
    limit: u64,
) -> Option<crate::block::BlockHeader> {
    let mut h = [0u8; BLOCK_HEADER_LEN];
    if at.checked_add(BLOCK_HEADER_LEN as u64)? > limit
        || read_at_full(f, &mut h, at).ok()? != h.len()
    {
        return None;
    }
    let header = crate::block::BlockHeader::decode(&h)?;
    let fits = header.body_len <= crate::block::MAX_BODY_LEN
        && at.checked_add(header.block_len())? <= limit;
    fits.then_some(header)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::{BlockHeader, MAX_BODY_LEN};
    use crate::fs::{Fs, MemFs, OpenMode};

    #[test]
    fn a_header_whose_body_is_longer_than_a_block_holds_is_none_wherever_the_limit_is() {
        let fs = MemFs::new();
        let f = fs.open("f".as_ref(), OpenMode::CreateNew).unwrap();
        for (body_len, fits) in [(MAX_BODY_LEN, true), (MAX_BODY_LEN + 1, false)] {
            let h = BlockHeader {
                block_type: block_type::SEGMENT_INDEX,
                flags: 0,
                body_len,
                body_crc32c: 0,
            };
            f.write_at(&h.encode(), 0).unwrap();
            assert_eq!(read_header_at(&*f, 0, u64::MAX), fits.then_some(h));
            assert_eq!(read_header_at(&*f, 0, h.block_len() - 1), None);
        }
    }
}
