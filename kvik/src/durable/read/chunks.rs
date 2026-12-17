//! The catalogue at a reader's cut (chunk design 5.1 C2a): the compacted files live at the cut's epoch, their layouts
//! and C(g). A catalogue that cannot be judged gives C(g) = origin, so the reader reads the log alone, which is whole
//! while nothing is released (Q-4040); one that cannot be read is the caller's to judge (RC-6).

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use kvik_files::catalogue::Catalogue;
use kvik_files::compaction::{Judgement, compacted_through, judge};
use kvik_files::desc::{FileClass, kind};
use kvik_files::layout::CompactedLayout;
use kvik_log::fs::{Fs, OpenMode};
use kvik_log::reader::ManifestWitness;
use kvik_log::store::MANIFEST;
use kvik_log::writer::Position as LogPos;

/// A compacted file live at the cut.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LiveFile {
    pub(crate) generation: u32,
    pub(crate) file_id: u64,
    pub(crate) class: FileClass,
    /// The least and greatest position it holds.
    pub(crate) range: (LogPos, LogPos),
    pub(crate) layout: CompactedLayout,
    /// Its run's files hold every position of the run's range in its generation: no loss was left out of it
    /// (compaction C-1, Q-10445).
    pub(crate) dense: bool,
}

/// See the module documentation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Chunks {
    epoch: u64,
    through: BTreeMap<u32, u64>,
    files: Vec<LiveFile>,
    /// Log segments whose every position is at or below C(g) of their generation, by `file_id` (Q-10447).
    below: std::collections::BTreeSet<u64>,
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
        if !matches!(judge(c), Judgement::Holds) {
            return Ok(Self::origin(epoch));
        }
        let through = compacted_through(c);
        let described = c
            .at_epoch(epoch)
            .into_iter()
            .filter(|e| e.description.kind == kind::COMPACTED)
            // Corruption-ack design 5: a live file a file-scoped loss names reads as retired, for every user.
            .filter(|e| !c.is_lost_file(e.description.file_ref()))
            .map(|e| {
                let d = &e.description;
                Described {
                    generation: d.generation,
                    file_id: d.file_id,
                    class: d.class,
                    range: d.range,
                    layout: c.layout(d.file_ref()).cloned(),
                }
            });
        let below = c
            .files()
            .filter(|e| e.description.kind == kind::LOG_SEGMENT)
            .filter(|e| {
                e.description.range.is_some_and(|((g, _), (g2, b))| {
                    g == g2 && through.get(&g).is_some_and(|&t| b <= t)
                })
            })
            .map(|e| e.description.file_id)
            .collect();
        Ok(Chunks {
            epoch,
            files: live_files(described, &through)?,
            through,
            below,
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
        Self::parse(&bytes, store_id, epoch)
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
        let held = match fs.open(&dir.join(MANIFEST), OpenMode::Read) {
            Ok(f) => f
                .identity()
                .and_then(|id| witness.held_bytes(&*f, id))
                .map_err(|_| ChunksError::Unreadable)?
                .ok_or(ChunksError::Unsettled)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return if *witness == ManifestWitness::default() {
                    Ok(Self::origin(epoch).under(witness))
                } else {
                    Err(ChunksError::Unsettled)
                };
            }
            Err(_) => return Err(ChunksError::Unreadable),
        };
        if held.is_empty() {
            return Ok(Self::origin(epoch).under(witness));
        }
        Self::parse(&held, store_id, epoch)
            .map(|c| c.under(witness))
            .map_err(|_| ChunksError::Unreadable)
    }

    fn parse(bytes: &[u8], store_id: &[u8; 16], epoch: u64) -> Result<Self, Unreadable> {
        let image = kvik_files::image::read(bytes, store_id).map_err(|_| Unreadable)?;
        if image.is_corrupt() {
            return Err(Unreadable);
        }
        Catalogue::replay(image.records().filter(|r| r.epoch <= epoch))
            .map_err(|_| Unreadable)
            .and_then(|c| Self::of(&c, epoch))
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
            files,
            ..self.clone()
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
    pub(crate) fn files(&self) -> &[LiveFile] {
        &self.files
    }

    #[cfg(test)]
    pub(crate) fn files_mut(&mut self) -> &mut [LiveFile] {
        &mut self.files
    }

    /// Whether `p` is at or below C(g) of its generation: read from chunks, not the log.
    pub(crate) fn compacted(&self, p: LogPos) -> bool {
        self.through
            .get(&p.generation)
            .is_some_and(|&c| p.sequence <= c)
    }

    /// Whether log segment `file_id` lies wholly at or below C(g): live compacted files serve its positions.
    pub(crate) fn below(&self, file_id: u64) -> bool {
        self.below.contains(&file_id)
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

fn live_files(
    described: impl Iterator<Item = Described>,
    through: &BTreeMap<u32, u64>,
) -> Result<Vec<LiveFile>, Unreadable> {
    let mut out = Vec::new();
    for d in described {
        let covered = through
            .get(&d.generation)
            .is_some_and(|&e| d.range.is_none_or(|(first, _)| first.1 <= e));
        match (d.layout, d.range) {
            (Some(layout), Some((first, last))) => out.push(LiveFile {
                generation: d.generation,
                file_id: d.file_id,
                class: d.class,
                range: (pos(first), pos(last)),
                layout,
                dense: false,
            }),
            _ if covered => return Err(Unreadable),
            _ => {}
        }
    }
    mark_dense(&mut out);
    Ok(out)
}

/// Marks the files of each run whose files together hold every position from the run's least to its greatest, in
/// one generation.
fn mark_dense(files: &mut [LiveFile]) {
    let mut runs: BTreeMap<u64, (u32, LogPos, LogPos, u64, bool)> = BTreeMap::new();
    for f in files.iter() {
        let g = f.range.0.generation;
        let held = f
            .layout
            .positions
            .iter()
            .find(|(pg, _)| *pg == g)
            .map_or(0, |(_, n)| *n);
        let one = f.range.1.generation == g && f.layout.positions.len() == 1;
        let e = runs
            .entry(f.layout.run_id)
            .or_insert((g, f.range.0, f.range.1, 0, true));
        e.1 = e.1.min(f.range.0);
        e.2 = e.2.max(f.range.1);
        e.3 = e.3.saturating_add(held);
        e.4 &= one && e.0 == g;
    }
    for f in files.iter_mut() {
        f.dense = runs
            .get(&f.layout.run_id)
            .is_some_and(|&(_, a, z, held, one)| {
                one && z
                    .sequence
                    .checked_sub(a.sequence)
                    .and_then(|d| d.checked_add(1))
                    == Some(held)
            });
    }
}

fn read_manifest(fs: &dyn Fs, dir: &Path) -> io::Result<Vec<u8>> {
    let f = fs.open(&dir.join(MANIFEST), OpenMode::Read)?;
    crate::durable::compact::read_whole(&*f)
}

#[cfg(test)]
mod tests;
