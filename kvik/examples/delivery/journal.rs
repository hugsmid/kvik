//! The journal of an alarm run: what the store-owning process sent, had acknowledged, received and confirmed, one line
//! an event, written before it goes on. It is kept by the parent process, outside the store, so that a kill of the
//! child takes nothing from it.

use std::collections::BTreeMap;
use std::io::Write;
use std::str::FromStr;
use std::time::Duration;

use kvik::{
    ConditionState, Consumer, Delivery, DeliveryKind, GateState, Position, ResyncCause, Store,
    TransitionId,
};

use super::common::block_on;

/// Marks a journal line among whatever else the child prints.
const MARK: &str = "@ ";

/// A reading's identity to the harness: its series and event time.
pub type Key = (u32, i64);

/// A gate transition's identity as journalled: position, timer instant, gate, series.
pub type GateKey = ((u32, u64), Option<i64>, u32, u32);

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// A condition funnel or gate in force and the series it reads.
    Watch { rule: Rule, id: u32, series: u32 },
    /// About to send a reading.
    Intent { key: Key, value: f64, wall: i64 },
    /// The reading was acknowledged; no position where it was a repeat of one the store held.
    Acked {
        key: Key,
        position: Option<(u32, u64)>,
        wall: i64,
    },
    /// About to take the consumer's handle.
    Take { wall: i64 },
    Fact {
        key: Key,
        position: (u32, u64),
        replayed: bool,
    },
    Trigger {
        funnel: u32,
        position: (u32, u64),
        on: bool,
        replayed: bool,
    },
    Gate {
        id: GateKey,
        from: Option<u8>,
        to: Option<u8>,
        replayed: bool,
    },
    /// The state of a condition funnel in the resync that follows.
    State {
        funnel: u32,
        on: bool,
        transition: bool,
    },
    /// The state of a gate instance in the resync that follows.
    Instance { gate: u32, level: Option<u8> },
    /// The last part of a resync; `reset` where it carries `forget_above`, so stands at a reset point.
    Resync {
        cause: Cause,
        position: (u32, u64),
        reset: bool,
        wall: i64,
    },
    /// The confirmation of the delivery before it returned.
    Confirmed,
    /// `transitions_not_delivered`, `transitions_not_replayed` and `gates_reseeded` of the run so far.
    Counts([u64; 3]),
    /// The child process was killed; written by the parent.
    Killed,
    /// The child process ended by itself with everything drained.
    Ended { wall: i64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cause {
    Resume,
    ResetPoint,
    Other,
}

/// What the harness evaluates for itself.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Rule {
    /// A threshold funnel: true above `on`, false below `clear`.
    Threshold { on: f64, clear: f64 },
    /// A held-for funnel, `n` in nanoseconds.
    Held { above: f64, n: i64 },
    /// A stale-for funnel: no arrival for this many nanoseconds, the staleness limit included.
    Stale { after: i64 },
    /// A gate of one level.
    Level { at: f64, clear: f64 },
}

fn place(p: Position) -> (u32, u64) {
    (p.generation, p.sequence)
}

fn gate_key(id: &TransitionId) -> GateKey {
    (
        place(id.at),
        id.due.map(|d| d.0),
        id.condition.0,
        id.series.0,
    )
}

fn level(s: Option<&GateState>) -> Option<u8> {
    match s {
        Some(GateState::Level(n)) => Some(*n),
        _ => None,
    }
}

/// Writes one or more events in one call, so that a kill leaves whole events.
pub fn write(events: &[Event]) {
    let text: String = events.iter().map(|e| format!("{MARK}{e}\n")).collect();
    std::io::stderr().write_all(text.as_bytes()).unwrap();
}

/// What a delivery adds to the journal.
pub fn events_of(d: &Delivery, wall: i64) -> Vec<Event> {
    let replayed = d.flags.replayed;
    let position = place(d.position);
    match &d.kind {
        DeliveryKind::Fact(f) => vec![Event::Fact {
            key: (f.series.0, f.t.0),
            position: place(f.position),
            replayed,
        }],
        DeliveryKind::Trigger(t) => vec![Event::Trigger {
            funnel: t.funnel.0,
            position,
            on: t.state == ConditionState::True,
            replayed,
        }],
        DeliveryKind::Transition(t) => vec![Event::Gate {
            id: gate_key(&t.id),
            from: level(t.from.as_ref()),
            to: level(t.to.as_ref()),
            replayed,
        }],
        DeliveryKind::Resync(r) => {
            let mut v: Vec<Event> = r
                .funnels
                .iter()
                .filter_map(|f| {
                    let on = *f.condition.as_ref()? == ConditionState::True;
                    Some(Event::State {
                        funnel: f.funnel.0,
                        on,
                        transition: f.transition,
                    })
                })
                .collect();
            v.extend(r.gates.iter().map(|g| Event::Instance {
                gate: g.condition.0,
                level: level(Some(&g.state)),
            }));
            if r.last {
                let cause = match r.cause {
                    ResyncCause::Resume => Cause::Resume,
                    ResyncCause::ResetPoint => Cause::ResetPoint,
                    _ => Cause::Other,
                };
                v.push(Event::Resync {
                    cause,
                    position,
                    reset: r.forget_above.is_some(),
                    wall,
                });
            }
            v
        }
        _ => Vec::new(),
    }
}

/// Journals a delivery, confirms it after `work` unless it is a fact, and journals that. Returns whether it ended a
/// resume.
pub fn deliver(c: &Consumer, d: &Delivery, wall: i64, work: Duration) -> bool {
    let events = events_of(d, wall);
    write(&events);
    if !matches!(d.kind, DeliveryKind::Fact(_)) {
        std::thread::sleep(work);
    }
    block_on(c.confirm(d.id)).unwrap();
    write(&[Event::Confirmed]);
    let ends = |e: &Event| {
        matches!(
            e,
            Event::Resync {
                cause: Cause::Resume,
                ..
            }
        )
    };
    events.last().is_some_and(ends)
}

/// Journals the store's own counts of what it did not deliver.
pub fn counts(store: &Store) {
    let s = store.stats().delivery;
    write(&[Event::Counts([
        s.transitions_not_delivered,
        s.transitions_not_replayed,
        s.gates_reseeded,
    ])]);
}

impl std::fmt::Display for Event {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let p = |p: &(u32, u64)| format!("{} {}", p.0, p.1);
        let o = |v: Option<i64>| v.map_or("-".into(), |v| v.to_string());
        match self {
            Event::Watch { rule, id, series } => {
                let (kind, a, b) = match rule {
                    Rule::Threshold { on, clear } => ("threshold", *on, *clear),
                    Rule::Held { above, n } => ("held", *above, *n as f64),
                    Rule::Stale { after } => ("stale", *after as f64, 0.0),
                    Rule::Level { at, clear } => ("level", *at, *clear),
                };
                write!(f, "watch {kind} {a} {b} {id} {series}")
            }
            Event::Intent { key, value, wall } => {
                write!(f, "intent {} {} {value} {wall}", key.0, key.1)
            }
            Event::Acked {
                key,
                position,
                wall,
            } => {
                let at = position.map_or("- -".into(), |q| p(&q));
                write!(f, "acked {} {} {at} {wall}", key.0, key.1)
            }
            Event::Take { wall } => write!(f, "take {wall}"),
            Event::Fact {
                key,
                position,
                replayed,
            } => write!(f, "fact {} {} {} {replayed}", key.0, key.1, p(position)),
            Event::Trigger {
                funnel,
                position,
                on,
                replayed,
            } => write!(f, "trigger {funnel} {} {on} {replayed}", p(position)),
            Event::Gate {
                id,
                from,
                to,
                replayed,
            } => write!(
                f,
                "gate {} {} {} {} {} {} {replayed}",
                p(&id.0),
                o(id.1),
                id.2,
                id.3,
                o(from.map(i64::from)),
                o(to.map(i64::from))
            ),
            Event::State {
                funnel,
                on,
                transition,
            } => write!(f, "state {funnel} {on} {transition}"),
            Event::Instance { gate, level } => {
                write!(f, "instance {gate} {}", o(level.map(i64::from)))
            }
            Event::Resync {
                cause,
                position,
                reset,
                wall,
            } => {
                let cause = match cause {
                    Cause::Resume => "resume",
                    Cause::ResetPoint => "reset",
                    Cause::Other => "other",
                };
                write!(f, "resync {cause} {} {reset} {wall}", p(position))
            }
            Event::Confirmed => write!(f, "confirmed"),
            Event::Counts([a, b, c]) => write!(f, "counts {a} {b} {c}"),
            Event::Killed => write!(f, "killed"),
            Event::Ended { wall } => write!(f, "ended {wall}"),
        }
    }
}

/// Parses a line the child printed: `None` for one that is not the journal's.
pub fn parse(line: &str) -> Option<Event> {
    fn n<T: FromStr>(it: &mut std::str::SplitWhitespace<'_>) -> Option<T> {
        it.next()?.parse().ok()
    }
    let mut it = line.strip_prefix(MARK)?.split_whitespace();
    let i = &mut it;
    Some(match i.next()? {
        "watch" => {
            let kind = i.next()?;
            let (a, b): (f64, f64) = (n(i)?, n(i)?);
            let rule = match kind {
                "threshold" => Rule::Threshold { on: a, clear: b },
                "held" => Rule::Held {
                    above: a,
                    n: b as i64,
                },
                "stale" => Rule::Stale { after: a as i64 },
                "level" => Rule::Level { at: a, clear: b },
                _ => return None,
            };
            Event::Watch {
                rule,
                id: n(i)?,
                series: n(i)?,
            }
        }
        "intent" => Event::Intent {
            key: (n(i)?, n(i)?),
            value: n(i)?,
            wall: n(i)?,
        },
        "acked" => Event::Acked {
            key: (n(i)?, n(i)?),
            position: n(i).zip(n(i)),
            wall: n(i)?,
        },
        "take" => Event::Take { wall: n(i)? },
        "fact" => Event::Fact {
            key: (n(i)?, n(i)?),
            position: (n(i)?, n(i)?),
            replayed: n(i)?,
        },
        "trigger" => Event::Trigger {
            funnel: n(i)?,
            position: (n(i)?, n(i)?),
            on: n(i)?,
            replayed: n(i)?,
        },
        "gate" => Event::Gate {
            id: ((n(i)?, n(i)?), n(i), n(i)?, n(i)?),
            from: n(i),
            to: n(i),
            replayed: n(i)?,
        },
        "state" => Event::State {
            funnel: n(i)?,
            on: n(i)?,
            transition: n(i)?,
        },
        "instance" => Event::Instance {
            gate: n(i)?,
            level: n(i),
        },
        "resync" => Event::Resync {
            cause: match i.next()? {
                "resume" => Cause::Resume,
                "reset" => Cause::ResetPoint,
                _ => Cause::Other,
            },
            position: (n(i)?, n(i)?),
            reset: n(i)?,
            wall: n(i)?,
        },
        "confirmed" => Event::Confirmed,
        "counts" => Event::Counts([n(i)?, n(i)?, n(i)?]),
        "ended" => Event::Ended { wall: n(i)? },
        _ => return None,
    })
}

/// The readings sent and never acknowledged, in the order sent: an adapter sends them again after a restart.
pub fn unacknowledged(events: &[Event]) -> Vec<(Key, f64)> {
    let mut open: BTreeMap<Key, (usize, f64)> = BTreeMap::new();
    for (i, e) in events.iter().enumerate() {
        match e {
            Event::Intent { key, value, .. } => {
                open.insert(*key, (i, *value));
            }
            Event::Acked { key, .. } => {
                open.remove(key);
            }
            _ => {}
        }
    }
    let mut v: Vec<_> = open.into_iter().map(|(k, (i, x))| (i, k, x)).collect();
    v.sort_unstable_by_key(|(i, _, _)| *i);
    v.into_iter().map(|(_, k, x)| (k, x)).collect()
}
