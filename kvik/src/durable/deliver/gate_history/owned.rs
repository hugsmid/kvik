//! What a gate's start is judged on off the writer's lock (Q-13449): a log reader of its own and what the deliverer
//! knew of the series it may read, taken under the lock. A read is as of a position already taken, so nothing later
//! changes its answer; one it cannot answer fails, and the start is judged under the lock.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use kvik_log::entries::Entry;
use kvik_log::facts::FactRow;
use kvik_log::reader::LogReader;
use kvik_model::gate::{Gate, Selector};
use kvik_model::types::{Position, SeriesId};

use super::{Kept, core_pos, defined, item_of, params_changed};
use crate::durable::deliver::Deliverer;
use crate::durable::keys::OnLog;
use crate::durable::keys::chunks::ChunkFacts;
use crate::durable::loss::{Latch, Regions};
use crate::durable::routing::View;
use crate::gates::{FactItem, HistoryError, SeriesParams};
use crate::series::SeriesSpec;

/// The series matching a pattern as of a position.
pub(in crate::durable::deliver) type Matching = BTreeMap<(String, Position), Vec<SeriesId>>;

/// Notes the series each `Each` gate of `gates` matches in `view`, which is as of `at`.
pub(in crate::durable::deliver) fn note_matching<'a>(
    view: &View,
    gates: impl IntoIterator<Item = &'a Gate>,
    at: Position,
    out: &mut Matching,
) {
    for g in gates {
        if let Selector::Each(p) = &g.selector {
            let found = view.matching(p).into_iter().map(SeriesId).collect();
            out.insert((p.clone(), at), found);
        }
    }
}

#[derive(Debug, Default)]
struct Series {
    spec: Option<SeriesSpec>,
    /// Its parameters from each entry about it on, in position order.
    params: Vec<(Position, SeriesParams)>,
}

/// What the deliverer knew.
#[derive(Debug)]
pub(in crate::durable::deliver) struct Known {
    series: BTreeMap<SeriesId, Series>,
    matching: Matching,
    lost: Regions,
    latch: Arc<Latch>,
    files: ChunkFacts,
}

/// Log reads made, for the deliverer's counts.
#[derive(Clone, Copy, Debug, Default)]
pub(in crate::durable::deliver) struct Reads {
    pub asked: u64,
    #[cfg(test)]
    pub read: u64,
    #[cfg(test)]
    pub facts: u64,
}

pub(in crate::durable::deliver) struct Owned<'a> {
    reader: RefCell<&'a mut LogReader>,
    known: &'a Known,
    reads: Cell<Reads>,
}

impl<'a> Owned<'a> {
    pub fn new(reader: &'a mut LogReader, known: &'a Known) -> Self {
        Owned {
            reader: RefCell::new(reader),
            known,
            reads: Cell::default(),
        }
    }

    pub fn reads(&self) -> Reads {
        self.reads.get()
    }

    fn count(&self, f: impl FnOnce(&mut Reads)) {
        let mut r = self.reads.get();
        f(&mut r);
        self.reads.set(r);
    }
}

fn not_taken() -> HistoryError {
    HistoryError("not taken with the start".into())
}

impl Kept for Owned<'_> {
    fn on_log<R>(&self, f: impl FnOnce(&mut OnLog<'_>) -> R) -> Result<R, HistoryError> {
        Ok(f(&mut OnLog {
            reader: &mut self.reader.borrow_mut(),
            lost: &self.known.lost,
            latch: &self.known.latch,
        }))
    }

    fn on_files<R>(&self, f: impl FnOnce(&ChunkFacts) -> R) -> R {
        f(&self.known.files)
    }

    fn asked(&self) {
        self.count(|r| r.asked += 1);
    }

    #[cfg(test)]
    fn found(&self, facts: u64) {
        self.count(|r| {
            r.read += 1;
            r.facts += facts;
        });
    }

    fn item(&self, row: &FactRow) -> FactItem {
        let known = self.known.series.get(&SeriesId(row.series_id));
        item_of(row, known.and_then(|k| k.spec.as_ref()))
    }

    fn params(&self, series: SeriesId, through: Position) -> Result<SeriesParams, HistoryError> {
        let known = self.known.series.get(&series).ok_or_else(not_taken)?;
        let upto = known.params.partition_point(|(p, _)| *p <= through);
        let last = upto.checked_sub(1).map(|i| known.params[i].1.clone());
        Ok(last.unwrap_or_default())
    }

    fn matching(&self, pattern: &str, through: Position) -> Result<Vec<SeriesId>, HistoryError> {
        let found = self.known.matching.get(&(pattern.to_owned(), through));
        found.cloned().ok_or_else(not_taken)
    }
}

impl Deliverer {
    /// What a start needs of `series` and the patterns asked of it, in one pass over the entries kept.
    pub(in crate::durable::deliver) fn known(
        &self,
        series: BTreeSet<SeriesId>,
        matching: Matching,
    ) -> Known {
        let mut views: BTreeMap<SeriesId, (View, Series)> = series
            .into_iter()
            .map(|s| {
                let spec = self.view.registry.get(s.0).map(|x| x.spec.clone());
                let known = Series {
                    spec,
                    params: Vec::new(),
                };
                (s, (View::default(), known))
            })
            .collect();
        for (p, e) in &self.entries {
            let id = defined(e).or(params_changed(e)).or(match e {
                Entry::ScaleRaise { id, .. } => Some(*id),
                _ => None,
            });
            if let Some(s) = id.map(SeriesId)
                && let Some((view, known)) = views.get_mut(&s)
            {
                view.apply(*p, e);
                known.params.push((core_pos(*p), view.series_params(s.0)));
            }
        }
        Known {
            series: views.into_iter().map(|(s, (_, k))| (s, k)).collect(),
            matching,
            lost: self.damaged.clone(),
            latch: self.latch.clone(),
            files: self.chunks.borrow().apart(),
        }
    }
}
