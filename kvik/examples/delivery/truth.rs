//! What the acknowledged readings of an alarm run give, evaluated here and never by the store's own code.

use std::collections::{BTreeMap, BTreeSet};

use super::journal::{Event, Key};

pub type Place = (u32, u64);

#[derive(Clone, Copy, Debug)]
pub struct Sent {
    pub key: Key,
    pub value: f64,
    pub place: Place,
    /// Journal index and time of the first intent, and of the last acknowledgement.
    pub intent: usize,
    pub sent: i64,
    pub first_ack: usize,
    pub acked: i64,
}

/// The acknowledged readings, by series in position order.
pub struct Truth {
    pub series: BTreeMap<u32, Vec<Sent>>,
    pub at: BTreeMap<Place, (u32, usize)>,
    pub unplaced: usize,
    /// The reset points the consumer was told of.
    pub resets: BTreeSet<Place>,
}

/// One change of a level: where, to what, and whether a reset point made it.
pub struct Change {
    pub place: Place,
    pub up: bool,
    pub reseed: bool,
}

impl Truth {
    pub fn new(events: &[Event]) -> Truth {
        let mut placed: BTreeMap<Key, Place> = BTreeMap::new();
        for e in events {
            match e {
                Event::Acked {
                    key,
                    position: Some(p),
                    ..
                } => {
                    placed.insert(*key, *p);
                }
                // A repeat's acknowledgement names no position: the delivery does.
                Event::Fact { key, position, .. } => {
                    placed.entry(*key).or_insert(*position);
                }
                _ => {}
            }
        }
        let mut intents: BTreeMap<Key, (usize, f64, i64)> = BTreeMap::new();
        let mut done: BTreeMap<Key, Sent> = BTreeMap::new();
        let mut unplaced = 0;
        for (i, e) in events.iter().enumerate() {
            match e {
                Event::Intent { key, value, wall } => {
                    intents.entry(*key).or_insert((i, *value, *wall));
                }
                Event::Acked { key, wall, .. } => {
                    let Some(&(intent, value, sent)) = intents.get(key) else {
                        continue;
                    };
                    let Some(&place) = placed.get(key) else {
                        unplaced += 1;
                        continue;
                    };
                    done.entry(*key)
                        .and_modify(|s| s.acked = *wall)
                        .or_insert(Sent {
                            key: *key,
                            value,
                            place,
                            intent,
                            sent,
                            first_ack: i,
                            acked: *wall,
                        });
                }
                _ => {}
            }
        }
        let mut series: BTreeMap<u32, Vec<Sent>> = BTreeMap::new();
        for s in done.into_values() {
            series.entry(s.key.0).or_default().push(s);
        }
        let mut at = BTreeMap::new();
        for (id, v) in &mut series {
            v.sort_unstable_by_key(|s| s.place);
            at.extend(v.iter().enumerate().map(|(i, s)| (s.place, (*id, i))));
        }
        Truth {
            series,
            at,
            unplaced,
            resets: events
                .iter()
                .filter_map(|e| match e {
                    Event::Resync {
                        position,
                        reset: true,
                        ..
                    } => Some(*position),
                    _ => None,
                })
                .collect(),
        }
    }

    /// Every change of a level gate over the series, starting below. A reset point seeds it again from the value
    /// alone, so one held between the levels falls there.
    pub fn changes(&self, series: u32, at: f64, clear: f64) -> Vec<Change> {
        let mut out = Vec::new();
        let (mut up, mut value) = (false, None);
        let mut resets = self.resets.iter().peekable();
        let readings = self.of(series).iter().map(|s| (s.place, Some(s.value)));
        for (place, v) in readings.chain([((u32::MAX, u64::MAX), None)]) {
            while let Some(r) = resets.next_if(|r| **r < place) {
                if up && value.is_some_and(|v| v <= at) {
                    up = false;
                    out.push(Change {
                        place: *r,
                        up,
                        reseed: true,
                    });
                }
            }
            let Some(v) = v else { break };
            value = Some(v);
            if step(up, v, at, clear) != up {
                up = !up;
                out.push(Change {
                    place,
                    up,
                    reseed: false,
                });
            }
        }
        out
    }

    pub fn of(&self, series: u32) -> &[Sent] {
        self.series.get(&series).map_or(&[], |v| v)
    }
}

/// A level with a clear level: the state after `v` from `on`.
pub fn step(state: bool, v: f64, on: f64, clear: f64) -> bool {
    if v > on {
        true
    } else if v < clear {
        false
    } else {
        state
    }
}
