//! The last position whose batch was committed at or before a time (`spec.md` §2.3 As-of time), read up to the
//! durable mark: from sealed segments' trailers where they decide it, otherwise from the segment's batches as a lookup
//! maps them.

use std::collections::{BTreeMap, HashSet};

use super::lookup::{Budget, BySeries, Query};
use super::named::Met;
use super::{LogReader, ReaderError};
use crate::scan::ScanLimit;
use crate::writer::Position;

/// What [`LogReader::position_at`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommitFind {
    /// The last position whose batch's commit time is at or before the time asked, if any.
    pub position: Option<Position>,
    /// Whether every segment that may hold a later such position was read, with only lost regions met.
    pub complete: bool,
    /// The mark's position read up to.
    pub durable: Position,
    /// The mark's reset stamp.
    pub stamp: crate::mark::ResetStamp,
}

impl LogReader {
    /// The last position up to the durable mark whose batch's commit time is at or before `at`, in position order:
    /// commit times are non-decreasing within one segment only (a generation's), so segments are taken newest first
    /// and the first that holds such a batch decides. `lost` is as for [`LogReader::lookup`].
    pub fn position_at(
        &mut self,
        at: i64,
        lost: &dyn Fn(u64, u64, u64) -> bool,
    ) -> Result<CommitFind, ReaderError> {
        let mark = self.read_mark()?;
        let mut out = CommitFind {
            position: None,
            complete: true,
            durable: Position {
                generation: mark.generation,
                sequence: mark.last_sequence,
            },
            stamp: mark.stamp,
        };
        let mut names = self.segments()?;
        names.retain(|n| n.file_id > 0 && n.file_id <= mark.file_id);
        match self.fill_to_mark(&mut names, &mark) {
            Ok(()) => {}
            Err(ReaderError::SegmentMissing { file_id }) => {
                if let e @ ReaderError::Released { .. } =
                    self.missing_or_released(file_id, mark.generation)
                {
                    return Err(e);
                }
                out.complete = false;
                return Ok(out);
            }
            Err(e) => return Err(e),
        }
        self.without_copies(&mut names, mark.file_id);
        let listed: HashSet<u64> = names.iter().map(|n| n.file_id).collect();
        let mut released = false;
        if self.caches.keep_listed(&listed) {
            // A lookup forgets a released segment only once it would choose it.
            let gone = self.caches.stood_beside(&listed);
            let gone = self.unrecorded(gone, mark.generation);
            if !gone.is_empty() {
                self.unreleased(gone, mark.generation);
                out.complete = false;
                return Ok(out);
            }
            released = true;
        }
        let none = Budget::new(0);
        for mut name in names.into_iter().rev() {
            let trailer = if name.sealed && name.file_id != mark.file_id {
                self.meet(&mut name, mark.file_id, |n| self.read_trailer(n))?
            } else {
                Met::Unreadable
            };
            if matches!(trailer, Met::Copy) {
                continue;
            }
            if let Met::Read((_, t, _)) = trailer {
                if t.first_commit_time > at {
                    continue;
                }
                if t.last_commit_time <= at {
                    out.position = Some(Position {
                        generation: name.generation,
                        sequence: t.last_sequence,
                    });
                    return Ok(out);
                }
            }
            let limit = if name.file_id == mark.file_id {
                ScanLimit::Mark(mark.offset)
            } else {
                ScanLimit::End
            };
            let aside = self.cfg.set_aside.clone();
            let query = Query {
                by_series: BySeries::new(BTreeMap::new()),
                ranges: Vec::new(),
                generation: mark.generation,
                last_sequence: mark.last_sequence,
                mark_file: mark.file_id,
                lost,
                budget: &none,
                above: None,
                upto: None,
                aside: &aside,
            };
            let read = self.lookup_segment(name, limit, &query, &mut Vec::new());
            let found = self.caches.last_committed(name.file_id, at, &query);
            self.caches.trim();
            if !read {
                self.released_under(name)?;
                out.complete = false;
                return Ok(out);
            }
            if let Some(p) = found {
                out.position = Some(p);
                return Ok(out);
            }
        }
        // It may be in what was released.
        out.complete = !released;
        Ok(out)
    }
}
