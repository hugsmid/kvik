//! The tables `series`, `facts` (and its as-of forms) and `latest`, each read at the statement's snapshot.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use datafusion::arrow::datatypes::SchemaRef;
use datafusion::arrow::record_batch::RecordBatch;
use datafusion::catalog::{Session, TableProvider};
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{Expr, TableProviderFilterPushDown, TableType};
use datafusion::physical_plan::ExecutionPlan;
use kvik::{Fact, QueryError, Select, Selection, SeriesId, SeriesKey, Snapshot, View};

use crate::SqlError;
use crate::convert;
use crate::exec::{self, Batches, Counters, Scan, native};
use crate::filters::{self, Columns, Pushed};
use crate::stop::Stop;

/// What every provider of a statement shares: its one snapshot, its counters and when it stops.
#[derive(Clone, Debug)]
pub(crate) struct Ctx {
    pub(crate) snap: Snapshot,
    pub(crate) counters: Arc<Counters>,
    pub(crate) stop: Stop,
}

impl Ctx {
    /// Counts one native call about to be made, unless the statement has stopped.
    pub(crate) fn call(&self) -> Result<()> {
        self.stop.check_engine()?;
        self.counters.call();
        Ok(())
    }

    /// The series `p` selects, as `Snapshot::select` gives them (Q-11164): retired series are never members.
    fn selected(&self, p: &Pushed) -> Result<Vec<SeriesId>> {
        let by_name = match &p.names {
            None => None,
            Some(names) => {
                let mut ids = Vec::new();
                for n in names {
                    self.call()?;
                    match self.snap.series(SeriesKey::Name(n.clone())) {
                        Ok(i) => ids.push(i.id.0),
                        Err(QueryError::UnknownSeries) => {}
                        Err(e) => return Err(native(e)),
                    }
                }
                Some(ids)
            }
        };
        let ids: Option<Vec<u32>> = match (&p.ids, by_name) {
            (Some(a), Some(b)) => Some(b.into_iter().filter(|i| a.contains(i)).collect()),
            (Some(a), None) => Some(a.iter().copied().collect()),
            (None, b) => b,
        };
        let sel = match ids {
            Some(ids) if ids.is_empty() => return Ok(Vec::new()),
            Some(mut ids) => {
                ids.sort_unstable();
                ids.dedup();
                Selection::new([Select::Ids(ids.into_iter().map(SeriesId).collect())])
            }
            None => Selection::all(),
        };
        self.call()?;
        self.snap.select(&sel).map_err(native)
    }

    /// Display names of `ids`.
    fn names(&self, ids: &[SeriesId]) -> Result<BTreeMap<SeriesId, String>> {
        ids.iter()
            .map(|id| {
                self.call()?;
                Ok((*id, self.snap.series(*id).map_err(native)?.name))
            })
            .collect()
    }
}

const SERIES_COLS: Columns = Columns { time: None };
const FACT_COLS: Columns = Columns { time: Some("t") };

/// `facts`, `facts_as_of(g, s)`, `facts_as_of_time(t)` or `facts_history()`: one view of the facts.
#[derive(Debug)]
pub(crate) struct FactsTable {
    pub(crate) ctx: Ctx,
    pub(crate) view: View,
    pub(crate) name: &'static str,
}

#[async_trait]
impl TableProvider for FactsTable {
    fn schema(&self) -> SchemaRef {
        convert::FACTS.clone()
    }

    fn table_type(&self) -> TableType {
        TableType::Base
    }

    fn supports_filters_pushdown(
        &self,
        filters: &[&Expr],
    ) -> Result<Vec<TableProviderFilterPushDown>> {
        Ok(filters::support(filters, FACT_COLS))
    }

    async fn scan(
        &self,
        state: &dyn Session,
        projection: Option<&[usize]>,
        filters: &[Expr],
        limit: Option<usize>,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        let p = filters::pushed(filters, FACT_COLS);
        if p.unbounded() {
            return Err(DataFusionError::External(Box::new(SqlError::FullScan {
                table: self.name,
            })));
        }
        let (ctx, view, table) = (self.ctx.clone(), self.view, self.name);
        let rows = state.config().batch_size().max(1);
        exec::plan(convert::FACTS.clone(), projection, limit, move || {
            facts(&ctx, &p, view, table, limit, rows)
        })
    }
}

fn facts(
    ctx: &Ctx,
    p: &Pushed,
    view: View,
    table: &'static str,
    limit: Option<usize>,
    rows: usize,
) -> Batches {
    let ids = match ctx.selected(p) {
        Ok(ids) => ids,
        Err(e) => return exec::once(Err(e)),
    };
    let range = p.range();
    ctx.counters.scan(Scan {
        table,
        series: p
            .ids
            .is_some()
            .then(|| ids.clone())
            .or_else(|| p.names.as_ref().map(|_| ids.clone())),
        range,
        limit,
    });
    let (Some(range), false) = (range, ids.is_empty()) else {
        return Box::new(std::iter::empty());
    };
    let names = match ctx.names(&ids) {
        Ok(n) => n,
        Err(e) => return exec::once(Err(e)),
    };
    let facts = ctx
        .call()
        .and_then(|()| ctx.snap.facts_of(&ids, range, view).map_err(native));
    let stream = match facts {
        Ok(s) => s,
        Err(e) => return exec::once(Err(e)),
    };
    let counters = ctx.counters.clone();
    let mut stream = stream.take(limit.unwrap_or(usize::MAX));
    let mut done = false;
    Box::new(std::iter::from_fn(move || {
        if done {
            return None;
        }
        let mut chunk: Vec<Fact> = Vec::new();
        for f in stream.by_ref() {
            match f {
                Ok(f) => chunk.push(f),
                Err(e) => {
                    done = true;
                    counters.read(chunk.len());
                    return Some(Err(native(e)));
                }
            }
            if chunk.len() == rows {
                break;
            }
        }
        if chunk.is_empty() {
            done = true;
            return None;
        }
        counters.read(chunk.len());
        let name = |id: SeriesId| names.get(&id).cloned().unwrap_or_default();
        Some(convert::facts(&chunk, &name))
    }))
}

/// `series` or `latest`: one row per selected series.
#[derive(Debug)]
pub(crate) struct PerSeries {
    pub(crate) ctx: Ctx,
    pub(crate) latest: bool,
}

#[async_trait]
impl TableProvider for PerSeries {
    fn schema(&self) -> SchemaRef {
        if self.latest {
            convert::LATEST.clone()
        } else {
            convert::SERIES.clone()
        }
    }

    fn table_type(&self) -> TableType {
        TableType::Base
    }

    fn supports_filters_pushdown(
        &self,
        filters: &[&Expr],
    ) -> Result<Vec<TableProviderFilterPushDown>> {
        Ok(filters::support(filters, SERIES_COLS))
    }

    async fn scan(
        &self,
        _state: &dyn Session,
        projection: Option<&[usize]>,
        filters: &[Expr],
        limit: Option<usize>,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        let p = filters::pushed(filters, SERIES_COLS);
        let (ctx, latest) = (self.ctx.clone(), self.latest);
        exec::plan(self.schema(), projection, limit, move || {
            exec::once(per_series(&ctx, &p, latest, limit))
        })
    }
}

fn per_series(ctx: &Ctx, p: &Pushed, latest: bool, limit: Option<usize>) -> Result<RecordBatch> {
    let mut ids = ctx.selected(p)?;
    ids.truncate(limit.unwrap_or(usize::MAX));
    ctx.counters.scan(Scan {
        table: if latest { "latest" } else { "series" },
        series: (p.ids.is_some() || p.names.is_some()).then(|| ids.clone()),
        range: None,
        limit,
    });
    if latest {
        let mut rows = Vec::with_capacity(ids.len());
        for id in ids {
            ctx.call()?;
            let name = ctx.snap.series(id).map_err(native)?.name;
            ctx.call()?;
            rows.push((id, name, ctx.snap.live(id).map_err(native)?));
        }
        return convert::latest(&rows);
    }
    let mut rows = Vec::with_capacity(ids.len());
    for id in ids {
        ctx.call()?;
        let info = ctx.snap.series(id).map_err(native)?;
        ctx.call()?;
        rows.push((info, ctx.snap.fact_count(id).map_err(native)?));
    }
    convert::series(&rows)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use kvik::{Backend, Store, StoreConfig, Timestamp};

    use super::*;
    use crate::stop::Cancel;

    #[test]
    fn a_stopped_statement_makes_no_native_call() {
        let config = StoreConfig::new("kvik-sql-unit/stopped", "Etc/UTC")
            .create_if_missing(true)
            .backend(Backend::Model)
            .env(kvik::env::Env::test(kvik::env::ManualClock::new(
                Timestamp(0),
            )));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let store = runtime.block_on(Store::open(config)).unwrap();
        let cancel = Cancel::new();
        let on = |stop| Ctx {
            snap: store.reader().snapshot().unwrap(),
            counters: Arc::new(Counters::default()),
            stop,
        };
        let calls = |c: &Ctx| c.counters.native_calls.load(Ordering::Relaxed);
        let all = Pushed::default();
        let running = on(Stop::new(Some(&cancel), Some(Duration::from_secs(3_600))));
        assert!(per_series(&running, &all, true, None).is_ok());
        assert!(calls(&running) > 0);

        cancel.cancel();
        for stop in [
            Stop::new(Some(&cancel), None),
            Stop::new(None, Some(Duration::ZERO)),
        ] {
            let c = on(stop);
            assert!(per_series(&c, &all, true, None).is_err());
            assert!(c.names(&[SeriesId(1)]).is_err());
            let read = facts(&c, &all, View::Current, "facts", None, 1).next();
            assert!(read.is_some_and(|b| b.is_err()));
            assert_eq!(calls(&c), 0);
        }
    }
}
