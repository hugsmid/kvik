//! A merge as a stepped task (`spec.md` §7; Q-7672): its inputs are compacted files of one period, its outputs keep
//! that period at the merge's level, cut into parts on series names by the size cap.

use std::collections::BTreeMap;
use std::ops::Range;

use kvik_chunk::file::{EntryRow, Position, TimedFact};
use kvik_log::entries::Entry;
use kvik_log::setaside::SetAside;

use super::super::{Cause, RunError, entry_digest, fact_digest};
use super::census::{Census, Group, Plan};
use super::file_source::{FileEvent, FileSource, Take};
use super::passes::{CURRENT, PRow, row_cost};

/// The census reads everything.
pub(super) struct All;

impl Take for All {
    fn batches(&self) -> bool {
        true
    }
    fn rows(&self, _: u32, _: i64, _: i64, _: bool) -> bool {
        true
    }
    fn entries(&self) -> bool {
        true
    }
}

/// What a pass takes: its group's chunks and blocks, and the entries with the first part's first pass.
pub(super) struct Part<'a> {
    pub(super) plan: &'a Plan,
    pub(super) group: &'a Group,
    pub(super) entries: bool,
    pub(super) set_aside: &'a SetAside,
}

impl Take for Part<'_> {
    fn batches(&self) -> bool {
        false
    }

    fn rows(&self, series: u32, lo: i64, hi: i64, flagged: bool) -> bool {
        let Some(order) = self.plan.order.get(&series) else {
            return false;
        };
        self.group.series.contains(order)
            && self.group.t.is_none_or(|r| {
                // A set-aside row goes with the first range whatever its `t`; past a restored end it may lie in an
                // unflagged chunk (Q-7830).
                let aside = r.first && (flagged || !self.set_aside.ends().is_empty());
                aside || (!flagged && r.lo <= hi && i128::from(lo) < r.hi)
            })
    }

    fn entries(&self) -> bool {
        self.entries
    }
}

impl Census {
    /// Takes what one step of an input read. Anchors come from the file's description and index, so an output that
    /// drops or repeats a row, or a position two inputs both hold, fails the counts (G-2).
    pub(super) fn take_file(&mut self, f: &FileSource, e: FileEvent) -> Result<bool, RunError> {
        match e {
            FileEvent::Pending => {}
            FileEvent::Opened => {
                let n: u64 = f.file().description().positions.iter().map(|p| p.1).sum();
                let a = &mut self.expect.anchors;
                a.positions = a.positions.wrapping_add(n);
            }
            FileEvent::Batches(rows) => {
                for b in rows {
                    let first = (b.generation, b.first_sequence);
                    if self.batches.insert(first, b).is_some_and(|old| old != b) {
                        return Err(RunError::Conflict(first));
                    }
                }
            }
            FileEvent::Indexed => {
                for e in f.order() {
                    let n = self.expect.anchors.facts.entry(e.series_id).or_default();
                    *n = n.wrapping_add(u64::from(e.row_count));
                    *self.chunks.entry(e.series_id).or_default() += u64::from(e.chunk_len);
                }
            }
            FileEvent::Rows(rows, _) => {
                for r in &rows {
                    self.fact(r);
                }
            }
            FileEvent::Entries(rows) => {
                for r in &rows {
                    self.entry(f, r)?;
                }
            }
            FileEvent::End => {
                self.source = self.source.max(f.held());
                for (g, (a, z)) in std::mem::take(&mut self.span) {
                    let i = f.input;
                    self.ranges.push(((g, a), (g, z), i.generation, i.file_id));
                }
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn seen(&mut self, p: Position) {
        let s = self.span.entry(p.0).or_insert((p.1, p.1));
        *s = (s.0.min(p.1), s.1.max(p.1));
    }

    fn fact(&mut self, r: &TimedFact) {
        let f = &r.fact;
        self.seen(f.position);
        let sum = self.expect.sums.entry(f.series_id).or_default();
        *sum = sum.wrapping_add(fact_digest(f, r.received_at, r.commit_time));
        let e = self.bytes.entry(f.series_id).or_insert((0, 0, f.t, f.t));
        *e = (
            e.0 + row_cost(f.text.len()),
            e.1 + 1,
            e.2.min(f.t),
            e.3.max(f.t),
        );
    }

    fn entry(&mut self, f: &FileSource, r: &EntryRow) -> Result<(), RunError> {
        if matches!(r.entry, Entry::Ignored { .. }) {
            return Err(f.stall(Cause::Unknown));
        }
        self.seen(r.position);
        let d = entry_digest(r.position, &r.entry, r.received_at, r.commit_time)
            .map_err(|_| f.stall(Cause::Unknown))?;
        self.expect.entries = self.expect.entries.wrapping_add(d);
        Ok(())
    }
}

/// Takes the rows of one step that fall in the pass; returns their texts' bytes.
pub(super) fn collect_file(
    plan: &Plan,
    window: &Range<usize>,
    group: &Group,
    set_aside: &SetAside,
    e: FileEvent,
    rows: &mut Vec<PRow>,
    entries: &mut BTreeMap<usize, Vec<(Position, Entry)>>,
) -> u64 {
    match e {
        FileEvent::Rows(block, flagged) => {
            let before = rows.len();
            for r in block {
                let Some(&order) = plan.order.get(&r.fact.series_id) else {
                    continue;
                };
                let aside = flagged || set_aside.holds(r.fact.position);
                if group.takes(order, r.fact.t, aside) {
                    rows.push(PRow {
                        period: window.start,
                        class: CURRENT,
                        order,
                        aside,
                        fact: r.fact,
                    });
                }
            }
            rows[before..]
                .iter()
                .map(|r| r.fact.text.capacity() as u64)
                .sum()
        }
        FileEvent::Entries(read) => {
            for r in read {
                entries
                    .entry(window.start)
                    .or_default()
                    .push((r.position, r.entry));
            }
            0
        }
        _ => 0,
    }
}
