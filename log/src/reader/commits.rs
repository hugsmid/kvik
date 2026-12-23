//! The last position whose batch was committed at or before a time (`spec.md` §2.3 As-of time), read up to the
//! durable mark: from sealed segments' trailers where they decide it, otherwise from the segment's batches as a lookup
//! maps them.

use std::collections::{BTreeMap, HashSet};

use super::hole::LookupHole;
use super::lookup::{Budget, BySeries, Query};
use super::named::Met;
use super::{LogReader, ReaderError};
use crate::mark::MarkSlot;
use crate::name::SegmentName;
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
    /// The epoch of the record that released segments which may hold a later such position, or one if there is no
    /// `position`, unless the caller serves them ([`LogReader::serve_through`]): a cut below it is to expire (Q-12938).
    pub released: Option<u64>,
    /// A hole met.
    pub hole: Option<LookupHole>,
}

/// A time asked for, under the mark read for it.
pub(super) struct AsOf<'a> {
    pub(super) at: i64,
    pub(super) mark: MarkSlot,
    pub(super) lost: &'a dyn Fn(u64, u64, u64) -> bool,
}

/// What one segment says of a time.
pub(super) enum Said {
    /// Its last batch committed by then ends here.
    Found(Position),
    /// It holds none.
    Later,
    Unread,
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
        self.caches.keep_maps_under(mark.stamp, mark.generation);
        let asked = AsOf { at, mark, lost };
        let out = CommitFind {
            position: None,
            complete: true,
            durable: Position {
                generation: mark.generation,
                sequence: mark.last_sequence,
            },
            stamp: mark.stamp,
            released: None,
            hole: None,
        };
        // It builds no summary: a first read as of a time is not to cost a read of every index (Q-12938).
        if self.caches.spans().is_some()
            && let Some(found) = self.position_by_slots(&asked, out)?
        {
            return Ok(found);
        }
        self.position_by_listing(&asked, out)
    }

    fn position_by_listing(
        &mut self,
        asked: &AsOf<'_>,
        mut out: CommitFind,
    ) -> Result<CommitFind, ReaderError> {
        let mark = asked.mark;
        let mut names = self.listing_to(&mark)?;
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
        // A lookup forgets a released segment only once it would choose it.
        if self.caches.keep_listed(&listed) {
            let gone = self.caches.stood_beside(&listed);
            let gone = self.unrecorded(gone, mark.generation);
            if !gone.is_empty() {
                self.unreleased(gone, mark.generation);
                out.complete = false;
                return Ok(out);
            }
        }
        let first = names.first().copied();
        let held = |_: &LogReader, id| listed.contains(&id);
        // Those read, ascending: the one that decides, and those above it.
        let mut above = std::collections::VecDeque::new();
        for name in names.into_iter().rev() {
            above.push_front(name);
            match self.committed_in(name, asked)? {
                Said::Found(p) => {
                    out.position = Some(p);
                    self.judge_as_of(
                        above.make_contiguous(),
                        asked.lost,
                        mark.generation,
                        &mut out,
                    )?;
                    if name.generation < mark.generation {
                        self.learn_released(first, mark.generation)?;
                        out.released = self.released_past(name, None, &held);
                    }
                    return Ok(out);
                }
                Said::Later => {}
                Said::Unread => {
                    self.released_under(name)?;
                    out.complete = false;
                    return Ok(out);
                }
            }
        }
        self.judge_as_of(
            above.make_contiguous(),
            asked.lost,
            mark.generation,
            &mut out,
        )?;
        self.learn_released(first, mark.generation)?;
        out.released = self.released_of(first, None, &held);
        Ok(out)
    }

    /// What segment `name` says of the time asked for: its trailer if that decides it, otherwise its batches.
    pub(super) fn committed_in(
        &mut self,
        mut name: SegmentName,
        asked: &AsOf<'_>,
    ) -> Result<Said, ReaderError> {
        let (at, mark) = (asked.at, asked.mark);
        let trailer = if name.sealed && name.file_id != mark.file_id {
            self.meet(&mut name, mark.file_id, |n| self.read_trailer(n))?
        } else {
            Met::Unreadable
        };
        if matches!(trailer, Met::Copy) {
            return Ok(Said::Later);
        }
        if let Met::Read((_, t, _)) = trailer {
            if t.first_commit_time > at {
                return Ok(Said::Later);
            }
            if t.last_commit_time <= at {
                return Ok(Said::Found(Position {
                    generation: name.generation,
                    sequence: t.last_sequence,
                }));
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
            lost: asked.lost,
            budget: &Budget::new(0),
            above: None,
            upto: None,
            aside: &aside,
        };
        let read = self.lookup_segment(name, limit, &query, &mut Vec::new());
        let found = self.caches.last_committed(name.file_id, at, &query);
        self.caches.trim();
        Ok(match found {
            _ if !read => Said::Unread,
            Some(p) => Said::Found(p),
            None => Said::Later,
        })
    }
}
