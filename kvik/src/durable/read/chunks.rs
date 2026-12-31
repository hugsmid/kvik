//! The catalogue at a reader's cut (chunk design 5.1 C2a): the compacted files live at the cut's epoch, their layouts
//! and C(g). A catalogue that cannot be judged gives C(g) = origin, so the reader reads the log alone, which is whole
//! while nothing is released (Q-4040); one that cannot be read is the caller's to judge (RC-6).

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;
use std::sync::Arc;

use kvik_files::catalogue::{Catalogue, FileEntry, LostFile};
use kvik_files::compaction::{Judgement, compacted_through, judge};
use kvik_files::desc::{FileClass, FileRef, kind};
use kvik_files::layout::CompactedLayout;
use kvik_log::fs::{FileIdentity, Fs, FsFile, OpenMode};
use kvik_log::manifest::RecordPosition;
use kvik_log::reader::ManifestWitness;
use kvik_log::store::MANIFEST;
use kvik_log::writer::Position as LogPos;

use super::pmap::PMap;
use crate::durable::manifest::segment_findings;

mod held;
mod live;

pub(crate) use held::HeldChunks;
pub(crate) use live::LiveFiles;

/// A compacted file live at the cut.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LiveFile {
    pub(crate) generation: u32,
    pub(crate) file_id: u64,
    pub(crate) class: FileClass,
    /// The least and greatest position it holds.
    pub(crate) range: (LogPos, LogPos),
    pub(crate) layout: CompactedLayout,
}

/// See the module documentation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Chunks {
    epoch: u64,
    through: BTreeMap<u32, u64>,
    files: LiveFiles,
    /// Log segments whose every position is at or below C(g) of their generation: `file_id` to generation (Q-10447).
    below: PMap<u64, u32>,
    /// Ranges the live files may not hold whole (Q-11330): log segments a run left positions out of (compaction
    /// C-1) and compacted files recorded lost.
    withheld: Arc<[(LogPos, LogPos)]>,
    /// Ranges of the compacted files recorded lost and listed again since, retired or not (Q-13257).
    back: Arc<[(LogPos, LogPos)]>,
    /// The ranges of log segments with an uncleared finding of damage, each with the wall time of its record.
    findings: Arc<[((LogPos, LogPos), i64)]>,
    /// The manifest it was read under, when read by [`Chunks::at_cut`] (RC-9).
    witness: Option<ManifestWitness>,
}

fn pos((generation, sequence): (u32, u64)) -> LogPos {
    LogPos {
        generation,
        sequence,
    }
}

/// A position as one number, generation then sequence.
pub(crate) fn linear(p: LogPos) -> u128 {
    (u128::from(p.generation) << 64) | u128::from(p.sequence)
}

fn unlinear(n: u128) -> LogPos {
    LogPos {
        generation: u32::try_from(n >> 64).expect("from a position"),
        sequence: n as u64,
    }
}

/// The recorded losses a rebuild in place cut off the ends of a segment's described range: a file that took the
/// segments on both sides spans them and holds none of their positions (Q-13071).
fn cut_off(c: &Catalogue) -> impl Iterator<Item = (RecordPosition, RecordPosition)> + '_ {
    c.losses().flat_map(move |l| {
        let ends = l.log_spans.iter().filter_map(move |s| {
            let r = l.log.as_ref()?;
            let f = c.file(FileRef {
                kind: kind::LOG_SEGMENT,
                file_id: s.0,
            })?;
            let (a, b) = f.description.range.filter(|_| f.restatement > 0)?;
            let below = a.1.checked_sub(1).map(|s| (r.first, r.last.min((a.0, s))));
            let above = b.1.checked_add(1).map(|s| (r.first.max((b.0, s)), r.last));
            Some([below, above].into_iter().flatten())
        });
        ends.flatten().filter(|(a, z)| a <= z)
    })
}

impl Chunks {
    /// No compacted file: every position is the log's.
    pub(crate) fn origin(epoch: u64) -> Self {
        Chunks {
            epoch,
            ..Self::default()
        }
    }

    /// The view of `c`, a catalogue replayed to `epoch` and no further; a live compacted file without a layout or
    /// range while C(g) covers it is [`Unreadable`], not a dropped file (reader-cuts design 3.1, Q-7440).
    pub(crate) fn of(c: &Catalogue, epoch: u64) -> Result<Self, Unreadable> {
        let holds = matches!(judge(c), Judgement::Holds);
        Self::of_judged(c, epoch, holds.then(|| compacted_through(c)))
    }

    /// [`Self::of`], given C(g), or `None` where the rule for compacted files is not shown to hold.
    fn of_judged(
        c: &Catalogue,
        epoch: u64,
        through: Option<BTreeMap<u32, u64>>,
    ) -> Result<Self, Unreadable> {
        let Some(through) = through else {
            return Ok(Chunks {
                findings: segment_findings(c).into(),
                ..Self::origin(epoch)
            });
        };
        // A live file a file-scoped loss names reads as retired, for every user.
        let lost: BTreeSet<FileRef> = c.lost_files().map(|l| l.file).collect();
        let described = c
            .at_epoch(epoch)
            .into_iter()
            .filter(|e| e.description.kind == kind::COMPACTED)
            .filter(|e| !lost.contains(&e.description.file_ref()))
            .map(|e| described(c, e));
        let below = c
            .files()
            .filter(|e| e.description.kind == kind::LOG_SEGMENT)
            .filter(|e| {
                e.description.range.is_some_and(|((g, _), (g2, b))| {
                    g == g2 && through.get(&g).is_some_and(|&t| b <= t)
                })
            })
            .map(|e| (e.description.file_id, e.description.generation));
        Ok(Chunks {
            epoch,
            files: LiveFiles::from_sorted(live_files(described, &through)?),
            below: PMap::from_sorted(below),
            through,
            withheld: withheld_of(c),
            back: back_of(c),
            findings: segment_findings(c).into(),
            witness: None,
        })
    }

    /// The view at `epoch` of the manifest in `dir`, an absent one the origin; one that exists and cannot be read,
    /// parsed or replayed is an error (Q-4441).
    pub(crate) fn try_read(
        fs: &dyn Fs,
        dir: &Path,
        store_id: &[u8; 16],
        epoch: u64,
    ) -> Result<Self, Unreadable> {
        let bytes = match read_manifest(fs, dir) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::origin(epoch)),
            Err(_) => return Err(Unreadable),
        };
        replay(&bytes, store_id, epoch).and_then(|c| Self::of(&c, epoch))
    }

    /// The view at `epoch` of the manifest `witness` holds, read as `[0, valid_end)` of the same file (reader-cuts design 3.1, RC-4):
    /// a file that no longer extends it is [`ChunksError::Unsettled`].
    pub(crate) fn at_cut(
        fs: &dyn Fs,
        dir: &Path,
        store_id: &[u8; 16],
        epoch: u64,
        witness: &ManifestWitness,
    ) -> Result<Self, ChunksError> {
        let c = match open_manifest(fs, dir, witness)? {
            Some((f, id)) => Self::catalogue_at(&*f, id, store_id, epoch, witness)?,
            None => None,
        };
        c.map_or_else(|| Ok(Self::origin(epoch)), |c| Self::of(&c, epoch))
            .map(|v| v.under(witness))
            .map_err(|_| ChunksError::Unreadable)
    }

    /// The catalogue at `epoch` of the manifest `witness` holds, read from `f`; `None` for one of no bytes.
    fn catalogue_at(
        f: &dyn FsFile,
        identity: Option<FileIdentity>,
        store_id: &[u8; 16],
        epoch: u64,
        witness: &ManifestWitness,
    ) -> Result<Option<Catalogue>, ChunksError> {
        let bytes = witness
            .held_bytes(f, identity)
            .map_err(|_| ChunksError::Unreadable)?
            .ok_or(ChunksError::Unsettled)?;
        if bytes.is_empty() {
            return Ok(None);
        }
        replay(&bytes, store_id, epoch)
            .map(Some)
            .map_err(|_| ChunksError::Unreadable)
    }

    /// The same view, noted as read under `witness`.
    pub(crate) fn under(self, witness: &ManifestWitness) -> Self {
        Chunks {
            witness: Some(witness.clone()),
            ..self
        }
    }

    /// The manifest it was read under, when read at a cut.
    pub(crate) fn witness(&self) -> Option<&ManifestWitness> {
        self.witness.as_ref()
    }

    /// The same catalogue with `files` live instead.
    #[cfg(test)]
    pub(crate) fn with_files(&self, files: Vec<LiveFile>) -> Self {
        Chunks {
            files: files.into_iter().collect(),
            ..self.clone()
        }
    }

    /// A view with C(g) `through`, live files `files` (`file_id`, range) and `withheld` ranges.
    #[cfg(test)]
    pub(crate) fn of_ranges(
        through: &[(u32, u64)],
        files: &[(u64, (LogPos, LogPos))],
        withheld: &[(LogPos, LogPos)],
    ) -> Self {
        let layout = |file_id| CompactedLayout {
            file_id,
            level: 0,
            period_start: 0,
            period_len: 0,
            run_id: 1,
            run_count: 1,
            min_t: 0,
            max_reach: 0,
            first_commit_time: 0,
            last_commit_time: 0,
            fact_count: 0,
            positions: Vec::new(),
            has_entries: false,
            has_set_aside: false,
            complete: true,
            name_range: None,
        };
        Chunks {
            through: through.iter().copied().collect(),
            files: files
                .iter()
                .map(|&(file_id, range)| LiveFile {
                    generation: range.0.generation,
                    file_id,
                    class: FileClass::Current,
                    range,
                    layout: layout(file_id),
                })
                .collect(),
            withheld: withheld.into(),
            ..Self::default()
        }
    }

    /// The epoch it is the view at.
    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
    }

    /// C(g) for each generation with a compacted prefix.
    pub(crate) fn through(&self) -> &BTreeMap<u32, u64> {
        &self.through
    }

    /// The live compacted files.
    pub(crate) fn files(&self) -> &LiveFiles {
        &self.files
    }

    /// The same catalogue with `change` made to each live file.
    #[cfg(test)]
    pub(crate) fn with_each_file(&self, change: impl FnMut(&mut LiveFile)) -> Self {
        let mut files = self.files.to_vec();
        files.iter_mut().for_each(change);
        self.with_files(files)
    }

    /// C(g) of generation `g`, if it has a compacted prefix.
    pub(crate) fn through_of(&self, g: u32) -> Option<u64> {
        self.through.get(&g).copied()
    }

    /// Ranges the live files may not hold whole: see the field.
    pub(crate) fn withheld(&self) -> &[(LogPos, LogPos)] {
        &self.withheld
    }

    /// Ranges of files that are back: see the field.
    pub(crate) fn back(&self) -> &[(LogPos, LogPos)] {
        &self.back
    }

    /// When the first record that a segment holding a position of `first..=last` is damaged or gone was written.
    pub(crate) fn found_at(&self, first: LogPos, last: LogPos) -> Option<i64> {
        self.findings
            .iter()
            .filter(|((a, z), _)| *a <= last && first <= *z)
            .map(|(_, at)| *at)
            .min()
    }

    /// Whether `p` is at or below C(g) of its generation: read from chunks, not the log.
    pub(crate) fn compacted(&self, p: LogPos) -> bool {
        self.through
            .get(&p.generation)
            .is_some_and(|&c| p.sequence <= c)
    }

    /// Whether log segment `file_id` lies wholly at or below C(g): live compacted files serve its positions.
    pub(crate) fn below(&self, file_id: u64) -> bool {
        self.below.get(&file_id).is_some()
    }

    /// The spans of positions above `above` and at or below `upto` that are above C(g), each as an exclusive lower
    /// and inclusive upper bound, ascending: the log tail's part of a pass.
    pub(crate) fn tail_spans(
        &self,
        above: Option<LogPos>,
        upto: LogPos,
    ) -> Vec<(Option<LogPos>, LogPos)> {
        let hi = linear(upto);
        // `None` is below every position.
        let mut from: Option<u128> = above.map(linear);
        let mut out = Vec::new();
        for (&g, &c) in &self.through {
            let start = linear(pos((g, 0)));
            if start > hi {
                break;
            }
            if let Some(end) = start.checked_sub(1)
                && from.is_none_or(|f| f < end.min(hi))
            {
                out.push((from.map(unlinear), unlinear(end.min(hi))));
            }
            let top = linear(pos((g, c)));
            from = Some(from.map_or(top, |f| f.max(top)));
        }
        if from.is_none_or(|f| f < hi) {
            out.push((from.map(unlinear), upto));
        }
        out
    }
}

/// Why [`Chunks::at_cut`] gave no view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChunksError {
    /// The manifest no longer extends the witnessed one: take it again.
    Unsettled,
    /// The manifest exists and could not be read, parsed or replayed.
    Unreadable,
}

/// The manifest exists and could not be read, parsed or replayed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Unreadable;

/// A compacted file as the catalogue describes it.
struct Described {
    generation: u32,
    file_id: u64,
    class: FileClass,
    range: Option<((u32, u64), (u32, u64))>,
    layout: Option<CompactedLayout>,
}

fn described(c: &Catalogue, e: &FileEntry) -> Described {
    let d = &e.description;
    Described {
        generation: d.generation,
        file_id: d.file_id,
        class: d.class,
        range: d.range,
        layout: c.layout(d.file_ref()).cloned(),
    }
}

/// Entry `e` of `c` as a live file; `None` where it has no layout or range.
fn live_file(c: &Catalogue, e: &FileEntry) -> Option<LiveFile> {
    described(c, e).laid()
}

impl Described {
    /// The live file it describes; `None` where it has no layout or range.
    fn laid(self) -> Option<LiveFile> {
        let (first, last) = self.range?;
        Some(LiveFile {
            generation: self.generation,
            file_id: self.file_id,
            class: self.class,
            range: (pos(first), pos(last)),
            layout: self.layout?,
        })
    }
}

/// The range of a lost file: its description's, else that of its record.
fn range_of(c: &Catalogue, l: &LostFile) -> ((u32, u64), (u32, u64)) {
    c.file(l.file)
        .and_then(|e| e.description.range)
        .unwrap_or((l.record.first, l.record.last))
}

/// [`Chunks::back`] of `c`.
fn back_of(c: &Catalogue) -> Arc<[(LogPos, LogPos)]> {
    c.losses()
        .flat_map(|l| l.files.iter())
        .filter(|f| c.is_back(f))
        .map(|l| range_of(c, l))
        .map(|(a, b)| (pos(a), pos(b)))
        .collect()
}

/// [`Chunks::withheld`] of `c`: the log segments in `file_id` order, then the lost files.
fn withheld_of(c: &Catalogue) -> Arc<[(LogPos, LogPos)]> {
    let mut left_out: Vec<_> = c
        .left_out_segments()
        .filter(|(_, n)| *n > 0)
        .filter_map(|((generation, file_id), _)| {
            let f = FileRef {
                kind: kind::LOG_SEGMENT,
                file_id,
            };
            let d = &c.file(f)?.description;
            Some((file_id, d.range.filter(|_| d.generation == generation)?))
        })
        .collect();
    left_out.sort_unstable();
    let lost = c
        .lost_files()
        .filter(|l| l.file.kind == kind::COMPACTED)
        .map(|l| range_of(c, l));
    left_out
        .into_iter()
        .map(|(_, range)| range)
        .chain(lost)
        .chain(cut_off(c))
        .map(|(a, b)| (pos(a), pos(b)))
        .collect()
}

type Opened = (Box<dyn FsFile>, Option<FileIdentity>);

/// The manifest of the store in `dir`, open, with its identity; `None` where there is none and `witness` saw none.
fn open_manifest(
    fs: &dyn Fs,
    dir: &Path,
    witness: &ManifestWitness,
) -> Result<Option<Opened>, ChunksError> {
    match fs.open(&dir.join(MANIFEST), OpenMode::Read) {
        Ok(f) => {
            let id = f.identity().map_err(|_| ChunksError::Unreadable)?;
            Ok(Some((f, id)))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if *witness == ManifestWitness::default() {
                Ok(None)
            } else {
                Err(ChunksError::Unsettled)
            }
        }
        Err(_) => Err(ChunksError::Unreadable),
    }
}

/// The records of the manifest `bytes` up to `epoch`, folded.
fn replay(bytes: &[u8], store_id: &[u8; 16], epoch: u64) -> Result<Catalogue, Unreadable> {
    let image = kvik_files::image::read(bytes, store_id).map_err(|_| Unreadable)?;
    if image.is_corrupt() {
        return Err(Unreadable);
    }
    Catalogue::replay(image.records().filter(|r| r.epoch <= epoch)).map_err(|_| Unreadable)
}

fn live_files(
    described: impl Iterator<Item = Described>,
    through: &BTreeMap<u32, u64>,
) -> Result<Vec<LiveFile>, Unreadable> {
    let mut out = Vec::new();
    for d in described {
        let covered = through
            .get(&d.generation)
            .is_some_and(|&e| d.range.is_none_or(|(first, _)| first.1 <= e));
        match d.laid() {
            Some(f) => out.push(f),
            None if covered => return Err(Unreadable),
            None => {}
        }
    }
    Ok(out)
}

fn read_manifest(fs: &dyn Fs, dir: &Path) -> io::Result<Vec<u8>> {
    let f = fs.open(&dir.join(MANIFEST), OpenMode::Read)?;
    kvik_log::manifest::read_open(&*f)
}

#[cfg(test)]
mod tests;
