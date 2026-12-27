//! Scores an alarm run from its journal alone: conditions are evaluated here from the acknowledged readings, never by
//! the store's own code, and compared with what the consumer was told (`docs/benchmarks.md` L6, Q-12813).

use std::collections::{BTreeMap, BTreeSet};

use super::journal::{Cause, Event, GateKey, Key, Rule};
use super::truth::{Change, Place, Sent, Truth, step};

/// Nanoseconds by which the store's clock readings may differ from the journal's for one event.
const SLACK: i64 = 5_000_000;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Score {
    pub kills: usize,
    /// Handles taken, and those that reached the resync ending their resume.
    pub taken: usize,
    pub resumed: usize,
    pub reset_points: usize,
    /// Funnel conditions that became true while the consumer was away, reported as transitions on resume.
    pub on_resume: usize,
    /// Rising transitions delivered live.
    pub live: usize,
    /// Reported again after a delivery whose confirmation had not returned (allowed: at least once).
    pub resent: usize,
    /// Reported again although confirmed.
    pub twice: usize,
    /// True and not reported.
    pub lost: usize,
    /// Any other state reported that the readings do not give.
    pub wrong: usize,
    /// True and cleared again before the resume: not promised by the specification.
    pub cleared: usize,
    /// As `cleared`, during the catch-up after the resume's resync.
    pub cleared_catching_up: usize,
    /// Rose, then fell between the levels, unconfirmed at the resume: false by spec §6 until it leaves the band.
    pub between: usize,
    pub gates_expected: usize,
    /// Levels a reset point seeded again without a transition (Q-2170): told by the resync's state alone.
    pub gates_reseeded: usize,
    pub gates_on_resume: usize,
    pub gates_live: usize,
    pub gates_resent: usize,
    pub gates_twice: usize,
    pub gates_lost: usize,
    pub gates_wrong: usize,
    pub facts: usize,
    /// Fact deliveries beyond the first (allowed: at least once).
    pub facts_again: usize,
    pub facts_lost: usize,
    /// Committed before the handle was taken, delivered without `replayed`.
    pub unflagged: usize,
    /// Sent after the consumer was live again, delivered as `replayed`.
    pub flagged_live: usize,
    /// The store's `transitions_not_delivered`, `transitions_not_replayed` and `gates_reseeded`, as last read before
    /// each kill.
    pub counts: [u64; 3],
    /// Each failure, with its place.
    pub problems: Vec<String>,
}

impl Score {
    pub fn failures(&self) -> usize {
        self.twice
            + self.lost
            + self.wrong
            + self.gates_twice
            + self.gates_lost
            + self.gates_wrong
            + self.facts_lost
            + self.unflagged
            + self.flagged_live
    }
}

/// One condition funnel as the consumer knows it.
struct Funnel {
    rule: Rule,
    series: u32,
    /// The last state whose confirmation returned.
    latch: Option<bool>,
    /// States delivered since and not confirmed.
    pending: BTreeSet<bool>,
    /// The state told in this attachment, once resumed.
    told: Option<bool>,
    /// Readings of the series accounted for.
    settled: usize,
    /// Until this reading the consumer was catching up; checked once passed.
    zone: Option<(usize, usize)>,
    /// Places of the rising transitions told in the zone.
    rises: Vec<Place>,
}

impl Funnel {
    fn latches(&self) -> BTreeSet<bool> {
        let mut s = self.pending.clone();
        s.insert(self.latch.unwrap_or(false));
        s
    }

    /// The states the readings allow at an instant within `from..=to`, over the first `k` readings. A hold is timed
    /// from its reading's timestamp at a resume, `live` from its arrival (spec §4 Timers).
    fn states(
        &self,
        l: &[Sent],
        k: usize,
        latch: bool,
        (from, to): (i64, i64),
        live: bool,
    ) -> BTreeSet<bool> {
        let Some(last) = k.checked_sub(1).map(|i| l[i]) else {
            return BTreeSet::from([latch]);
        };
        // A state that became true at some time within the bounds may be seen either way.
        let since = |earliest: i64, latest: i64, n: i64| {
            let mut s = BTreeSet::new();
            if to.saturating_add(SLACK) - earliest >= n {
                s.insert(true);
            }
            if from - SLACK - latest < n {
                s.insert(false);
            }
            s
        };
        match self.rule {
            Rule::Threshold { on, clear } => BTreeSet::from([step(latch, last.value, on, clear)]),
            Rule::Held { above, n } => {
                let run = l[..k].iter().rev().take_while(|s| s.value > above).count();
                if run == 0 {
                    return BTreeSet::from([false]);
                }
                let first = l[k - run];
                let latest = if live { first.acked } else { first.key.1 };
                since(first.key.1, latest, n)
            }
            Rule::Stale { after } => since(last.sent, last.acked, after),
            Rule::Level { .. } => unreachable!("gates are scored by their ids"),
        }
    }

    /// The states a timed funnel may be in between the `k`th reading and the next one's evaluation, which runs the
    /// timers first; from just before that evaluation if `due`.
    fn timed(&self, l: &[Sent], k: usize, due: bool) -> BTreeSet<bool> {
        let next = l.get(k);
        let to = next.map_or(i64::MAX, |s| s.acked);
        let from = match next.filter(|_| due) {
            Some(s) => s.sent,
            None => k.checked_sub(1).map_or(0, |i| l[i].sent),
        };
        self.states(l, k, false, (from, to), true)
    }

    /// Whether the condition was certainly true at some time and false again, within the readings `from..to`.
    fn cleared(&self, l: &[Sent], from: usize, to: usize) -> Vec<usize> {
        let latch = self.latches().contains(&true);
        let mut out = Vec::new();
        match self.rule {
            Rule::Threshold { on, clear } => {
                let (mut state, mut rose) = (latch, None);
                for (i, s) in l.iter().enumerate().take(to).skip(from) {
                    let new = step(state, s.value, on, clear);
                    if new && !state {
                        rose = Some(i);
                    } else if !new && state {
                        out.extend(rose.take());
                    }
                    state = new;
                }
            }
            Rule::Held { above, n } => {
                let mut start: Option<usize> = None;
                for (i, s) in l.iter().enumerate().take(to) {
                    if s.value > above {
                        start.get_or_insert(i);
                    } else if let Some(a) = start.take()
                        && i >= from
                        && s.sent - l[a].acked >= n + SLACK
                        && !(latch && a < from)
                    {
                        out.push(a);
                    }
                }
            }
            Rule::Stale { after } => {
                for i in from.max(1)..to {
                    if l[i].sent - l[i - 1].acked >= after + SLACK && !(latch && i == from) {
                        out.push(i - 1);
                    }
                }
            }
            Rule::Level { .. } => unreachable!("gates are scored by their ids"),
        }
        out
    }
}

struct Run<'a> {
    events: &'a [Event],
    truth: Truth,
    funnels: BTreeMap<u32, Funnel>,
    gates: BTreeMap<GateKey, Vec<(bool, usize)>>,
    /// Journal indexes of confirmations' deliveries that returned.
    confirmed: BTreeSet<usize>,
    facts: BTreeMap<Key, usize>,
    states: Vec<(u32, bool, bool)>,
    instances: Vec<(u32, Option<u8>)>,
    levels: BTreeMap<u32, (u32, Vec<Change>)>,
    /// The last delivery journalled, awaiting its confirmation.
    last: Option<usize>,
    take: (usize, i64),
    resumed: bool,
    /// Where the first delivery not flagged came after the resume.
    live_from: Option<usize>,
    counts: [u64; 3],
    out: Score,
}

/// Scores a whole run, which must have ended with the store drained.
pub fn score(events: &[Event]) -> Score {
    let mut r = Run {
        events,
        truth: Truth::new(events),
        funnels: BTreeMap::new(),
        gates: BTreeMap::new(),
        confirmed: BTreeSet::new(),
        facts: BTreeMap::new(),
        states: Vec::new(),
        instances: Vec::new(),
        levels: BTreeMap::new(),
        last: None,
        take: (0, 0),
        resumed: false,
        live_from: None,
        counts: [0; 3],
        out: Score::default(),
    };
    for (i, e) in events.iter().enumerate() {
        r.event(i, e);
    }
    r.gates();
    r.facts();
    r.out
}

impl Run<'_> {
    fn problem(&mut self, text: String) {
        if self.out.problems.len() < 100 {
            self.out.problems.push(text);
        }
    }

    fn event(&mut self, i: usize, e: &Event) {
        match e {
            Event::Watch { rule, id, series } => {
                if let Rule::Level { at, clear } = rule {
                    let changes = self.truth.changes(*series, *at, *clear);
                    self.levels.insert(*id, (*series, changes));
                } else {
                    self.funnels.entry(*id).or_insert(Funnel {
                        rule: *rule,
                        series: *series,
                        latch: None,
                        pending: BTreeSet::new(),
                        told: None,
                        settled: 0,
                        zone: None,
                        rises: Vec::new(),
                    });
                }
            }
            Event::Take { wall } => {
                self.out.taken += 1;
                self.take = (i, *wall);
                self.resumed = false;
                self.live_from = None;
                self.states.clear();
                self.instances.clear();
                for f in self.funnels.values_mut() {
                    f.told = None;
                    f.zone = None;
                }
            }
            Event::Fact {
                key,
                position,
                replayed,
            } => {
                self.last = Some(i);
                *self.facts.entry(*key).or_default() += 1;
                self.flag(i, *position, *replayed, "fact");
                if self.live_from.is_some() {
                    self.live_fact(*position);
                }
            }
            Event::Trigger {
                funnel,
                position,
                on,
                replayed,
            } => {
                self.last = Some(i);
                self.trigger(*funnel, *position, *on, *replayed);
            }
            Event::Gate { id, replayed, .. } => {
                self.last = Some(i);
                self.gates.entry(*id).or_default().push((*replayed, i));
                self.flag(i, id.0, *replayed, "gate transition");
            }
            Event::State {
                funnel,
                on,
                transition,
            } => self.states.push((*funnel, *on, *transition)),
            Event::Instance { gate, level } => self.instances.push((*gate, *level)),
            Event::Resync {
                cause,
                position,
                reset,
                wall,
            } => {
                self.last = Some(i);
                self.out.reset_points += usize::from(*reset);
                self.gate_states(i, *position);
                match cause {
                    Cause::Resume => self.resume(i, *position, *wall),
                    Cause::ResetPoint => {}
                    Cause::Other => {
                        self.out.wrong += 1;
                        self.problem(format!("a resync of an unexpected cause at {position:?}"));
                    }
                }
            }
            Event::Confirmed => {
                self.confirmed.extend(self.last.take());
                for f in self.funnels.values_mut() {
                    if let Some(s) = f.told.filter(|_| !f.pending.is_empty()) {
                        f.latch = Some(s);
                        f.pending.clear();
                    }
                }
            }
            Event::Counts(c) => self.counts = *c,
            Event::Intent { .. } | Event::Acked { .. } => {}
            Event::Killed | Event::Ended { .. } => {
                self.out.kills += usize::from(*e == Event::Killed);
                let run = std::mem::take(&mut self.counts);
                for (a, b) in self.out.counts.iter_mut().zip(run) {
                    *a += b;
                }
                self.last = None;
                if let Event::Ended { wall } = e {
                    self.end(i, *wall);
                }
            }
        }
    }

    /// Replayed told apart from live: judged only where the order of the journal leaves no doubt.
    fn flag(&mut self, i: usize, place: Place, replayed: bool, what: &str) {
        let Some(s) = self
            .truth
            .at
            .get(&place)
            .map(|(id, k)| self.truth.of(*id)[*k])
        else {
            return;
        };
        if !replayed && s.first_ack < self.take.0 {
            self.out.unflagged += 1;
            self.problem(format!(
                "a {what} at {place:?} from before the take came without its flag"
            ));
        }
        if replayed && self.live_from.is_some_and(|l| s.intent > l) {
            self.out.flagged_live += 1;
            self.problem(format!("a live {what} at {place:?} came flagged replayed"));
        }
        if !replayed && self.resumed && self.live_from.is_none() {
            self.live_from = Some(i);
            for f in self.funnels.values_mut() {
                let l = self.truth.of(f.series);
                let end = l.partition_point(|s| s.intent < i);
                f.zone = Some((f.settled, end.max(f.settled)));
            }
        }
    }

    /// A fact delivered live settles every earlier reading of its series: their triggers came before it.
    fn live_fact(&mut self, place: Place) {
        let Some(&(series, j)) = self.truth.at.get(&place) else {
            return;
        };
        let l = self.truth.of(series);
        let mut problems = Vec::new();
        for (id, f) in &mut self.funnels {
            let Some(told) = f.told.filter(|_| f.series == series) else {
                continue;
            };
            let Rule::Threshold { on, clear } = f.rule else {
                if f.zone.is_none_or(|(_, end)| j >= end) {
                    f.zone = None;
                    let allowed = f.timed(l, j, true);
                    if !allowed.contains(&told) {
                        problems.push((
                            !told,
                            format!(
                                "funnel {id} ({:?}): told {told} live, though the readings before {place:?} give {}",
                                f.rule, !told
                            ),
                        ));
                        f.told = Some(!told);
                    }
                }
                f.settled = f.settled.max(j);
                continue;
            };
            let mut state = told;
            if let Some((from, end)) = f.zone {
                if j < end {
                    continue;
                }
                f.zone = None;
                f.settled = f.settled.max(end);
                if end > from {
                    state = step(told, l[end - 1].value, on, clear);
                    let rises = std::mem::take(&mut f.rises);
                    for a in f.cleared(l, from, end) {
                        let clears = l[a + 1..end]
                            .iter()
                            .find(|s| s.value < clear)
                            .map_or(l[end - 1].place, |s| s.place);
                        let told = rises.iter().any(|r| (l[a].place..clears).contains(r));
                        self.out.cleared_catching_up += usize::from(!told);
                    }
                }
            }
            let mut at = l[f.settled.max(1) - 1].place;
            for s in &l[f.settled.min(j)..j] {
                let new = step(state, s.value, on, clear);
                if new != state && new != told {
                    at = s.place;
                }
                state = new;
            }
            if state != told {
                problems.push((
                    state,
                    format!("funnel {id}: the crossing at {at:?} was not delivered live"),
                ));
                f.told = Some(state);
            }
            f.settled = f.settled.max(j);
        }
        for (rising, p) in problems {
            if rising {
                self.out.lost += 1;
            } else {
                self.out.wrong += 1;
            }
            self.problem(p);
        }
    }

    fn trigger(&mut self, funnel: u32, place: Place, on: bool, replayed: bool) {
        let Some(f) = self.funnels.get_mut(&funnel) else {
            return;
        };
        let l = self.truth.of(f.series);
        let before = f.told;
        f.told = Some(on);
        f.pending.insert(on);
        self.out.live += usize::from(on);
        let mut bad = Vec::new();
        if replayed {
            self.out.flagged_live += 1;
            bad.push("came flagged replayed");
        }
        if before.is_none() && self.out.taken > 1 {
            self.out.wrong += 1;
            bad.push("came before the resync that ends the resume");
        } else if before == Some(on) {
            self.out.twice += 1;
            bad.push("was told again");
        } else if let Rule::Threshold { on: up, clear } = f.rule {
            let j = l.partition_point(|s| s.place <= place);
            let live = self.live_from.is_some() && f.zone.is_none_or(|(_, end)| j > end);
            if on {
                f.rises.push(place);
            }
            let last = j.checked_sub(1).map(|k| l[k].value);
            if last.is_none_or(|v| step(!on, v, up, clear) != on) {
                self.out.wrong += 1;
                bad.push("is not what the readings give");
            }
            if live {
                f.settled = f.settled.max(j);
                f.zone = None;
            }
        } else {
            let k = l.partition_point(|s| s.place <= place);
            if !f.timed(l, k, false).contains(&on) {
                self.out.wrong += 1;
                bad.push("is not what the readings give");
            }
        }
        for b in bad {
            self.problem(format!(
                "funnel {funnel}: the trigger at {place:?} ({on}) {b}"
            ));
        }
    }

    fn resume(&mut self, i: usize, place: Place, wall: i64) {
        self.out.resumed += 1;
        self.resumed = true;
        let from = self.take.1;
        let states = std::mem::take(&mut self.states);
        let mut problems = Vec::new();
        for (id, f) in &mut self.funnels {
            let l = self.truth.of(f.series);
            let Some(&(_, on, transition)) = states.iter().find(|s| s.0 == *id) else {
                self.out.lost += 1;
                problems.push(format!("funnel {id}: no state in the resync at {place:?}"));
                continue;
            };
            // The state is that of the resync's evaluation: at its position, or after readings sent by then.
            let least = l.partition_point(|s| s.place <= place);
            let most = l.partition_point(|s| s.intent < i).max(least);
            let latches = f.latches();
            let allowed: BTreeSet<bool> = (least..=most)
                .flat_map(|k| latches.iter().map(move |x| (k, *x)))
                .flat_map(|(k, x)| f.states(l, k, x, (from, wall), false))
                .collect();
            let sure = f.pending.is_empty();
            let latch = f.latch.unwrap_or(false);
            let say = |what: &str| {
                let at = l.get(least.max(1) - 1).map(|s| (s.place, s.value));
                format!(
                    "funnel {id} ({:?}): {what} in the resync at {place:?}; last reading {at:?}",
                    f.rule
                )
            };
            if !allowed.contains(&on) {
                if on {
                    self.out.wrong += 1;
                    problems.push(say("true, though the readings give false"));
                } else {
                    self.out.lost += 1;
                    problems.push(say("false, though the readings give true"));
                }
            } else if transition && !sure {
                self.out.resent += usize::from(f.pending.contains(&on) && on);
            } else if transition && on && !latch {
                self.out.on_resume += 1;
            } else if transition && Some(on) == f.latch {
                self.out.twice += 1;
                problems.push(say("a transition to the state already confirmed"));
            } else if !transition && sure && on != latch {
                if on {
                    self.out.lost += 1;
                } else {
                    self.out.wrong += 1;
                }
                problems.push(say("a change not marked as a transition"));
            }
            let away = f.settled.min(least);
            let missed = f.cleared(l, away, least);
            self.out.cleared += missed.len();
            if let Rule::Threshold { on: up, clear } = f.rule {
                let held = l[away..least]
                    .iter()
                    .fold(latch, |s, r| step(s, r.value, up, clear));
                self.out.between += usize::from(held && !on && sure);
            }
            f.told = Some(on);
            f.pending.insert(on);
            f.settled = least;
            f.rises.clear();
        }
        for p in problems {
            self.problem(p);
        }
    }

    /// A resync carries each instance's state as it is handed out: that after some reading sent by then.
    fn gate_states(&mut self, i: usize, place: Place) {
        for (gate, level) in std::mem::take(&mut self.instances) {
            let Some((series, changes)) = self.levels.get(&gate) else {
                continue;
            };
            let l = self.truth.of(*series);
            let most = l
                .partition_point(|s| s.intent < i)
                .checked_sub(1)
                .map_or(place, |k| l[k].place.max(place));
            let after = |p: Place| changes[..changes.partition_point(|c| c.place <= p)].last();
            let mut allowed = vec![after(place).is_some_and(|c| c.up)];
            let between = |c: &&Change| c.place > place && c.place <= most;
            allowed.extend(changes.iter().filter(between).map(|c| c.up));
            if !level.is_some_and(|n| allowed.contains(&(n > 0))) {
                self.out.gates_wrong += 1;
                self.problem(format!(
                    "gate {gate}: state {level:?} in the resync at {place:?} is not what the readings give"
                ));
            }
        }
    }

    /// With the load stopped and time passed, what the consumer was told last is what the readings give.
    fn end(&mut self, i: usize, wall: i64) {
        let mut problems = Vec::new();
        for (id, f) in &self.funnels {
            let l = self.truth.of(f.series);
            let Some(told) = f.told else { continue };
            let sent = l.partition_point(|s| s.intent < i);
            let allowed = f.states(l, sent, told, (wall, wall), true);
            if !allowed.contains(&told) {
                problems.push((
                    !told,
                    format!("funnel {id} ({:?}): told {told} at the end", f.rule),
                ));
            }
        }
        for (alarm, p) in problems {
            if alarm {
                self.out.lost += 1;
            } else {
                self.out.wrong += 1;
            }
            self.problem(p);
        }
    }

    fn gates(&mut self) {
        let mut expected: BTreeMap<GateKey, (u8, u8)> = BTreeMap::new();
        for (id, (series, changes)) in &self.levels {
            for c in changes {
                if c.reseed {
                    self.out.gates_reseeded += 1;
                } else {
                    let key = (c.place, None, *id, *series);
                    expected.insert(key, (u8::from(!c.up), u8::from(c.up)));
                }
            }
        }
        self.out.gates_expected = expected.len();
        for (id, change) in &expected {
            let Some(got) = self.gates.get(id).cloned() else {
                self.out.gates_lost += 1;
                self.problem(format!(
                    "gate {}: the transition at {:?} never came",
                    id.2, id.0
                ));
                continue;
            };
            if got[0].0 {
                self.out.gates_on_resume += 1;
            } else {
                self.out.gates_live += 1;
            }
            for w in got.windows(2) {
                if self.confirmed.contains(&w[0].1) {
                    self.out.gates_twice += 1;
                    self.problem(format!(
                        "gate {}: {:?} came again after it was confirmed",
                        id.2, id.0
                    ));
                } else {
                    self.out.gates_resent += 1;
                }
            }
            for (_, i) in &got {
                if let Event::Gate { from, to, .. } = &self.events[*i]
                    && (*from, *to) != (Some(change.0), Some(change.1))
                {
                    self.out.gates_wrong += 1;
                    self.problem(format!("gate {}: {from:?} to {to:?} at {:?}", id.2, id.0));
                }
            }
        }
        let extra: Vec<GateKey> = self
            .gates
            .iter()
            .filter(|(id, got)| {
                !expected.contains_key(*id)
                    && !matches!(&self.events[got[0].1], Event::Gate { from: None, .. })
            })
            .map(|(id, _)| *id)
            .collect();
        for id in extra {
            self.out.gates_wrong += 1;
            self.problem(format!(
                "gate {}: a transition at {:?} the readings do not give",
                id.2, id.0
            ));
        }
    }

    fn facts(&mut self) {
        let sent: Vec<(Key, Place)> = self
            .truth
            .series
            .values()
            .flatten()
            .map(|s| (s.key, s.place))
            .collect();
        self.out.facts = sent.len() + self.truth.unplaced;
        self.out.facts_lost = self.truth.unplaced;
        for (key, place) in sent {
            match self.facts.get(&key) {
                Some(n) => self.out.facts_again += n - 1,
                None => {
                    self.out.facts_lost += 1;
                    self.problem(format!("the fact at {place:?} never came"));
                }
            }
        }
    }
}
