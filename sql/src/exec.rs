//! A scan as a single-partition stream of record batches, read on the polling thread (Q-740: one core per query).

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use datafusion::arrow::datatypes::SchemaRef;
use datafusion::arrow::record_batch::RecordBatch;
use datafusion::error::{DataFusionError, Result};
use datafusion::execution::TaskContext;
use datafusion::physical_plan::ExecutionPlan;
use datafusion::physical_plan::SendableRecordBatchStream;
use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
use datafusion::physical_plan::streaming::{PartitionStream, StreamingTableExec};
use kvik::{QueryError, SeriesId, TimeRange};

/// Batches of one scan, made when the plan is executed.
pub(crate) type Batches = Box<dyn Iterator<Item = Result<RecordBatch>> + Send>;

/// One scan's source: `make` runs at execution, so a plan that is never run reads nothing.
pub(crate) struct Source {
    schema: SchemaRef,
    make: Arc<dyn Fn() -> Batches + Send + Sync>,
}

impl fmt::Debug for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Source")
    }
}

impl PartitionStream for Source {
    fn schema(&self) -> &SchemaRef {
        &self.schema
    }

    fn execute(&self, _ctx: Arc<TaskContext>) -> SendableRecordBatchStream {
        Box::pin(RecordBatchStreamAdapter::new(
            self.schema.clone(),
            futures::stream::iter((self.make)()),
        ))
    }
}

/// A plan reading `make`'s batches, projected and limited by the engine.
pub(crate) fn plan(
    schema: SchemaRef,
    projection: Option<&[usize]>,
    limit: Option<usize>,
    make: impl Fn() -> Batches + Send + Sync + 'static,
) -> Result<Arc<dyn ExecutionPlan>> {
    let source = Source {
        schema: schema.clone(),
        make: Arc::new(make),
    };
    Ok(Arc::new(StreamingTableExec::try_new(
        schema,
        vec![Arc::new(source)],
        projection,
        [],
        false,
        limit,
    )?))
}

/// A native error carried through the engine; [`crate::SqlError`] takes it back out.
pub(crate) fn native(e: QueryError) -> DataFusionError {
    DataFusionError::External(Box::new(e))
}

/// One scan as pushed down: what the native call was asked for (`README.md` Push-down).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Scan {
    /// The table or function read.
    pub table: &'static str,
    /// The series asked for; `None` for every series the selection gives.
    pub series: Option<Vec<SeriesId>>,
    /// The range of `t` asked for; `None` when unbounded or not a facts read.
    pub range: Option<TimeRange>,
    /// The most rows read, when a limit was pushed.
    pub limit: Option<usize>,
}

/// Counters of one statement's native reads.
#[derive(Debug, Default)]
pub(crate) struct Counters {
    pub(crate) native_calls: AtomicU64,
    pub(crate) facts_read: AtomicU64,
    pub(crate) scans: Mutex<Vec<Scan>>,
}

impl Counters {
    pub(crate) fn call(&self) {
        self.native_calls.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn read(&self, n: usize) {
        self.facts_read.fetch_add(n as u64, Ordering::Relaxed);
    }

    pub(crate) fn scan(&self, s: Scan) {
        self.scans
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(s);
    }
}

/// A source with one result: a batch or an error.
pub(crate) fn once(r: Result<RecordBatch>) -> Batches {
    Box::new(std::iter::once(r))
}
