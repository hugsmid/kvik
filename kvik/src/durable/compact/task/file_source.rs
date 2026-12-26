//! One compacted input of a merge read a step at a time (`spec.md` §7): through windows of 128 KiB, at most one
//! device call a step, a block decoded a step.

use kvik_chunk::file::{
    Batch, CompactedFile, Directory, EntryRow, FileError, Identity, Ignored, IndexEntry, TimedFact,
};
use kvik_log::fs::OpenMode;

use super::super::merge::MergeInput;
use super::super::run::RunInput;
use super::super::segment::PIECE;
use super::super::verify::{Budget, Src};
use super::super::{Cause, RunError, Stall, final_path};

/// What one step of a file did.
pub(super) enum FileEvent {
    /// A read, a header or an index block; more follows.
    Pending,
    /// The file is open and its description fits the merge.
    Opened,
    /// Commit-time rows, in file order.
    Batches(Vec<Batch>),
    /// The index is read.
    Indexed,
    /// The rows of one data block; `true` when its chunk is flagged set aside.
    Rows(Vec<TimedFact>, bool),
    /// The non-fact entries.
    Entries(Vec<EntryRow>),
    /// Everything asked for was read.
    End,
}

/// What a reading of a file takes.
pub(super) trait Take {
    /// Whether to read the commit-time rows.
    fn batches(&self) -> bool;
    /// Whether to read rows of `series` with `t` in `lo..=hi`, of a chunk flagged set aside or not.
    fn rows(&self, series: u32, lo: i64, hi: i64, flagged: bool) -> bool;
    /// Whether to read the entries.
    fn entries(&self) -> bool;
}

/// A compacted file being read.
pub(super) struct FileSource {
    pub(super) input: MergeInput,
    budget: Budget,
    src: Src,
    file: Option<Box<CompactedFile<Src>>>,
    /// Commit-time blocks handed out, then index blocks read.
    times: usize,
    index: usize,
    indexed: bool,
    order: Vec<IndexEntry>,
    at: (usize, usize),
    dir: Option<Box<Directory>>,
    entries: bool,
    /// Commit-time rows the open file keeps once read.
    pub(super) table: u64,
}

impl FileSource {
    pub(super) fn open(input: &RunInput<'_>, f: MergeInput) -> Result<Self, RunError> {
        let budget = Budget::default();
        let path = final_path(input.dir, f.generation, f.file_id);
        let src = Src::over(input.fs.open(&path, OpenMode::Read)?.into(), &budget)?;
        Ok(Self {
            input: f,
            budget,
            src,
            file: None,
            times: 0,
            index: 0,
            indexed: false,
            order: Vec::new(),
            at: (0, 0),
            dir: None,
            entries: false,
            table: 0,
        })
    }

    pub(super) fn stall(&self, cause: Cause) -> RunError {
        RunError::Stalled(Stall {
            generation: self.input.generation,
            file_id: self.input.file_id,
            cause,
        })
    }

    /// The open file.
    pub(super) fn file(&self) -> &CompactedFile<Src> {
        self.file.as_ref().expect("opened")
    }

    /// The index entries it reads rows of.
    pub(super) fn order(&self) -> &[IndexEntry] {
        &self.order
    }

    /// Bytes it holds: its windows, its index, the commit-time rows read and a decoded block.
    pub(super) fn held(&self) -> u64 {
        self.src.held()
            + (self.order.capacity() * std::mem::size_of::<IndexEntry>()) as u64
            + self.table * std::mem::size_of::<Batch>() as u64
            + 2 * PIECE as u64
    }

    /// Whether the next step issues a device read of this many bytes.
    pub(super) fn reading(&self) -> Option<u64> {
        self.budget.wanted()
    }

    pub(super) fn step(
        &mut self,
        input: &RunInput<'_>,
        period: (i64, i64),
        take: &dyn Take,
    ) -> Result<FileEvent, RunError> {
        self.budget.begin();
        match self.step_once(input, period, take) {
            Ok(e) => {
                self.src.settle();
                Ok(e)
            }
            Err(Refused::File(FileError::Io(e))) => match e.kind() {
                std::io::ErrorKind::WouldBlock => Ok(FileEvent::Pending),
                // An offset past the file's end, not a failed device.
                std::io::ErrorKind::UnexpectedEof => Err(self.stall(Cause::Unknown)),
                _ => Err(e.into()),
            },
            Err(_) => Err(self.stall(Cause::Unknown)),
        }
    }

    /// A step that reads before it changes anything, so that one stopped by `WouldBlock` is taken again.
    fn step_once(
        &mut self,
        input: &RunInput<'_>,
        period: (i64, i64),
        take: &dyn Take,
    ) -> Result<FileEvent, Refused> {
        let Some(file) = &self.file else {
            let id = Identity {
                store_id: input.store_id,
                generation: self.input.generation,
                file_id: self.input.file_id,
            };
            let file = CompactedFile::open(self.src.clone(), &id, None)?;
            let d = file.description();
            let inside = d.period_start >= period.0
                && d.period_start.saturating_add(d.period_len) <= period.0.saturating_add(period.1);
            if file.ignored() != Ignored(0) || !inside {
                return Err(Refused::Unfit);
            }
            self.file = Some(Box::new(file));
            return Ok(FileEvent::Opened);
        };
        if take.batches() && self.times < file.times_directory().len() {
            let rows = file.times_block(self.times)?.to_vec();
            self.table += rows.len() as u64;
            self.times += 1;
            return Ok(FileEvent::Batches(rows));
        }
        if self.index < file.root().len() {
            let block = file.index_block(self.index)?;
            self.order.extend(
                block
                    .into_iter()
                    .filter(|e| take.rows(e.series_id, e.min_t, e.max_t, e.set_aside())),
            );
            self.index += 1;
            return Ok(FileEvent::Pending);
        }
        if !self.indexed {
            self.order.sort_unstable_by_key(|e| e.chunk_offset);
            self.indexed = true;
            return Ok(FileEvent::Indexed);
        }
        if let Some(e) = self.order.get(self.at.0).copied() {
            let Some(d) = &self.dir else {
                self.dir = Some(Box::new(file.directory(&e)?));
                return Ok(FileEvent::Pending);
            };
            let next = d
                .blocks
                .iter()
                .enumerate()
                .skip(self.at.1)
                .find(|(_, b)| take.rows(e.series_id, b.first_t, b.last_t, e.set_aside()));
            let Some((i, _)) = next else {
                self.at = (self.at.0 + 1, 0);
                self.dir = None;
                return Ok(FileEvent::Pending);
            };
            let rows = file.read_block(&e, d, i)?;
            self.at.1 = i + 1;
            return Ok(FileEvent::Rows(rows, e.set_aside()));
        }
        if !self.entries {
            let rows = if take.entries() {
                file.entries()?
            } else {
                Vec::new()
            };
            self.entries = true;
            return Ok(FileEvent::Entries(rows));
        }
        // An element met in a block this binary does not know would be dropped by the rewrite (Q-809).
        if file.ignored() != Ignored(0) {
            return Err(Refused::Unfit);
        }
        Ok(FileEvent::End)
    }
}

/// Why a step of a file ended the merge.
enum Refused {
    File(FileError),
    /// Outside the merge's period, or holding an element this binary does not know.
    Unfit,
}

impl From<FileError> for Refused {
    fn from(e: FileError) -> Self {
        Refused::File(e)
    }
}
