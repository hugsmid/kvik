//! A reader process across a restore into its directory (`docs/spec.md` §7 Readers, §8 Restore step 1): the restored
//! ends belong to the generation they were read under, and a mark of another generation is a restored store, taken as
//! a reader opened now would take it.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use kvik_log::reader::{LogReader, MARK_RETRIES, ReadEvent, ReaderError, VoidCause};
use kvik_log::setaside::SetAside;
use kvik_log::writer::Position as LogPos;

use super::{DurableReader, ReaderClock, log_config, query_error};
use crate::durable::lock;
use crate::durable::restore;
use crate::env::{Env, Fs};
use crate::error::{OpenError, QueryError};

/// The restored ends in force and the generation they were read under; `None` for the reader of a writer's process,
/// whose directory no restore replaces, and where no mark read.
#[derive(Clone, Debug)]
pub(crate) struct Aside {
    pub(super) generation: Option<u32>,
    pub(super) ends: Arc<SetAside>,
}

impl Aside {
    /// As the start of this process's writer read them.
    pub(crate) fn of_writer(env: &Env) -> Self {
        Aside {
            generation: None,
            ends: env.set_aside.clone(),
        }
    }

    /// As the store in `dir` has them now. The mark is read before the record: a restore writes its record before its
    /// generation's first mark, so the record read is that of the mark's generation, or of a later one, whose mark
    /// the next read of the log meets.
    pub(super) fn read(fs: &Arc<dyn Fs>, dir: &Path) -> Result<Self, OpenError> {
        let descriptor = kvik_log::store::read_descriptor(&**fs, dir).ok();
        let generation = descriptor.and_then(|d| {
            let read = || restore::mark_generation(&**fs, dir, &d.store_id);
            (0..=MARK_RETRIES).find_map(|_| read().ok().flatten())
        });
        let restored = restore::state(fs, dir)?;
        let ends = Arc::new(restored.map(|r| r.start.set_aside).unwrap_or_default());
        Ok(Aside { generation, ends })
    }
}

fn unread(dir: &Path, e: OpenError) -> QueryError {
    match e {
        OpenError::Io { path, source } => QueryError::Io { path, source },
        OpenError::Corrupt { file } => QueryError::Corrupt { file },
        OpenError::UnsupportedFormat {
            file,
            found,
            supported,
            offset,
            detail,
        } => QueryError::UnsupportedFormat {
            file,
            found,
            supported,
            offset,
            detail,
        },
        e => QueryError::Corrupt {
            file: format!("{}: {e}", dir.display()).into(),
        },
    }
}

impl DurableReader {
    pub(super) fn aside(&self) -> Aside {
        lock(&self.aside).clone()
    }

    /// A log reader of its own on the store, with this reader's ages: the fact index's, the lookups' and a live
    /// session's catch-up.
    pub(crate) fn second_reader(&self) -> Result<LogReader, ReaderError> {
        self.log_reader(&self.aside())
    }

    fn log_reader(&self, aside: &Aside) -> Result<LogReader, ReaderError> {
        let clock = Arc::new(ReaderClock(self.env.clock.clone()));
        let mut cfg = log_config(&self.dir, &self.env, clock, aside);
        (cfg.lease_refresh, cfg.cut_max_age) = (self.lease_refresh, self.cut_max_age);
        cfg.writer = self.writer.clone();
        cfg.published = self.published.clone();
        LogReader::open(cfg)
    }

    /// Takes the restored store in the directory: its ends, a new log reader (a restore gives file ids again, by which
    /// the held one keeps what it read), and nothing kept of the store before. Every cut taken ends, and the live
    /// sessions are told that everything is void (Q-13891). An error changes nothing.
    pub(super) fn adopt(&self) -> Result<(), Arc<QueryError>> {
        let aside =
            Aside::read(&self.env.fs, &self.dir).map_err(|e| Arc::new(unread(&self.dir, e)))?;
        let Some(to) = aside.generation else {
            return Err(Arc::new(QueryError::MarkUnreadable));
        };
        let log = self
            .log_reader(&aside)
            .map_err(|e| Arc::new(query_error(&self.dir, e)))?;
        let mut w = self.lock();
        let Some(old) = w.log.replace(log) else {
            w.log = None;
            return Err(Arc::new(QueryError::Closed));
        };
        let void = ReadEvent::Void {
            above: LogPos::default(),
            cause: VoidCause::Generation {
                from: old.state().generation,
                to,
            },
        };
        let _ = old.close();
        if let Some(f) = w.facts.take() {
            let _ = f.log.close();
        }
        w.latest = None;
        w.seed_stamp = None;
        w.lost_ranges = Arc::default();
        w.chunks = None;
        w.closed_seen = 0;
        // Before the reads at a cut are dropped: one that ends later keeps nothing under a view of the log before.
        *lock(&self.aside) = aside;
        self.cuts.replace_log();
        if let Some(l) = lock(&self.lookups).take() {
            let _ = l.close();
        }
        lock(&self.rows).clear();
        self.rows_read.store(false, Ordering::SeqCst);
        lock(&self.searched).clear();
        *lock(&self.compacted_latest) = None;
        lock(&self.tree).clear();
        self.seeded.store(false, Ordering::Relaxed);
        self.note_missing(None);
        self.latch.clear();
        if let Some(mut c) = self.hub.collector() {
            c.events(&[void], &[]);
            let now = self.monotonic();
            self.hub.finish(Some(c.skipped()), now, self.cut_max_age);
            self.hub.ring_pending();
        }
        Ok(())
    }
}
