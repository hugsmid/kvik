//! A part written as a stream (design tree-memory sections 2 and 6): entries pushed in `(series, level, start)`
//! order, one run held at a time, blocks written to the sink as the run closes. The bytes equal
//! [`Part::encode`]'s for the same content (the same-bytes invariant), and whatever `Part::encode` refuses is refused here
//! without decoding.
//!
//! [`Part::encode`]: super::Part::encode

use std::io::{self, Write};

use kvik_log::block::encode_block;
use kvik_log::crc::Crc32c;

use super::encode::{
    EntryHead, Summary, directory_record, entry, head, put_directory, put_trailer, trailer_body,
};
use super::{DIRECTORY_RECORD, Entry, KIND, Part, PartHead, Run, TARGET_BODY, block_type, decode};
use crate::frame::{EncodeError, check_header_fields, width_of};
use crate::level::MINUTE;
use crate::node::Kind;
use crate::root::PartRef;

/// Why a streamed part was not written.
#[derive(Debug, thiserror::Error)]
pub enum StreamError {
    /// The content is not a valid part: the same contents [`super::Part::encode`] refuses.
    #[error(transparent)]
    Encode(#[from] EncodeError),
    /// The sink failed.
    #[error("writing a part: {0}")]
    Io(#[from] io::Error),
}

const FAILED: EncodeError = EncodeError::Shape("a part writer used after an error");

/// Writes one part to `W` as its entries arrive; holds one run, the directory records and a block.
pub struct PartWriter<W: Write> {
    head: PartHead,
    period_end: i64,
    sink: W,
    at: u64,
    crc: Crc32c,
    directory: Vec<[u8; DIRECTORY_RECORD]>,
    run: Option<RunBuf>,
    /// The series of the last run opened and its node kind so far: one kind per series across its levels (T.9).
    kind: Option<(u64, Option<Kind>)>,
    series_lo: Option<u64>,
    least_start: i64,
    greatest_end: i64,
    entry_count: u64,
    body: Vec<u8>,
    scratch: Vec<u8>,
    frame: Vec<u8>,
    /// The last run written; a run opened after it must ascend past it.
    ended: Option<(u64, u8)>,
    failed: bool,
}

impl<W: Write> std::fmt::Debug for PartWriter<W> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PartWriter")
            .field("file_id", &self.head.header.file_id)
            .field("at", &self.at)
            .field("run", &self.run.as_ref().map(|r| (r.series, r.level)))
            .field("failed", &self.failed)
            .finish_non_exhaustive()
    }
}

struct RunBuf {
    series: u64,
    level: u8,
    width: i64,
    entries: Vec<Pending>,
    /// The entries' node bytes, back to back; `Pending::node_end` delimits them.
    nodes: Vec<u8>,
    last_end: i64,
}

struct Pending {
    head: EntryHead,
    node_end: usize,
}

impl<W: Write> PartWriter<W> {
    /// Checks `head` as a reader would and writes the file header to `sink`.
    pub fn new(head: PartHead, mut sink: W) -> Result<Self, StreamError> {
        check_header_fields(&head.header, KIND)?;
        let probe = Summary {
            least_start: 0,
            greatest_end: 0,
            series_lo: 0,
            series_hi: 0,
            entry_count: 0,
            root_at: 0,
            file_crc: 0,
        };
        // The head's own fields take the reader's trailer checks (period, level table) on a trailer of no entries.
        decode::trailer(&trailer_body(&head, &probe)?, 0).map_err(EncodeError::from)?;
        let period_end = head.period_start + head.period_len as i64;
        let h = head.header.encode();
        sink.write_all(&h)?;
        let mut crc = Crc32c::new();
        crc.update(&h);
        Ok(Self {
            head,
            period_end,
            sink,
            at: h.len() as u64,
            crc,
            directory: Vec::new(),
            run: None,
            kind: None,
            series_lo: None,
            least_start: i64::MAX,
            greatest_end: i64::MIN,
            entry_count: 0,
            body: Vec::new(),
            scratch: Vec::new(),
            frame: Vec::new(),
            ended: None,
            failed: false,
        })
    }

    /// Adds `e` to the run of `(series, level)`; runs ascend by `(series, level)`, entries within one by start.
    pub fn push(&mut self, series: u64, level: u8, e: &Entry) -> Result<(), StreamError> {
        if self.failed {
            return Err(FAILED.into());
        }
        let r = self.push_inner(series, level, e);
        self.failed = r.is_err();
        r
    }

    /// Heap bytes held now: the open run, the directory records and the block buffers.
    pub fn held(&self) -> usize {
        let run = self.run.as_ref().map_or(0, |r| {
            r.entries.capacity() * size_of::<Pending>() + r.nodes.capacity()
        });
        run + self.directory.capacity() * DIRECTORY_RECORD
            + self.body.capacity()
            + self.scratch.capacity()
            + self.frame.capacity()
    }

    /// The sink, so that its owner can release what it holds between runs.
    pub fn sink_mut(&mut self) -> &mut W {
        &mut self.sink
    }

    /// Writes the open run and releases the block buffers; a later run must still ascend past it.
    pub fn end_run(&mut self) -> Result<(), StreamError> {
        if self.failed {
            return Err(FAILED.into());
        }
        let r = self.flush_run();
        self.failed = r.is_err();
        self.body = Vec::new();
        self.scratch = Vec::new();
        self.frame = Vec::new();
        r
    }

    /// Writes the last run, the directory, the trailer and the end; returns the root's record of the part and the
    /// sink.
    pub fn finish(mut self) -> Result<(PartRef, W), StreamError> {
        if self.failed {
            return Err(FAILED.into());
        }
        self.flush_run()?;
        let directory = std::mem::take(&mut self.directory);
        self.frame.clear();
        let local = put_directory(&directory, self.at, &mut self.frame)?;
        let root_at = self.at + local as u64;
        self.emit_frame()?;
        let (least_start, greatest_end) = if self.entry_count == 0 {
            (0, 0)
        } else {
            (self.least_start, self.greatest_end)
        };
        let series_lo = self.series_lo.unwrap_or(0);
        let series_hi = self.kind.map_or(0, |(s, _)| s);
        let file_crc = self.crc.finish();
        let s = Summary {
            least_start,
            greatest_end,
            series_lo,
            series_hi,
            entry_count: self.entry_count,
            root_at,
            file_crc,
        };
        let t = trailer_body(&self.head, &s)?;
        self.frame.clear();
        put_trailer(&t, self.at, &mut self.frame)?;
        self.sink.write_all(&self.frame)?;
        self.sink.flush()?;
        let byte_len = self.at + self.frame.len() as u64;
        let r = PartRef {
            file_id: self.head.header.file_id,
            seq: self.head.seq,
            class: self.head.class,
            file_crc32c: file_crc,
            period_start: self.head.period_start,
            period_len: self.head.period_len,
            least_start,
            greatest_end,
            least_series: series_lo,
            greatest_series: series_hi,
            byte_len,
        };
        Ok((r, self.sink))
    }

    fn push_inner(&mut self, series: u64, level: u8, e: &Entry) -> Result<(), StreamError> {
        match &self.run {
            Some(r) if (r.series, r.level) == (series, level) => {}
            Some(r) if (r.series, r.level) > (series, level) => {
                return Err(EncodeError::Shape("runs not ascending by series and level").into());
            }
            None if self.ended.is_some_and(|k| k >= (series, level)) => {
                return Err(EncodeError::Shape("runs not ascending by series and level").into());
            }
            _ => {
                let width = width_of(&self.head.levels, level).ok_or(EncodeError::Shape(
                    "a run's level is not in the level table",
                ))?;
                self.flush_run()?;
                if self.kind.is_none_or(|(s, _)| s != series) {
                    self.kind = Some((series, None));
                }
                self.series_lo.get_or_insert(series);
                self.run = Some(RunBuf {
                    series,
                    level,
                    width,
                    entries: Vec::new(),
                    nodes: Vec::new(),
                    last_end: i64::MIN,
                });
            }
        }
        let r = self.run.as_mut().expect("a run is open");
        let end = e
            .start
            .checked_add(r.width)
            .ok_or(EncodeError::Shape("an entry end beyond i64"))?;
        if e.start.rem_euclid(r.width) != 0 {
            return Err(EncodeError::Shape("an entry off its level's grid").into());
        }
        if e.start < self.head.period_start || end > self.period_end {
            return Err(EncodeError::Shape("an entry outside the period").into());
        }
        if !r.entries.is_empty() {
            let d = e.start.checked_sub(r.last_end);
            if !d.is_some_and(|d| d >= 0 && d % MINUTE == 0) {
                return Err(EncodeError::Shape("entries not ascending by whole minutes").into());
            }
        }
        if let Some(n) = &e.node {
            if n.start != e.start || n.end != end {
                return Err(EncodeError::Shape("a node whose span is not its entry's").into());
            }
            if n.count == 0 {
                return Err(EncodeError::Shape("an empty node stored in full").into());
            }
            let kind = &mut self.kind.as_mut().expect("a run is open").1;
            match *kind {
                Some(k) if k != n.body.kind() => {
                    return Err(EncodeError::Shape("nodes of two kinds in one series").into());
                }
                _ => *kind = Some(n.body.kind()),
            }
            r.nodes
                .extend_from_slice(&crate::encode(n).map_err(EncodeError::from)?);
        }
        r.entries.push(Pending {
            head: e.into(),
            node_end: r.nodes.len(),
        });
        r.last_end = end;
        Ok(())
    }

    /// Splits the open run into nodes blocks as `encode` does (T.9: greedy, within [`TARGET_BODY`], at least one
    /// entry each) and writes them.
    fn flush_run(&mut self) -> Result<(), StreamError> {
        let Some(r) = self.run.take() else {
            return Ok(());
        };
        self.ended = Some((r.series, r.level));
        let base = r
            .entries
            .iter()
            .map(|p| p.head.as_of)
            .min()
            .unwrap_or_default();
        let mut open: Option<(u32, i64, i64)> = None;
        let mut node_from = 0;
        for p in &r.entries {
            let node = &r.nodes[node_from..p.node_end];
            node_from = p.node_end;
            let end = p.head.start + r.width;
            if let Some((count, first, last_end)) = open.as_mut() {
                self.scratch.clear();
                entry(p.head, Some(*last_end), base, node, &mut self.scratch)?;
                if self.body.len() + self.scratch.len() <= TARGET_BODY {
                    self.body.extend_from_slice(&self.scratch);
                    *count += 1;
                    *last_end = end;
                    continue;
                }
                let (count, first, last_end) = (*count, *first, *last_end);
                self.emit_nodes(&r, count, first, last_end)?;
            }
            self.body = head(r.series, r.level, p.head.start, base);
            entry(p.head, None, base, node, &mut self.body)?;
            open = Some((1, p.head.start, end));
        }
        if let Some((count, first, last_end)) = open {
            self.emit_nodes(&r, count, first, last_end)?;
        }
        Ok(())
    }

    fn emit_nodes(
        &mut self,
        r: &RunBuf,
        count: u32,
        first: i64,
        last_end: i64,
    ) -> Result<(), StreamError> {
        self.frame.clear();
        let h = encode_block(block_type::NODES, 0, &self.body, &mut self.frame)
            .map_err(|_| EncodeError::Shape("a nodes block body above 16 MiB"))?;
        self.directory.push(directory_record(
            r.series,
            r.level,
            count,
            first,
            last_end,
            self.at,
            h.block_len(),
        ));
        self.least_start = self.least_start.min(first);
        self.greatest_end = self.greatest_end.max(last_end);
        self.entry_count += u64::from(count);
        self.emit_frame()
    }

    fn emit_frame(&mut self) -> Result<(), StreamError> {
        self.sink.write_all(&self.frame)?;
        self.crc.update(&self.frame);
        self.at += self.frame.len() as u64;
        Ok(())
    }
}

/// Streams a whole `part` to `sink`: the bytes of [`Part::encode`], with its refusals, and no decode.
pub fn write_part<W: Write>(p: &Part, sink: W) -> Result<(PartRef, W), StreamError> {
    let mut w = PartWriter::new(p.head(), sink)?;
    push_runs(&mut w, &p.runs)?;
    w.finish()
}

/// Pushes whole runs, refusing what a part may not hold but the writer would join: two runs of one
/// `(series, level)`, runs out of order, an empty run.
pub(crate) fn push_runs<W: Write>(w: &mut PartWriter<W>, runs: &[Run]) -> Result<(), StreamError> {
    let mut prev: Option<(u64, u8)> = None;
    for run in runs {
        if prev.is_some_and(|k| k >= (run.series, run.level)) {
            return Err(EncodeError::Shape("runs not one per series and level, ascending").into());
        }
        if run.entries.is_empty() {
            return Err(EncodeError::Shape("an empty run").into());
        }
        prev = Some((run.series, run.level));
        for e in &run.entries {
            w.push(run.series, run.level, e)?;
        }
    }
    Ok(())
}
