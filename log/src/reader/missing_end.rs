//! What a generation before the mark's lost with its last segments, gone whole: no segment follows them to show a hole
//! (`spec.md` §3 Recovery rule 2, Q-13639).

use std::collections::BTreeSet;

use super::continuity::clipped;
use super::lost_tail::Unsealed;
use super::spans::SealedSpans;
use super::{LogReader, ReadEvent, ReaderError, View};
use crate::header::HEADER_LEN;
use crate::manifest::{LostRange, listed_segments, released_prefix};
use crate::mark::MarkSlot;
use crate::name::SegmentName;
use crate::scan::{InvalidRegion, LossCause};
use crate::writer::Position;

const HEAD: u64 = HEADER_LEN as u64;

/// Positions of one generation in no segment present: above `above`, up to `through`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Missing {
    /// The id after the last segment before them, present or recorded lost: never that of a segment a device read
    /// can find whole.
    file_id: u64,
    above: u64,
    through: u64,
}

/// Where a pass goes on once it has left the generations before a segment's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Left {
    Done,
    /// A loss lies above the position the pass reads up to.
    Upto,
}

/// The parts of `last + 1..=end` of generation `g` that no range of `lost` covers, `file` the last segment present (0
/// with none).
fn uncovered(lost: &[LostRange], g: u32, file: u64, last: u64, end: u64) -> Vec<Missing> {
    let mut ranges: Vec<_> = clipped(lost, g).collect();
    ranges.sort_unstable();
    let mut out = Vec::new();
    let (mut above, mut file_id) = (last, file.saturating_add(1));
    for (first, z, of) in ranges {
        if above >= end {
            break;
        }
        let through = first.saturating_sub(1).min(end);
        if through > above {
            out.push(Missing {
                file_id,
                above,
                through,
            });
        }
        above = above.max(z);
        file_id = file_id.max(of.saturating_add(1));
    }
    if above < end {
        out.push(Missing {
            file_id,
            above,
            through: end,
        });
    }
    out
}

/// The segments a lookup knows of: those of its summary, if it has one, and `all` past them.
pub(super) struct Held<'a> {
    pub(super) spans: Option<&'a SealedSpans>,
    pub(super) all: &'a [SegmentName],
    /// The segment they begin at, or 0: those below it are left out (Q-13723).
    pub(super) from: u64,
}

impl Held<'_> {
    /// The last segment of generation `g`.
    fn newest(&self, g: u32) -> Option<SegmentName> {
        let past = self.all.iter().rfind(|n| n.generation == g).copied();
        past.or_else(|| self.spans?.last_of(g))
    }

    /// The segments of generation `g`, by file id.
    fn of(&self, g: u32) -> Vec<SegmentName> {
        let slots = self.spans.into_iter();
        let slots = slots.flat_map(|s| s.present().filter_map(|k| s.name(k)));
        let all = slots.chain(self.all.iter().copied());
        all.filter(|n| n.generation == g).collect()
    }
}

impl LogReader {
    /// The generations in `from..to` whose end a restored end or a recorded loss may give.
    fn bounded(&self, from: u32, to: u32) -> BTreeSet<u32> {
        let ends = self.cfg.set_aside.ends().iter().map(|e| e.end.0);
        ends.chain(self.lost.iter().map(|r| r.first.0))
            .filter(|g| (from..to).contains(g))
            .collect()
    }

    /// The last sequence generation `g` is known to have held in force: the restored end, else the one before the last
    /// loss `lost` records of a file after `file`; 0 where neither tells.
    fn known_end(&self, lost: &[LostRange], g: u32, file: u64) -> u64 {
        self.cfg.set_aside.through_of(g).unwrap_or_else(|| {
            lost.iter()
                .filter(|r| r.first.0 == g && r.file_id > file)
                .map(|r| r.first.1.saturating_sub(1))
                .max()
                .unwrap_or(0)
        })
    }

    /// The last segment of generation `g` in `names` that is no copy.
    fn last_present(
        &self,
        names: &[SegmentName],
        g: u32,
    ) -> Result<Option<SegmentName>, ReaderError> {
        for n in names.iter().rev().filter(|n| n.generation == g) {
            let Some((n, f)) = self.probe(n.file_id, g)? else {
                return Err(ReaderError::SegmentMissing { file_id: n.file_id });
            };
            if !self.base_now(n, &*f)?.1 {
                return Ok(Some(n));
            }
        }
        Ok(None)
    }

    /// What generation `g` lost above `last` after `present`, its last segment in `names`. One manifest read, and one
    /// more listing where something is lost, since a directory read can miss a name (RC-8). Released positions are
    /// not lost; a listed segment after `present` that is absent and in no record is `SegmentMissing`, and with none
    /// present the absent ones are a released prefix, as in [`LogReader::judge`] (Q-7092).
    fn missing(
        &self,
        (names, from): (&[SegmentName], u64),
        g: u32,
        present: Option<SegmentName>,
        last: u64,
        mark: &MarkSlot,
    ) -> Result<Vec<Missing>, ReaderError> {
        let file = present.map_or(0, |n| n.file_id);
        let (bytes, m) = self.manifest_now()?;
        let lost: Vec<LostRange> = m.lost_ranges().cloned().collect();
        let released = released_prefix(&bytes, &m).unwrap_or_default();
        let last = last.max(released.through.map_or(0, |p| within(g, p)));
        let listed: BTreeSet<u64> = listed_segments(&bytes, &m)
            .into_iter()
            .filter(|&(of, id)| of == g && id > file)
            .map(|(_, id)| id)
            .collect();
        let after = |&(of, id): &(u32, u64)| of == g && id > file;
        // A description with no range gives no bound (Q-7094).
        if (released.unranged && released.segments.iter().any(after))
            || (present.is_none() && !listed.is_empty())
        {
            return Ok(Vec::new());
        }
        let out = uncovered(&lost, g, file, last, self.known_end(&lost, g, file));
        if out.is_empty() {
            return Ok(out);
        }
        let recorded = |id: &u64| lost.iter().any(|r| r.first.0 == g && r.file_id == *id);
        let unread = |n: &SegmentName| {
            n.generation == g
                && n.file_id >= from
                && self.verified.copy_of(*n).is_none()
                && !names.iter().any(|x| x.file_id == n.file_id)
        };
        let gone = listed
            .into_iter()
            .find(|id| !released.segments.contains(&(g, *id)) && !recorded(id));
        let gone = match gone {
            Some(id) => Some(id),
            None => self
                .listing_to(mark)?
                .iter()
                .find(|n| unread(n))
                .map(|n| n.file_id),
        };
        gone.map_or(Ok(out), |file_id| {
            Err(ReaderError::SegmentMissing { file_id })
        })
    }

    /// Reports what each generation before `to` lost with its last segments, for a pass that has read all of them
    /// present, and moves the floor to their ends, so that each loss is given once.
    pub(super) fn leave_generations(
        &self,
        view: &mut View,
        events: &mut Vec<ReadEvent>,
        to: u32,
        upto: Option<Position>,
        (listing, mark): (&mut Option<Vec<SegmentName>>, &MarkSlot),
    ) -> Result<Left, ReaderError> {
        let from = view.taken.max(view.floor).generation;
        if from >= to {
            return Ok(Left::Done);
        }
        for g in self.bounded(from, to) {
            let last = within(g, view.taken.max(view.floor));
            let end = self.known_end(&self.lost, g, 0);
            if end <= last.max(self.released_through(g)) {
                continue;
            }
            let names = self.listed(listing, mark)?;
            let present = self.last_present(names, g)?;
            for m in self.missing((names, 0), g, present, last, mark)? {
                let at = |sequence| Position {
                    generation: g,
                    sequence,
                };
                if upto.is_some_and(|u| u < at(m.above + 1)) {
                    return Ok(Left::Upto);
                }
                events.push(ReadEvent::Corruption {
                    file_id: m.file_id,
                    generation: g,
                    earlier: true,
                    region: InvalidRegion {
                        start: HEAD,
                        end: HEAD,
                        last_sequence_before: Some(m.above),
                        first_sequence_after: None,
                        cause: LossCause::Corruption,
                    },
                    through: Some(m.through),
                });
                view.floor = view.floor.max(at(m.through));
            }
            view.floor = view.floor.max(Position {
                generation: g,
                sequence: end,
            });
        }
        Ok(Left::Done)
    }

    /// Whether a generation before the mark's lost positions with its last segments that neither the caller serves nor
    /// `lost` takes: a lookup of the segments `held`, for positions above `above`, misses them.
    pub(super) fn ends_missing(
        &self,
        held: &Held<'_>,
        mark: &MarkSlot,
        above: Option<Position>,
        lost: &dyn Fn(u64, u64, u64) -> bool,
    ) -> Result<bool, ReaderError> {
        // Every segment before the mark's generation is passed over.
        if self.past.is_some() {
            return Ok(false);
        }
        for g in self.bounded(0, mark.generation) {
            let served = self.served.get(&g).copied().unwrap_or(0);
            let served = served.max(self.released_through(g));
            let served = above.map_or(served, |a| served.max(within(g, a)));
            let end = self.known_end(&self.lost, g, 0);
            if end <= served {
                continue;
            }
            if let Some(n) = held.newest(g)
                && self.sealed_last(n)?.is_some_and(|last| end <= last)
            {
                continue;
            }
            let names = held.of(g);
            let present = self.last_present(&names, g)?;
            let last = present.map_or(Ok(0), |n| self.known_to(n, &names))?;
            for m in self.missing((&names, held.from), g, present, last.max(served), mark)? {
                if !lost(m.file_id, HEAD, HEAD) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// The last sequence a pass has read or reported by the end of `n`, the last segment of its generation in `names`,
    /// from the file as it is now.
    fn known_to(&self, n: SegmentName, names: &[SegmentName]) -> Result<u64, ReaderError> {
        if let Some(last) = self.trailer_last(n)? {
            return Ok(last);
        }
        let Some((n, f)) = self.open_segment(n)? else {
            return Err(ReaderError::SegmentMissing { file_id: n.file_id });
        };
        let tail = self.scan_whole(n, &*f, |s| {
            for found in &mut *s {
                found?;
            }
            Ok(Unsealed::of(s))
        })?;
        let held = tail.and_then(|t| t.held()).unwrap_or(0);
        let end = self.tail_end(n, names, held)?;
        Ok(held.max(end.floor().unwrap_or(0)))
    }

    /// The last sequence of generation `g` released as of the manifest this reader took in.
    pub(super) fn released_through(&self, g: u32) -> u64 {
        let through = self.manifest.released.as_ref().and_then(|p| p.through);
        through.map_or(0, |p| within(g, p))
    }
}

/// The last sequence of generation `g` at or below `p`: 0 below the generation, `u64::MAX` above it.
fn within(g: u32, p: Position) -> u64 {
    match p.generation.cmp(&g) {
        std::cmp::Ordering::Less => 0,
        std::cmp::Ordering::Equal => p.sequence,
        std::cmp::Ordering::Greater => u64::MAX,
    }
}
