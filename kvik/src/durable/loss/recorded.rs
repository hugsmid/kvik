//! The ranges recorded lost while the store runs, for the deliverer: each position once, whatever later record names it
//! again (`spec.md` §4 Resync).

use kvik_log::writer::Position as LogPos;

use super::Latch;

type Range = (LogPos, LogPos);

#[derive(Debug, Default)]
pub(super) struct Recorded {
    /// Those the manifest recorded at the open.
    opened: Vec<Range>,
    /// Those recorded since the open, in the order recorded.
    fresh: Vec<Range>,
}

/// The parts of `range` that none of `known` holds.
pub(crate) fn beyond(range: Range, known: [&[Range]; 2]) -> Vec<Range> {
    let mut known = known.concat();
    known.sort_unstable();
    let (mut from, last) = range;
    let mut out = Vec::new();
    for (a, z) in known {
        if z < from || a > last {
            continue;
        }
        if a > from {
            let before = LogPos {
                sequence: a.sequence.saturating_sub(1),
                ..a
            };
            out.push((from, before));
        }
        if z >= last {
            return out;
        }
        from = LogPos {
            sequence: z.sequence.saturating_add(1),
            ..z
        };
    }
    out.push((from, last));
    out
}

impl Latch {
    /// Takes the ranges the manifest records at the open: every consumer meets those in its resume.
    pub(crate) fn seed_recorded(&self, ranges: impl IntoIterator<Item = Range>) {
        self.lock().recorded.opened.extend(ranges);
    }

    /// Notes that `first..=last` was recorded lost.
    pub(crate) fn note_recorded(&self, first: LogPos, last: LogPos) {
        let r = &mut self.lock().recorded;
        let new = beyond((first, last), [&r.opened, &r.fresh]);
        r.fresh.extend(new);
    }

    /// The ranges recorded after the first `*seen` of this run, which then counts them all.
    pub(crate) fn recorded_since(&self, seen: &mut usize) -> Vec<Range> {
        let s = self.lock();
        let new = s.recorded.fresh.get(*seen..).unwrap_or_default().to_vec();
        *seen = s.recorded.fresh.len();
        new
    }

    /// The first of `ranges` that holds a position neither recorded at the open nor among the first `seen` ranges of
    /// this run: a reader of the manifest may meet a record before the latch is told of it.
    pub(crate) fn untold(
        &self,
        ranges: impl IntoIterator<Item = Range>,
        seen: usize,
    ) -> Option<Range> {
        let r = &self.lock().recorded;
        let told = [&r.opened[..], r.fresh.get(..seen).unwrap_or(&r.fresh)];
        let new = ranges.into_iter().flat_map(|g| beyond(g, told));
        new.min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(a: u64, z: u64) -> Range {
        let p = |sequence| LogPos {
            generation: 0,
            sequence,
        };
        (p(a), p(z))
    }

    #[test]
    fn a_range_recorded_again_or_grown_hands_on_only_its_new_positions() {
        let l = Latch::default();
        let mut seen = 0;
        l.seed_recorded([at(1, 2)]);
        let mut note = |a, z| {
            l.note_recorded(at(a, z).0, at(a, z).1);
            l.recorded_since(&mut seen)
        };
        assert_eq!(note(5, 7), [at(5, 7)]);
        assert_eq!(note(5, 7), []);
        assert_eq!(note(4, 9), [at(4, 4), at(8, 9)]);
        assert_eq!(note(1, 3), [at(3, 3)]);
        assert_eq!(l.untold([at(1, 3), at(4, 9)], seen), None);
        assert_eq!(l.untold([at(4, 9), at(1, 3)], seen - 1), Some(at(3, 3)));
        assert_eq!(l.untold([at(9, 12)], seen), Some(at(10, 12)));
    }
}
