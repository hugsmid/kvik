//! A merge (chunks design 7.1 C4a): compacted files of one period read whole, each key re-ranked across them, and
//! written as the run writes, at a higher level; verified against its inputs by the run's check (rule 3).

use std::collections::{BTreeMap, BTreeSet};

use kvik_chunk::file::{Batch, CompactedFile, Identity, Ignored, Input, Level, Position};
use kvik_log::entries::Entry;
use kvik_log::fs::OpenMode;

use super::reference::{Inputs, Row, Taken, place, verified_or_removed, write};
use super::run::RunInput;
use super::verify::Anchors;
use super::{Cause, Output, RunError, Stall, final_path};
use kvik_log::fs::read_whole;

/// The compacted kind of a description's inputs (`files` crate, `kind::COMPACTED`).
pub(crate) const KIND_COMPACTED: u8 = 2;

/// A merge input; it must lie under its final name in `data/`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct MergeInput {
    pub(crate) generation: u32,
    pub(crate) file_id: u64,
}

/// Merges `files`, each inside the period `period`, into verified, unpublished outputs at `level`; on any failure the
/// outputs are removed and the inputs stay as they are.
pub(crate) fn merge(
    input: &RunInput<'_>,
    files: &[MergeInput],
    level: Level,
    period: (i64, i64),
) -> Result<Vec<Output>, RunError> {
    merge_capped(input, files, level, period, None)
}

/// The size cap on one output (§3.3 Size cap).
pub(crate) const SIZE_CAP: u64 = 256 << 20;

/// [`merge`], splitting any output above `cap` bytes on series-name ranges.
pub(crate) fn merge_capped(
    input: &RunInput<'_>,
    files: &[MergeInput],
    level: Level,
    period: (i64, i64),
    cap: Option<u64>,
) -> Result<Vec<Output>, RunError> {
    let mut taken = take(input, files, level, period)?;
    taken.cap = cap;
    let parts = place(input, &taken)?;
    let written = write(input, &taken, parts)?;
    verified_or_removed(input, &taken, &written)
}

fn stall(f: &MergeInput, cause: Cause) -> RunError {
    RunError::Stalled(Stall {
        generation: f.generation,
        file_id: f.file_id,
        cause,
    })
}

/// Reads every input whole. Anchors come from each file's own description and index, so an output that drops or
/// repeats a row, or a position two inputs both hold, fails the counts (G-2).
pub(super) fn take(
    input: &RunInput<'_>,
    files: &[MergeInput],
    level: Level,
    period: (i64, i64),
) -> Result<Inputs, RunError> {
    let mut rows: BTreeMap<Position, Row> = BTreeMap::new();
    let mut batches: BTreeMap<(u32, u64), Batch> = BTreeMap::new();
    let mut anchors = Anchors::default();
    let mut ranges = Vec::new();
    for f in files {
        let path = final_path(input.dir, f.generation, f.file_id);
        let bytes = read_whole(
            &*input.fs.open(&path, OpenMode::Read)?,
            kvik_log::fs::NO_LIMIT,
        )?;
        let id = Identity {
            store_id: input.store_id,
            generation: f.generation,
            file_id: f.file_id,
        };
        let file = CompactedFile::open(bytes, &id, None).map_err(|_| stall(f, Cause::Unknown))?;
        let d = file.description();
        let inside = d.period_start >= period.0
            && d.period_start.saturating_add(d.period_len) <= period.0.saturating_add(period.1);
        if file.ignored() != Ignored(0) || !inside {
            return Err(stall(f, Cause::Unknown));
        }
        anchors.positions += d.positions.iter().map(|p| p.1).sum::<u64>();
        let mut span: BTreeMap<u32, (u64, u64)> = BTreeMap::new();
        let mut seen = |p: Position| {
            let s = span.entry(p.0).or_insert((p.1, p.1));
            *s = (s.0.min(p.1), s.1.max(p.1));
        };
        let bad = |_| stall(f, Cause::Unknown);
        for e in file.index().map_err(bad)? {
            *anchors.facts.entry(e.series_id).or_default() += u64::from(e.row_count);
            let set_aside = e.flags & 0b100 != 0;
            for tf in file.read_chunk(&e).map_err(bad)? {
                let p = tf.fact.position;
                seen(p);
                let row = Row {
                    received_at: tf.received_at,
                    commit_time: tf.commit_time,
                    // A file made before a restore holds rows past the restored end in unflagged chunks
                    // (design 3.6, Q-7830).
                    item: Taken::Fact {
                        fact: tf.fact,
                        set_aside: set_aside || input.set_aside.holds(p),
                    },
                };
                rows.insert(p, row);
            }
        }
        for e in file.entries().map_err(bad)? {
            if matches!(e.entry, Entry::Ignored { .. }) {
                return Err(stall(f, Cause::Unknown));
            }
            let p = e.position;
            seen(p);
            let row = Row {
                received_at: e.received_at,
                commit_time: e.commit_time,
                item: Taken::Entry(e.entry),
            };
            rows.insert(p, row);
        }
        for b in file.batches().map_err(bad)? {
            batches.insert((b.generation, b.first_sequence), b);
        }
        for (g, (a, z)) in span {
            ranges.push(((g, a), (g, z), f.generation, f.file_id));
        }
    }
    let batches: Vec<Batch> = batches.into_values().collect();
    let last_commit_time = batches
        .iter()
        .map(|b| b.commit_time)
        .max()
        .unwrap_or(i64::MIN);
    let names: BTreeSet<Input> = files
        .iter()
        .map(|f| Input {
            kind: KIND_COMPACTED,
            file_id: f.file_id,
        })
        .collect();
    Ok(Inputs {
        rows,
        batches,
        anchors,
        last_commit_time,
        names: names.into_iter().collect(),
        definitions: BTreeMap::new(),
        ranges,
        level,
        fixed: Some(period),
        cap: None,
    })
}
