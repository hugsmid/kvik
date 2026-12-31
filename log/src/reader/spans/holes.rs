//! What happens to a slot after its segment was summarised, and the gaps in the positions between neighbours.

use super::*;

/// Positions of `generation` that neither segment `prev` nor segment `file_id`, neighbours in the summary, holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::reader) struct Hole {
    pub(in crate::reader) generation: u32,
    pub(in crate::reader) prev: u64,
    pub(in crate::reader) file_id: u64,
    /// The first and last sequence missing.
    pub(in crate::reader) first: u64,
    pub(in crate::reader) last: u64,
}

impl Hole {
    /// The gap between the segment `below` and segment `file_id` of `generation`, which begins at `base`; `None` if
    /// there is none, or if it cannot be judged: across generations, or with an end unknown (Q-7517).
    pub(in crate::reader) fn between(
        below: &End,
        generation: u32,
        file_id: u64,
        base: u64,
    ) -> Option<Hole> {
        let first = below.last_sequence?.checked_add(1)?;
        (below.generation == generation && base > first).then(|| Hole {
            generation,
            prev: below.file_id,
            file_id,
            first,
            last: base - 1,
        })
    }
}

impl SealedSpans {
    pub(super) fn note(&mut self, below: &End, generation: u32, file_id: u64, base: u64) {
        if let Some(h) = Hole::between(below, generation, file_id, base) {
            grow(&mut self.holes);
            self.holes.push(h);
        }
    }

    /// The gaps not explained for good.
    pub(in crate::reader) fn holes(&self) -> &[Hole] {
        &self.holes
    }

    /// Drops a gap that recorded losses cover: they are never withdrawn.
    pub(in crate::reader) fn explain(&mut self, hole: &Hole) {
        self.holes.retain(|h| h != hole);
    }

    /// The last slot whose segment is present.
    pub(in crate::reader) fn end(&self) -> Option<End> {
        self.end
    }

    /// The file id of the last slot, present or not.
    pub(in crate::reader) fn last_id(&self) -> Option<u64> {
        let e = self.extents.last()?;
        Some(e.file_id + u64::from(e.count) - 1)
    }

    pub(in crate::reader) fn is_present(&self, slot: u32) -> bool {
        (self.live_from..self.slots()).contains(&slot) && !self.gone.contains(&slot)
    }

    /// The slot of a segment, if it is live and not gone.
    pub(in crate::reader) fn slot_of(&self, file_id: u64) -> Option<u32> {
        let k = self.extents.partition_point(|e| e.file_id <= file_id);
        let e = self.extents[..k].last()?;
        let at = u32::try_from(file_id - e.file_id)
            .ok()
            .filter(|&k| k < e.count)?;
        Some(e.slot + at).filter(|&k| self.is_present(k))
    }

    /// The slots present, ascending.
    pub(in crate::reader) fn present(&self) -> impl DoubleEndedIterator<Item = u32> {
        (self.live_from..self.slots()).filter(|&k| !self.gone.contains(&k))
    }

    /// The first slot present of a generation.
    pub(in crate::reader) fn first_of(&self, generation: u32) -> Option<u32> {
        let mut of = self.extents.iter().filter(|e| e.generation == generation);
        of.find_map(|e| (e.slot..e.slot + e.count).find(|&k| self.is_present(k)))
    }

    /// The last segment present of a generation.
    pub(in crate::reader) fn last_of(&self, generation: u32) -> Option<SegmentName> {
        let of = self.extents.iter().rev();
        of.filter(|e| e.generation == generation)
            .find_map(|e| {
                let mut slots = (e.slot..e.slot + e.count).rev();
                slots.find(|&k| self.is_present(k))
            })
            .and_then(|k| self.name(k))
    }

    /// The nearest slot present below `slot`, and above it.
    pub(in crate::reader) fn neighbours(&self, slot: u32) -> (Option<u32>, Option<u32>) {
        let below = (self.live_from..slot).rev().find(|&k| self.is_present(k));
        let above = (slot + 1..self.slots()).find(|&k| self.is_present(k));
        (below, above)
    }

    /// The lowest slot present of each generation.
    pub(in crate::reader) fn lowest_of_each(&self) -> Vec<u32> {
        let mut out: Vec<(u32, u32)> = Vec::new();
        for e in &self.extents {
            if out.iter().all(|&(g, _)| g != e.generation)
                && let Some(slot) = (e.slot..e.slot + e.count).find(|&k| self.is_present(k))
            {
                out.push((e.generation, slot));
            }
        }
        out.into_iter().map(|(_, slot)| slot).collect()
    }

    /// The slots whose index does not read.
    pub(in crate::reader) fn opaque(&self) -> Vec<u32> {
        self.opaque.keys().copied().collect()
    }

    pub(in crate::reader) fn is_opaque(&self, slot: u32) -> bool {
        self.opaque.contains_key(&slot)
    }

    /// Whether the base and the last sequence of `slot` were known when it was last read.
    pub(in crate::reader) fn knows(&self, slot: u32) -> (bool, bool) {
        self.opaque
            .get(&slot)
            .map_or((true, true), |e| (e.base, e.last))
    }

    /// Whether what was read of an opaque slot since gives its base or its last sequence for the first time.
    pub(in crate::reader) fn news(&self, slot: u32, s: &Sealed<'_>) -> (bool, bool) {
        self.opaque.get(&slot).map_or((false, false), |e| {
            (
                !e.base && s.base_sequence > 0,
                !e.last && s.last_sequence.is_some(),
            )
        })
    }

    /// Takes what was read of the opaque slot of `s` since it was pushed. Its event times are measured from the base
    /// its run has, but for the first commit time known, which dates every slot (Q-12827). `below` is the last sequence
    /// of the neighbour below and `above` the base of the one above, where [`SealedSpans::news`] asks for them.
    pub(in crate::reader) fn fill(
        &mut self,
        slot: u32,
        s: &Sealed<'_>,
        (below, above): (Option<u64>, Option<u64>),
        room: &mut dyn FnMut(usize) -> bool,
    ) -> Pushed {
        let (base, last) = self.news(slot, s);
        let read = s.trusted().filter(|_| self.is_opaque(slot));
        if !room(self.room_for(slot, read.map_or(&[], |(r, _)| r.records))) {
            return Pushed::Full;
        }
        let (prev, next) = self.neighbours(slot);
        if base && let Some(n) = prev.and_then(|k| self.name(k)) {
            let end = End {
                generation: n.generation,
                file_id: n.file_id,
                last_sequence: below,
            };
            self.note(&end, s.generation, s.file_id, s.base_sequence);
        }
        if last {
            let end = End {
                generation: s.generation,
                file_id: s.file_id,
                last_sequence: s.last_sequence,
            };
            match next.and_then(|k| self.name(k)) {
                Some(n) => self.note(&end, n.generation, n.file_id, above.unwrap_or(0)),
                None => self.end = Some(end),
            }
        }
        if let Some(e) = self.opaque.get_mut(&slot) {
            (e.base, e.last) = (e.base || base, e.last || last);
        }
        if let Some((r, last)) = read {
            self.opaque.remove(&slot);
            self.summarise(slot, s, &r, last);
        }
        self.settle(room)
    }

    /// Takes `last` as the last sequence of a slot whose segment was replaced under its name, and notes the gap after it
    /// again, up to `above`, the base of the slot after it. Its block keeps its spans, which only widens them (Q-12836).
    pub(in crate::reader) fn reend(
        &mut self,
        slot: u32,
        last: Option<u64>,
        above: Option<u64>,
        room: &mut dyn FnMut(usize) -> bool,
    ) -> Pushed {
        let Some(n) = self.name(slot).filter(|_| self.is_present(slot)) else {
            return Pushed::Taken;
        };
        if !room(self.room_for(slot, &[])) {
            return Pushed::Full;
        }
        if let Some(e) = self.opaque.get_mut(&slot) {
            e.last = last.is_some();
        }
        self.holes.retain(|h| h.prev != n.file_id);
        let end = End {
            generation: n.generation,
            file_id: n.file_id,
            last_sequence: last,
        };
        match self.neighbours(slot).1.and_then(|k| self.name(k)) {
            None => self.end = Some(end),
            Some(n) => self.note(&end, n.generation, n.file_id, above.unwrap_or(0)),
        }
        self.settle(room)
    }

    /// Forgets a slot whose segment was released though the one below it is gone and stays. What a release passed is no
    /// gap; the gap after the released segment is then the one after the slot below, of its generation, which may hold
    /// a segment missing with no record.
    pub(in crate::reader) fn let_go(
        &mut self,
        slot: u32,
        room: &mut dyn FnMut(usize) -> bool,
    ) -> Pushed {
        let Some(n) = self.name(slot).filter(|_| self.is_present(slot)) else {
            return Pushed::Taken;
        };
        let below = self.neighbours(slot).0.and_then(|k| self.name(k));
        let Some(below) = below.filter(|b| b.generation == n.generation) else {
            return self.forget(slot, (None, None), room);
        };
        let after = self.holes.iter().find(|h| h.prev == n.file_id).copied();
        let end = self.end.filter(|e| e.file_id == n.file_id);
        let pushed = self.forget(slot, (None, None), room);
        if matches!(pushed, Pushed::Full) {
            return pushed;
        }
        let prev = below.file_id;
        if let Some(h) = after {
            let at = self.holes.partition_point(|o| o.file_id < h.file_id);
            self.holes.insert(at, Hole { prev, ..h });
        }
        if let Some(e) = end {
            let file_id = prev;
            self.end = Some(End { file_id, ..e });
        }
        pushed
    }

    /// Forgets a slot whose segment is gone with no record of it. The gap is then between its neighbours: from past
    /// `below`, the last sequence of the one below, to `above`, the base of the one above. Without one below, the
    /// segment was the lowest and leaves none. Its block keeps its spans, which only widens them.
    pub(in crate::reader) fn forget(
        &mut self,
        slot: u32,
        (below, above): (Option<u64>, Option<u64>),
        room: &mut dyn FnMut(usize) -> bool,
    ) -> Pushed {
        let Some(gone) = self.name(slot).filter(|_| self.is_present(slot)) else {
            return Pushed::Taken;
        };
        if !room(self.room_for(slot, &[])) {
            return Pushed::Full;
        }
        let (prev, next) = self.neighbours(slot);
        self.gone.insert(slot);
        self.opaque.remove(&slot);
        let id = gone.file_id;
        self.holes.retain(|h| h.prev != id && h.file_id != id);
        let end = prev.and_then(|k| self.name(k)).map(|n| End {
            generation: n.generation,
            file_id: n.file_id,
            last_sequence: below,
        });
        match next.and_then(|k| self.name(k)) {
            None => self.end = end,
            Some(n) => {
                if let Some(end) = end {
                    self.note(&end, n.generation, n.file_id, above.unwrap_or(0));
                }
            }
        }
        self.settle(room)
    }
}
