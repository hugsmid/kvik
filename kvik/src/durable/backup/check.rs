//! The scheduled check of the bucket on the `kvik-backup` thread (Q-10257): its schedule, its
//! figures, and what it tells [`Answers`](crate::durable::repair::copy::Answers).

use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use kvik_backup::LocalStore;
use kvik_backup::check::{BucketCheck, CheckConfig, CheckStep};
use kvik_backup::envelope::ChunkedXChaCha;
use kvik_backup::fetch::Judge;
use kvik_backup::keys::{Keys, ObjectName};
use kvik_backup::port::ManifestPort;
use kvik_backup::upload::UploadError;
use kvik_files::catalogue::Catalogue;
use kvik_files::desc::{FileRef, kind};
use kvik_log::fs::{Fs, OpenMode};
use kvik_sink_api::{BackupSink, SinkError, VerifyError};

use super::port::StorePort;
use super::run::block_on_until;
use super::{Gauge, Tuning, mono};
use crate::durable::compact::publish::final_path;
use crate::durable::release_executor::segment_path;
use crate::durable::{Writer, repair_copy, scrub};
use crate::env::Clock;
use crate::health::BucketCheckStats;
use crate::time::Timestamp;

/// The check and what feeds the copy answers.
pub(super) struct Checker {
    check: BucketCheck<Arc<dyn BackupSink>, ChunkedXChaCha>,
    /// Off with `scrub.period`: files are asked for and no pass runs.
    passes: bool,
    keys: Keys,
    port: StorePort,
    fs: Arc<dyn Fs>,
    dir: PathBuf,
    gauge: Arc<Gauge>,
    copy: Arc<repair_copy::Shared>,
    scrub: Option<Arc<scrub::Handle>>,
    fail_retry: Duration,
    /// No step before this, after one that failed.
    held: Option<Instant>,
    error: Option<String>,
    /// As `held` and `error`, for the files asked for.
    ask_held: Option<Instant>,
    ask_error: Option<String>,
    /// What the answers were last refreshed from.
    told: Option<(u64, Vec<FileRef>)>,
}

impl Checker {
    pub(super) fn new(
        w: &Arc<Writer>,
        port: StorePort,
        sink: Arc<dyn BackupSink>,
        envelope: ChunkedXChaCha,
        tuning: &Tuning,
    ) -> Self {
        let local = LocalStore {
            fs: w.env.fs.clone(),
            dir: w.dir.clone(),
        };
        let cfg = CheckConfig {
            judge: judge(w, tuning),
            period: w.backup.period.unwrap_or(Duration::MAX),
            sample: w.backup.config.sample_download,
        };
        let mut check = BucketCheck::new(sink, envelope, Keys::new(w.store_id), local, cfg);
        // A first pass over a half-uploaded store would put the check of the rest off by a period.
        check.allow_first_pass(false);
        Self {
            check,
            passes: w.backup.period.is_some(),
            keys: Keys::new(w.store_id),
            port,
            fs: w.env.fs.clone(),
            dir: w.dir.clone(),
            gauge: w.backup.gauge.clone(),
            copy: w.copy_shared().clone(),
            scrub: w.scrub.clone(),
            fail_retry: tuning.fail_retry,
            held: None,
            error: None,
            ask_held: None,
            ask_error: None,
            told: None,
        }
    }

    /// Puts a file whose bytes failed their hash at an upload first in the local check (Q-10247).
    pub(super) fn suspect(&self, f: FileRef) {
        if let Some(h) = &self.scrub {
            h.suspect(f.kind, f.file_id);
        }
    }

    /// Whether an upload stopped at one file: the bucket is then this store's, and the check may run on. Other content
    /// under a file's key is for the check to find, as that takes the file out of the queue (Q-12777).
    pub(super) fn one_file(&self, e: &UploadError) -> bool {
        match e {
            UploadError::LocalHash { .. }
            | UploadError::TooLarge { .. }
            | UploadError::Unreadable { .. } => true,
            UploadError::Verify(VerifyError::Sink(SinkError::Exists { key })) => {
                matches!(self.keys.parse(key), Some(ObjectName::File { .. }))
            }
            _ => false,
        }
    }

    /// Brings the copy answers up to the manifest and to what this run judged.
    pub(super) fn refresh(&mut self) {
        let mut judged = self.copy.no_copies();
        judged.extend(self.check.no_copies());
        let c = self.port.snapshot();
        let now = (c.last_epoch(), judged);
        if self.told.as_ref() != Some(&now) {
            self.gauge.answers.refresh(&c, now.1.iter().copied());
            self.told = Some(now);
        }
    }

    /// One step for a damaged file no copy record names (Q-12781), whatever the uploads do. `None` once stopped; else
    /// how long until a file is due, if one is asked for.
    pub(super) fn ask(&mut self, clock: &dyn Clock, stop: &AtomicBool) -> Option<Option<Duration>> {
        if let Some(left) = left(self.ask_held) {
            return Some(Some(left));
        }
        let step = block_on_until(self.check.ask(&mut self.port, mono(clock)), stop)?;
        if let Some(f) = step.answered {
            self.copy.heard(f, mono(clock));
        }
        match step.did {
            Some(CheckStep::Failed(e)) => {
                self.ask_error = Some(e.to_string());
                self.ask_held = Some(Instant::now() + self.fail_retry);
                return Some(Some(self.fail_retry));
            }
            Some(_) => {
                self.ask_error = None;
                self.refresh();
            }
            None => {}
        }
        Some(step.next)
    }

    /// One step, after an upload step that was `idle` or stopped at one file. `None` once stopped; else how long to
    /// wait, or as long as an idle upload does.
    pub(super) fn step(
        &mut self,
        clock: &dyn Clock,
        idle: bool,
        stop: &AtomicBool,
    ) -> Option<Option<Duration>> {
        if !self.passes {
            return Some(None);
        }
        if let Some(left) = left(self.held) {
            return Some(Some(left));
        }
        if idle {
            self.check.allow_first_pass(true);
        }
        let c = self.port.snapshot();
        let local = |f: FileRef| on_disk(&*self.fs, &self.dir, &c, f);
        let step = self
            .check
            .step(&mut self.port, mono(clock), clock.wall().0, &local);
        let wait = match block_on_until(step, stop)? {
            CheckStep::Failed(e) => {
                self.error = Some(e.to_string());
                self.held = Some(Instant::now() + self.fail_retry);
                Some(self.fail_retry)
            }
            CheckStep::Retry { after } => Some(after),
            CheckStep::Idle { .. } => {
                self.error = None;
                None
            }
            _ => {
                self.error = None;
                Some(Duration::ZERO)
            }
        };
        self.refresh();
        Some(wait)
    }

    pub(super) fn stats(&self) -> BucketCheckStats {
        let f = self.check.figures();
        BucketCheckStats {
            pass_started: f.pass_start.map(Timestamp),
            last_pass_completed: f.last_complete.map(Timestamp),
            objects_checked: f.listing.current,
            lookups: f.lookups,
            lost: f.lost,
            corrupted: f.damaged,
            sampled: f.sampled,
            sampled_bytes: f.sampled_bytes,
            superseded: f.listing.superseded,
            ahead: f.listing.ahead,
            error: self.error.clone().or_else(|| self.ask_error.clone()),
        }
    }
}

/// What is left of a wait until `until`.
fn left(until: Option<Instant>) -> Option<Duration> {
    until
        .map(|t| t.saturating_duration_since(Instant::now()))
        .filter(|d| !d.is_zero())
}

/// When a copy is lost or damaged in the bucket (Q-82), for the check and the repairs alike.
pub(super) fn judge(w: &Writer, tuning: &Tuning) -> Judge {
    Judge {
        lost_tries: w.repair.lost_tries,
        lost_over: w.repair.lost_over,
        retry_first: tuning.retry_first,
        retry_max: tuning.retry_max,
    }
}

/// Only a file that is not found is absent: one that fails to open for another reason may be whole (Q-12778).
pub(super) fn on_disk(fs: &dyn Fs, dir: &std::path::Path, c: &Catalogue, f: FileRef) -> bool {
    let Some(g) = c.file(f).map(|e| e.description.generation) else {
        return false;
    };
    let path = match f.kind {
        kind::LOG_SEGMENT => segment_path(dir, g, f.file_id),
        kind::COMPACTED => final_path(dir, g, f.file_id),
        _ => return false,
    };
    !matches!(fs.open(&path, OpenMode::Read), Err(e) if e.kind() == ErrorKind::NotFound)
}
