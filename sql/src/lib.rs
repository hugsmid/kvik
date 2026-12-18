//! SQL over a kvik store (roadmap 9.1a; the query design's §2.4): the tables `series`, `facts` and `latest`, the
//! functions `facts_as_of`, `facts_as_of_time`, `facts_history`, `buckets` and `window`, every one read at one
//! snapshot per statement, admitted by one query slot.
//!
//! ```
//! # fn f(reader: &kvik::Reader) -> Result<(), kvik_sql::SqlError> {
//! let sql = kvik_sql::Sql::new(kvik_sql::SqlOptions::default())?;
//! let answer = sql.query(reader, "SELECT count(*) FROM facts WHERE series_id = 1")?;
//! println!("{} rows, {} facts read", answer.stats.rows, answer.stats.facts_read);
//! # Ok(()) }
//! ```
#![forbid(unsafe_code)]

mod convert;
mod exec;
mod filters;
mod functions;
mod tables;

use std::error::Error;
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};

use datafusion::arrow::record_batch::RecordBatch;
use datafusion::error::DataFusionError;
use datafusion::execution::memory_pool::GreedyMemoryPool;
use datafusion::execution::runtime_env::RuntimeEnvBuilder;
use datafusion::prelude::{SessionConfig, SessionContext};
use futures::StreamExt;
use kvik::{QueryError, QueryStats, Reader, Snapshot};

pub use datafusion;
pub use exec::Scan;

use exec::Counters;
use tables::Ctx;

/// A refused or failed statement.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SqlError {
    /// The native read failed, as the call of the same name would.
    #[error(transparent)]
    Query(#[from] QueryError),
    /// A `facts` read with no series predicate and no time range: refused on site (§2.4).
    #[error("{table} needs a series predicate or a time range")]
    FullScan {
        /// The table read.
        table: &'static str,
    },
    /// The statement did not parse, plan or run.
    #[error("sql: {0}")]
    Engine(DataFusionError),
}

/// The error a source raised, out of the engine's wrappers.
fn external(e: DataFusionError) -> Result<Box<dyn Error + Send + Sync>, DataFusionError> {
    match e {
        DataFusionError::External(x) => Ok(x),
        DataFusionError::Context(_, e) => external(*e),
        DataFusionError::Shared(a) => match Arc::try_unwrap(a) {
            Ok(e) => external(e),
            Err(a) => Err(DataFusionError::Shared(a)),
        },
        e => Err(e),
    }
}

impl From<DataFusionError> for SqlError {
    fn from(e: DataFusionError) -> Self {
        match external(e) {
            Ok(x) => match x.downcast::<QueryError>() {
                Ok(q) => SqlError::Query(*q),
                Err(x) => match x.downcast::<SqlError>() {
                    Ok(s) => *s,
                    Err(x) => SqlError::Engine(DataFusionError::External(x)),
                },
            },
            Err(e) => SqlError::Engine(e),
        }
    }
}

/// How statements run.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct SqlOptions {
    /// Bytes the engine's operators may hold, beside the reader's own cap (§2.4 Memory).
    pub memory_pool: usize,
    /// Rows per record batch.
    pub batch_rows: usize,
}

impl Default for SqlOptions {
    fn default() -> Self {
        SqlOptions {
            memory_pool: 64 << 20,
            batch_rows: 8_192,
        }
    }
}

/// What one statement read (`README.md` Push-down).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SqlStats {
    /// Rows the statement returned.
    pub rows: u64,
    /// Facts the native streams yielded.
    pub facts_read: u64,
    /// Native calls made, light ones included.
    pub native_calls: u64,
    /// Each scan as pushed down.
    pub scans: Vec<Scan>,
    /// How the statement's slot was admitted; `None` with the model backend.
    pub admission: Option<QueryStats>,
}

/// A statement's rows and what it read.
#[derive(Debug)]
#[non_exhaustive]
pub struct SqlAnswer {
    /// The rows.
    pub batches: Vec<RecordBatch>,
    /// What it read.
    pub stats: SqlStats,
}

/// Registers the tables and functions on `ctx`, every one reading at `snapshot` (§2.4: one snapshot per statement),
/// for the caller's own context and runtime; the result reads the counters.
pub fn register(ctx: &SessionContext, snapshot: Snapshot) -> Result<Registered, SqlError> {
    let c = Ctx {
        snap: snapshot,
        counters: Arc::new(Counters::default()),
    };
    ctx.register_table(
        "facts",
        Arc::new(tables::FactsTable {
            ctx: c.clone(),
            view: kvik::View::Current,
            name: "facts",
        }),
    )?;
    for (name, latest) in [("series", false), ("latest", true)] {
        ctx.register_table(
            name,
            Arc::new(tables::PerSeries {
                ctx: c.clone(),
                latest,
            }),
        )?;
    }
    for name in ["facts_as_of", "facts_as_of_time", "facts_history"] {
        ctx.register_udtf(
            name,
            Arc::new(functions::FactsAs {
                ctx: c.clone(),
                name,
            }),
        );
    }
    for (name, window) in [("buckets", false), ("window", true)] {
        ctx.register_udtf(
            name,
            Arc::new(functions::Native {
                ctx: c.clone(),
                window,
            }),
        );
    }
    Ok(Registered {
        counters: c.counters,
    })
}

/// The counters of the tables [`register`] added.
#[derive(Debug)]
pub struct Registered {
    counters: Arc<Counters>,
}

impl Registered {
    /// What has been read so far; `rows` and `admission` are left to the caller.
    pub fn stats(&self) -> SqlStats {
        let c = &self.counters;
        SqlStats {
            rows: 0,
            facts_read: c.facts_read.load(Ordering::Relaxed),
            native_calls: c.native_calls.load(Ordering::Relaxed),
            scans: c
                .scans
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
            admission: None,
        }
    }
}

/// Runs statements on a current-thread runtime of its own, one partition and one slot each (§2.4 One thread). Not
/// to be called from inside an async runtime.
#[derive(Debug)]
pub struct Sql {
    runtime: tokio::runtime::Runtime,
    options: SqlOptions,
}

impl Sql {
    /// A runner with `options`.
    pub fn new(options: SqlOptions) -> Result<Self, SqlError> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .map_err(|e| SqlError::Engine(DataFusionError::External(Box::new(e))))?;
        Ok(Sql { runtime, options })
    }

    fn context(&self) -> Result<SessionContext, SqlError> {
        let config = SessionConfig::new()
            .with_target_partitions(1)
            .with_batch_size(self.options.batch_rows.max(1));
        let rt = RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::new(GreedyMemoryPool::new(self.options.memory_pool)))
            .build_arc()?;
        Ok(SessionContext::new_with_config_rt(config, rt))
    }

    /// Runs `sql` at one statement snapshot of `reader` ([`Reader::statement`]), handing each batch to `each`; the
    /// slot is given up when it returns.
    pub fn run(
        &self,
        reader: &Reader,
        sql: &str,
        mut each: impl FnMut(&RecordBatch) -> Result<(), SqlError>,
    ) -> Result<SqlStats, SqlError> {
        let snapshot = reader.statement()?;
        let admission = reader.last_query_stats();
        let ctx = self.context()?;
        let registered = register(&ctx, snapshot)?;
        let rows = self.runtime.block_on(async {
            let mut stream = ctx.sql(sql).await?.execute_stream().await?;
            let mut rows = 0u64;
            while let Some(b) = stream.next().await {
                let b = b?;
                rows += b.num_rows() as u64;
                each(&b)?;
            }
            Ok::<_, SqlError>(rows)
        })?;
        let mut stats = registered.stats();
        stats.rows = rows;
        stats.admission = admission;
        Ok(stats)
    }

    /// As [`Sql::run`], gathering the rows.
    pub fn query(&self, reader: &Reader, sql: &str) -> Result<SqlAnswer, SqlError> {
        let mut batches = Vec::new();
        let stats = self.run(reader, sql, |b| {
            batches.push(b.clone());
            Ok(())
        })?;
        Ok(SqlAnswer { batches, stats })
    }
}
