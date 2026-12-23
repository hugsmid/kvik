//! The position as of a time from the segments the summary holds, by name and with no listing (Q-12938).

use super::gaps::{Gaps, Left};
use super::plan::past_mark;
use super::slots::{Seen, Step};
use super::*;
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
                if let e @ ReaderError::Released { .. } =
                    self.missing_or_released(file_id, mark.generation)
                {
                    return Err(e);
                }
                out.complete = false;
                return Ok(Some(out));
            }
            Err(e) => return Err(e),
        }
        if self.adrift(mark.generation) {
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
                    self.released_under(n)?;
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
                        out.complete = false;
                        return Ok(Some(out));
                    }
                    Left::GivenUp => return Ok(None),
                },
            }
        }
        // A segment missing above the one that decides may hold a later position.
        let above = from.map_or(0, |n| n.file_id);
        match self.judge_slots(&mark, asked.lost, above, &seen, &mut out.hole)? {
            Gaps::Explained => {}
            Gaps::Stand => out.complete = false,
            Gaps::Again => {
                self.caches.drop_slots();
                return Ok(None);
            }
            Gaps::GivenUp => return Ok(None),
        }
        let mut ends = self.verified.all_scanned();
        ends.retain(|e| e.1 >= above);
        for pair in self.end_pairs(&ends, &seen.tail) {
            self.judge_as_of(&pair, asked.lost, mark.generation, &mut out)?;
        }
        let held = |r: &LogReader, id| r.holds_slot(id, &seen.tail);
        out.released = match from {
            Some(n) => self.released_past(n, None, &held),
            None => self.released_of(self.lowest(&mark, &seen.tail), None, &held),
        };
        Ok(Some(out))
    }
}
