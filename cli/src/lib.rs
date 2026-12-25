//! The command-line tool `kvik` (the query design's section 6): the read commands `series`, `latest` (static and
//! `--live`), `tail`, `range`, `at`, `summary`, `health`, `info` and `verify`, which write nothing to the store directory
//! but a temporary lease under `leases/` (Q-727, suppressed for `verify` with `--no-lease`), and the writer's
//! commands `rebuild` and `record-lost`, which open the store as its writer, `lost-check`, a reader's preview of
//! `record-lost`, and `restore`, which runs on the S3 sink its arguments and the environment name (Q-10262);
//! [`restore::run`] runs it on any sink.
//!
//! ```no_run
//! let args: Vec<String> = ["latest", "--store", "store", "*/*/power"].map(String::from).into();
//! kvik_cli::run(&args, None, kvik::env::Env::system(), &mut std::io::stdout()).unwrap();
//! ```

#![forbid(unsafe_code)]

mod args;
mod bucket;
mod commands;
mod files;
mod live;
mod lost;
mod out;
mod query;
pub mod restore;
mod show;
#[cfg(feature = "sql")]
mod sql;
mod verify;

use std::io::Write;
use std::path::PathBuf;

pub use args::{Args, Command, DEFAULT_POINTS, Format, Period, Read, Shape, Since, USAGE};

/// Why a command failed.
#[derive(Debug)]
pub enum Error {
    /// The command line is wrong.
    Usage(String),
    /// `restore` cannot make its sink from the arguments and the environment; nothing was contacted or written.
    Setup(String),
    /// The store could not be opened for reading.
    Open(kvik::OpenError),
    /// A read failed.
    Query(kvik::QueryError),
    /// Writing the output failed.
    Output(std::io::Error),
    /// The answer was written, but the reader knows of lost data it may lack (the query design's section 6).
    Losses(Vec<String>),
    /// `health` wrote its table, and the store needs attention.
    Unhealthy {
        /// The level the reader or the status file gives, then its reasons.
        reasons: Vec<String>,
    },
    /// A live read was closed; its row was written.
    Closed(String),
    /// `rebuild` could not open the store as its writer, or the rebuild failed.
    Rebuild(String),
    /// `record-lost` could not open the store as its writer, or the write failed.
    Writer(String),
    /// `restore` failed; the directory holds what the restore wrote (`cli/README.md` Exit status).
    Restore(kvik::BackupError),
    /// `restore` ended, with this many ranges of positions lost: the bucket no longer holds their files, or holds other
    /// content under their keys. The ranges were written.
    RestoredWithLosses(usize),
    /// The store refused `record-lost`, or `lost-check` says it would; nothing was recorded as lost.
    Refused(kvik::LostRefusal),
    /// A statement of `kvik sql` failed while it ran (the pool exhausted, a division by zero).
    Sql(String),
    /// `verify` wrote its report and found warnings or errors.
    Verify {
        /// Number of files with warnings.
        warnings: usize,
        /// Number of files with errors.
        errors: usize,
    },
}

/// The exit status for a temporary failure (`EX_TEMPFAIL`): the read may succeed when run again; see the README's "Exit status".
pub const EXIT_TEMPFAIL: u8 = 75;

/// The exit status of a refused `record-lost` or `lost-check`; see the README's "Exit status".
pub const EXIT_REFUSED: u8 = 3;

impl Error {
    /// The process exit status: 0 for a reader that stopped reading, 2 for bad usage or set-up or a
    /// verify that found errors, 3 for a refused `record-lost` or `lost-check`, 75 for an expired cut or a restore
    /// that may succeed when run again, else 1.
    pub fn exit_code(&self) -> u8 {
        match self {
            Error::Usage(_) | Error::Setup(_) | Error::Query(kvik::QueryError::Invalid { .. }) => 2,
            Error::Query(kvik::QueryError::CutExpired) => EXIT_TEMPFAIL,
            Error::Output(e) if e.kind() == std::io::ErrorKind::BrokenPipe => 0,
            Error::Refused(_) => EXIT_REFUSED,
            Error::Restore(e) => restore::exit_code(e),
            Error::Verify { errors: 0, .. } => 1,
            Error::Verify { .. } => 2,
            _ => 1,
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Usage(s) | Error::Setup(s) => write!(f, "{s}"),
            Error::Open(e) => write!(f, "cannot read the store: {e}"),
            Error::Query(kvik::QueryError::CutExpired) => {
                write!(
                    f,
                    "the store is starting or was reset; run the command again"
                )
            }
            Error::Query(kvik::QueryError::DirectoryUnavailable { bytes, .. }) => write!(
                f,
                "the series directories are behind by {bytes} sealed bytes: a running writer rebuilds them, so \
                 run the command again soon; if the writer is down, add --scan to read the log directly (slow)"
            ),
            Error::Query(e) => write!(f, "{e}"),
            Error::Output(e) => write!(f, "output: {e}"),
            Error::Losses(l) => write!(
                f,
                "the answer may be incomplete: {} loss{} ({}); see `kvik health`",
                l.len(),
                if l.len() == 1 { "" } else { "es" },
                l.join(", ")
            ),
            Error::Unhealthy { reasons } => {
                write!(f, "the store needs attention: {}", reasons.join(", "))
            }
            Error::Closed(r) => write!(f, "the live read was closed: {r}"),
            Error::Rebuild(e) => write!(f, "rebuild: {e}"),
            Error::Writer(e) => write!(f, "as the writer: {e}"),
            Error::Restore(e) => {
                write!(f, "restore: {e}")?;
                match restore::advice(e) {
                    Some(next) => write!(f, "\nnext: {next}"),
                    None => Ok(()),
                }
            }
            Error::RestoredWithLosses(n) => write!(
                f,
                "restore: not a whole restore: {n} range{} of positions lost, as the bucket no longer holds the file, \
                 or holds one that does not verify",
                if *n == 1 { "" } else { "s" }
            ),
            Error::Sql(e) => write!(f, "{e}"),
            Error::Refused(r) => write!(f, "refused, nothing recorded as lost: {r}"),
            Error::Verify {
                warnings,
                errors: 0,
            } => write!(
                f,
                "verify found {warnings} warning{}",
                if *warnings == 1 { "" } else { "s" }
            ),
            Error::Verify {
                warnings: 0,
                errors,
            } => write!(
                f,
                "verify found {errors} error{}",
                if *errors == 1 { "" } else { "s" }
            ),
            Error::Verify { warnings, errors } => write!(
                f,
                "verify found {errors} error{} and {warnings} warning{}",
                if *errors == 1 { "" } else { "s" },
                if *warnings == 1 { "" } else { "s" }
            ),
        }
    }
}

impl std::error::Error for Error {}

impl From<kvik::QueryError> for Error {
    fn from(e: kvik::QueryError) -> Self {
        Error::Query(e)
    }
}

impl From<kvik::OpenError> for Error {
    fn from(e: kvik::OpenError) -> Self {
        Error::Open(e)
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Output(e)
    }
}

/// Runs the command line `args` (without the program name) in `env`, writing to `out`; `store` is the directory used
/// when `--store` is not given.
pub fn run(
    args: &[String],
    store: Option<PathBuf>,
    env: kvik::env::Env,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let a = Args::parse(args, store)?;
    let clock = show::Clock::new(a.zone.as_deref())?;
    if let Command::Verify { quick, no_lease } = a.command {
        let done = verify::run(&a, quick, no_lease, &env, out);
        out.flush()?;
        return done;
    }
    match a.command {
        Command::Rebuild => return rebuild(&a, &env),
        Command::Restore { .. } => {
            let done = bucket::restore(&a, &|name| std::env::var_os(name), &env, out);
            out.flush()?;
            return done;
        }
        Command::RecordLost(call) => {
            let done = lost::record(&a, call, &env, out);
            out.flush()?;
            return done;
        }
        _ => {}
    }
    let reader = kvik::Reader::open(
        kvik::ReaderConfig::new(&a.store)
            .env(env.clone())
            .scan_uncovered(a.scan),
    )?;
    let c = commands::Ctx {
        args: &a,
        reader: &reader,
        env: &env,
        clock: &clock,
    };
    let done = match a.command {
        Command::Series => commands::series(&c, out),
        Command::Latest { live: false } => commands::latest(&c, out),
        Command::Latest { live: true } => live::latest(&c, out),
        Command::Tail { since, once } => live::tail(&c, since, once, out),
        Command::Range => query::range(&c, out),
        Command::At { t } => query::at(&c, t, out),
        Command::Summary => query::summary(&c, out),
        #[cfg(feature = "sql")]
        Command::Sql => sql::sql(&c, out),
        #[cfg(not(feature = "sql"))]
        Command::Sql => Err(Error::Usage(
            "sql is not in this build: build the tool with the feature `sql`".into(),
        )),
        Command::Health => commands::health(&c, out),
        Command::Info => commands::info(&c, out),
        Command::LostCheck {
            file,
            abandon_sources,
        } => lost::check(a.format, &reader, file, abandon_sources, out),
        Command::Verify { .. }
        | Command::Rebuild
        | Command::RecordLost(_)
        | Command::Restore { .. } => unreachable!(),
    };
    out.flush()?;
    done
}

/// `kvik rebuild`: one of the commands that open the store as its writer, so it fails while another writer runs.
/// The environment the binary runs `args` in. A reading command's only new file is its lease, which the writer must
/// read even under another account, so it is created as the umask allows (Q-13041); what a writing command creates
/// follows the store's descriptor, and is private in a new store (Q-13157).
pub fn environment(args: &[String], store: Option<PathBuf>) -> kvik::env::Env {
    let env = kvik::env::Env::system();
    match Args::parse(args, store).map(|a| a.command) {
        Ok(Command::Rebuild | Command::RecordLost(_) | Command::Restore { .. }) => env,
        _ => env.shared_files(),
    }
}

fn rebuild(a: &Args, env: &kvik::env::Env) -> Result<(), Error> {
    let fail = |e: &dyn std::fmt::Display| Error::Rebuild(e.to_string());
    let store = open_writer(a, env).map_err(Error::Rebuild)?;
    let done = block_on(store.rebuild(kvik::Rebuild::Derived)).map_err(|e| fail(&e));
    let shut = block_on(store.shutdown()).map_err(|e| fail(&e));
    done.and(shut)
}

/// Opens the store at `a.store` as its writer, in the zone in force.
fn open_writer(a: &Args, env: &kvik::env::Env) -> Result<kvik::Store, String> {
    let d = files::descriptor(&*env.fs, &a.store)
        .ok_or_else(|| format!("{} holds no store", a.store.display()))?;
    let (zone, _) = files::in_force(&*env.fs, &a.store, &d);
    block_on(kvik::Store::open(
        kvik::StoreConfig::new(&a.store, zone).env(env.clone()),
    ))
    .map_err(|e| e.to_string())
}

/// Runs a future on this thread, parking it while pending: the tool has no runtime of its own.
fn block_on<F: std::future::Future>(f: F) -> F::Output {
    struct Unpark(std::thread::Thread);
    impl std::task::Wake for Unpark {
        fn wake(self: std::sync::Arc<Self>) {
            self.0.unpark();
        }
    }
    let mut f = std::pin::pin!(f);
    let waker = std::task::Waker::from(std::sync::Arc::new(Unpark(std::thread::current())));
    let mut cx = std::task::Context::from_waker(&waker);
    loop {
        if let std::task::Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
        std::thread::park();
    }
}
