//! The merge of a fold's middle, kept between evaluations so that a tick merges no unit of it and a step at either edge
//! merges only what entered (Q-13449). `front` answers for the units the head will enter next, `back` for those the
//! tail has left since. Merge is associative (spec §5.3) and exact, so the grouping never shows in the node.

use std::borrow::Cow;

use kvik_model::types::Nanos;
use kvik_tree as kt;

use super::units::node_bytes;

/// Units at the head's side with a merge of their own at a rebuild (Q-13798): the minutes of an hour, and the hours of
/// a day and a half after it.
pub(super) const FRONT: usize = 96;

/// The units of a middle, in ascending order without overlap.
pub(super) trait Parts {
    fn len(&self) -> usize;
    fn span(&self, i: usize) -> (Nanos, Nanos);
    fn node(&self, i: usize) -> Cow<'_, kt::Node>;
    /// Where the units a late fact likely changes begin, at an edge no later coalescing merges across.
    fn young(&self) -> usize;
}

/// Entries are keyed by time, not index: a coalesced or split unit leaves them in force.
#[derive(Clone, Debug, Default)]
pub(super) struct Middle {
    /// Merges from their start through one common end, the latest start first; the last is the one in use.
    front: Vec<kt::Node>,
    /// The merge from `front`'s end on.
    back: Option<kt::Node>,
}

#[cfg(test)]
thread_local! {
    static MERGES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Merges made for middles on this thread so far.
#[cfg(test)]
pub(super) fn merges() -> usize {
    MERGES.get()
}

/// [`kt::merge`], over a gap between the two if there is one: an interval series' readings are apart.
pub(super) fn join(np: &kt::Params, l: &kt::Node, r: &kt::Node) -> kt::Node {
    if l.end == r.start {
        return kt::merge(np, l, r);
    }
    let l = kt::Node {
        end: r.start,
        ..l.clone()
    };
    kt::merge(np, &l, r)
}

fn joined(np: &kt::Params, l: &kt::Node, r: &kt::Node) -> kt::Node {
    #[cfg(test)]
    MERGES.set(MERGES.get() + 1);
    join(np, l, r)
}

/// The first index of `0..n` for which `below` does not hold.
fn first(n: usize, below: impl Fn(usize) -> bool) -> usize {
    let (mut a, mut b) = (0, n);
    while a < b {
        let m = a + (b - a) / 2;
        if below(m) {
            a = m + 1;
        } else {
            b = m;
        }
    }
    a
}

impl Middle {
    pub fn clear(&mut self) {
        *self = Middle::default();
    }

    /// The span merged, if any.
    pub fn span(&self) -> Option<(Nanos, Nanos)> {
        let start = self.front.last().or(self.back.as_ref())?.start;
        let end = self.back.as_ref().or(self.front.first())?.end;
        Some((start, end))
    }

    /// The unit `[from, to)` changed: every merge holding any of it is dropped, whether or not it held the reading. A
    /// unit coalesced since may lie across a merge's end, and what is merged must hold no part of a dirty unit.
    pub fn touched(&mut self, from: Nanos, to: Nanos) {
        let Some((start, end)) = self.span() else {
            return;
        };
        if to <= start || from >= end {
            return;
        }
        match &self.back {
            Some(b) if from >= b.start => self.back = None,
            _ => self.clear(),
        }
    }

    /// Drops the merges starting before `start`.
    pub fn pass(&mut self, start: Nanos) {
        while self.front.last().is_some_and(|n| n.start < start) {
            self.front.pop();
        }
        if self.front.is_empty() && self.back.as_ref().is_some_and(|b| b.start < start) {
            self.back = None;
        }
    }

    /// Brings the merges to exactly `parts`, whose changed units were reported and whose units before it were passed;
    /// false when they cannot be carried on and [`Middle::rebuild`] must.
    pub fn follow(&mut self, np: &kt::Params, parts: &impl Parts) -> bool {
        let n = parts.len();
        let Some((start, end)) = self.span() else {
            return false;
        };
        let lead = first(n, |i| parts.span(i).0 < start);
        let next = first(n, |i| parts.span(i).0 < end);
        // A merge can only be carried on from an edge of a unit.
        if lead > FRONT || lead == n || parts.span(lead).0 != start || parts.span(next - 1).1 > end
        {
            return false;
        }
        for i in (0..lead).rev() {
            self.lead(np, &parts.node(i));
        }
        for i in next..n {
            let u = parts.node(i);
            self.back = Some(match &self.back {
                Some(b) => joined(np, b, &u),
                None => u.into_owned(),
            });
        }
        true
    }

    /// Adds a unit in front of the span.
    fn lead(&mut self, np: &kt::Params, u: &kt::Node) {
        let n = match self.front.last() {
            Some(top) => joined(np, u, top),
            None => u.clone(),
        };
        self.front.push(n);
    }

    pub fn rebuild(&mut self, np: &kt::Params, parts: &impl Parts) {
        self.clear();
        let (n, young) = (parts.len(), parts.young());
        let merged = |a: usize, b: usize| {
            (a..b).fold(None, |acc: Option<kt::Node>, i| {
                let u = parts.node(i);
                Some(match acc {
                    Some(a) => joined(np, &a, &u),
                    None => u.into_owned(),
                })
            })
        };
        let own = young.min(FRONT);
        self.back = merged(young, n);
        self.front.extend(merged(own, young));
        for i in (0..own).rev() {
            self.lead(np, &parts.node(i));
        }
    }

    /// `acc` merged with the span.
    pub fn after(&self, np: &kt::Params, acc: kt::Node) -> kt::Node {
        self.front
            .last()
            .into_iter()
            .chain(&self.back)
            .fold(acc, |a, n| join(np, &a, n))
    }

    pub fn bytes(&self) -> usize {
        self.front.iter().chain(&self.back).map(node_bytes).sum()
    }
}
