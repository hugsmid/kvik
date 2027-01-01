//! The position as of a time from the segments the summary holds, by name and with no listing (Q-12938); a time before
//! those of a summary with a floor is left to the listing (Q-13727).

use super::gaps::{Gaps, Left};
use super::plan::past_mark;
use super::slots::{Seen, Step};
use super::*;
use crate::mark::MarkSlot;
use crate::reader::commits::{AsOf, CommitFind, Said};

impl LogReader {
    /// [`LogReader::position_at`] over the segments past the summary and then its own, newest first. `None` if the
    /// summary does not stand, for the caller to list the segments.
    pub(in crate::reader) fn position_by_slots(
        &mut self,
        asked: &AsOf<'_>,
        mut out: CommitFind,
    ) -> Result<Option<CommitFind>, ReaderError> {
        let mark = asked.mark;
        let mut seen = Seen::default();
        match self.extend_slots(&mark, &mut seen) {
            Ok(Step::Stands) => {}
            Ok(Step::Again) => {
                self.caches.drop_slots();
                return Ok(None);
            }
            Ok(Step::GivenUp) => return Ok(None),
            Err(ReaderError::SegmentMissing { file_id }) => {
                self.unless_released(file_id, mark.generation)?;
                out.complete = false;
                return Ok(Some(out));
            }
            Err(e) => return Err(e),
        }
        if self.adrift(&mark, None)? {
            out.complete = false;
            return Ok(Some(out));
        }
        for &n in seen.tail.iter().rev() {
            match self.committed_in(n, asked)? {
                Said::Found(p) => {
                    out.position = Some(p);
                    return Ok(Some(out));
                }
                Said::Later => {}
                Said::Unread => {
                    self.released_under(n, mark.segment())?;
                    out.complete = false;
                    return Ok(Some(out));
                }
            }
        }
        // The segment that decides.
        let mut from = None;
        let mut at = self.caches.spans().map_or(0, |s| s.slots());
        loop {
            let Some(spans) = self.caches.spans() else {
                return Ok(None);
            };
            let Some(slot) = spans.neighbours(at).0 else {
                break;
            };
            at = slot;
            let Some(n) = spans.name(slot).filter(|n| !past_mark(n, &mark)) else {
                continue;
            };
            let said = self.committed_in(n, asked)?;
            // The summary holds what a check of the positions needs of it.
            self.verified.forget((n.generation, n.file_id));
            match said {
                Said::Found(p) => {
                    out.position = Some(p);
                    from = Some(n);
                    break;
                }
                Said::Later => {}
                Said::Unread if self.slot_there(slot, &Seen::none()) => {
                    // One that is back above it may decide, and the summary lacks it.
                    if !self.judge_above(n.file_id, asked, &seen, &mut out)?
                        || self.back_at_a_bottom(n.file_id, &mark, &seen.tail)?
                    {
                        return Ok(None);
                    }
                    out.complete = false;
                    return Ok(Some(out));
                }
                Said::Unread => match self.slot_left(slot, &mark, None) {
                    Left::Released(e) => {
                        if self.caches.spans().is_none_or(|s| s.is_present(slot)) {
                            return Err(e);
                        }
                    }
                    Left::Forgotten => {}
                    Left::Below(_) | Left::Stays => {
                        // Also one below it that is back, by which its loss may be judged (Q-13864).
                        let from = self.kept_below(n.file_id).map_or(0, |b| b.file_id);
                        if !self.judge_above(from, asked, &seen, &mut out)?
                            || self.back_at_a_bottom(from, &mark, &seen.tail)?
                        {
                            return Ok(None);
                        }
                        out.complete = false;
                        return Ok(Some(out));
                    }
                    Left::GivenUp => return Ok(None),
                },
            }
        }
        let floor = self.caches.slots.as_ref().and_then(|s| s.floor);
        if from.is_none() && floor.is_some() {
            // The one that decides may lie below the floor (Q-13727); the summary stands for the lookups above it.
            return Ok(None);
        }
        // A segment missing above the one that decides may hold a later position.
        let above = from.map_or(0, |n| n.file_id);
        if !self.judge_above(above, asked, &seen, &mut out)? {
            return Ok(None);
        }
        let held = |r: &LogReader, id| r.holds_slot(id, &seen.tail);
        out.released = match from {
            Some(n) => self.released_past(n, None, &held),
            None => self.released_of(self.lowest(&mark, &seen.tail), None, &held),
        };
        Ok(Some(out))
    }

    /// Whether a segment that the summary lacks is there just below the lowest one it or `tail` holds of a generation,
    /// above segment `above`: no gap is noted between generations (Q-13864). The summary is then given up.
    fn back_at_a_bottom(
        &mut self,
        above: u64,
        mark: &MarkSlot,
        tail: &[SegmentName],
    ) -> Result<bool, ReaderError> {
        for n in self.lows(tail) {
            let below = self.caches.spans().and_then(|s| {
                let at = s.slot_of(n.file_id).unwrap_or(s.slots());
                s.name(s.neighbours(at).0?)
            });
            // None where it is the lowest of all: what is below the summary is not asked for here.
            let Some(below) = below.filter(|b| b.file_id >= above && !past_mark(&n, mark)) else {
                continue;
            };
            if self.there_below(n, below.file_id + 1)? {
                self.caches.drop_slots();
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Judges what is missing after segment `above`; `false` if the summary, given up then, lacks one that is there.
    fn judge_above(
        &mut self,
        above: u64,
        asked: &AsOf<'_>,
        seen: &Seen,
        out: &mut CommitFind,
    ) -> Result<bool, ReaderError> {
        match self.judge_slots(&asked.mark, asked.lost, above, None, seen, &mut out.hole)? {
            Gaps::Explained => {}
            Gaps::Stand => out.complete = false,
            Gaps::Again => {
                self.caches.drop_slots();
                return Ok(false);
            }
            Gaps::GivenUp => return Ok(false),
        }
        self.learn_released_since(&asked.mark)?;
        let mut ends = self.verified.all_scanned();
        ends.retain(|e| e.1 >= above);
        for pair in self.end_pairs(&ends, &seen.tail) {
            let whole = out.complete;
            self.judge_as_of(&pair, asked, out)?;
            if whole && !out.complete && self.back_between(&pair)? {
                self.caches.drop_slots();
                return Ok(false);
            }
        }
        Ok(true)
    }
}
