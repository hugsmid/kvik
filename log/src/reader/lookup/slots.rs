//! The summary of the sealed segments a reader's lookups choose from: built from a listing at the first lookup, and
//! extended by name at each later one (`spec.md` §7 Readers). One built for positions above a bound begins at a floor, and
//! one that is to answer below it is built again (Q-13723).

use std::cell::Cell;
use std::collections::HashSet;
use std::ops::Bound::{Excluded, Included, Unbounded};

use super::floor::{Descent, Floor, Seals};
use super::seal::Seal;
use super::*;
use crate::fs::FsFile;
use crate::mark::MarkSlot;
use crate::reader::continuity::Judged;
use crate::reader::named::Met;
use crate::reader::segments::up_to;
use crate::reader::spans::SealedSpans;

/// How many ids between two segments of an older generation, or in a gap, are tried by name.
pub(in crate::reader) const TRIED: usize = 4096;
/// The most forgotten names a lookup tries: 4,096 took 13 ms.
const AWAY_TRIED: usize = 128;

/// The summary, with what its keeper knows beside it.
#[derive(Debug)]
pub(super) struct Slots {
    pub(super) spans: SealedSpans,
    /// The lowest segment of a generation and its base, where that is above 1 and nothing explains it: the listing may
    /// have missed the ones before it.
    pub(super) unexplained: Vec<(SegmentName, u64)>,
    /// Segments a lookup took a fact from that have no slot and no name, and no record of it: they leave every range
    /// incomplete (Q-1066).
    pub(super) adrift: Vec<u64>,
    /// The lowest segment met last, by file id, with its base.
    pub(super) low: Option<(u64, Option<u64>)>,
    /// The segment it was built from, if not from the lowest; it stays when that segment leaves.
    pub(super) floor: Option<Floor>,
}

/// What a call found when it brought the summary up to the mark.
#[derive(Debug, Default)]
pub(super) struct Seen {
    /// The segments above the last slot, up to the mark's: from the first one not sealed.
    pub(super) tail: Vec<SegmentName>,
    /// The slots from this one on, and those of `filled`, were read in this call.
    fresh: u32,
    filled: Vec<u32>,
    /// The manifest was read for the ids found absent, and what it says of the first one it names released.
    asked: bool,
    released: Option<ReaderError>,
}

impl Seen {
    /// Of a call that has read no slot.
    pub(super) fn none() -> Self {
        Seen {
            fresh: u32::MAX,
            ..Seen::default()
        }
    }

    pub(super) fn read(&self, slot: u32) -> bool {
        slot >= self.fresh || self.filled.contains(&slot)
    }
}

/// What became of the summary when a call brought it up to the mark.
pub(super) enum Step {
    Stands,
    /// It lacks a segment that is there: it is to be built again.
    Again,
    /// There is none to have, and the call walks.
    GivenUp,
}

/// What a build learnt of each generation: its lowest segment with its base, and the last sequence of its highest
/// sealed one, 0 if unknown.
#[derive(Default)]
struct Bounds {
    lows: Vec<(SegmentName, u64)>,
    ends: BTreeMap<u32, u64>,
}

/// What became of a sealed segment met past the last slot.
enum Put {
    /// A slot, with the segment's base and last sequence.
    Slot(u64, Option<u64>),
    Copy,
    /// The mark's name, over a copy of another segment.
    MarkCopy,
    Absent,
    GivenUp,
}

impl LogReader {
    /// Builds the summary, for positions above `above`, from a listing (RC-19), taken once more when it may have missed a
    /// segment.
    pub(super) fn build_slots(
        &mut self,
        mark: &MarkSlot,
        seen: &mut Seen,
        above: Option<Position>,
    ) -> Result<Step, ReaderError> {
        let mut listed = self.listing_to(mark)?;
        let mut back = std::mem::take(&mut self.caches.back);
        back.retain(|&n| up_to(&n, mark) && matches!(self.open_sealed(n), Ok(Some(_))));
        join(&mut listed, back);
        let mut again = false;
        loop {
            let mut names = listed.clone();
            self.fill_to_mark(&mut names, mark)?;
            self.leave_out(&mut names, mark);
            *seen = Seen::default();
            if mark.file_id > 0 && names.last().is_some_and(|n| n.file_id > mark.file_id) {
                // Ids of this generation lie above every restored one (Q-268): these are not in order.
                self.caches.give_up();
                return Ok(Step::GivenUp);
            }
            self.fill_above(&mut names, mark)?;
            self.leave_out(&mut names, mark);
            let mut seals = Seals::new();
            let floor = self.floor_of(&names, above, mark, Descent::Build(&mut seals))?;
            let floor = floor.map(|(at, floor)| {
                names.drain(..at);
                floor
            });
            self.caches.drop_slots();
            self.caches.slots = Some(Slots {
                spans: self.caches.no_spans(),
                unexplained: Vec::new(),
                adrift: Vec::new(),
                low: None,
                floor,
            });
            let built = self.fill_slots(names, seals, mark, seen);
            let Ok(Some(Bounds { lows, ends })) = built else {
                self.caches.slots = None;
                return built.map(|_| Step::GivenUp);
            };
            if let Some(f) = floor
                && !self.holds_slot(f.file_id, &[])
            {
                // It left meanwhile, and no other says what is missing after it.
                listed.retain(|n| n.file_id != f.file_id);
                continue;
            }
            let from_1 = lows.first().is_some_and(|(_, base)| *base == 1);
            if mark.generation > 0 || (floor.is_none() && !from_1) {
                // It names what was released, which a summary that stands is not asked again.
                if let Err(e) = self.take_manifest() {
                    self.caches.slots = None;
                    return Err(e);
                }
            }
            // What lies below the floor is not asked for.
            let begun = |generation| floor.is_some_and(|f| generation <= f.last.generation);
            for &(n, base) in lows.iter().filter(|l| l.1 > 0) {
                self.verified.set_base((n.generation, n.file_id), base);
            }
            let unexplained: Vec<_> = lows
                .into_iter()
                .filter(|&(n, base)| !begun(n.generation) && !self.explained(n, base))
                .collect();
            let least = floor.map_or(0, |f| f.last.generation);
            let short = !unexplained.is_empty() || !self.restored_whole(&ends, least);
            self.keep_beside(seen, mark, unexplained);
            if again || !short {
                return Ok(Step::Stands);
            }
            again = true;
            let more = self.listing_to(mark)?;
            if !join(&mut listed, more) {
                return Ok(Step::Stands);
            }
        }
    }

    /// Takes the segments that are not the reader's to read out of `names`: those before its start, and copies.
    fn leave_out(&mut self, names: &mut Vec<SegmentName>, mark: &MarkSlot) {
        if let Some(past) = self.past {
            names.retain(|n| (n.generation, n.file_id) > past);
        }
        self.without_copies(names, mark.file_id);
    }

    /// Gives the sealed segments of `names` up to the first one that is not a slot each, from `seals` where it holds
    /// them and the caches still their index; `None` if the summary is given up.
    fn fill_slots(
        &mut self,
        names: Vec<SegmentName>,
        mut seals: Seals,
        mark: &MarkSlot,
        seen: &mut Seen,
    ) -> Result<Option<Bounds>, ReaderError> {
        let Bounds { mut lows, mut ends } = Bounds::default();
        let mut names = names.into_iter().peekable();
        while let Some(n) = names.next_if(|n| n.sealed) {
            let mut n = n;
            let held = seals.remove(&n.file_id).and_then(|(own, seal)| {
                let index = self.caches.take_index(own.file_id)?;
                Some((own, Seal { index, ..seal }))
            });
            let put = match held {
                Some((own, seal)) => {
                    n = own;
                    self.put_seal(n, seal)
                }
                None => self.append(&mut n, None, mark)?,
            };
            match put {
                Put::Slot(base, last) => {
                    ends.insert(n.generation, last.unwrap_or(0));
                    if lows.iter().all(|l| l.0.generation != n.generation) {
                        lows.push((n, base));
                    }
                }
                Put::Copy => {}
                Put::MarkCopy => {
                    seen.tail.push(n);
                    break;
                }
                Put::Absent => {
                    self.unless_released(n.file_id, n.generation)?;
                }
                Put::GivenUp => return Ok(None),
            }
        }
        seen.tail.extend(names);
        for &n in &seen.tail {
            if lows.iter().all(|l| l.0.generation != n.generation) {
                lows.push((n, self.base_by_name(n)?.unwrap_or(0)));
            }
        }
        Ok(Some(Bounds { lows, ends }))
    }

    /// Keeps what a build found beside the slots.
    fn keep_beside(&mut self, seen: &Seen, mark: &MarkSlot, unexplained: Vec<(SegmentName, u64)>) {
        let Some(slots) = &self.caches.slots else {
            return;
        };
        let there = |id: u64| {
            slots.spans.slot_of(id).is_some() || seen.tail.iter().any(|n| n.file_id == id)
        };
        // One below the floor is not asked for, and stays noted for a summary that goes lower.
        let from = slots.floor.map_or(0, |f| f.file_id);
        let stood = self.caches.stood.range(from..).map(|(id, _)| *id);
        let gone: Vec<u64> = stood.filter(|&id| !there(id)).collect();
        let mut adrift = Vec::new();
        for id in gone {
            if self.unreleased(vec![id], mark.segment()) {
                adrift.push(id);
            }
        }
        if let Some(slots) = &mut self.caches.slots {
            (slots.unexplained, slots.adrift) = (unexplained, adrift);
        }
        self.caches.settle_away();
    }

    /// Whether `base`, that of the lowest segment `n` of its generation, says that nothing is missing before it, or
    /// that the reader cannot tell (Q-7004).
    fn explained(&self, n: SegmentName, base: u64) -> bool {
        let restored = self.cfg.set_aside.ends();
        base <= 1
            || (n.generation > 0 && restored.iter().all(|e| e.generation != n.generation))
            || self.past == Some((n.generation, n.file_id - 1))
            || matches!(
                self.judge(None, n, 1, base - 1),
                Ok(Judged::Covered | Judged::Released { .. })
            )
    }

    /// Whether the last sequences `ends` of the older generations from `least` on reach the ends the restores recorded.
    fn restored_whole(&self, ends: &BTreeMap<u32, u64>, least: u32) -> bool {
        let restored = self.cfg.set_aside.ends().iter();
        let mut restored = restored.filter(|e| e.end.0 >= least);
        restored.all(|e| ends.get(&e.end.0).copied().unwrap_or(0) >= e.end.1)
    }

    /// Adds the older generations' segments above the mark's that the listing missed between two it gave.
    fn fill_above(&self, names: &mut Vec<SegmentName>, mark: &MarkSlot) -> Result<(), ReaderError> {
        let mut found = Vec::new();
        for w in names.windows(2).filter(|w| w[0].file_id > mark.file_id) {
            let between = w[0].file_id + 1..w[1].file_id;
            for file_id in between.take(TRIED) {
                for generation in w[0].generation..=w[1].generation.max(w[0].generation) {
                    if let Some((n, _)) = self.probe(file_id, generation)? {
                        found.push(n);
                        break;
                    }
                }
            }
        }
        names.extend(found);
        names.sort_by_key(|n| n.file_id);
        Ok(())
    }

    /// Reads the sealed segment `n`, which `n` then names rightly ([`LogReader::meet`]), and gives it the next slot.
    fn append(
        &mut self,
        n: &mut SegmentName,
        open: Option<Box<dyn FsFile>>,
        mark: &MarkSlot,
    ) -> Result<Put, ReaderError> {
        let asked = *n;
        let open = Cell::new(open);
        let read = |of: SegmentName| match open.take().filter(|_| of == asked) {
            Some(f) => self.seal_of(of, &*f, true).map(Some),
            None => self.read_seal(of, true),
        };
        let seal = match self.meet(n, mark.file_id, read)? {
            Met::Read(Some(seal)) => seal,
            Met::Read(None) => return Ok(Put::Absent),
            Met::Copy => return Ok(Put::Copy),
            Met::Unreadable if self.verified.copy_of(*n).is_some() && n.file_id == mark.file_id => {
                return Ok(Put::MarkCopy);
            }
            Met::Unreadable => Seal::default(),
        };
        Ok(self.put_seal(*n, seal))
    }

    /// Gives `n` the next slot, `seal` being what was read of it.
    fn put_seal(&mut self, n: SegmentName, seal: Seal) -> Put {
        if !self.caches.push_slot(&seal.of(n)) {
            return Put::GivenUp;
        }
        self.caches.put_index(n.file_id, seal.index);
        // The summary holds what a check of the positions needs of it now.
        self.verified.forget((n.generation, n.file_id));
        Put::Slot(seal.base, seal.last)
    }

    /// The ids above `last` up to the mark's. Where more than a pass looks for by name lie between, only those a
    /// listing has and those to be judged if absent: released, or a fact was taken from them (Q-13159).
    fn ids_past(
        &mut self,
        last: SegmentName,
        mark: &MarkSlot,
    ) -> Result<Box<dyn Iterator<Item = u64>>, ReaderError> {
        let past = last.file_id + 1..=mark.file_id;
        if last.generation != mark.generation || !self.far(last.file_id, mark.segment())? {
            return Ok(Box::new(past));
        }
        let mut ids = self.listed_ids(mark.generation, mark.file_id)?;
        ids.insert(mark.file_id);
        ids.extend(self.caches.stood.range(past.clone()).map(|(id, _)| *id));
        let _ = self.take_manifest();
        if let Some(released) = &self.manifest.released {
            let of = |id| (mark.generation, id);
            let within = released.segments.range(of(*past.start())..=of(*past.end()));
            ids.extend(within.map(|s| s.1));
        }
        Ok(Box::new(
            ids.into_iter().filter(move |id| past.contains(id)),
        ))
    }

    /// Brings the summary up to the mark: each id above the last slot by name, with no listing but past a gap too
    /// long for that.
    pub(super) fn extend_slots(
        &mut self,
        mark: &MarkSlot,
        seen: &mut Seen,
    ) -> Result<Step, ReaderError> {
        *seen = Seen::default();
        if !self.refill(mark, seen)? {
            return Ok(Step::GivenUp);
        }
        let Some((slots, last)) = self
            .caches
            .spans()
            .and_then(|s| Some((s.slots(), s.name(s.slots().checked_sub(1)?)?)))
        else {
            return Ok(Step::Again);
        };
        // A copy has no slot, or the original's: one put right since is a segment the summary lacks.
        if self.copies_put_right(last.file_id, mark.file_id) || self.one_is_back(last, mark) {
            return Ok(Step::Again);
        }
        seen.fresh = slots;
        if mark.file_id > 0
            && mark.file_id <= last.file_id
            && self.probe(mark.file_id, mark.generation)?.is_none()
        {
            return Err(ReaderError::SegmentMissing {
                file_id: mark.file_id,
            });
        }
        let mut below = last.generation;
        for file_id in self.ids_past(last, mark)? {
            let at_mark = file_id == mark.file_id;
            let first = if at_mark { mark.generation } else { below };
            let known = self.gone.holds(first, file_id);
            let open = match self.probe_past(file_id, first, mark) {
                Ok(o) => o,
                // Unreadable, not absent: read under its likely name, it leaves its ranges incomplete.
                Err(_) => {
                    seen.tail.push(SegmentName {
                        generation: mark.generation,
                        file_id,
                        sealed: false,
                    });
                    continue;
                }
            };
            let Some((mut n, f)) = open else {
                if at_mark {
                    return Err(ReaderError::SegmentMissing { file_id });
                }
                if !known {
                    self.absent_past(file_id, [below, mark.generation], seen);
                }
                continue;
            };
            if !n.sealed || !seen.tail.is_empty() {
                seen.tail.push(n);
                continue;
            }
            match self.append(&mut n, Some(f), mark)? {
                Put::Slot(..) => below = n.generation,
                Put::Copy => {}
                Put::MarkCopy => seen.tail.push(n),
                Put::Absent => self.absent_past(file_id, [n.generation; 2], seen),
                Put::GivenUp => return Ok(Step::GivenUp),
            }
        }
        // Once every id has its slot, so that the lookup after this one meets none of them.
        if let Some(e @ ReaderError::Released { .. }) = seen.released.take() {
            self.release_slots(mark.segment());
            return Err(e);
        }
        self.without_copies(&mut seen.tail, mark.file_id);
        if self.caches.spans().is_some_and(|s| s.slots() > slots) && self.lacks_one(mark, seen)? {
            return Ok(Step::Again);
        }
        Ok(Step::Stands)
    }

    /// Whether a segment whose slot was forgotten is there again, by its sealed name (Q-13864); [`AWAY_TRIED`] are tried a
    /// call, in turn, none of them below the summary's floor. It stays one to try until the summary holds it: it may leave
    /// again before that is built. One between the slot of `last` and the mark's is left to be met by name; one above the
    /// mark's, as a restore may leave it or a mark of no segment has, is not. One no build takes under this mark asks for
    /// none. One released since is not looked for; the manifest is read for that only where one is there.
    fn one_is_back(&mut self, last: SegmentName, mark: &MarkSlot) -> bool {
        if self.caches.away.is_empty() {
            return false;
        }
        let released = |r: &LogReader, n: &(u32, u64)| {
            let of = r.manifest.released.as_ref();
            of.is_some_and(|r| r.segments.contains(n))
        };
        let mut asked = false;
        let floor = self.caches.slots.as_ref().and_then(|s| s.floor);
        let floor = floor.map_or((0, 0), |f| (f.last.generation, f.file_id));
        let (away, after) = (&self.caches.away, self.caches.away_after.max(floor));
        let next = away.range((Excluded(after), Unbounded));
        let turn = next.chain(away.range((Excluded(floor), Included(after))));
        let turn = turn.take(AWAY_TRIED);
        let mut back = false;
        for n in turn.copied().collect::<Vec<_>>() {
            self.caches.away_after = n;
            let (generation, file_id) = n;
            let known = self.caches.spans().and_then(|s| s.slot_of(file_id));
            if known.is_some() || self.past.is_some_and(|past| n <= past) || released(self, &n) {
                self.caches.away.remove(&n);
                continue;
            }
            let name = SegmentName {
                generation,
                file_id,
                sealed: true,
            };
            // A copy put right is met as one ([`LogReader::copies_put_right`]).
            if self.verified.copy_of(name).is_none()
                && matches!(self.open_sealed(name), Ok(Some(_)))
            {
                if !std::mem::replace(&mut asked, true) {
                    let _ = self.take_manifest();
                }
                if released(self, &n) {
                    self.caches.away.remove(&n);
                    continue;
                }
                self.gone.is_back(n);
                if up_to(&name, mark) && (file_id <= last.file_id || file_id > mark.file_id) {
                    self.caches.back.push(name);
                    back = true;
                }
            }
        }
        back
    }

    /// [`LogReader::probe_once`] under generation `below`, the mark's, then any between, as [`LogReader::fill`] tries
    /// them.
    fn probe_past(
        &self,
        file_id: u64,
        below: u32,
        mark: &MarkSlot,
    ) -> Result<Option<crate::reader::files::OpenSegment>, ReaderError> {
        let above = mark.generation;
        let ends = (below != above).then_some(above);
        for g in std::iter::once(below)
            .chain(ends)
            .chain(below.saturating_add(1)..above)
        {
            if let Some(o) = self.probe_once(file_id, g, mark.file_id)? {
                return Ok(Some(o));
            }
        }
        Ok(None)
    }

    /// Judges the id of a segment found absent past the last slot.
    fn absent_past(&mut self, file_id: u64, generations: [u32; 2], seen: &mut Seen) {
        if !std::mem::replace(&mut seen.asked, true) {
            let _ = self.take_manifest();
        }
        for g in generations {
            let released = self.manifest.released.as_ref();
            if released.is_some_and(|p| p.segments.contains(&(g, file_id))) {
                self.caches.stood.remove(&file_id);
                if seen.released.is_none() {
                    seen.released = Some(self.missing_or_released(file_id, g));
                }
                return;
            }
        }
        if self.caches.stood.contains_key(&file_id)
            && let Some(s) = &mut self.caches.slots
        {
            s.adrift.push(file_id);
        }
    }

    /// Reads again each slot whose index did not read; `false` if the summary is given up.
    fn refill(&mut self, mark: &MarkSlot, seen: &mut Seen) -> Result<bool, ReaderError> {
        for slot in self.caches.spans().map_or(Vec::new(), SealedSpans::opaque) {
            let Some(mut n) = self.caches.spans().and_then(|s| s.name(slot)) else {
                continue;
            };
            let Met::Read(Some(seal)) =
                self.meet(&mut n, mark.file_id, |n| self.read_seal(n, true))?
            else {
                continue;
            };
            seen.filled.push(slot);
            let of = seal.of(n);
            let beside = self
                .caches
                .spans()
                .map(|s| (s.neighbours(slot), s.news(slot, &of)));
            let Some(ends) = beside.and_then(|(at, needs)| self.ends_beside(at, needs)) else {
                continue;
            };
            let more = seal
                .index
                .as_ref()
                .map_or(0, |s| size_of_val(&s.records[..]));
            if !self
                .caches
                .change(more, |spans, room| spans.fill(slot, &of, ends, room))
            {
                return Ok(false);
            }
            self.caches.put_index(n.file_id, seal.index);
        }
        Ok(true)
    }

    /// The last sequence of the slot `below` a gap and the base of the one `above`, each if `needs` asks for it. `None`
    /// if one the summary has known does not read now, so that no gap can be judged beside it.
    pub(super) fn ends_beside(
        &self,
        (below, above): (Option<u32>, Option<u32>),
        needs: (bool, bool),
    ) -> Option<(Option<u64>, Option<u64>)> {
        let spans = self.caches.spans()?;
        let read = |k: u32| {
            let seal = self.read_seal(spans.name(k)?, false).ok()??;
            Some((Some(seal.base).filter(|&b| b > 0), seal.last))
        };
        let (mut last, mut base) = (None, None);
        if needs.0
            && let Some(k) = below
        {
            last = read(k).and_then(|e| e.1);
            if last.is_none() && spans.knows(k).1 {
                return None;
            }
        }
        if needs.1
            && let Some(k) = above
        {
            base = read(k).and_then(|e| e.0);
            if base.is_none() && spans.knows(k).0 {
                return None;
            }
        }
        Some((last, base))
    }

    /// Whether a listing names a segment the summary lacks, taken while the lowest one's base is unexplained and only
    /// when a segment was appended.
    fn lacks_one(&mut self, mark: &MarkSlot, seen: &Seen) -> Result<bool, ReaderError> {
        let Some(slots) = &mut self.caches.slots else {
            return Ok(false);
        };
        let mut lows = std::mem::take(&mut slots.unexplained);
        lows.retain(|(n, base)| {
            let there = self
                .caches
                .spans()
                .is_some_and(|s| s.slot_of(n.file_id).is_some());
            there && !self.explained(*n, *base)
        });
        let lacking = !lows.is_empty();
        if let Some(slots) = &mut self.caches.slots {
            slots.unexplained = lows;
        }
        if !lacking {
            return Ok(false);
        }
        let mut names = self.listing_to(mark)?;
        self.without_copies(&mut names, mark.file_id);
        let floor = self.caches.slots.as_ref().and_then(|s| s.floor);
        names.retain(|n| floor.is_none_or(|f| n.file_id > f.file_id));
        let released = |n: &SegmentName| {
            let of = self.manifest.released.as_ref();
            of.is_some_and(|r| r.segments.contains(&(n.generation, n.file_id)))
        };
        Ok(names.iter().any(|n| {
            self.past.is_none_or(|p| (n.generation, n.file_id) > p)
                && self
                    .caches
                    .spans()
                    .is_some_and(|s| s.slot_of(n.file_id).is_none())
                && seen.tail.iter().all(|t| t.file_id != n.file_id)
                && self.verified.copy_of(*n).is_none()
                && !released(n)
        }))
    }

    /// The base of segment `n`, sealed or not, if its header gives one.
    pub(super) fn base_by_name(&self, n: SegmentName) -> Result<Option<u64>, ReaderError> {
        match self.probe(n.file_id, n.generation) {
            Ok(Some((found, f))) => self.segment_base(found, &*f),
            Ok(None) | Err(_) => Ok(None),
        }
    }

    /// Lets the slots at the front that the manifest, as held, names released go, and forgets that facts were taken
    /// from them (L4).
    pub(super) fn release_front(&mut self) {
        let (Some(released), Some(slots)) = (&self.manifest.released, &mut self.caches.slots)
        else {
            return;
        };
        let spans = &mut slots.spans;
        let mut gone = Vec::new();
        let mut low = spans.last_id().map_or(0, |id| id + 1);
        for n in spans.present().filter_map(|k| spans.name(k)) {
            if !released.segments.contains(&(n.generation, n.file_id)) {
                low = n.file_id;
                break;
            }
            gone.push(n.file_id);
        }
        if gone.is_empty() {
            return;
        }
        spans.release_below(low);
        for id in gone {
            self.caches.stood.remove(&id);
            self.caches.drop_segment(id);
        }
    }
}

/// Adds to `listed` the names of `more` whose file id it lacks; whether there were any.
fn join(listed: &mut Vec<SegmentName>, more: Vec<SegmentName>) -> bool {
    let known: HashSet<u64> = listed.iter().map(|n| n.file_id).collect();
    let before = listed.len();
    listed.extend(more.into_iter().filter(|n| !known.contains(&n.file_id)));
    listed.sort_by_key(|n| n.file_id);
    listed.len() > before
}
