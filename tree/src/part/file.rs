//! A part read by block: the trailer and directory root at open, a directory block when first asked for, a nodes
//! block when a key in it is. Which checks run when is Q-2390.

use std::sync::{Arc, OnceLock};

use kvik_log::block::BLOCK_HEADER_LEN;
use kvik_log::fs::{FsFile, read_exact};
use kvik_log::header::{FileHeader, HEADER_LEN};
use kvik_log::writer::Position;

use super::decode::{Trailer, array_record_size, kind_matches, nodes, trailer};
use super::{
    ARRAY_PREFIX, Class, DIRECTORY_RECORD, DIRECTORY_ROOT_RECORD, END_MARKER, Entry, KIND, KNOWN,
    block_type,
};
use crate::frame::{
    FileError, LEVEL_RECORD, MAX_BODY, Refusal, block_in, expect_type, header, width_of,
};
use crate::level::Level;
use crate::read::PartError;
use crate::root::PartRef;

/// Heap a decoded entry holds beyond twice its block's body, measured on a 12-day store (Q-2391).
pub const ENTRY_WEIGHT: usize = 330;

/// The longest trailer block a reader accepts: level ids are distinct and above zero, so at most 255 levels (T.11).
const TRAILER_MAX: u64 = (16 + super::TRAILER_FIXED + 255 * LEVEL_RECORD) as u64;

/// One directory record (T.10): where a nodes block is and the keys it holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirRecord {
    /// Series id.
    pub series: u64,
    /// Level id.
    pub level: u8,
    /// Entries in the block, at least one.
    pub entries: u32,
    /// Start of the block's first entry.
    pub first_start: i64,
    /// End of the block's last entry.
    pub last_end: i64,
    /// File offset of the block.
    pub offset: u64,
    /// Block length with header and padding.
    pub len: u32,
}

impl DirRecord {
    fn key(&self) -> (u64, u8, i64) {
        (self.series, self.level, self.first_start)
    }
}

/// A nodes block, checked against its record and decoded.
#[derive(Clone, Debug, PartialEq)]
pub struct NodesBlock {
    /// The record it was read by.
    pub record: DirRecord,
    /// Its entries in ascending start.
    pub entries: Vec<Entry>,
}

impl NodesBlock {
    /// Estimated heap of the decoded block, at or above the allocator's count (Q-2391).
    pub fn weight(&self) -> usize {
        2 * self.record.len as usize + ENTRY_WEIGHT * self.entries.len()
    }
}

#[derive(Clone, Copy, Debug)]
struct RootRecord {
    key: (u64, u8, i64),
    count: u32,
    offset: u64,
}

/// An open part: its trailer and directory root, directory blocks as they are first read.
#[derive(Debug)]
pub struct PartFile {
    file: Box<dyn FsFile>,
    header: FileHeader,
    trailer: Trailer,
    roots: Vec<RootRecord>,
    directory: Vec<OnceLock<Arc<[DirRecord]>>>,
}

impl PartFile {
    /// Opens a part the root lists as `r`: reads the header, tail, trailer and directory root only, and refuses a
    /// part whose length or trailer differ from `r`.
    pub fn open(file: Box<dyn FsFile>, r: &PartRef) -> Result<PartFile, PartError> {
        let len = file.len()?;
        if len != r.byte_len {
            return Err(PartError::Mismatch);
        }
        let hl = HEADER_LEN as u64;
        if len < hl + 16 {
            return Err(refused(len.saturating_sub(8), Refusal::EndMarker));
        }
        let h = header(&read_exact(&*file, 0, hl)?, KIND)?;
        let tail_bytes = read_exact(&*file, len - 16, 16)?;
        if &tail_bytes[8..] != END_MARKER {
            return Err(refused(len - 8, Refusal::EndMarker));
        }
        let tail = len - 16;
        let trailer_at = u64::from_le_bytes(tail_bytes[..8].try_into().expect("8"));
        if trailer_at < hl
            || !trailer_at.is_multiple_of(8)
            || trailer_at >= tail
            || tail - trailer_at > TRAILER_MAX
        {
            return Err(refused(tail, Refusal::TrailerOffset));
        }
        let buf = read_exact(&*file, trailer_at, tail - trailer_at)?;
        let t = block_in(&buf, trailer_at, trailer_at, tail)?;
        if t.next != tail {
            return Err(refused(tail, Refusal::TrailerOffset));
        }
        expect_type(&t, block_type::TRAILER, KNOWN)?;
        let tr = trailer(t.body, trailer_at + 16)?;
        let listed = h.file_id == r.file_id
            && tr.seq == r.seq
            && tr.class == r.class
            && tr.file_crc == r.file_crc32c
            && (tr.period_start, tr.period_len) == (r.period_start, r.period_len)
            && (tr.least_start, tr.greatest_end) == (r.least_start, r.greatest_end)
            && (tr.least_series, tr.greatest_series) == (r.least_series, r.greatest_series);
        if !listed {
            return Err(PartError::Mismatch);
        }
        let root_field = trailer_at + 16 + 88;
        if tr.root_at < hl || !tr.root_at.is_multiple_of(8) || tr.root_at >= trailer_at {
            return Err(refused(root_field, Refusal::Summary));
        }
        let buf = read_block(&*file, tr.root_at, trailer_at)?;
        let b = block_in(&buf, tr.root_at, tr.root_at, trailer_at)?;
        expect_type(&b, block_type::DIRECTORY_ROOT, KNOWN)?;
        if b.next != trailer_at {
            return Err(refused(b.next, Refusal::BlockOrder));
        }
        array_record_size(&b, DIRECTORY_ROOT_RECORD)?;
        let body_at = b.at + 16;
        let recs = array(b.body, DIRECTORY_ROOT_RECORD, body_at)?;
        let mut roots: Vec<RootRecord> = Vec::with_capacity(recs.len());
        for (i, x) in recs.iter().enumerate() {
            let at = body_at + (ARRAY_PREFIX + i * DIRECTORY_ROOT_RECORD) as u64;
            if x[9..12] != [0; 3] {
                return Err(refused(at + 9, Refusal::Reserved));
            }
            let rec = RootRecord {
                key: (le(&x[0..8]), x[8], le(&x[16..24]) as i64),
                count: le(&x[12..16]) as u32,
                offset: le(&x[24..32]),
            };
            let after = roots
                .last()
                .is_none_or(|p| p.key < rec.key && p.offset < rec.offset);
            let inside = rec.offset >= hl && rec.offset < tr.root_at;
            if rec.count == 0 || !inside || !rec.offset.is_multiple_of(8) || !after {
                return Err(refused(at, Refusal::DirectoryRoot));
            }
            roots.push(rec);
        }
        if roots.is_empty() != (tr.entry_count == 0) {
            return Err(refused(trailer_at + 16 + 80, Refusal::Summary));
        }
        let directory = roots.iter().map(|_| OnceLock::new()).collect();
        Ok(PartFile {
            file,
            header: h,
            trailer: tr,
            roots,
            directory,
        })
    }

    /// The A.1 header.
    pub fn header(&self) -> &FileHeader {
        &self.header
    }

    /// The part's `seq`: a higher one overlays.
    pub fn seq(&self) -> u64 {
        self.trailer.seq
    }

    /// Why it was written.
    pub fn class(&self) -> Class {
        self.trailer.class
    }

    /// `(period_start, period_len)`.
    pub fn period(&self) -> (i64, u64) {
        (self.trailer.period_start, self.trailer.period_len)
    }

    /// The checkpoint K it was written at.
    pub fn through(&self) -> Position {
        self.trailer.through
    }

    /// Its level table.
    pub fn levels(&self) -> &[Level] {
        &self.trailer.levels
    }

    /// Every `(series, level)` with entries, ascending; reads the whole directory.
    pub fn runs(&self) -> Result<Vec<(u64, u8)>, PartError> {
        let mut out: Vec<(u64, u8)> = Vec::new();
        for i in 0..self.roots.len() {
            for r in self.directory(i)?.iter() {
                if out.last() != Some(&(r.series, r.level)) {
                    out.push((r.series, r.level));
                }
            }
        }
        Ok(out)
    }

    /// The records of `(series, level)` whose blocks hold an entry meeting `[from, to)`, ascending.
    pub fn blocks(
        &self,
        series: u64,
        level: u8,
        from: i64,
        to: i64,
    ) -> Result<Vec<DirRecord>, PartError> {
        let mut out = Vec::new();
        if from >= to {
            return Ok(out);
        }
        let lo = self
            .roots
            .partition_point(|r| r.key <= (series, level, from))
            .saturating_sub(1);
        let hi = self.roots.partition_point(|r| r.key < (series, level, to));
        for i in lo..hi {
            let d = self.directory(i)?;
            let a = d.partition_point(|r| (r.series, r.level, r.last_end) <= (series, level, from));
            let b = d.partition_point(|r| r.key() < (series, level, to));
            out.extend_from_slice(&d[a..b.max(a)]);
        }
        Ok(out)
    }

    /// The nodes block of `r`, read, checked against `r` and decoded.
    pub fn read(&self, r: &DirRecord) -> Result<NodesBlock, PartError> {
        let end = r.offset + u64::from(r.len);
        let buf = read_block(&*self.file, r.offset, end)?;
        let b = block_in(&buf, r.offset, r.offset, end)?;
        expect_type(&b, block_type::NODES, KNOWN)?;
        if b.next != end {
            return Err(refused(r.offset, Refusal::Directory));
        }
        let n = nodes(b.body, b.at + 16, &self.trailer.levels)?;
        let width = width_of(&self.trailer.levels, n.level).expect("checked by nodes");
        let last = n
            .entries
            .last()
            .expect("nodes refuses an empty block")
            .start;
        let matches = (n.series, n.level) == (r.series, r.level)
            && n.entries.len() == r.entries as usize
            && n.entries[0].start == r.first_start
            && last.checked_add(width) == Some(r.last_end);
        if !matches {
            return Err(refused(r.offset, Refusal::Directory));
        }
        let period_end = self.trailer.period_start + self.trailer.period_len as i64;
        if r.first_start < self.trailer.period_start || r.last_end > period_end {
            return Err(refused(r.offset, Refusal::OutsidePeriod));
        }
        kind_matches(&mut None, &n.entries, r.offset)?;
        Ok(NodesBlock {
            record: *r,
            entries: n.entries,
        })
    }

    /// The entry of `(series, level)` at `start`; reads at most one directory and one nodes block.
    pub fn entry(&self, series: u64, level: u8, start: i64) -> Result<Option<Entry>, PartError> {
        let Some(r) = self
            .blocks(series, level, start, start.saturating_add(1))?
            .pop()
        else {
            return Ok(None);
        };
        let mut b = self.read(&r)?;
        Ok(b.entries
            .binary_search_by_key(&start, |e| e.start)
            .ok()
            .map(|i| b.entries.swap_remove(i)))
    }

    /// The entries of `(series, level)` meeting `[from, to)`, one block at a time.
    pub fn cursor(
        &self,
        series: u64,
        level: u8,
        from: i64,
        to: i64,
    ) -> Result<Cursor<'_>, PartError> {
        Ok(Cursor {
            file: self,
            records: self.blocks(series, level, from, to)?.into_iter(),
            block: Vec::new().into_iter().peekable(),
            width: width_of(&self.trailer.levels, level).unwrap_or(1),
            from,
            to,
        })
    }

    fn directory(&self, i: usize) -> Result<Arc<[DirRecord]>, PartError> {
        if let Some(d) = self.directory[i].get() {
            return Ok(d.clone());
        }
        let d: Arc<[DirRecord]> = self.load_directory(i)?.into();
        Ok(self.directory[i].get_or_init(|| d).clone())
    }

    fn load_directory(&self, i: usize) -> Result<Vec<DirRecord>, PartError> {
        let root = self.roots[i];
        let first_nodes = self.roots[0].offset;
        let end = self
            .roots
            .get(i + 1)
            .map_or(self.trailer.root_at, |n| n.offset);
        if end < root.offset {
            return Err(refused(root.offset, Refusal::DirectoryRoot));
        }
        let buf = read_block(&*self.file, root.offset, end)?;
        let b = block_in(&buf, root.offset, root.offset, end)?;
        expect_type(&b, block_type::DIRECTORY, KNOWN)?;
        if b.next != end {
            return Err(refused(b.next, Refusal::BlockOrder));
        }
        array_record_size(&b, DIRECTORY_RECORD)?;
        let body_at = b.at + 16;
        let recs = array(b.body, DIRECTORY_RECORD, body_at)?;
        if recs.len() != root.count as usize {
            return Err(refused(b.at, Refusal::DirectoryRoot));
        }
        let (lo, hi) = self.period_bounds();
        let mut out: Vec<DirRecord> = Vec::with_capacity(recs.len());
        for (j, x) in recs.iter().enumerate() {
            let at = body_at + (ARRAY_PREFIX + j * DIRECTORY_RECORD) as u64;
            if x[9..12] != [0; 3] || x[44..48] != [0; 4] {
                return Err(refused(at, Refusal::Reserved));
            }
            let r = DirRecord {
                series: le(&x[0..8]),
                level: x[8],
                entries: le(&x[12..16]) as u32,
                first_start: le(&x[16..24]) as i64,
                last_end: le(&x[24..32]) as i64,
                offset: le(&x[32..40]),
                len: le(&x[40..44]) as u32,
            };
            if width_of(&self.trailer.levels, r.level).is_none() {
                return Err(refused(at + 8, Refusal::UnknownLevel));
            }
            if j == 0 && r.key() != root.key {
                return Err(refused(at, Refusal::DirectoryRoot));
            }
            let fits = r.entries > 0
                && r.first_start < r.last_end
                && r.offset >= HEADER_LEN as u64
                && r.offset.is_multiple_of(8)
                && r.len >= 16
                && r.offset
                    .checked_add(u64::from(r.len))
                    .is_some_and(|e| e <= first_nodes);
            if !fits || out.last().is_some_and(|p| p.offset >= r.offset) {
                return Err(refused(at, Refusal::Directory));
            }
            if r.first_start < lo || r.last_end > hi {
                return Err(refused(at, Refusal::OutsidePeriod));
            }
            if out.last().is_some_and(|p| {
                p.key() >= r.key()
                    || ((p.series, p.level) == (r.series, r.level) && p.last_end > r.first_start)
            }) {
                return Err(refused(at, Refusal::Order));
            }
            out.push(r);
        }
        Ok(out)
    }

    fn period_bounds(&self) -> (i64, i64) {
        let s = self.trailer.period_start;
        (s, s + self.trailer.period_len as i64)
    }
}

/// The entries of one `(series, level)` of one part meeting a span, in ascending start; holds one decoded block.
#[derive(Debug)]
pub struct Cursor<'a> {
    file: &'a PartFile,
    records: std::vec::IntoIter<DirRecord>,
    block: std::iter::Peekable<std::vec::IntoIter<Entry>>,
    width: i64,
    from: i64,
    to: i64,
}

impl Cursor<'_> {
    /// The next entry without taking it.
    pub fn peek(&mut self) -> Result<Option<&Entry>, PartError> {
        while self.block.peek().is_none() {
            // The record is taken only once its block has read, so a failed block fails again (Q-2411).
            let Some(r) = self.records.as_slice().first() else {
                return Ok(None);
            };
            let (from, to, w) = (self.from, self.to, self.width);
            let mut es = self.file.read(r)?.entries;
            self.records.next();
            es.retain(|e| e.start < to && e.start.saturating_add(w) > from);
            self.block = es.into_iter().peekable();
        }
        Ok(self.block.peek())
    }

    /// The next entry.
    pub fn next_entry(&mut self) -> Result<Option<Entry>, PartError> {
        self.peek()?;
        Ok(self.block.next())
    }

    /// Estimated heap of the entries of the block it holds, at [`ENTRY_WEIGHT`] each (Q-2391).
    pub fn held(&self) -> usize {
        self.block.len() * ENTRY_WEIGHT
    }
}

fn refused(at: u64, refusal: Refusal) -> PartError {
    PartError::Decode(FileError { at, refusal })
}

fn le(b: &[u8]) -> u64 {
    let mut a = [0u8; 8];
    a[..b.len()].copy_from_slice(b);
    u64::from_le_bytes(a)
}

/// The records of a directory or directory root body whose record size is already checked.
fn array(body: &[u8], size: usize, body_at: u64) -> Result<Vec<&[u8]>, PartError> {
    let count = le(&body[0..4]) as usize;
    if Some(body.len()) != count.checked_mul(size).map(|n| n + ARRAY_PREFIX) {
        return Err(refused(body_at, Refusal::ArrayLength));
    }
    Ok(body[ARRAY_PREFIX..].chunks_exact(size).collect())
}

/// The bytes from `at` to `end`, where one block must lie; refused unread where they are more than one may hold.
fn read_block(file: &dyn FsFile, at: u64, end: u64) -> Result<Vec<u8>, PartError> {
    let len = end - at;
    if len > (BLOCK_HEADER_LEN + MAX_BODY) as u64 {
        return Err(refused(at + 4, Refusal::BodyLength));
    }
    Ok(read_exact(file, at, len)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvik_log::fs::{Fs, MemFs, OpenMode};

    #[test]
    fn a_span_of_the_longest_block_is_read_and_one_byte_more_refused() {
        let fs = MemFs::new();
        let f = fs.open("f".as_ref(), OpenMode::CreateNew).unwrap();
        let longest = (BLOCK_HEADER_LEN + MAX_BODY) as u64;
        f.set_len(longest + 1).unwrap();
        assert_eq!(read_block(&*f, 0, longest).unwrap().len() as u64, longest);
        let got = read_block(&*f, 0, longest + 1);
        assert!(
            matches!(
                got,
                Err(PartError::Decode(FileError {
                    at: 4,
                    refusal: Refusal::BodyLength
                }))
            ),
            "{:?}",
            got.err()
        );
    }
}
