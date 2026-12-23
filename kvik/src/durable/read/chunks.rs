//! The catalogue at a reader's cut (chunk design 5.1 C2a): the compacted files live at the cut's epoch, their layouts
//! and C(g). A catalogue that cannot be judged gives C(g) = origin, so the reader reads the log alone, which is whole
//! while nothing is released (Q-4040); one that cannot be read is the caller's to judge (RC-6).

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use kvik_files::catalogue::Catalogue;
use kvik_files::compaction::{Judgement, compacted_through, judge};
use kvik_files::desc::{FileClass, FileRef, kind};
use kvik_files::layout::CompactedLayout;
use kvik_log::fs::{Fs, OpenMode};
use kvik_log::manifest::RecordPosition;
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
}

/// See the module documentation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Chunks {
    epoch: u64,
    through: BTreeMap<u32, u64>,
    files: Vec<LiveFile>,
    /// Log segments whose every position is at or below C(g) of their generation: `file_id` to generation (Q-10447).
    below: BTreeMap<u64, u32>,
    /// Ranges the live files may not hold whole (Q-11330): log segments a run left positions out of (compaction
    /// C-1) and compacted files recorded lost.
    withheld: Vec<(LogPos, LogPos)>,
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
            .map(|e| (e.description.file_id, e.description.generation))
            .collect();
        let left_out = c
            .files()
            .filter(|e| e.description.kind == kind::LOG_SEGMENT)
            .filter(|e| {
                let d = &e.description;
                c.left_out_of(d.generation, d.file_id)
                    .is_some_and(|n| n > 0)
            })
            .filter_map(|e| e.description.range);
        let lost = c
            .lost_files()
            .filter(|l| l.file.kind == kind::COMPACTED)
            .map(|l| {
                c.file(l.file)
                    .and_then(|e| e.description.range)
                    .unwrap_or((l.record.first, l.record.last))
            });
        Ok(Chunks {
            epoch,
            files: live_files(described, &through)?,
            through,
            below,
            withheld: left_out
                .chain(lost)
                .chain(cut_off(c))
                .map(|(a, b)| (pos(a), pos(b)))
                .collect(),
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
            withheld: withheld.to_vec(),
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
    pub(crate) fn files(&self) -> &[LiveFile] {
        &self.files
    }

    #[cfg(test)]
    pub(crate) fn files_mut(&mut self) -> &mut [LiveFile] {
        &mut self.files
    }

    /// C(g) of generation `g`, if it has a compacted prefix.
    pub(crate) fn through_of(&self, g: u32) -> Option<u64> {
        self.through.get(&g).copied()
    }

    /// Ranges the live files may not hold whole: see the field.
    pub(crate) fn withheld(&self) -> &[(LogPos, LogPos)] {
        &self.withheld
    }

    /// Whether `p` is at or below C(g) of its generation: read from chunks, not the log.
    pub(crate) fn compacted(&self, p: LogPos) -> bool {
        self.through
            .get(&p.generation)
            .is_some_and(|&c| p.sequence <= c)
    }

    /// Whether log segment `file_id` lies wholly at or below C(g): live compacted files serve its positions.
    pub(crate) fn below(&self, file_id: u64) -> bool {
        self.below.contains_key(&file_id)
    }

    /// The generation of log segment `file_id` when it lies wholly at or below C(g).
    pub(crate) fn below_in(&self, file_id: u64) -> Option<u32> {
        self.below.get(&file_id).copied()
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
            }),
            _ if covered => return Err(Unreadable),
            _ => {}
        }
    }
    Ok(out)
}

fn read_manifest(fs: &dyn Fs, dir: &Path) -> io::Result<Vec<u8>> {
    let f = fs.open(&dir.join(MANIFEST), OpenMode::Read)?;
    crate::durable::compact::read_whole(&*f)
}

#[cfg(test)]
mod tests;
