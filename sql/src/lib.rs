//! SQL over a kvik store (roadmap 9.1a; the query design's §2.4): the tables `series`, `facts` and `latest`, the
//! functions `facts_as_of`, `facts_as_of_time`, `facts_history`, `buckets` and `window`, every one read at one
//! snapshot per statement, admitted by one query slot. Only queries run (Q-11281).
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
mod guard;
mod stop;
mod tables;

/// The integration tests' helpers, which the unit tests share, name the crate as a user does.
#[cfg(test)]
extern crate self as kvik_sql;

use std::error::Error;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use datafusion::arrow::record_batch::RecordBatch;
use datafusion::error::DataFusionError;
use datafusion::execution::disk_manager::{DiskManagerBuilder, DiskManagerMode};
use datafusion::execution::memory_pool::GreedyMemoryPool;
use datafusion::execution::runtime_env::RuntimeEnvBuilder;
use datafusion::physical_plan::execute_stream;
use datafusion::prelude::{SessionConfig, SessionContext};
use futures::StreamExt;
use kvik::{QueryError, QueryStats, Reader, Snapshot};

pub use datafusion;
pub use exec::Scan;
pub use stop::Cancel;

use exec::Counters;
use stop::Stop;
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
    /// Not a query: DDL, DML, `COPY`, `SET` and other statements are refused before anything runs (Q-11281).
    #[error("sql: only queries run; {statement} refused")]
    NotAQuery {
        /// What the statement would have done.
        statement: String,
    },
    /// More operators and keywords, or more tables and queries, than [`SqlOptions::max_operators`]: refused before it
    /// is planned (Q-11282, Q-11421).
    #[error("sql: {operators} operators, keywords, tables or queries, above the limit of {limit}")]
    TooComplex {
        /// Operators and keywords, or tables and queries, counted.
        operators: usize,
        /// The limit.
        limit: usize,
    },
    /// More grouping sets than [`SqlOptions::max_grouping_sets`]: refused before it is planned (Q-13044).
    #[error("sql: {sets} grouping sets, above the limit of {limit}")]
    TooManyGroupingSets {
        /// The grouping sets counted; `usize::MAX` for that many or more.
        sets: usize,
        /// The limit.
        limit: usize,
    },
    /// [`SqlOptions::deadline`] passed before the statement ended (Q-13044).
    #[error("sql: the statement's deadline passed")]
    DeadlinePassed,
    /// The statement's [`Cancel`] was cancelled before it ended (Q-13044).
    #[error("sql: the statement was cancelled")]
    Cancelled,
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

/// Why the statement was stopped, from an error the plan still holds: a join shares the error of the side it gathers
/// (Q-13044).
fn stopped(e: &DataFusionError) -> Option<SqlError> {
    match e {
        DataFusionError::External(x) => match x.downcast_ref()? {
            SqlError::DeadlinePassed => Some(SqlError::DeadlinePassed),
            SqlError::Cancelled => Some(SqlError::Cancelled),
            _ => None,
        },
        DataFusionError::Context(_, e) => stopped(e),
        DataFusionError::Shared(a) => stopped(a),
        _ => None,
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
            Err(e) => stopped(&e).unwrap_or(SqlError::Engine(e)),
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
    /// Operators and keywords a statement may hold, refused above before parsing (Q-11282): it bounds the depth of
    /// an expression, and so the engine thread's stack, and the planning time, which grows with its square. Tables and
    /// queries a statement names are held to the same limit (Q-11421).
    pub max_operators: usize,
    /// Grouping sets a statement may ask for (`CUBE`, `ROLLUP`, `GROUPING SETS`), refused above before planning
    /// (Q-13044): the planner's memory grows with them and is not counted in `memory_pool`.
    pub max_grouping_sets: usize,
    /// The longest a statement may run, its wait for a slot included; `None`, the default, for no limit (Q-13160).
    pub deadline: Option<Duration>,
}

impl Default for SqlOptions {
    fn default() -> Self {
        SqlOptions {
            memory_pool: 64 << 20,
            batch_rows: 8_192,
            max_operators: 1_024,
            max_grouping_sets: 4_096,
            deadline: None,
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
    /// How the statement's slot was admitted (its own, Q-11280); `None` with the model backend.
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
/// for the caller's own context and runtime; the result reads the counters. The caller keeps the [`kvik::Statement`]
/// that holds the slot, and its context decides which statements run: nothing here refuses one (Q-11281).
pub fn register(ctx: &SessionContext, snapshot: Snapshot) -> Result<Registered, SqlError> {
    register_stopping(ctx, snapshot, Stop::default())
}

fn register_stopping(
    ctx: &SessionContext,
    snapshot: Snapshot,
    stop: Stop,
) -> Result<Registered, SqlError> {
    let c = Ctx {
        snap: snapshot,
        counters: Arc::new(Counters::default()),
        stop,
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

fn engine_error(e: std::io::Error) -> SqlError {
    SqlError::Engine(DataFusionError::External(Box::new(e)))
}

/// The engine thread's stack: the planner recurses once per expression level and clones a deep expression by
/// recursion with no guard; a chain of casts, the costliest level measured, takes 8 to 16 KiB a level of two
/// operators (Q-11350), so 32 KiB an operator.
fn stack_bytes(max_operators: usize) -> usize {
    max_operators.max(1_024).saturating_mul(32 << 10)
}

/// Plans and runs `sql` on this thread's own current-thread runtime, sending each batch to `tx`; every plan, task
/// and runtime of the statement is dropped before it returns, a partition's task never polled included (Q-11280),
/// and so when `stop` ends it.
fn execute(
    ctx: SessionContext,
    sql: &str,
    stop: &Stop,
    tx: SyncSender<RecordBatch>,
) -> Result<u64, SqlError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .build()
        .map_err(engine_error)?;
    runtime.block_on(async {
        let plan = ctx.state().create_logical_plan(sql).await?;
        guard::queries_only(&plan)?;
        stop.check()?;
        let planned = ctx.execute_logical_plan(plan).await?;
        let tasks = Arc::new(planned.task_ctx());
        let plan = stop.over(planned.create_physical_plan().await?)?;
        stop.check()?;
        let mut stream = execute_stream(plan, tasks)?;
        let mut rows = 0u64;
        while let Some(b) = stream.next().await {
            let b = b?;
            rows += b.num_rows() as u64;
            if tx.send(b).is_err() {
                break;
            }
        }
        Ok(rows)
    })
}

/// Runs each statement on a thread and current-thread runtime of its own, one partition and one slot each (§2.4 One
/// thread, Q-11350); the calling thread blocks and receives the batches.
#[derive(Debug)]
pub struct Sql {
    options: SqlOptions,
}

impl Sql {
    /// A runner with `options`.
    pub fn new(options: SqlOptions) -> Result<Self, SqlError> {
        Ok(Sql { options })
    }

    fn context(&self) -> Result<SessionContext, SqlError> {
        let config = SessionConfig::new()
            .with_target_partitions(1)
            .with_batch_size(self.options.batch_rows.max(1));
        let rt = RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::new(GreedyMemoryPool::new(self.options.memory_pool)))
            // An operator above the pool fails its statement (Q-11168) and writes no temporary file (Q-13045).
            .with_disk_manager_builder(
                DiskManagerBuilder::default().with_mode(DiskManagerMode::Disabled),
            )
            .build_arc()?;
        Ok(SessionContext::new_with_config_rt(config, rt))
    }

    /// Runs query `sql` in one [`Reader::statement`], handing each batch to `each`; the slot is given up when it
    /// returns, unwinds included.
    pub fn run(
        &self,
        reader: &Reader,
        sql: &str,
        each: impl FnMut(&RecordBatch) -> Result<(), SqlError>,
    ) -> Result<SqlStats, SqlError> {
        self.run_until(reader, sql, &Stop::new(None, self.options.deadline), each)
    }

    /// As [`Sql::run`], ended by `cancel` too: [`SqlError::Cancelled`] once the operator at work has made its batch
    /// (Q-13161). A wait for a slot is not ended early, and a handle already cancelled reads nothing.
    pub fn run_with(
        &self,
        reader: &Reader,
        sql: &str,
        cancel: &Cancel,
        each: impl FnMut(&RecordBatch) -> Result<(), SqlError>,
    ) -> Result<SqlStats, SqlError> {
        let stop = Stop::new(Some(cancel), self.options.deadline);
        self.run_until(reader, sql, &stop, each)
    }

    fn run_until(
        &self,
        reader: &Reader,
        sql: &str,
        stop: &Stop,
        mut each: impl FnMut(&RecordBatch) -> Result<(), SqlError>,
    ) -> Result<SqlStats, SqlError> {
        let o = &self.options;
        guard::shallow(sql, o.max_operators)?;
        guard::narrow(sql, o.max_operators, o.max_grouping_sets)?;
        stop.check()?;
        let statement = reader.statement()?;
        stop.check()?;
        let ctx = self.context()?;
        let registered = register_stopping(&ctx, statement.snapshot().clone(), stop.clone())?;
        let (tx, rx) = sync_channel(1);
        let rows = std::thread::scope(|scope| {
            let engine = std::thread::Builder::new()
                .name("kvik-sql".into())
                .stack_size(stack_bytes(self.options.max_operators))
                .spawn_scoped(scope, move || execute(ctx, sql, stop, tx))
                .map_err(engine_error)?;
            let stopped = rx.iter().find_map(|b| each(&b).err());
            drop(rx);
            let ran = engine
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
            stopped.map_or(ran, Err)
        })?;
        let mut stats = registered.stats();
        stats.rows = rows;
        stats.admission = statement.admission().copied();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stop_is_found_in_an_error_another_holds_and_any_other_error_stays_the_engines() {
        let of = |e: SqlError| {
            let side = DataFusionError::External(Box::new(e)).context("a side");
            let shared = Arc::new(side);
            let e = DataFusionError::Shared(shared.clone()).context("a join");
            (SqlError::from(e), shared).0
        };
        assert!(matches!(of(SqlError::Cancelled), SqlError::Cancelled));
        assert!(matches!(
            of(SqlError::DeadlinePassed),
            SqlError::DeadlinePassed
        ));
        let other = of(SqlError::NotAQuery {
            statement: String::new(),
        });
        assert!(matches!(other, SqlError::Engine(_)), "{other:?}");
    }

    #[test]
    fn a_statements_context_makes_no_temporary_file() {
        let sql = Sql::new(SqlOptions::default()).unwrap();
        let disk = &sql.context().unwrap().runtime_env().disk_manager;
        assert!(!disk.tmp_files_enabled());
        assert!(disk.create_tmp_file("a sort").is_err());
    }
}
