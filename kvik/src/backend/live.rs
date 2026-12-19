//! Live reads on the model backend, the oracle of the durable session (roadmap 9.0d): each batch computes everything
//! again at the model's head, every `Latest` member judged and every entry above a `Tail`'s position replayed in
//! order with the registry it builds (Q-895), every `Facts` and `At` read again whole and compared with what its
//! consumer holds. The model has no resets and no losses, so it sends neither; it has no
//! timing, so a batch comes whenever something changed.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use km::engine::EntryBody;
use km::registry::Registry;
use kvik_model as km;

use super::convert::{fact_out, mpos, pos, sid};
use super::{Error, Shared, Slot};
use crate::error::QueryError;
use crate::read::{
    Aggregate, Answer, Appended, CalendarWindow, ChartData, Live, LiveEvent, LiveId, Part, Query,
    Resolution, Selection, UpdateBatch, Updated, View, Window, WindowResult, at_span, chart_change,
    event_rank, row_key,
};
use crate::series::SeriesKey;
use crate::time::{TimeRange, Timestamp};
use crate::types::{Fact, Position, SeriesId};

#[derive(Debug)]
enum Read {
    Latest {
        sel: Selection,
        shown: Option<Vec<(SeriesId, Live)>>,
    },
    Tail {
        sel: Selection,
        /// The position delivered through and the registry as of it, once opened.
        at: Option<(Position, Registry)>,
        /// The position it delivers above, when opened from a start (Q-10781).
        start: Option<Position>,
    },
    Facts {
        sel: Selection,
        range: TimeRange,
        view: View,
        /// Its members and rows as the consumer holds them, once opened.
        shown: Option<(Vec<SeriesId>, Vec<Fact>)>,
    },
    At {
        series: SeriesId,
        t: Timestamp,
        view: View,
        shown: Option<Option<Fact>>,
    },
    Buckets {
        series: SeriesId,
        range: TimeRange,
        resolution: Resolution,
        shown: Option<ChartData>,
    },
    Calendar {
        series: SeriesId,
        window: Window,
        aggregate: Aggregate,
        shown: Option<WindowResult>,
    },
}

/// See the module documentation.
#[derive(Debug)]
pub(crate) struct Session {
    shared: Arc<Shared>,
    reads: BTreeMap<LiveId, Read>,
    last_id: u64,
    /// A batch was given since the session last had no read (Q-10781).
    started: bool,
}

/// What turns a `Facts` consumer holding `old` of `old_members` into one holding `rows` of `members`: `Left` and
/// `Joined`, then per key of the rows held whose rows changed a `Corrected` of that key, then the rows after the last
/// held in `Appended`; the durable backend's rule, with every row delivered.
fn facts_changes(
    s: &mut Slot,
    (old_members, mut old): (&[SeriesId], Vec<Fact>),
    (members, rows): (&[SeriesId], &[Fact]),
) -> Result<Vec<LiveEvent>, QueryError> {
    let mut out = Vec::new();
    for m in old_members.iter().filter(|m| !members.contains(m)) {
        out.push(LiveEvent::Left { series: *m });
        old.retain(|f| f.series != *m);
    }
    let last = old.last().map(row_key);
    let held = |f: &&Fact| last.is_some_and(|l| row_key(f) <= l);
    for (index, m) in members.iter().enumerate() {
        if old_members.contains(m) {
            continue;
        }
        out.push(LiveEvent::Joined {
            series: *m,
            info: Box::new(s.series(SeriesKey::Id(*m)).map_err(Error::query)?),
            index,
            part: Part::Rows(
                rows.iter()
                    .filter(|f| f.series == *m)
                    .filter(held)
                    .cloned()
                    .collect(),
            ),
        });
    }
    let keys: std::collections::BTreeSet<(Timestamp, SeriesId)> = old
        .iter()
        .chain(rows.iter().filter(held))
        .filter(|f| old_members.contains(&f.series))
        .map(|f| (f.t, f.series))
        .collect();
    for (t, series) in keys {
        let at = |v: &[Fact]| -> Vec<Fact> {
            v.iter()
                .filter(|f| f.t == t && f.series == series)
                .filter(held)
                .cloned()
                .collect()
        };
        let now = at(rows);
        if at(&old) != now {
            out.push(LiveEvent::Corrected {
                series,
                span: TimeRange::new(t, Timestamp(t.0.saturating_add(1))),
                rows: now,
            });
        }
    }
    let after: Vec<Fact> = rows.iter().filter(|f| !held(f)).cloned().collect();
    if !after.is_empty() {
        out.push(LiveEvent::Appended(Appended::Facts(after)));
    }
    Ok(out)
}

fn known(registry: &Registry) -> Vec<(SeriesId, Vec<String>, bool)> {
    registry
        .all()
        .map(|d| (sid(d.id), d.names.clone(), d.retired))
        .collect()
}

fn resolve(sel: &Selection, known: &[(SeriesId, Vec<String>, bool)]) -> Vec<SeriesId> {
    let known: Vec<(SeriesId, &[String], bool)> = known
        .iter()
        .map(|(id, n, r)| (*id, n.as_slice(), *r))
        .collect();
    sel.resolve(&known)
}

impl Session {
    pub(crate) fn new(shared: Arc<Shared>) -> Self {
        Session {
            shared,
            reads: BTreeMap::new(),
            last_id: 0,
            started: false,
        }
    }

    pub(crate) fn open(&mut self, q: Query, start: Option<Position>) -> Result<LiveId, QueryError> {
        crate::store::live_check(&q)?;
        if start.is_some() && self.started {
            return Err(QueryError::Invalid {
                reason: "a Tail from a start opens before the session's first batch".into(),
            });
        }
        self.last_id += 1;
        let id = LiveId(self.last_id);
        let read = match q {
            Query::Latest(sel) => Read::Latest { sel, shown: None },
            Query::Tail { sel, .. } => Read::Tail {
                sel,
                at: None,
                start,
            },
            Query::Facts { sel, range, view } => Read::Facts {
                sel,
                range,
                view,
                shown: None,
            },
            Query::At { series, t, view } => Read::At {
                series,
                t,
                view,
                shown: None,
            },
            Query::Buckets {
                series,
                range,
                resolution,
            } => Read::Buckets {
                series,
                range,
                resolution,
                shown: None,
            },
            Query::Calendar {
                series,
                period,
                zone,
                aggregate,
            } => Read::Calendar {
                series,
                window: Window::Calendar {
                    window: CalendarWindow::Period(period),
                    zone,
                },
                aggregate,
                shown: None,
            },
            Query::Window {
                series,
                window,
                aggregate,
            } => Read::Calendar {
                series,
                window,
                aggregate,
                shown: None,
            },
        };
        self.reads.insert(id, read);
        Ok(id)
    }

    pub(crate) fn cancel(&mut self, id: LiveId) -> bool {
        let was = self.reads.remove(&id).is_some();
        self.started &= !self.reads.is_empty();
        was
    }

    pub(crate) fn next(&mut self, timeout: Duration) -> Result<Option<UpdateBatch>, QueryError> {
        let until = crate::time::deadline(timeout);
        loop {
            let shared = self.shared.clone();
            let b = shared.with(|s| self.batch(s))?;
            if b.is_some() || Instant::now() >= until {
                return Ok(b);
            }
            std::thread::sleep(Duration::from_millis(10).min(until - Instant::now()));
        }
    }

    fn batch(&mut self, s: &mut Slot) -> Result<Option<UpdateBatch>, QueryError> {
        let q = Error::query;
        let durable = s.refresh().map_err(q)?.durable;
        let now = s.now();
        let registry = s
            .model
            .registry()
            .map_err(|e| q(super::convert::error(e)))?
            .clone();
        let known = known(&registry);
        let entries = s.model.entries().map_err(|e| q(super::convert::error(e)))?;
        let mut events = Vec::new();
        for (id, read) in self.reads.iter_mut() {
            let mut mine = Vec::new();
            match read {
                Read::Latest { sel, shown } => {
                    let members = resolve(sel, &known);
                    let mut values = Vec::new();
                    for m in &members {
                        values.push((*m, s.live(*m).map_err(q)?));
                    }
                    match shown {
                        None => mine.push(LiveEvent::Opened(Answer::Latest(values.clone()))),
                        Some(old) => {
                            for (k, _) in old.iter().filter(|(k, _)| !members.contains(k)) {
                                mine.push(LiveEvent::Left { series: *k });
                            }
                            for (index, (k, live)) in values.iter().enumerate() {
                                match old.iter().find(|(o, _)| o == k) {
                                    None => mine.push(LiveEvent::Joined {
                                        series: *k,
                                        info: Box::new(s.series(SeriesKey::Id(*k)).map_err(q)?),
                                        index,
                                        part: Part::Live(live.clone()),
                                    }),
                                    Some((_, was)) if was != live => {
                                        mine.push(LiveEvent::Updated(Updated::Live {
                                            series: *k,
                                            live: live.clone(),
                                        }))
                                    }
                                    Some(_) => {}
                                }
                            }
                        }
                    }
                    *shown = Some(values);
                }
                Read::Tail { sel, at, start } => match at {
                    None if start.is_none() => {
                        let mut r = Registry::default();
                        for e in entries.iter().filter(|e| pos(e.position) <= durable) {
                            if let EntryBody::Registry(ev) = &e.body {
                                r.apply(ev);
                            }
                        }
                        *at = Some((durable, r));
                        mine.push(LiveEvent::Opened(Answer::Tail));
                    }
                    _ => {
                        if let Some(from) = start.take() {
                            let mut r = Registry::default();
                            for e in entries.iter().filter(|e| pos(e.position) <= from) {
                                if let EntryBody::Registry(ev) = &e.body {
                                    r.apply(ev);
                                }
                            }
                            *at = Some((from, r));
                            mine.push(LiveEvent::Opened(Answer::Tail));
                        }
                        let (from, r) = at.as_mut().expect("opened above");
                        let mut facts = Vec::new();
                        let above = mpos(*from);
                        for e in entries
                            .iter()
                            .filter(|e| e.position > above && pos(e.position) <= durable)
                        {
                            match &e.body {
                                EntryBody::Registry(ev) => r.apply(ev),
                                EntryBody::Fact(f) => {
                                    let taken = r.get(f.series).is_some_and(|d| {
                                        sel.selects(sid(d.id), &d.names, d.retired)
                                    });
                                    if taken {
                                        facts.push(fact_out(f, s.specs.get(&sid(f.series))));
                                    }
                                }
                                _ => {}
                            }
                        }
                        *from = durable;
                        if !facts.is_empty() {
                            mine.push(LiveEvent::Appended(Appended::Facts(facts)));
                        }
                    }
                },
                Read::Facts {
                    sel,
                    range,
                    view,
                    shown,
                } => {
                    let members = resolve(sel, &known);
                    let mut rows = Vec::new();
                    for m in &members {
                        for f in s.facts(*m, *range, *view).map_err(q)? {
                            rows.push(f?);
                        }
                    }
                    rows.sort_by_key(row_key);
                    match shown.take() {
                        None => {
                            mine.push(LiveEvent::Opened(Answer::Facts));
                            if !rows.is_empty() {
                                mine.push(LiveEvent::Appended(Appended::Facts(rows.clone())));
                            }
                        }
                        Some((old_members, old)) => {
                            mine.extend(facts_changes(s, (&old_members, old), (&members, &rows))?)
                        }
                    }
                    *shown = Some((members, rows));
                }
                Read::At {
                    series,
                    t,
                    view,
                    shown,
                } => {
                    let fact = s.at(*series, *t, *view).map_err(q)?;
                    match shown {
                        None => mine.push(LiveEvent::Opened(Answer::At(fact.clone()))),
                        Some(was) if *was != fact => mine.push(LiveEvent::Corrected {
                            series: *series,
                            span: at_span(*t),
                            rows: fact.clone().into_iter().collect(),
                        }),
                        Some(_) => {}
                    }
                    *shown = Some(fact);
                }
                Read::Buckets {
                    series,
                    range,
                    resolution,
                    shown,
                } => {
                    let chart = s.buckets(*series, *range, *resolution).map_err(q)?;
                    match shown {
                        None => mine.push(LiveEvent::Opened(Answer::Buckets(chart.clone()))),
                        Some(was) => mine.extend(chart_change(*series, was, &chart)),
                    }
                    *shown = Some(chart);
                }
                Read::Calendar {
                    series,
                    window,
                    aggregate,
                    shown,
                } => {
                    let result = s.window(*series, window, aggregate).map_err(q)?;
                    match shown {
                        None if matches!(window, Window::Calendar { .. }) => {
                            mine.push(LiveEvent::Opened(Answer::Calendar(result.clone())))
                        }
                        None => mine.push(LiveEvent::Opened(Answer::Window(result.clone()))),
                        Some(was) if *was != result => {
                            mine.push(LiveEvent::Updated(Updated::Window {
                                series: *series,
                                result: result.clone(),
                            }))
                        }
                        Some(_) => {}
                    }
                    *shown = Some(result);
                }
            }
            mine.sort_by_key(event_rank);
            events.extend(mine.into_iter().map(|e| (*id, e)));
        }
        self.started |= !events.is_empty();
        Ok((!events.is_empty()).then_some(UpdateBatch {
            durable,
            now,
            events,
        }))
    }
}
