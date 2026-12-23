//! The released facts' part of the series directory's fold at a start from the log (`format.md` A.18, `spec.md` §3
//! Seeded start): the state of the facts at positions below the kept log's first, from the compacted files.

use std::collections::BTreeMap;
use std::path::Path;

use kvik_log::entries::{Entry, Versioning};
use kvik_log::writer::Position as LogPos;

use crate::durable::derived::{self, Hook, state::State};
use crate::durable::index::{Index, Stored};
use crate::durable::loss::Latch;
use crate::durable::read::chunk_source::{Carried, ChunkSource, SeriesBelow, row_bytes};
use crate::durable::read::chunks::Chunks;
use crate::durable::read::source::{Pass, Read, Source};
use crate::env::Env;

pub(super) const TOP: LogPos = LogPos {
    generation: u32::MAX,
    sequence: u64::MAX,
};

/// Bytes of rows held at a time, for a group and again for each series of it; tests reach it with a few hundred rows.
const BUDGET: u64 = if cfg!(test) { 16 << 10 } else { 64 << 20 };
/// Series whose newest rows are read together, and the span of `t` those may lie in.
const GROUP: usize = 256;
const HOUR: i64 = 3_600_000_000_000;
/// The first span read back below a series' newest rows; each further one is eight times as long.
const SPAN: i64 = HOUR / 60;

/// A compacted file that is needed cannot be read.
struct Unreadable;

/// Gives the hook's fold the state of the facts only the compacted files hold, unless it continues a directory,
/// which has it, and the deliverer their last arrivals. A needed file that cannot be read leaves the run without a
/// series directory (Q-13621).
#[allow(clippy::too_many_arguments)]
pub(super) fn complete(
    hook: &Hook,
    env: &Env,
    dir: &Path,
    store_id: [u8; 16],
    index: &Index,
    restored: &mut crate::durable::deliver::Below,
    latch: &Latch,
    now: i64,
) {
    let Some(compacted) = &restored.compacted else {
        return;
    };
    let bound = index.first().unwrap_or(TOP);
    let mut entries: Vec<(LogPos, &Entry)> = restored
        .rows
        .iter()
        .filter(|(p, _, _)| *p < bound)
        .map(|(p, _, e)| (*p, e))
        .collect();
    entries.sort_by_key(|(p, _)| *p);
    hook.fold.seed_entries(entries);
    let unkept = |id: u32| index.latest_t(id).is_none();
    if hook.fold.continued() {
        restored.arrivals = hook.fold.arrivals();
        restored.arrivals.retain(|id, _| unkept(*id));
        return;
    }
    if compacted.damaged_below {
        derived::passed_over(hook);
    }
    if hook.fold.broken() {
        return;
    }
    let Ok(chunks) = Chunks::try_read(&*env.fs, dir, &store_id, u64::MAX) else {
        derived::passed_over(hook);
        return;
    };
    let mut files = Released {
        source: ChunkSource {
            fs: &*env.fs,
            dir,
            store_id,
            chunks: &chunks,
            history: true,
            latch,
            blocks: 0,
            carried: &Carried::default(),
        },
        upto: before(bound),
        now,
    };
    match files.states(index, &compacted.below) {
        Ok((states, arrivals)) => {
            hook.fold.below(states, now);
            restored.arrivals = arrivals;
        }
        Err(Unreadable) => derived::passed_over(hook),
    }
}

/// The position before `p`, which is above the origin.
fn before(p: LogPos) -> LogPos {
    match p.sequence.checked_sub(1) {
        Some(sequence) => LogPos { sequence, ..p },
        None => LogPos {
            generation: p.generation.saturating_sub(1),
            sequence: u64::MAX,
        },
    }
}

/// A series whose newest fact, or the one its lateness reference is of, may be a released one.
struct Quiet {
    id: u32,
    below: SeriesBelow,
    versioned: bool,
    /// The released rows read, every one with `t` from `from` on; `None` before any is.
    rows: Vec<Stored>,
    from: Option<i64>,
}

struct Released<'a> {
    source: ChunkSource<'a>,
    /// The last position below the kept log.
    upto: LogPos,
    now: i64,
}

type States = (BTreeMap<u32, State>, BTreeMap<u32, i64>);

impl Released<'_> {
    fn states(
        &mut self,
        index: &Index,
        below: &BTreeMap<u32, SeriesBelow>,
    ) -> Result<States, Unreadable> {
        let mut states = BTreeMap::new();
        let mut arrivals = BTreeMap::new();
        let mut quiet = Vec::new();
        for (&id, &below) in below {
            // A kept fact at the released facts' latest `t` may be outranked by the released one (spec §2.4).
            if index.latest_t(id) <= Some(below.max_t)
                || index.lateness_reference(id) <= Some(below.max_t)
            {
                quiet.push(Quiet {
                    id,
                    below,
                    versioned: index
                        .registry()
                        .get(id)
                        .is_some_and(|s| s.def.versioning != Versioning::None),
                    rows: Vec::new(),
                    from: None,
                });
            } else {
                let mut st = State::default();
                st.unread_to(below.max_t, self.now);
                states.insert(id, st);
            }
        }
        quiet.sort_by_key(|q| q.below.max_t);
        let mut rest = &mut quiet[..];
        while let Some(first) = rest.first() {
            let from = first.below.max_t;
            let n = rest
                .iter()
                .take(GROUP)
                .take_while(|q| q.below.max_t.saturating_sub(from) < HOUR)
                .count();
            let (group, tail) = rest.split_at_mut(n);
            self.newest(group, from)?;
            for q in group {
                let mut st = self.state(q)?;
                // With no kept fact the last one is released, unless the kept log lost it: no row is found (Q-13622).
                if index.latest_t(q.id).is_none() {
                    let last = self.last(q)?;
                    st.arrived(&last);
                    if !self.outranked(&last)? {
                        arrivals.insert(q.id, last.received_at);
                    }
                }
                states.insert(q.id, st);
                q.rows = Vec::new();
            }
            rest = tail;
        }
        Ok((states, arrivals))
    }

    /// The rows of `series` with `t` in `from..=to` above position `above`; `None` when they pass `budget`.
    fn read(
        &mut self,
        series: &[u32],
        (from, to): (i64, i64),
        above: Option<LogPos>,
        budget: u64,
    ) -> Result<Option<Vec<Stored>>, Unreadable> {
        let pass = Pass {
            series,
            from,
            to,
            above,
            upto: self.upto,
            revisions: true,
        };
        match self.source.read(&pass, budget, 0) {
            Ok(Read::Rows(rows)) => Ok(Some(rows)),
            Ok(Read::TooMany) => Ok(None),
            Err(_) => Err(Unreadable),
        }
    }

    /// Reads the rows of `group` from `from` on together; when they pass the budget, [`Released::state`] reads each
    /// series alone.
    fn newest(&mut self, group: &mut [Quiet], from: i64) -> Result<(), Unreadable> {
        let mut ids: Vec<u32> = group.iter().map(|q| q.id).collect();
        ids.sort_unstable();
        let to = group.iter().map(|q| q.below.max_t).max().unwrap_or(from);
        let Some(rows) = self.read(&ids, (from, to), None, BUDGET)? else {
            return Ok(());
        };
        let mut by_id: BTreeMap<u32, Vec<Stored>> = BTreeMap::new();
        for row in rows {
            by_id.entry(row.row.series_id).or_default().push(row);
        }
        for q in group {
            q.rows = by_id.remove(&q.id).unwrap_or_default();
            q.from = Some(from);
        }
        Ok(())
    }

    /// The state of `q`'s released facts, read back until they hold a current good fact and the one the lateness
    /// reference is of. When as many rows as the budget holds have no such good fact, the state is unsure and only
    /// the reference is looked for further back, since the next start takes it as exact.
    fn state(&mut self, q: &mut Quiet) -> Result<State, Unreadable> {
        let (min_t, max_t) = (q.below.min_t, q.below.max_t);
        let (mut to, mut span) = match q.from {
            Some(from) => (from.saturating_sub(1), SPAN),
            None => (max_t, 0),
        };
        let mut held: u64 = q.rows.iter().map(|r| row_bytes(&r.row)).sum();
        let mut full = false;
        let mut reference = reference_of(&q.rows);
        let mut whole = q.from.is_some_and(|from| from <= min_t);
        while !whole && !(reference.is_some() && (full || q.has_current(self.now))) {
            let from = to.saturating_sub(span).max(min_t);
            match self.read(&[q.id], (from, to), None, BUDGET.saturating_sub(held))? {
                Some(rows) => {
                    reference = reference.max(reference_of(&rows));
                    if !full {
                        held += rows.iter().map(|r| row_bytes(&r.row)).sum::<u64>();
                        q.rows.extend(rows);
                    }
                    whole = from <= min_t;
                    to = from.saturating_sub(1);
                    span = span.max(SPAN / 8).saturating_mul(8);
                }
                None if held > 0 => (full, held) = (true, 0),
                None if from < to => span = to.saturating_sub(from) / 2,
                None => return Err(Unreadable),
            }
        }
        let mut st = q.folded();
        if full {
            st.unread_to(max_t, self.now);
            if let Some(t) = reference {
                st.refer(t);
            }
        }
        Ok(st)
    }

    /// The released fact of `q` at its highest position, whatever its `t`.
    fn last(&mut self, q: &Quiet) -> Result<Stored, Unreadable> {
        let SeriesBelow { last, last_t, .. } = q.below;
        if let Some(r) = q.rows.iter().find(|r| r.position == last) {
            return Ok(r.clone());
        }
        self.read(&[q.id], last_t, Some(before(last)), BUDGET)?
            .and_then(|mut rows| rows.pop())
            .ok_or(Unreadable)
    }

    /// Whether an earlier fact of its key outranks `last` (`spec.md` §4 Outranked facts).
    fn outranked(&mut self, last: &Stored) -> Result<bool, Unreadable> {
        let Some(c) = last.row.changed_at else {
            return Ok(false);
        };
        let t = last.row.t;
        let rows = self
            .read(&[last.row.series_id], (t, t), None, BUDGET)?
            .ok_or(Unreadable)?;
        Ok(rows
            .iter()
            .any(|r| r.position < last.position && r.row.changed_at.is_some_and(|b| b > c)))
    }
}

impl Quiet {
    fn folded(&mut self) -> State {
        self.rows.sort_by_key(|r| r.position);
        State::of_released(&self.rows, self.versioned)
    }

    fn has_current(&mut self, now: i64) -> bool {
        self.folded().promoted(now, self.versioned).0.is_some()
    }
}

/// The lateness reference among `rows` (spec §2.2).
fn reference_of(rows: &[Stored]) -> Option<i64> {
    rows.iter()
        .filter(|r| !r.row.flags.future && !r.row.flags.unsynced_clock)
        .map(|r| r.row.t)
        .max()
}
