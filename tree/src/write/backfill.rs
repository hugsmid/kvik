//! A backfill as a resumable task (design tree-memory section 6 Rebuild, backfill): its entries streamed series by
//! series into one part per settled period, published in one root once every series is in, under a `seq` taken when
//! it began, so that it may outlive checkpoints that do not touch its range.

use std::collections::BTreeMap;
use std::time::Duration;

use kvik_log::header::FileHeader;

use super::{NewPart, TreeFiles, WriteError, Written};
use crate::part::{self, Class, Entry, PartHead};
use crate::root::{Covered, Floor};

/// An entry above the finest level, with its level and period.
type Coarse = (u8, (i64, u64), Entry);

/// A backfill in hand; dropped unfinished, its temporary files are removed.
#[derive(Debug)]
pub struct Backfill {
    seq: u64,
    wall: i64,
    /// The floors it was planned under: a change means a series it serves changed hands (M8).
    floors: (u64, Vec<Floor>),
    parts: BTreeMap<(i64, u64), NewPart>,
    /// The series in hand and its entries above the finest level with their periods, pushed once its finest level
    /// is in.
    held: Option<(u64, Vec<Coarse>)>,
    finest: u8,
}

impl Backfill {
    /// Whether any entry has been pushed.
    pub fn is_empty(&self) -> bool {
        self.parts.is_empty() && self.held.as_ref().is_none_or(|(_, h)| h.is_empty())
    }

    /// Heap bytes its open parts and held entries take.
    pub fn held(&self) -> usize {
        self.parts.values().map(NewPart::held).sum::<usize>()
            + self
                .held
                .as_ref()
                .map_or(0, |(_, h)| h.len() * part::ENTRY_WEIGHT)
    }
}

impl TreeFiles {
    /// Begins a backfill at `wall` (the time its periods are settled at), taking the `seq` its parts carry: above
    /// every part live now, and no root's.
    pub fn begin_backfill(&mut self, wall: i64) -> Backfill {
        let seq = self.next_seq;
        self.next_seq += 1;
        Backfill {
            seq,
            wall,
            floors: (self.root.floor, self.root.floors.clone()),
            parts: BTreeMap::new(),
            held: None,
            finest: self.root.levels.iter().map(|l| l.id).min().unwrap_or(1),
        }
    }

    /// Adds entries of `series` (ascending series across calls; within a series, ascending start per level),
    /// each to the part of its `period`.
    pub fn backfill_push(
        &mut self,
        b: &mut Backfill,
        series: u64,
        entries: impl IntoIterator<Item = ((i64, u64), u8, Entry)>,
    ) -> Result<(), WriteError> {
        if b.held.as_ref().is_some_and(|(s, _)| *s != series) {
            self.backfill_series_end(b)?;
        }
        let held = &mut b.held.get_or_insert_with(|| (series, Vec::new())).1;
        let mut finest = Vec::new();
        for (period, level, e) in entries {
            if level == b.finest {
                finest.push((period, e));
            } else {
                held.push((level, period, e));
            }
        }
        let level = b.finest;
        for (period, e) in finest {
            self.backfill_part(b, period)?.push(series, level, &e)?;
        }
        Ok(())
    }

    /// Pushes the held entries of the series in hand, by level then start, and ends its runs.
    fn backfill_series_end(&mut self, b: &mut Backfill) -> Result<(), WriteError> {
        let Some((series, mut held)) = b.held.take() else {
            return Ok(());
        };
        held.sort_by_key(|(l, _, e)| (*l, e.start));
        for (level, period, e) in held {
            self.backfill_part(b, period)?.push(series, level, &e)?;
        }
        for p in b.parts.values_mut() {
            p.end_run()?;
        }
        Ok(())
    }

    fn backfill_part<'a>(
        &mut self,
        b: &'a mut Backfill,
        (period_start, period_len): (i64, u64),
    ) -> Result<&'a mut NewPart, WriteError> {
        if !b.parts.contains_key(&(period_start, period_len)) {
            let file_id = self.take_file_id();
            let p = self.new_part(PartHead {
                header: FileHeader::new(
                    part::KIND,
                    self.id.generation,
                    file_id,
                    b.wall,
                    self.id.store_id,
                ),
                seq: b.seq,
                class: Class::Rebuilt,
                period_start,
                period_len,
                through: self.root.checkpoint,
                levels: self.root.levels.clone(),
            })?;
            b.parts.insert((period_start, period_len), p);
        }
        Ok(b.parts
            .get_mut(&(period_start, period_len))
            .expect("opened"))
    }

    /// Publishes `b` with `cover` added to `covered`, at the root's K; false, with its parts removed, when the floors
    /// changed since it began (M8), so that it is planned again.
    pub fn finish_backfill(
        &mut self,
        mut b: Backfill,
        cover: Vec<Covered>,
        now: Duration,
    ) -> Result<bool, WriteError> {
        if b.floors != (self.root.floor, self.root.floors.clone()) {
            return Ok(false);
        }
        self.backfill_series_end(&mut b)?;
        let mut written: Vec<Written> = Vec::new();
        for (_, p) in std::mem::take(&mut b.parts) {
            match self.finish_part(p) {
                Ok(w) => written.push(w),
                Err(e) => {
                    self.remove_written(&written);
                    return Err(e);
                }
            }
        }
        let mut next = self.root.clone();
        next.covered.extend(cover);
        next.covered = crate::set::merge::normalise(std::mem::take(&mut next.covered));
        self.publish(next, written, b.wall, now)?;
        Ok(true)
    }
}
