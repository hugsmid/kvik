//! A fold's units: UTC minutes held raw or as nodes, and the quarter and hour nodes merged from them.

use crate::fold::Reading;
use kvik_model::types::{HOUR, MINUTE, Nanos, QUARTER};
use kvik_tree as kt;

/// A span of the fold: a minute, or a quarter or hour merged from aligned minutes. `raw` holds every reading of the
/// span when known; `node` caches their fold. Neither present means dirty: the span must be read again.
#[derive(Clone, Debug)]
pub(super) struct Unit {
    pub start: Nanos,
    pub end: Nanos,
    pub raw: Option<Vec<Reading>>,
    pub node: Option<kt::Node>,
}

impl Unit {
    pub fn minute(start: Nanos, raw: Vec<Reading>) -> Unit {
        Unit {
            start,
            end: start.saturating_add(MINUTE),
            raw: Some(raw),
            node: None,
        }
    }

    /// A unit over the node's span, its readings not held.
    pub fn of_node(n: kt::Node) -> Unit {
        Unit {
            start: n.start,
            end: n.end,
            raw: None,
            node: Some(n),
        }
    }

    /// A unit asked for as a node: dirty when it was not answered.
    pub fn asked(start: Nanos, end: Nanos, node: Option<kt::Node>) -> Unit {
        Unit {
            start,
            end,
            raw: None,
            node,
        }
    }

    pub fn dirty(&self) -> bool {
        self.raw.is_none() && self.node.is_none()
    }

    /// The last reading of the span, `Err` when the unit is dirty.
    pub fn last(&self) -> Result<Option<&Reading>, ()> {
        match (&self.raw, &self.node) {
            (Some(r), _) => Ok(r.last()),
            (None, Some(n)) => Ok(n.last.as_ref()),
            (None, None) => Err(()),
        }
    }

    /// The unit's node, folded from its readings when not cached. Only for a span that ends by the credit limit.
    pub fn node(&mut self, p: &kt::Params) -> &kt::Node {
        let (start, end) = (self.start, self.end);
        let raw = &self.raw;
        self.node.get_or_insert_with(|| {
            kt::fold(
                p,
                start,
                end,
                raw.as_deref()
                    .expect("a unit without a node holds its readings"),
            )
        })
    }

    /// Inserts, replaces or removes the reading at `t`; the cached node no longer holds.
    pub fn edit(&mut self, t: Nanos, r: Option<&Reading>) {
        if let Some(raw) = &mut self.raw {
            edit(raw, t, r);
        }
        self.node = None;
    }

    pub fn bytes(&self) -> usize {
        std::mem::size_of::<Unit>()
            + self
                .raw
                .as_ref()
                .map_or(0, |r| r.iter().map(reading_bytes).sum())
            + self.node.as_ref().map_or(0, node_bytes)
    }
}

pub(super) fn node_bytes(n: &kt::Node) -> usize {
    std::mem::size_of::<kt::Node>()
        + n.first.as_ref().map_or(0, reading_bytes)
        + n.last.as_ref().map_or(0, reading_bytes)
}

pub(super) fn reading_bytes(r: &Reading) -> usize {
    std::mem::size_of::<Reading>()
        + match &r.1 {
            kt::Value::Text(s) => s.capacity(),
            _ => 0,
        }
}

/// Inserts, replaces or removes the reading at `t` in readings held in `t` order.
pub(super) fn edit(raw: &mut Vec<Reading>, t: Nanos, r: Option<&Reading>) {
    debug_assert!(
        r.is_none_or(|r| r.0 == t),
        "a touch carries the reading at its own t"
    );
    let i = raw.partition_point(|(x, _)| *x < t);
    let here = raw.get(i).is_some_and(|(x, _)| *x == t);
    match (r, here) {
        (Some(r), true) => raw[i] = r.clone(),
        (Some(r), false) => raw.insert(i, r.clone()),
        (None, true) => {
            raw.remove(i);
        }
        (None, false) => {}
    }
}

pub(super) fn minute_floor(t: Nanos) -> Nanos {
    t.saturating_sub(t.rem_euclid(MINUTE))
}

/// Minute units over `[from, to)` (both minute edges) holding `readings`, which lie in that span in `t` order.
pub(super) fn minutes(from: Nanos, to: Nanos, readings: &[Reading]) -> Vec<Unit> {
    let mut out = Vec::new();
    let mut rest = readings;
    let mut m = from;
    while m < to {
        let end = m.saturating_add(MINUTE);
        let k = rest.partition_point(|(t, _)| *t < end);
        out.push(Unit::minute(m, rest[..k].to_vec()));
        rest = &rest[k..];
        m = end;
    }
    debug_assert!(rest.is_empty(), "readings outside the minutes");
    out
}

/// When the middle holds more than `minutes` minute units, every aligned quarter of clean minute nodes is merged
/// into one node; likewise aligned hours of quarter nodes above `quarters` quarter units (`kt::merge` equals the
/// fold over the union, spec §5.3).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Coalesce {
    pub minutes: usize,
    pub quarters: usize,
}

impl Default for Coalesce {
    fn default() -> Self {
        Coalesce {
            minutes: 32,
            quarters: 6,
        }
    }
}

/// Coalesces `middle`, whose clean units are nodes without readings; a run holding a dirty unit stays as it is.
pub(super) fn coalesce(p: &kt::Params, c: Coalesce, middle: &mut Vec<Unit>) {
    for (from, len, limit) in [(MINUTE, QUARTER, c.minutes), (QUARTER, HOUR, c.quarters)] {
        let size = |u: &Unit| u.end - u.start == from;
        if middle.iter().filter(|u| size(u)).count() <= limit {
            continue;
        }
        let per = usize::try_from(len / from).expect("small ratio");
        let mut out = Vec::with_capacity(middle.len());
        let mut i = 0;
        while i < middle.len() {
            let u = &middle[i];
            let run = &middle[i..(i + per).min(middle.len())];
            let whole = u.start.rem_euclid(len) == 0
                && run.len() == per
                && run.iter().all(|u| size(u) && u.node.is_some())
                && run
                    .last()
                    .is_some_and(|l| l.end == u.start.saturating_add(len));
            if whole {
                let node = kt::merge_all(p, u.start, run.iter().filter_map(|u| u.node.as_ref()));
                out.push(Unit::of_node(node));
                i += per;
            } else {
                out.push(u.clone());
                i += 1;
            }
        }
        *middle = out;
    }
}

/// Readings held raw by `units`.
#[cfg(test)]
pub(super) fn raw_readings(units: &[Unit]) -> usize {
    units
        .iter()
        .filter_map(|u| u.raw.as_ref())
        .map(Vec::len)
        .sum()
}
