//! Compacted files as a source (chunk design 5.1 C2b): the positions at or below C(g) of a pass, from the files live at
//! the view's cut. Files are picked by period, `t` and position range; then chunks by the index, blocks by their
//! directory records, each read with the file reader's checks (`format-compacted.md` B.1). A file that fails a check
//! is marked damaged (C2b2) and every read over it is an error naming it, never fewer rows (V-4).

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use kvik_chunk::file::{
    CompactedFile, Fact, FileElement, FileError, Identity, IndexEntry, ReadAt, TimedFact,
};
use kvik_files::desc::FileClass;
use kvik_log::facts::{FactFlags, FactRow, Quality, Value, ValueType, flag};
use kvik_log::fs::{Fs, FsFile, OpenMode};
use kvik_log::writer::Position as LogPos;

use super::chunks::{Chunks, LiveFile, linear};
use super::merge;
use super::source::{Pass, Read, Source};
use crate::durable::compact::{final_path, layout};
use crate::durable::index::Stored;
use crate::durable::loss::Latch;
use crate::error::QueryError;

/// The event times asked of one series: its id, the first and the last.
pub(crate) type Span = (u32, i64, i64);

/// From this many spans on a file's index is read once, whole, rather than a block for each.
const WHOLE_INDEX: usize = 64;

/// See the module documentation. `blocks` counts the data blocks it decoded.
pub(crate) struct ChunkSource<'a> {
    pub(crate) fs: &'a dyn Fs,
    pub(crate) dir: &'a Path,
    pub(crate) store_id: [u8; 16],
    pub(crate) chunks: &'a Chunks,
    /// Revision files are read too.
    pub(crate) history: bool,
    pub(crate) latch: &'a Latch,
    pub(crate) blocks: u64,
    /// Blocks a pass decoded that reach past its time range, for the next part to take (Q-4052).
    pub(crate) carried: &'a Carried,
}

/// A decoded block's place: generation, `file_id`, series, index entry and block.
type BlockKey = (u32, u64, u32, usize, usize);

/// Decoded blocks kept between the parts of a read; at most [`CARRIED`], held beside the grant like the one block a
/// pass decodes.
#[derive(Debug, Default)]
pub(crate) struct Carried(std::sync::Mutex<std::collections::HashMap<BlockKey, Vec<TimedFact>>>);

const CARRIED: usize = 256;

impl Carried {
    fn take(&self, k: &BlockKey) -> Option<Vec<TimedFact>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(k)
    }

    fn keep(&self, k: BlockKey, facts: Vec<TimedFact>) {
        let mut m = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if m.len() >= CARRIED {
            m.clear();
        }
        m.insert(k, facts);
    }
}

impl std::fmt::Debug for ChunkSource<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChunkSource")
            .field("epoch", &self.chunks.epoch())
            .field("blocks", &self.blocks)
            .finish_non_exhaustive()
    }
}

struct At(Box<dyn FsFile>, u64);

impl ReadAt for At {
    fn len(&self) -> u64 {
        self.1
    }

    fn read_at(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        kvik_log::fs::read_exact(&*self.0, offset, len as u64)
    }
}

/// Why a file could not be read: damage, which marks it; a version refusal or a failed file operation, which do not.
enum Fail {
    Damaged(String),
    Unsupported(FileError),
    Io(io::Error),
    /// Absent under a manifest that moved since the view's witness: retired in order (RC-9).
    Moved,
}

impl From<FileError> for Fail {
    fn from(e: FileError) -> Self {
        match e {
            // A short file is damage; any other failed read may pass and must not mark a healthy file.
            FileError::Io(e) if e.kind() != io::ErrorKind::UnexpectedEof => Fail::Io(e),
            // A version refusal is never damage (`format-compacted.md` B.1, Q-7060).
            e @ FileError::Unsupported { .. } => Fail::Unsupported(e),
            e => Fail::Damaged(e.to_string()),
        }
    }
}

fn lp((generation, sequence): (u32, u64)) -> LogPos {
    LogPos {
        generation,
        sequence,
    }
}

/// A compacted file's fact as the log holds it: the inverse of `compact::chunk_fact`.
fn log_row(f: &Fact) -> Result<FactRow, &'static str> {
    let vt = ValueType::from_code(f.value_type).ok_or("value type")?;
    let quality = match f.quality {
        0 => Quality::Good,
        1 => Quality::Estimated,
        2 => Quality::Suspect,
        3 => Quality::Bad,
        _ => return Err("quality"),
    };
    let b = |bit: u16| f.flags & bit != 0;
    let value = if b(flag::NO_VALUE) {
        Value::Absent {
            value_type: vt,
            scale: f.scale,
        }
    } else {
        match vt {
            ValueType::F64 => Value::F64(f.value),
            ValueType::Decimal => Value::Decimal {
                units: f.value as i64,
                scale: f.scale,
            },
            ValueType::State => Value::State(u16::try_from(f.value).map_err(|_| "state")?),
            ValueType::Bool => Value::Bool(f.value != 0),
            ValueType::Text => Value::Text(String::from_utf8(f.text.clone()).map_err(|_| "text")?),
        }
    };
    Ok(FactRow {
        series_id: f.series_id,
        t: f.t,
        quality,
        flags: FactFlags {
            future: b(flag::FUTURE),
            late: b(flag::LATE),
            revise: b(flag::REVISE),
            host_time: b(flag::HOST_TIME),
            unsynced_clock: b(flag::UNSYNCED_CLOCK),
            rounded: b(flag::ROUNDED),
        },
        value,
        changed_at: b(flag::HAS_CHANGED_AT).then_some(f.changed_at),
    })
}

pub(crate) fn row_bytes(r: &FactRow) -> u64 {
    std::mem::size_of::<Stored>() as u64
        + match &r.value {
            Value::Text(t) => t.len() as u64,
            _ => 0,
        }
}

impl ChunkSource<'_> {
    fn path(&self, f: &LiveFile) -> PathBuf {
        final_path(self.dir, f.generation, f.file_id)
    }

    /// Whether `f` may hold a row of `spans` at or below C(g), above `above` and at or below `upto`.
    fn picks(&self, f: &LiveFile, spans: &[Span], (above, upto): (Option<LogPos>, LogPos)) -> bool {
        let class =
            f.class == FileClass::Current || (self.history && f.class == FileClass::Revision);
        let l = &f.layout;
        let end = l.period_start.saturating_add(l.period_len);
        let (first, last) = (linear(f.range.0), linear(f.range.1));
        let positions = above.is_none_or(|a| last > linear(a)) && first <= linear(upto);
        class
            && positions
            && l.fact_count > 0
            && self.chunks.compacted(f.range.0)
            && spans
                .iter()
                .any(|&(_, from, to)| l.period_start <= to && end > from)
    }

    /// Why a live file is absent: retired when the manifest moved since the view's witness, damage when it did not,
    /// and the check's own failure is an I/O error that marks nothing (RC-9).
    fn absent(&self) -> Fail {
        let Some(w) = self.chunks.witness() else {
            return Fail::Damaged("missing".into());
        };
        match kvik_log::reader::manifest_moved(
            self.fs,
            &self.dir.join(kvik_log::store::MANIFEST),
            w,
        ) {
            Ok(true) => Fail::Moved,
            Ok(false) => Fail::Damaged("missing".into()),
            Err(e) => Fail::Io(e),
        }
    }

    /// `read` on live file `f`, opened and checked against its publish record; damage marks the file (C2b2).
    fn with_file<T>(
        &mut self,
        f: &LiveFile,
        read: impl FnOnce(&mut Self, &CompactedFile<At>) -> Result<T, Fail>,
    ) -> Result<T, QueryError> {
        let key = (f.generation, f.file_id);
        if self.latch.damage(key).is_some() {
            return Err(QueryError::Corrupt { file: self.path(f) });
        }
        // Before the open: a repair after it must not be marked by what the old file held (Q-11994).
        let repairs = self.latch.repairs(key);
        let got = self.open_file(f).and_then(|cf| read(self, &cf));
        got.map_err(|e| match e {
            Fail::Damaged(why) => {
                self.latch.mark_damaged_at(key, repairs, why);
                QueryError::Corrupt { file: self.path(f) }
            }
            Fail::Unsupported(e) => {
                self.latch.mark_unsupported(key);
                unsupported(self.path(f), &e)
            }
            Fail::Io(source) => QueryError::Io {
                path: self.path(f),
                source,
            },
            Fail::Moved => QueryError::CutExpired,
        })
    }

    fn open_file(&self, f: &LiveFile) -> Result<CompactedFile<At>, Fail> {
        let file = self
            .fs
            .open(&self.path(f), OpenMode::Read)
            .map_err(|e| match e.kind() {
                io::ErrorKind::NotFound => self.absent(),
                _ => Fail::Io(e),
            })?;
        let len = file.len().map_err(Fail::Io)?;
        let id = Identity {
            store_id: self.store_id,
            generation: f.generation,
            file_id: f.file_id,
        };
        let cf = CompactedFile::open(At(file, len), &id, None)?;
        if layout(&cf.layout()) != f.layout {
            return Err(Fail::Damaged(
                "its layout differs from its publish record".into(),
            ));
        }
        Ok(cf)
    }

    /// The rows of `spans` in `f`, appended to `runs` while `held` stays within `budget`; `Ok(false)` once it would not.
    #[allow(clippy::too_many_arguments)]
    fn read_file(
        &mut self,
        f: &LiveFile,
        cf: &CompactedFile<At>,
        spans: &[Span],
        (above, upto): (Option<LogPos>, LogPos),
        budget: u64,
        runs: &mut Vec<Vec<Stored>>,
        held: &mut u64,
    ) -> Result<bool, Fail> {
        let (above, upto) = (above.map(linear), linear(upto));
        let wanted = |p: LogPos| {
            above.is_none_or(|a| linear(p) > a) && linear(p) <= upto && self.chunks.compacted(p)
        };
        let index = match spans.len() {
            n if n >= WHOLE_INDEX => Some(cf.index()?),
            _ => None,
        };
        for &(series, from, to) in spans {
            let own;
            let entries = match &index {
                Some(i) => {
                    let start = i.partition_point(|e| e.series_id < series);
                    let len = i[start..].partition_point(|e| e.series_id == series);
                    &i[start..start + len]
                }
                None => {
                    own = cf.series(series)?;
                    &own[..]
                }
            };
            for (j, e) in entries.iter().enumerate() {
                if e.set_aside()
                    || e.max_t < from
                    || e.min_t > to
                    || above.is_some_and(|a| linear(lp(e.last)) <= a)
                    || linear(lp(e.first)) > upto
                {
                    continue;
                }
                let d = cf.directory(e)?;
                let mut rows = Vec::new();
                for (i, b) in d.blocks.iter().enumerate() {
                    if b.last_t < from || b.first_t > to {
                        continue;
                    }
                    let key = (f.generation, f.file_id, series, j, i);
                    // One decoded block is held beside the grant's rows: bounded by the file format's block size.
                    let facts = match self.carried.take(&key) {
                        Some(facts) => facts,
                        None => {
                            self.blocks += 1;
                            cf.read_block(e, &d, i)?
                        }
                    };
                    for tf in &facts {
                        let p = lp(tf.fact.position);
                        if tf.fact.t < from || tf.fact.t > to || !wanted(p) {
                            continue;
                        }
                        let row = log_row(&tf.fact)
                            .map_err(|w| Fail::Damaged(format!("a fact's {w}")))?;
                        *held += row_bytes(&row);
                        if *held > budget {
                            return Ok(false);
                        }
                        rows.push(Stored {
                            position: p,
                            received_at: tf.received_at,
                            row,
                        });
                    }
                    if b.first_t < from || b.last_t > to {
                        self.carried.keep(key, facts);
                    }
                }
                if !rows.is_empty() {
                    runs.push(rows);
                }
            }
        }
        Ok(true)
    }

    /// The rows of `spans` above `above` and at or below `upto`, each file opened once.
    pub(crate) fn read_spans(
        &mut self,
        spans: &[Span],
        above: Option<LogPos>,
        upto: LogPos,
        budget: u64,
    ) -> Result<Read, QueryError> {
        self.read_files(spans, (above, upto), budget, false)
    }

    /// [`Self::read_spans`] without a budget, which goes on past a file it cannot read, so that each damaged one is
    /// marked; the error is the first's (Q-11334).
    pub(crate) fn read_every_file(
        &mut self,
        spans: &[Span],
        above: Option<LogPos>,
        upto: LogPos,
    ) -> Result<Read, QueryError> {
        self.read_files(spans, (above, upto), u64::MAX, true)
    }

    fn read_files(
        &mut self,
        spans: &[Span],
        within: (Option<LogPos>, LogPos),
        budget: u64,
        past_errors: bool,
    ) -> Result<Read, QueryError> {
        let mut rows = Vec::new();
        let mut held = 0u64;
        let mut failed = None;
        let files: Vec<LiveFile> = self
            .chunks
            .files()
            .iter()
            .filter(|f| self.picks(f, spans, within))
            .cloned()
            .collect();
        for f in &files {
            let read = self.with_file(f, |s, cf| {
                s.read_file(f, cf, spans, within, budget, &mut rows, &mut held)
            });
            match read {
                Ok(true) => {}
                Ok(false) => return Ok(Read::TooMany),
                Err(e) if past_errors => {
                    failed.get_or_insert(e);
                }
                Err(e) => return Err(e),
            }
            if failed.is_some() {
                (rows, held) = (Vec::new(), 0);
            }
        }
        if let Some(e) = failed {
            return Err(e);
        }
        let held: u64 = rows.iter().map(super::cache::held).sum();
        let room = budget.saturating_sub(held);
        for run in &mut rows {
            merge::sort(run, room);
        }
        Ok(Read::Rows(merge::runs(rows)))
    }

    /// The greatest `t` of each series among the chunks of `f` whose first and last position `meets` takes, from its
    /// index alone.
    pub(crate) fn newest(
        &mut self,
        f: &LiveFile,
        meets: impl Fn(LogPos, LogPos) -> bool,
    ) -> Result<BTreeMap<u32, i64>, QueryError> {
        self.with_file(f, |_, cf| {
            let mut out = BTreeMap::new();
            let mut index = cf.index()?;
            index.retain(|e| !e.set_aside() && meets(lp(e.first), lp(e.last)));
            raise(&mut out, index);
            Ok(out)
        })
    }
}

impl Source for ChunkSource<'_> {
    fn read(&mut self, pass: &Pass<'_>, budget: u64, _expect: u64) -> Result<Read, QueryError> {
        let spans: Vec<Span> = pass
            .series
            .iter()
            .map(|id| (*id, pass.from, pass.to))
            .collect();
        self.read_spans(&spans, pass.above, pass.upto, budget)
    }
}

/// A failure to read compacted file `file` at a start: a version refusal as such, anything else as `Io`.
pub(crate) fn open_error(dir: &Path, file: PathBuf, e: &FileError) -> crate::error::OpenError {
    if let FileError::Unsupported { .. } = e
        && let QueryError::UnsupportedFormat {
            file,
            found,
            supported,
            offset,
            detail,
        } = unsupported(file, e)
    {
        return crate::error::OpenError::UnsupportedFormat {
            file,
            found,
            supported,
            offset,
            detail,
        };
    }
    crate::error::OpenError::Io {
        path: dir.to_path_buf(),
        source: std::io::Error::other(format!(
            "a compacted file could not be read at the start: {e}"
        )),
    }
}

/// A compacted file's version refusal as the log's, where the log has the element (`format_major`, an entries
/// block's element); the reader reports only those (Q-7465).
pub(crate) fn log_refusal(e: &FileError) -> Option<kvik_log::FormatError> {
    let FileError::Unsupported { offset, element } = e else {
        return None;
    };
    let element = match element {
        FileElement::FormatMajor(v) => kvik_log::Element::FormatMajor(*v),
        FileElement::Entries(e) => *e,
        _ => return None,
    };
    Some(kvik_log::FormatError::Unsupported {
        offset: *offset,
        element,
    })
}

fn unsupported(file: PathBuf, e: &FileError) -> QueryError {
    let FileError::Unsupported { offset, element } = e else {
        unreachable!("only a version refusal is Fail::Unsupported")
    };
    let supported = u32::from(kvik_log::FORMAT_MAJOR);
    QueryError::UnsupportedFormat {
        file,
        found: match element {
            FileElement::FormatMajor(v) => u32::from(*v),
            _ => supported,
        },
        supported,
        offset: Some(*offset),
        detail: log_refusal(e).map_or_else(
            || format!("{} ({e})", kvik_log::NEWER_VERSION),
            |refusal| refusal.to_string(),
        ),
    }
}

/// B.1 rule 2 (provisional under Q-810): the description's `run_id` and `run_count` equal the publish record's layout;
/// a run that disagrees is refused, not skipped as damage.
fn run_agrees<S: ReadAt>(cf: &CompactedFile<S>, f: &LiveFile) -> Result<(), FileError> {
    let d = cf.layout();
    if (d.run_id, d.run_count) != (f.layout.run_id, f.layout.run_count) {
        return Err(FileError::Layout("run"));
    }
    Ok(())
}

/// The last compacted position at or below `upto` whose batch was committed at or before `at`, from the commit-times
/// blocks of every live file of `chunks` (`spec.md` §2.3 As-of time over a released prefix, Q-8044).
pub(crate) fn last_committed(
    fs: &dyn Fs,
    dir: &Path,
    store_id: [u8; 16],
    chunks: &Chunks,
    at: i64,
    upto: LogPos,
) -> Result<Option<LogPos>, FileError> {
    let mut out: Option<LogPos> = None;
    for f in chunks.files() {
        let file = fs.open(&final_path(dir, f.generation, f.file_id), OpenMode::Read)?;
        let len = file.len()?;
        let id = Identity {
            store_id,
            generation: f.generation,
            file_id: f.file_id,
        };
        for b in CompactedFile::open(At(file, len), &id, None)?.batches()? {
            let p = lp((b.generation, b.last_sequence));
            if b.commit_time <= at && p <= upto && chunks.compacted(p) && out.is_none_or(|o| p > o)
            {
                out = Some(p);
            }
        }
    }
    Ok(out)
}

type Opened = Result<CompactedFile<At>, FileError>;

/// Live file `f` opened: its path, and the file or why it is unreadable; fails when the file cannot be opened.
fn open_live(
    fs: &dyn Fs,
    dir: &Path,
    store_id: [u8; 16],
    f: &LiveFile,
) -> Result<(PathBuf, Opened), (PathBuf, FileError)> {
    let path = final_path(dir, f.generation, f.file_id);
    let file = fs
        .open(&path, OpenMode::Read)
        .map_err(|e| (path.clone(), FileError::Io(e)))?;
    let len = file.len().map_err(|e| (path.clone(), FileError::Io(e)))?;
    let id = Identity {
        store_id,
        generation: f.generation,
        file_id: f.file_id,
    };
    Ok((path, CompactedFile::open(At(file, len), &id, None)))
}

/// The file at `path` as a compacted file is read from it.
pub(crate) fn source_at(fs: &dyn Fs, path: &Path) -> Result<impl ReadAt, FileError> {
    let file = fs.open(path, OpenMode::Read)?;
    let len = file.len()?;
    Ok(At(file, len))
}

/// The greatest `t` of each series of the compacted file `id`, listed or not, from its index.
pub(crate) fn newest_of(src: impl ReadAt, id: &Identity) -> Result<BTreeMap<u32, i64>, FileError> {
    let mut out = BTreeMap::new();
    raise(&mut out, CompactedFile::open(src, id, None)?.index()?);
    Ok(out)
}

fn raise(newest: &mut BTreeMap<u32, i64>, index: Vec<IndexEntry>) {
    for e in index {
        let t = newest.entry(e.series_id).or_insert(e.max_t);
        *t = (*t).max(e.max_t);
    }
}

/// The least and greatest `t` of each series of `wanted` the index of compacted file `file_id` lists; `None` where the
/// file or its index cannot be read.
pub(crate) fn times_in(
    fs: &dyn Fs,
    dir: &Path,
    store_id: [u8; 16],
    (generation, file_id): (u32, u64),
    wanted: impl Fn(u32) -> bool,
) -> Option<BTreeMap<u32, (i64, i64)>> {
    let file = fs
        .open(&final_path(dir, generation, file_id), OpenMode::Read)
        .ok()?;
    let len = file.len().ok()?;
    let id = Identity {
        store_id,
        generation,
        file_id,
    };
    let index = CompactedFile::open(At(file, len), &id, None).and_then(|f| f.index());
    let mut out = BTreeMap::new();
    for e in index.ok()?.iter().filter(|e| wanted(e.series_id)) {
        let (a, z) = out.entry(e.series_id).or_insert((e.min_t, e.max_t));
        (*a, *z) = ((*a).min(e.min_t), (*z).max(e.max_t));
    }
    Some(out)
}

pub(crate) type EntryRow = (kvik_log::writer::Position, i64, kvik_log::entries::Entry);

/// The registry entries of every live compacted file of `chunks`, as `(position, received_at, entry)`.
pub(crate) fn entry_rows(
    fs: &dyn Fs,
    dir: &Path,
    store_id: [u8; 16],
    chunks: &Chunks,
) -> Result<EntryRows, (PathBuf, FileError)> {
    let mut out = Vec::new();
    let mut skipped = Vec::new();
    for f in chunks.files() {
        let (path, cf) = open_live(fs, dir, store_id, f)?;
        let cf = match cf {
            Ok(cf) => cf,
            Err(e) if damaged(&e) => {
                skipped.push(((f.generation, f.file_id), f.range.1, e.to_string()));
                continue;
            }
            Err(e) => return Err((path, e)),
        };
        run_agrees(&cf, f).map_err(|e| (path.clone(), e))?;
        let entries = match cf.entries() {
            Ok(e) => e,
            Err(e) if damaged(&e) => {
                skipped.push(((f.generation, f.file_id), f.range.1, e.to_string()));
                continue;
            }
            Err(e) => return Err((path, e)),
        };
        for r in entries {
            out.push((
                kvik_log::writer::Position {
                    generation: r.position.0,
                    sequence: r.position.1,
                },
                r.received_at,
                r.entry,
            ));
        }
    }
    Ok((out, skipped))
}

/// The chunks of a series that hold a position below a bound, by their index entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SeriesBelow {
    /// Bounds on `t`: a chunk that reaches past the bound counts whole.
    pub(crate) min_t: i64,
    pub(crate) max_t: i64,
    /// The greatest position, and the bounds on `t` of the chunk that holds it.
    pub(crate) last: LogPos,
    pub(crate) last_t: (i64, i64),
}

/// What the indexes of the readable live files say of each series.
#[derive(Debug)]
pub(crate) struct Compacted {
    /// The live files the rest was read from.
    pub(crate) chunks: Chunks,
    /// The greatest `t` (Q-11597).
    pub(crate) latest: BTreeMap<u32, i64>,
    /// The part below the bound asked for.
    pub(crate) below: BTreeMap<u32, SeriesBelow>,
    /// A file with positions below the bound is damaged and was passed over.
    pub(crate) damaged_below: bool,
}

/// Per series, the greatest `t` and the part below a position.
type BySeries = (BTreeMap<u32, i64>, BTreeMap<u32, SeriesBelow>);

/// The greatest `t` and the part at positions below `bound` of each series over the live files of `chunks`, from their
/// indexes; `unread` decides over each file that cannot be read.
pub(crate) fn latest_by_series(
    fs: &dyn Fs,
    dir: &Path,
    store_id: [u8; 16],
    chunks: &Chunks,
    bound: LogPos,
    mut unread: impl FnMut(&LiveFile, &FileError) -> bool,
) -> Result<BySeries, (PathBuf, FileError)> {
    let (mut latest, mut below) = (BTreeMap::new(), BTreeMap::new());
    for f in chunks.files() {
        let (path, cf) = open_live(fs, dir, store_id, f).unwrap_or_else(|(path, e)| (path, Err(e)));
        let index = match cf.and_then(|cf| cf.index()) {
            Ok(i) => i,
            Err(e) if unread(f, &e) => continue,
            Err(e) => return Err((path, e)),
        };
        for e in index {
            let t = latest.entry(e.series_id).or_insert(e.max_t);
            *t = (*t).max(e.max_t);
            if e.set_aside() || lp(e.first) >= bound {
                continue;
            }
            let last = lp(e.last);
            let b = below.entry(e.series_id).or_insert(SeriesBelow {
                min_t: e.min_t,
                max_t: e.max_t,
                last,
                last_t: (e.min_t, e.max_t),
            });
            b.min_t = b.min_t.min(e.min_t);
            b.max_t = b.max_t.max(e.max_t);
            if last > b.last {
                (b.last, b.last_t) = (last, (e.min_t, e.max_t));
            }
        }
    }
    Ok((latest, below))
}

/// A chunk's last position and its bounds on `t`.
pub(crate) type Part = (LogPos, (i64, i64));

/// The parts of `series` in the live files of `chunks` that begin at or below `through`; an unreadable file fails them all.
pub(crate) fn parts_of(
    fs: &dyn Fs,
    dir: &Path,
    store_id: [u8; 16],
    chunks: &Chunks,
    series: u32,
    through: LogPos,
) -> Result<Vec<Part>, FileError> {
    let mut out = Vec::new();
    for f in chunks.files().iter().filter(|f| f.range.0 <= through) {
        let (_, cf) = open_live(fs, dir, store_id, f).map_err(|(_, e)| e)?;
        let index = cf?.index()?;
        out.extend(
            index
                .into_iter()
                .filter(|e| e.series_id == series && !e.set_aside() && lp(e.first) <= through)
                .map(|e| (lp(e.last), (e.min_t, e.max_t))),
        );
    }
    Ok(out)
}

/// The registry entries of the readable live files, and each damaged file skipped with its last position and error.
pub(crate) type EntryRows = (Vec<EntryRow>, Vec<((u32, u64), LogPos, String)>);

/// The first live compacted file of `chunks` naming a series that `defined` does not hold, with that series
/// (chunk track design §6.2 C3c1: the registry is checked against the compacted files' entries).
pub(crate) fn undefined_series(
    fs: &dyn Fs,
    dir: &Path,
    store_id: [u8; 16],
    chunks: &Chunks,
    defined: impl Fn(u32) -> bool,
) -> Result<Option<(PathBuf, u32)>, (PathBuf, FileError)> {
    for f in chunks.files() {
        let (path, cf) = open_live(fs, dir, store_id, f)?;
        let cf = match cf {
            Ok(cf) => cf,
            Err(e) if damaged(&e) => continue,
            Err(e) => return Err((path, e)),
        };
        run_agrees(&cf, f).map_err(|e| (path.clone(), e))?;
        let index = match cf.index() {
            Ok(i) => i,
            Err(e) if damaged(&e) => continue,
            Err(e) => return Err((path, e)),
        };
        if let Some(e) = index.into_iter().find(|e| !defined(e.series_id)) {
            return Ok(Some((path, e.series_id)));
        }
    }
    Ok(None)
}

/// Damage, not an io error or a version refusal: a start skips such a file and its health names it (Q-7750).
pub(crate) fn damaged(e: &FileError) -> bool {
    match e {
        FileError::Invalid { .. } | FileError::Layout(_) => true,
        FileError::Io(e) => e.kind() == io::ErrorKind::UnexpectedEof,
        _ => false,
    }
}

#[cfg(test)]
mod accounting;
#[cfg(test)]
mod cost;
#[cfg(test)]
mod release_cost;
#[cfg(test)]
mod release_start_time;
#[cfg(test)]
mod split;
#[cfg(test)]
pub(crate) mod tail;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod witness;
