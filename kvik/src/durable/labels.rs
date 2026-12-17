//! The label index (design series-labels A1.5 "In memory", A1.6 `LabelIndex`):
//! the kept label changes by position, persistent so a view's clone copies no
//! version. Every answer equals the reference model's `LabelLog` over the same
//! rows; limits are checked by [`LabelIndex::plan`] only, never by a load.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::sync::Arc;

use kvik_log::writer::Position as LogPos;

use super::read::pmap::PMap;

const MAX_KEY_LEN: usize = 63;
const MAX_VALUE_LEN: usize = 255;
const MAX_ITEMS: usize = 64;
const MAX_KEYS_PER_SERIES: usize = 64;
const RESERVED_KEYS: [&str; 6] = ["site", "area", "device", "metric", "month", "series"];
const RESERVED_PREFIX: &str = "kvik_";

/// One item of a label change (`format.md` A.6 type 10 field 70 `op`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LabelOp {
    Set(String),
    Remove,
    Withdraw,
}

/// One kept label change; `from` `None` is effective `Always`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LabelRow {
    pub pos: LogPos,
    pub recorded_at: i64,
    pub id: u32,
    pub from: Option<i64>,
    pub items: Vec<(String, LabelOp)>,
}

/// Which versions a read takes (spec §2.3 Label views).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LabelView {
    Current,
    AsOf(LogPos),
    AsOfTime(i64),
}

/// One version of a series' history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LabelVersion {
    pub key: String,
    pub from: Option<i64>,
    pub pos: LogPos,
    pub recorded_at: i64,
    pub item: LabelOp,
    pub superseded: bool,
}

/// The configurable label limits (spec §2.1 Labels).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Limits {
    pub versions_per_series: u64,
    pub versions: u64,
    pub bytes: u64,
}

/// One label call, or the labels a new definition carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Call {
    Set {
        id: u32,
        from: Option<i64>,
        items: Vec<(String, LabelOp)>,
    },
    Declare {
        id: u32,
        labels: Vec<(String, String)>,
        now: i64,
    },
    /// A series defined in the same batch, so not yet in `defined`.
    Define {
        id: u32,
        labels: Vec<(String, String)>,
    },
}

/// One entry a plan appends: series, effective time and items.
pub(crate) type Planned = (u32, Option<i64>, Vec<(String, LabelOp)>);

/// The entries a call appends, in order, and the highest stored version an
/// item duplicated: the call resolves once both are durable (Q-1040).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Plan {
    pub entries: Vec<Planned>,
    pub recorded: u32,
    pub duplicates: u32,
    pub matched: Option<LogPos>,
}

/// Which store-wide limit a call would pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StoreLimit {
    Versions,
    Bytes,
}

/// Why a call is refused; a refused call appends nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LabelError {
    UnknownSeries(u32),
    BadKey { key: String },
    Reserved { key: String },
    BadValue { key: String },
    Duplicate { key: String },
    TooManyItems,
    TooManyKeys { limit: usize },
    SeriesLimit { limit: u64 },
    StoreLimit { which: StoreLimit, limit: u64 },
}

/// A load whose rows do not rise by position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NotRising {
    pub after: LogPos,
    pub at: LogPos,
}

#[derive(Debug, PartialEq)]
struct Row {
    recorded_at: i64,
    from: Option<i64>,
    items: Vec<(String, LabelOp)>,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Series {
    rows: PMap<LogPos, Arc<Row>>,
    versions: u64,
    keys: Arc<BTreeSet<String>>,
}

/// The kept label changes of one generation chain, by position.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct LabelIndex {
    series: PMap<u32, Series>,
    /// `(max recorded_at up to the row, pos)`: rising with `pos`, so the
    /// prefix an `AsOfTime` view takes is a range (the model's take-while).
    ceilings: PMap<(i64, LogPos), ()>,
    last: Option<LogPos>,
    versions: u64,
    bytes: u64,
}

const TOP: LogPos = LogPos {
    generation: u32::MAX,
    sequence: u64::MAX,
};

/// Encoded length of a type 10 entry with header and padding (Q-1022).
fn entry_bytes(from: Option<i64>, items: &[(String, LabelOp)]) -> u64 {
    let pad4 = |n: u64| n.div_ceil(4) * 4;
    let mut fields = 8 + if from.is_some() { 12 } else { 0 };
    for (key, op) in items {
        let value = match op {
            LabelOp::Set(v) => v.len() as u64,
            LabelOp::Remove | LabelOp::Withdraw => 0,
        };
        fields += 4 + pad4(2 + key.len() as u64 + value);
    }
    8 + fields.div_ceil(8) * 8
}

fn key_ok(key: &str) -> bool {
    let b = key.as_bytes();
    (1..=MAX_KEY_LEN).contains(&b.len())
        && b[0].is_ascii_lowercase()
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_')
}

fn value_ok(value: &str) -> bool {
    (1..=MAX_VALUE_LEN).contains(&value.len())
        && !value.chars().any(|c| c <= '\u{1f}' || c == '\u{7f}')
}

/// Q-1023's order: grammar, reservation, value, a key once, then the count.
fn check(items: &[(String, LabelOp)]) -> Result<(), LabelError> {
    let mut seen = BTreeSet::new();
    for (key, op) in items {
        if !key_ok(key) {
            return Err(LabelError::BadKey { key: key.clone() });
        }
        if RESERVED_KEYS.contains(&key.as_str()) || key.starts_with(RESERVED_PREFIX) {
            return Err(LabelError::Reserved { key: key.clone() });
        }
        if let LabelOp::Set(v) = op
            && !value_ok(v)
        {
            return Err(LabelError::BadValue { key: key.clone() });
        }
        if !seen.insert(key.as_str()) {
            return Err(LabelError::Duplicate { key: key.clone() });
        }
    }
    if items.len() > MAX_ITEMS {
        return Err(LabelError::TooManyItems);
    }
    Ok(())
}

fn sets(labels: &[(String, String)]) -> Vec<(String, LabelOp)> {
    labels
        .iter()
        .map(|(k, v)| (k.clone(), LabelOp::Set(v.clone())))
        .collect()
}

impl LabelIndex {
    /// The index of `rows`, which must rise by position.
    pub(crate) fn load(rows: impl IntoIterator<Item = LabelRow>) -> Result<Self, NotRising> {
        let mut index = LabelIndex::default();
        for row in rows {
            if let Some(after) = index.last
                && row.pos <= after
            {
                return Err(NotRising { after, at: row.pos });
            }
            index.apply(row);
        }
        Ok(index)
    }

    /// Applies one acknowledged row above every row held.
    pub(crate) fn apply(&mut self, row: LabelRow) {
        debug_assert!(self.last.is_none_or(|l| row.pos > l), "label rows rise");
        let ceiling = self
            .ceilings
            .last()
            .map_or(row.recorded_at, |((c, _), _)| (*c).max(row.recorded_at));
        self.ceilings.insert((ceiling, row.pos), ());
        self.last = Some(row.pos);
        self.versions += row.items.len() as u64;
        self.bytes += entry_bytes(row.from, &row.items);
        let s = self.series.get_or_insert_with(row.id, Series::default);
        s.versions += row.items.len() as u64;
        if row.items.iter().any(|(k, _)| !s.keys.contains(k)) {
            let keys = Arc::make_mut(&mut s.keys);
            keys.extend(row.items.iter().map(|(k, _)| k.clone()));
        }
        s.rows.insert(
            row.pos,
            Arc::new(Row {
                recorded_at: row.recorded_at,
                from: row.from,
                items: row.items,
            }),
        );
    }

    /// The highest position a view knows; `None` knows nothing.
    fn known(&self, v: LabelView) -> Option<LogPos> {
        match v {
            LabelView::Current => self.last,
            LabelView::AsOf(p) => Some(p),
            LabelView::AsOfTime(t) => self
                .ceilings
                .range(Bound::Unbounded, Bound::Included(&(t, TOP)))
                .next_back()
                .map(|((_, p), _)| *p),
        }
    }

    /// The current item of each `(key, from)` among a series' versions at
    /// or below `known`: the one of highest position.
    fn current(
        &self,
        id: u32,
        known: Option<LogPos>,
    ) -> BTreeMap<(&str, Option<i64>), (LogPos, &LabelOp)> {
        let mut out = BTreeMap::new();
        let (Some(s), Some(known)) = (self.series.get(&id), known) else {
            return out;
        };
        for (pos, row) in s.rows.range(Bound::Unbounded, Bound::Included(&known)) {
            for (key, op) in &row.items {
                out.insert((key.as_str(), row.from), (*pos, op));
            }
        }
        out
    }

    fn in_force(&self, id: u32, t: i64, v: LabelView) -> BTreeMap<&str, (LogPos, &str)> {
        let mut latest: BTreeMap<&str, (Option<i64>, LogPos, &LabelOp)> = BTreeMap::new();
        for ((key, from), (pos, op)) in self.current(id, self.known(v)) {
            if from.is_some_and(|f| f > t) || *op == LabelOp::Withdraw {
                continue;
            }
            if latest.get(key).is_none_or(|(f, _, _)| from > *f) {
                latest.insert(key, (from, pos, op));
            }
        }
        latest
            .into_iter()
            .filter_map(|(key, (_, pos, op))| match op {
                LabelOp::Set(v) => Some((key, (pos, v.as_str()))),
                LabelOp::Remove | LabelOp::Withdraw => None,
            })
            .collect()
    }

    /// The labels in force on `id` at event time `now` under `v`; none for
    /// a series with no definition.
    pub(crate) fn labels_at(
        &self,
        defined: impl Fn(u32) -> bool,
        id: u32,
        now: i64,
        v: LabelView,
    ) -> BTreeMap<String, String> {
        if !defined(id) {
            return BTreeMap::new();
        }
        self.in_force(id, now, v)
            .into_iter()
            .map(|(k, (_, v))| (k.to_string(), v.to_string()))
            .collect()
    }

    /// Every version of `id` in position order, item order within a row.
    pub(crate) fn history(&self, defined: impl Fn(u32) -> bool, id: u32) -> Vec<LabelVersion> {
        let Some(s) = self.series.get(&id).filter(|_| defined(id)) else {
            return Vec::new();
        };
        let mut out: Vec<LabelVersion> = Vec::new();
        let mut last: BTreeMap<(&str, Option<i64>), usize> = BTreeMap::new();
        for (pos, row) in s.rows.iter() {
            for (key, op) in &row.items {
                if let Some(i) = last.insert((key.as_str(), row.from), out.len()) {
                    out[i].superseded = true;
                }
                out.push(LabelVersion {
                    key: key.clone(),
                    from: row.from,
                    pos: *pos,
                    recorded_at: row.recorded_at,
                    item: op.clone(),
                    superseded: false,
                });
            }
        }
        out
    }

    fn now_labels(
        &self,
        defined: impl Fn(u32) -> bool,
        now: i64,
    ) -> impl Iterator<Item = BTreeMap<&str, (LogPos, &str)>> {
        self.series
            .iter()
            .filter(move |(id, _)| defined(**id))
            .map(move |(id, _)| self.in_force(*id, now, LabelView::Current))
    }

    /// Each key carried now by a defined series, with the count of series.
    pub(crate) fn keys(&self, defined: impl Fn(u32) -> bool, now: i64) -> BTreeMap<String, u32> {
        let mut out = BTreeMap::new();
        for labels in self.now_labels(defined, now) {
            for key in labels.into_keys() {
                *out.entry(key.to_string()).or_insert(0) += 1;
            }
        }
        out
    }

    /// Each value of `key` carried now, with the count of series.
    pub(crate) fn values(
        &self,
        defined: impl Fn(u32) -> bool,
        key: &str,
        now: i64,
    ) -> BTreeMap<String, u32> {
        let mut out = BTreeMap::new();
        for labels in self.now_labels(defined, now) {
            if let Some((_, v)) = labels.get(key) {
                *out.entry(v.to_string()).or_insert(0) += 1;
            }
        }
        out
    }

    /// Rows whose series has no definition (`orphaned_label_entries`).
    pub(crate) fn orphaned(&self, defined: impl Fn(u32) -> bool) -> u64 {
        self.series
            .iter()
            .filter(|(id, _)| !defined(**id))
            .map(|(_, s)| s.rows.len() as u64)
            .sum()
    }

    /// What `calls` would append, as one batch: every call's checks in
    /// order, then the duplicate rule against the current version at exactly
    /// `(series, key, from)` (earlier entries of the batch included), then
    /// the limits over the whole call (Q-1023, Q-1024, Q-1041).
    pub(crate) fn plan(
        &self,
        limits: &Limits,
        defined: impl Fn(u32) -> bool,
        calls: &[Call],
    ) -> Result<Plan, LabelError> {
        for call in calls {
            match call {
                Call::Set { id, items, .. } => {
                    if !defined(*id) {
                        return Err(LabelError::UnknownSeries(*id));
                    }
                    check(items)?;
                }
                Call::Declare { id, labels, .. } => {
                    if !defined(*id) {
                        return Err(LabelError::UnknownSeries(*id));
                    }
                    check(&sets(labels))?;
                }
                Call::Define { labels, .. } => check(&sets(labels))?,
            }
        }
        let base = self.last;
        let mut next = self.clone();
        let mut plan = Plan::default();
        let mut pos = base.unwrap_or_default();
        for call in calls {
            let (id, from, asked, in_force) = match call {
                Call::Set { id, from, items } => (*id, *from, items.clone(), 0),
                Call::Define { id, labels } => (*id, None, sets(labels), 0),
                Call::Declare { id, labels, now } => {
                    let held = next.in_force(*id, *now, LabelView::Current);
                    let mut change = Vec::new();
                    for (k, v) in labels {
                        match held.get(k.as_str()) {
                            Some((at, value)) if value == v => {
                                if Some(*at) <= base {
                                    plan.matched = plan.matched.max(Some(*at));
                                }
                            }
                            _ => change.push((k.clone(), LabelOp::Set(v.clone()))),
                        }
                    }
                    let matched = (labels.len() - change.len()) as u32;
                    (*id, Some(*now), change, matched)
                }
            };
            plan.duplicates += in_force;
            let current = next.current(id, next.last);
            let mut items = Vec::new();
            for (key, op) in asked {
                match current.get(&(key.as_str(), from)) {
                    Some((at, held)) if **held == op => {
                        plan.duplicates += 1;
                        if Some(*at) <= base {
                            plan.matched = plan.matched.max(Some(*at));
                        }
                    }
                    _ => items.push((key, op)),
                }
            }
            if items.is_empty() {
                continue;
            }
            plan.recorded += items.len() as u32;
            pos.sequence += 1;
            plan.entries.push((id, from, items.clone()));
            next.apply(LabelRow {
                pos,
                recorded_at: i64::MAX,
                id,
                from,
                items,
            });
        }
        let grown: BTreeSet<u32> = plan.entries.iter().map(|(id, _, _)| *id).collect();
        for id in &grown {
            let s = next.series.get(id).expect("grown series held");
            if s.keys.len() > MAX_KEYS_PER_SERIES {
                return Err(LabelError::TooManyKeys {
                    limit: MAX_KEYS_PER_SERIES,
                });
            }
            if s.versions > limits.versions_per_series {
                return Err(LabelError::SeriesLimit {
                    limit: limits.versions_per_series,
                });
            }
        }
        if !grown.is_empty() && next.versions > limits.versions {
            return Err(LabelError::StoreLimit {
                which: StoreLimit::Versions,
                limit: limits.versions,
            });
        }
        if !grown.is_empty() && next.bytes > limits.bytes {
            return Err(LabelError::StoreLimit {
                which: StoreLimit::Bytes,
                limit: limits.bytes,
            });
        }
        Ok(plan)
    }
}

#[cfg(test)]
#[path = "labels/tests.rs"]
mod tests;
