//! `Store::attach_backup` on the durable backend (backup-81d 3.1, 3.2): the attach checks, the probe on the
//! caller's future, the `ReleasedLog` refusal under the manifest slot, and the `kvik-backup` thread that steps the
//! upload driver and publishes its progress for stats and health.

use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{JoinHandle, Thread};
use std::time::Duration;

use kvik_backup::LocalStore;
use kvik_backup::envelope::{ChunkedXChaCha, EnvelopeError};
use kvik_backup::keys::Keys;
use kvik_backup::upload::{
    BackupDriver, Progress, Refused, Step, UploadConfig, UploadError, Uploader,
};
use kvik_files::catalogue::Catalogue;
use kvik_files::desc::kind;
use kvik_log::fs::{Fs, OpenMode};
use kvik_log::name::SegmentName;
use kvik_log::store::LOG_DIR;
use kvik_sink_api::{BackupSink, SinkError, VerifyError};

use self::check::Checker;
use super::manifest::Bell;
use super::manifest::unlisted::Waiting;
use super::repair::copy::Answers;
use super::{Writer, lock};
use crate::env::Clock;
use crate::error::BackupError;
use crate::health::{BackupRefusal, BackupStats, BucketCheckStats, Reason};
use crate::time::Timestamp;
use crate::types::Position;
use crate::{BackupConfig, Encryption};

mod check;
pub(crate) mod port;

/// The driver's limits and the thread's waits (Q-10245).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Tuning {
    pub(crate) retry_first: Duration,
    pub(crate) retry_max: Duration,
    pub(crate) max_object: u64,
    /// The longest an idle or held thread waits without a wake.
    pub(crate) idle_poll: Duration,
    /// The wait after a failed step.
    pub(crate) fail_retry: Duration,
    /// The longest manifest a restore writes and an open reads (Q-13746).
    pub(crate) restore_limit: u64,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            retry_first: Duration::from_secs(1),
            retry_max: Duration::from_secs(300),
            max_object: 5 << 30,
            idle_poll: Duration::from_secs(5),
            fail_retry: Duration::from_secs(60),
            restore_limit: kvik_log::manifest::MAX_MANIFEST_FILE,
        }
    }
}

/// The store's backup: what is attached, and what stats and health read of it.
#[derive(Debug)]
pub(crate) struct Backup {
    state: Mutex<State>,
    /// What the release step reads of this backup (3.3).
    pub(crate) gauge: Arc<Gauge>,
    config: BackupConfig,
    /// `scrub.period`, the schedule of the check of the bucket too.
    period: Option<Duration>,
    pub(crate) tuning: Mutex<Tuning>,
    /// The generation a restore claimed above this store's, once seen: for the rest of the process (3.4; Q-10243).
    superseded: Arc<Mutex<Option<u32>>>,
}

/// The backup state the release rule reads (3.3, A1.4), shared with the compaction job.
#[derive(Debug, Default)]
pub(crate) struct Gauge {
    /// Set under the manifest slot by a passed attach, for the rest of the process; read by the release step under
    /// the same slot (Q-9562).
    pub(crate) attached: AtomicBool,
    /// What the bucket has said of single files.
    pub(crate) answers: Answers,
    shared: Mutex<Option<Arc<Mutex<Shared>>>>,
    superseded: Arc<Mutex<Option<u32>>>,
    stall_after: Duration,
}

/// What [`Gauge::read`] returns: the fields of `kvik_files::release::Backup`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Reading {
    pub(crate) attached: bool,
    pub(crate) marked_through: u64,
    pub(crate) stalled: bool,
}

impl Gauge {
    pub(crate) fn new(stall_after: Duration) -> Self {
        Self {
            stall_after,
            ..Self::default()
        }
    }

    /// A1.4: `stalled` is health's `BackupStalled`, an ended thread or `Superseded`; the figure is 0 until the
    /// thread has published a step. Attached with no upload session yet holds release like a stall (Q-11541, Q-12430).
    pub(crate) fn read(&self, now: Duration) -> Reading {
        let attached = self.attached.load(Ordering::SeqCst);
        let superseded = lock(&self.superseded).is_some();
        let Some(shared) = lock(&self.shared).clone() else {
            return Reading {
                attached,
                marked_through: 0,
                stalled: superseded || attached,
            };
        };
        let s = lock(&shared);
        Reading {
            attached,
            marked_through: s.progress.marked_through,
            stalled: superseded || s.ended || stalled(&s, now, self.stall_after).is_some(),
        }
    }

    /// Stands in for an upload thread that has published `marked_through`, for tests.
    #[cfg(test)]
    pub(crate) fn published(&self, marked_through: u64) -> Arc<Mutex<Shared>> {
        let mut s = Shared::default();
        s.progress.marked_through = marked_through;
        let s = Arc::new(Mutex::new(s));
        *lock(&self.shared) = Some(s.clone());
        s
    }
}

/// Why the latest attach was refused, and the wall time of the first refusal since an attach passed (Q-12746).
#[derive(Clone, Copy, Debug)]
struct Refusal {
    why: BackupRefusal,
    since: Timestamp,
}

#[derive(Debug)]
enum State {
    Detached,
    /// An attach is probing; an earlier refusal stays reported meanwhile.
    Attaching(Option<Refusal>),
    /// Health reports it until an attach passes (api.md Refused buckets).
    Refused(Refusal),
    Attached(Handle),
}

#[derive(Debug)]
struct Handle {
    shared: Arc<Mutex<Shared>>,
    stop: Arc<AtomicBool>,
    bell: Arc<Bell>,
    thread: Option<JoinHandle<()>>,
}

/// What the thread publishes after each step.
#[derive(Debug, Default)]
pub(crate) struct Shared {
    pub(crate) progress: Progress,
    /// A failure no retry mends, or a panic of the thread: stalled at once from this monotonic instant.
    stuck: Option<(Duration, String)>,
    /// When the step running now began (monotonic), of the uploads or of the check of the bucket, which the uploads
    /// wait behind (Q-13167); `None` between steps.
    step_since: Option<Duration>,
    /// The last step found nothing to do.
    pub(crate) idle: bool,
    /// Steps taken.
    pub(crate) steps: u64,
    /// The thread has returned or panicked: nothing more is uploaded in this process.
    pub(crate) ended: bool,
    /// The check of the bucket; its failures never stall the uploads.
    check: BucketCheckStats,
}

/// Why uploads count as stalled now, if they do: since when (monotonic) and the error (3.1 Health).
fn stalled(s: &Shared, now: Duration, stall_after: Duration) -> Option<(Duration, String)> {
    if let Some((at, e)) = &s.stuck {
        let since = s.progress.failing_since.map_or(*at, |f| f.min(*at));
        return Some((since, e.clone()));
    }
    let long = |since: &Duration| now.saturating_sub(*since) >= stall_after;
    let failing = s.progress.failing_since.filter(long);
    let step = s.step_since.filter(long);
    match (failing, step) {
        (Some(f), step) if step.is_none_or(|b| f <= b) => {
            Some((f, s.progress.last_error.clone().unwrap_or_default()))
        }
        (_, step) => Some((step?, LONG_STEP.to_owned())),
    }
}

/// Q-13167.
const LONG_STEP: &str = "a backup step has run since then without an answer";
/// The queue health and stats report: the driver's, and the sealed segments no record lists (Q-13029).
fn queued(p: &Progress, unlisted: Waiting) -> Waiting {
    Waiting {
        files: p.queued_files.saturating_add(unlisted.files),
        bytes: p.queued_bytes.saturating_add(unlisted.bytes),
    }
}

/// A failure that a retry cannot mend stalls at once (3.1 Health).
fn unmendable(e: &UploadError) -> bool {
    matches!(
        e,
        UploadError::MarkerVersion { .. }
            | UploadError::Object { .. }
            | UploadError::ForeignClaim { .. }
            | UploadError::Verify(VerifyError::Reported { .. })
            | UploadError::Verify(VerifyError::Sink(SinkError::Exists { .. }))
            | UploadError::Envelope(EnvelopeError::TooLarge { .. })
            | UploadError::LocalHash { .. }
            | UploadError::TooLarge { .. }
            | UploadError::Diverged { .. }
    )
}

fn mono(clock: &dyn Clock) -> Duration {
    Duration::from_nanos(clock.monotonic().0)
}

fn refusal(r: Refused) -> Result<BackupRefusal, BackupError> {
    Ok(match r {
        Refused::NoConditionalWrites => BackupRefusal::NoConditionalWrites,
        Refused::NoChecksums => BackupRefusal::NoChecksums,
        Refused::OtherStore { .. } => BackupRefusal::OtherStore,
        Refused::WrongKey => BackupRefusal::WrongKey,
        Refused::BackupMissing => BackupRefusal::BackupMissing,
        Refused::ForeignClaim { generation } => BackupRefusal::ForeignClaim { generation },
        Refused::Superseded { by } => return Err(BackupError::Superseded { generation: by }),
        Refused::Sink(e) => return Err(BackupError::Sink(e)),
        r => {
            return Err(BackupError::Sink(SinkError::Failed {
                reason: r.to_string(),
            }));
        }
    })
}

/// Step 4: a released log segment that is gone from the device and has no deep copy cannot reach a bucket
/// (Q-10240). One still present is not refused: the unlinking step re-checks it and the queue uploads it.
fn released_unreachable(fs: &dyn Fs, dir: &std::path::Path, c: &Catalogue) -> bool {
    c.released().keys().any(|f| {
        let Some(e) = c.file(*f) else {
            return false;
        };
        let d = &e.description;
        if d.kind != kind::LOG_SEGMENT || e.deep.is_some() {
            return false;
        }
        let name = SegmentName {
            generation: d.generation,
            file_id: d.file_id,
            sealed: true,
        };
        let path = dir.join(LOG_DIR).join(name.to_string());
        matches!(fs.open(&path, OpenMode::Read), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
    })
}

/// Puts the state back unless the attach got past its last `await` (a dropped future attaches nothing).
struct Undo<'a> {
    backup: &'a Backup,
    before: Option<State>,
}

impl Drop for Undo<'_> {
    fn drop(&mut self) {
        if let Some(s) = self.before.take() {
            *lock(&self.backup.state) = s;
        }
    }
}

impl Backup {
    pub(crate) fn new(config: BackupConfig, period: Option<Duration>, gauge: Arc<Gauge>) -> Self {
        Self {
            state: Mutex::new(State::Detached),
            superseded: gauge.superseded.clone(),
            gauge,
            config,
            period,
            tuning: Mutex::new(Tuning::default()),
        }
    }

    /// The generation that retired this store, if one did (3.4).
    pub(crate) fn superseded(&self) -> Option<u32> {
        *lock(&self.superseded)
    }

    pub(super) fn superseded_cell(&self) -> Arc<Mutex<Option<u32>>> {
        self.superseded.clone()
    }

    /// `BackupStats` (3.2): default until an attach passes. `unlisted` is what the driver cannot see yet.
    pub(crate) fn stats(&self, unlisted: impl FnOnce() -> Waiting) -> BackupStats {
        let st = lock(&self.state);
        let State::Attached(h) = &*st else {
            return BackupStats::default();
        };
        let (p, check) = {
            let s = lock(&h.shared);
            (s.progress.clone(), s.check.clone())
        };
        let queued = queued(&p, unlisted());
        BackupStats {
            attached: true,
            backed_up_through: p.backed_up_through.map(|(generation, sequence)| Position {
                generation,
                sequence,
            }),
            queued_files: queued.files,
            queued_bytes: queued.bytes,
            queued_records: p.queued_records,
            uploaded_files: p.uploaded_files,
            uploaded_bytes: p.uploaded_bytes,
            retries: p.retries,
            check,
        }
    }

    /// `Superseded`, `BackupStalled` or `BackupRefused`, the first that holds now.
    pub(crate) fn reason(&self, clock: &dyn Clock, unlisted: Waiting) -> Option<Reason> {
        if let Some(generation) = self.superseded() {
            return Some(Reason::Superseded { generation });
        }
        let st = lock(&self.state);
        match &*st {
            State::Refused(r) | State::Attaching(Some(r)) => Some(Reason::BackupRefused(r.why)),
            State::Attached(h) => {
                let s = lock(&h.shared);
                let (since, error) = self.stalled_since(&s, clock)?;
                Some(Reason::BackupStalled {
                    since,
                    queued_files: queued(&s.progress, unlisted).files,
                    error,
                })
            }
            State::Detached | State::Attaching(None) => None,
        }
    }

    /// `RestoreLimitNear` from three quarters of the limit on, while a backup is attached (Q-13746).
    pub(crate) fn restore_limit_near(&self) -> Option<Reason> {
        let bytes = match &*lock(&self.state) {
            State::Attached(h) => lock(&h.shared).progress.restore_bytes,
            _ => return None,
        };
        let limit = lock(&self.tuning).restore_limit;
        (bytes >= limit - limit / 4).then_some(Reason::RestoreLimitNear { bytes, limit })
    }

    fn stalled_since(&self, s: &Shared, clock: &dyn Clock) -> Option<(Timestamp, String)> {
        let now = mono(clock);
        let (since, error) = stalled(s, now, self.config.stall_after)?;
        let ago = i64::try_from(now.saturating_sub(since).as_nanos()).unwrap_or(i64::MAX);
        Some((Timestamp(clock.wall().0.saturating_sub(ago)), error))
    }

    /// Since when the backup counts as failed for `Alert::BackupFailed`: its stall or its first refusal; `None` once
    /// superseded, which is a fault.
    pub(crate) fn failed_since(&self, clock: &dyn Clock) -> Option<Timestamp> {
        if self.superseded().is_some() {
            return None;
        }
        match &*lock(&self.state) {
            State::Refused(r) | State::Attaching(Some(r)) => Some(r.since),
            State::Attached(h) => self
                .stalled_since(&lock(&h.shared), clock)
                .map(|(since, _)| since),
            State::Detached | State::Attaching(None) => None,
        }
    }

    /// Stops the thread and waits for it, unless called on it (a last drop of the writer there).
    pub(crate) fn stop(&self) {
        let thread = {
            let mut st = lock(&self.state);
            let State::Attached(h) = &mut *st else {
                return;
            };
            h.stop.store(true, Ordering::SeqCst);
            h.bell.ring();
            h.thread.take()
        };
        if let Some(t) = thread {
            t.thread().unpark();
            if t.thread().id() != std::thread::current().id() {
                let _ = t.join();
            }
        }
    }

    /// Whether the upload thread has not been stopped, for tests.
    #[cfg(test)]
    pub(crate) fn running(&self) -> bool {
        matches!(&*lock(&self.state), State::Attached(h) if h.thread.is_some())
    }

    /// The published state, for tests.
    #[cfg(test)]
    pub(crate) fn shared(&self) -> Option<Arc<Mutex<Shared>>> {
        match &*lock(&self.state) {
            State::Attached(h) => Some(h.shared.clone()),
            _ => None,
        }
    }
}

/// 3.1 step 1: the refusals made without touching the bucket, in order.
fn precheck(drill: bool, fault: Option<crate::Fault>, state: &State) -> Result<(), BackupError> {
    if drill {
        return Err(BackupError::Drill);
    }
    if let Some(f) = fault {
        return Err(BackupError::ReadOnly(f));
    }
    if matches!(state, State::Attaching(_) | State::Attached(_)) {
        return Err(BackupError::AlreadyAttached);
    }
    Ok(())
}

/// `Store::attach_backup` on the durable backend (3.1).
pub(crate) async fn attach(
    w: &Arc<Writer>,
    sink: Arc<dyn BackupSink>,
    key: Encryption,
) -> Result<(), BackupError> {
    let Encryption::Key(key) = key;
    let b = &w.backup;
    let (mut undo, shown) = {
        let mut st = lock(&b.state);
        // A drill's directory does not open yet (restore-83 R2b), so no open store is a drill's.
        if w.closed.load(Ordering::SeqCst) {
            return Err(closed(w));
        }
        precheck(false, w.fault().map(|f| w.fault_of(&f)), &st)?;
        // Q-10520: with no sealed-segment listing nothing but `STORE` would ever go up.
        if !w.lists_segments {
            return Err(BackupError::NotSupportedYet {
                what: "backup of a store that lists no sealed segment (compaction off)",
            });
        }
        let shown = match &*st {
            State::Refused(r) => Some(*r),
            _ => None,
        };
        let undo = Undo {
            backup: b,
            before: Some(std::mem::replace(&mut *st, State::Attaching(shown))),
        };
        (undo, shown)
    };
    let refused = |why| {
        let since = shown.map_or_else(|| w.env.clock.wall(), |r| r.since);
        Some(State::Refused(Refusal { why, since }))
    };
    let Some(m) = w.manifest.as_ref() else {
        return Err(BackupError::NotSupportedYet {
            what: "backup without the manifest",
        });
    };
    let Some(slot) = m.slot.clone() else {
        return Err(BackupError::NotSupportedYet {
            what: "backup while the manifest takes no records",
        });
    };
    let tuning = *lock(&b.tuning);
    let local = LocalStore {
        fs: w.env.fs.clone(),
        dir: w.dir.clone(),
    };
    let envelope = ChunkedXChaCha::new(key, w.store_id);
    let checker = Checker::new(
        w,
        port::StorePort::new(slot.clone(), w, m.rebuilds.clone()),
        sink.clone(),
        envelope.clone(),
        &tuning,
    );
    let mut driver: Box<dyn BackupDriver> = Box::new(Uploader::new(
        sink,
        envelope,
        Keys::new(w.store_id),
        local,
        port::StorePort::new(slot.clone(), w, m.rebuilds.clone()),
        UploadConfig {
            max_object: tuning.max_object,
            retry_first: tuning.retry_first,
            retry_max: tuning.retry_max,
        },
    ));
    let entropy = w.env.entropy.clone();
    let mut random = move || {
        let mut b = [0u8; 8];
        entropy.fill(&mut b);
        u64::from_le_bytes(b)
    };
    if let Err(r) = driver.probe(&mut random).await {
        if let Refused::Superseded { by } = r {
            w.supersede(by);
        }
        let r = refusal(r)?;
        undo.before = refused(r);
        return Err(BackupError::Refused(r));
    }
    {
        let d = slot.wait().map_err(|_| closed(w))?;
        if released_unreachable(&*w.env.fs, &w.dir, d.appender().catalogue()) {
            undo.before = refused(BackupRefusal::ReleasedLog);
            return Err(BackupError::Refused(BackupRefusal::ReleasedLog));
        }
        b.gauge.answers.refresh(d.appender().catalogue(), []);
        b.gauge.attached.store(true, Ordering::SeqCst);
    }
    let shared = Arc::new(Mutex::new(Shared::default()));
    *lock(&b.gauge.shared) = Some(shared.clone());
    let stop = Arc::new(AtomicBool::new(false));
    let bell = slot.moved.clone();
    let run = Run {
        superseder: w.superseder(),
        shared: shared.clone(),
        stop: stop.clone(),
        bell: bell.clone(),
        clock: w.env.clock.clone(),
        tuning,
        checker: Some(checker),
    };
    let thread = std::thread::Builder::new()
        .name("kvik-backup".into())
        .spawn(move || run.go(driver))
        .map_err(|e| {
            // Nothing was copied in this run, so the release reads the store as it was before.
            b.gauge.attached.store(false, Ordering::SeqCst);
            *lock(&b.gauge.shared) = None;
            BackupError::Io {
                op: "spawn",
                path: w.dir.clone(),
                kind: e.kind(),
            }
        })?;
    undo.before = None;
    *lock(&b.state) = State::Attached(Handle {
        shared,
        stop,
        bell,
        thread: Some(thread),
    });
    // A shutdown that ran while the probe waited found `Attaching` and stopped nothing.
    if w.closed.load(Ordering::SeqCst) {
        b.stop();
    }
    Ok(())
}

fn closed(w: &Writer) -> BackupError {
    BackupError::Io {
        op: "attach_backup",
        path: w.dir.clone(),
        kind: std::io::ErrorKind::NotConnected,
    }
}

/// The `kvik-backup` thread.
struct Run {
    superseder: super::Superseder,
    shared: Arc<Mutex<Shared>>,
    stop: Arc<AtomicBool>,
    bell: Arc<Bell>,
    clock: Arc<dyn Clock>,
    tuning: Tuning,
    checker: Option<Checker>,
}

impl Run {
    fn go(mut self, mut driver: Box<dyn BackupDriver>) {
        let r = std::panic::catch_unwind(AssertUnwindSafe(|| {
            let mut checker = self.checker.take();
            self.steps(&mut *driver, checker.as_mut());
        }));
        if let Err(p) = r {
            let text = p
                .downcast_ref::<&str>()
                .map(|s| (*s).to_owned())
                .or_else(|| p.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "the upload thread panicked".into());
            lock(&self.shared).stuck = Some((mono(&*self.clock), text));
        }
        let mut s = lock(&self.shared);
        s.step_since = None;
        s.ended = true;
    }

    /// Notes the start of a step, which counts as a stall once it has run for `stall_after`.
    fn begin(&self) -> Duration {
        let now = mono(&*self.clock);
        lock(&self.shared).step_since = Some(now);
        now
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    fn publish(&self, driver: &dyn BackupDriver, f: impl FnOnce(&mut Shared)) {
        let mut s = lock(&self.shared);
        // Q-11552: an at-once stall keeps its start until a step finds nothing to do.
        let held = s.stuck.as_ref().and(s.progress.failing_since);
        s.progress = driver.progress();
        if let Some(h) = held {
            s.progress.failing_since = Some(s.progress.failing_since.map_or(h, |f| f.min(h)));
        }
        s.steps += 1;
        s.step_since = None;
        f(&mut s);
    }

    /// Publishes the queue counted again, and nothing else of the driver's (Q-13029).
    fn recount(&self, driver: &mut dyn BackupDriver) {
        driver.recount();
        let p = driver.progress();
        let mut s = lock(&self.shared);
        s.progress.queued_files = p.queued_files;
        s.progress.queued_bytes = p.queued_bytes;
        s.progress.queued_records = p.queued_records;
        s.progress.restore_bytes = p.restore_bytes;
    }

    /// Waits `d` of real time or until stopped; a ring of the bell after `seen` counts the queue again and does not
    /// shorten the wait.
    fn sleep(&self, driver: &mut dyn BackupDriver, mut seen: u64, d: Duration) {
        let start = std::time::Instant::now();
        // A stop is set before its ring, so one rung after the flag is read ends the wait.
        while !self.stopped() && start.elapsed() < d {
            if self.bell.wait(seen, d.saturating_sub(start.elapsed())) {
                seen = self.bell.seen();
                if !self.stopped() {
                    self.recount(driver);
                }
            }
        }
    }

    /// One step of the check, which only a step that is idle or stopped at one file allows: the bucket is then known
    /// to be this store's. `None` once stopped.
    fn check(&self, checker: Option<&mut Checker>, idle: bool) -> Option<Duration> {
        let max = self.tuning.idle_poll;
        let Some(c) = checker else {
            return Some(max);
        };
        self.begin();
        let wait = c.step(&*self.clock, idle, &self.stop)?;
        let mut s = lock(&self.shared);
        s.step_since = None;
        s.check = c.stats();
        drop(s);
        Some(wait.map_or(max, |w| w.min(max)))
    }

    fn steps(&self, driver: &mut dyn BackupDriver, mut checker: Option<&mut Checker>) {
        loop {
            // The count before the flag: a stop rung after it ends the wait.
            let seen = self.bell.seen();
            if self.stopped() {
                break;
            }
            let now = self.begin();
            let Some(step) = block_on_until(driver.step(now), &self.stop) else {
                break;
            };
            if let Some(c) = checker.as_deref_mut() {
                c.refresh();
            }
            match step {
                Step::Progress => self.publish(driver, |s| s.idle = false),
                Step::Idle => {
                    // An unmendable file in the queue never lets a step be idle (Q-11552).
                    lock(&self.shared).stuck = None;
                    self.publish(driver, |s| s.idle = true);
                    let Some(wait) = self.check(checker.as_deref_mut(), true) else {
                        break;
                    };
                    self.bell.wait(seen, wait);
                }
                Step::Held => {
                    self.publish(driver, |s| s.idle = false);
                    self.bell.wait(seen, self.tuning.idle_poll);
                }
                Step::Retry { after, .. } => {
                    self.publish(driver, |s| s.idle = false);
                    self.sleep(driver, seen, after);
                }
                Step::Failed(UploadError::Superseded { by }) => {
                    self.publish(driver, |s| s.idle = false);
                    self.superseder.supersede(by);
                    break;
                }
                Step::Failed(e) => {
                    let stuck = unmendable(&e).then(|| (now, e.to_string()));
                    let one_file = checker.as_deref().is_some_and(|c| c.one_file(&e));
                    if let (UploadError::LocalHash { file }, Some(c)) = (&e, checker.as_deref()) {
                        c.suspect(*file);
                    }
                    self.publish(driver, |s| {
                        s.idle = false;
                        if s.stuck.is_none() {
                            s.stuck = stuck;
                        }
                    });
                    // A file that stalls the uploads does not stop the check.
                    if one_file && self.check(checker.as_deref_mut(), false).is_none() {
                        break;
                    }
                    self.sleep(driver, seen, self.tuning.fail_retry);
                }
                _ => {
                    self.publish(driver, |s| s.idle = false);
                    self.sleep(driver, seen, self.tuning.fail_retry);
                }
            }
        }
    }
}

struct Unpark(Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

/// Polls `f` on this thread, parking between polls; `None` once `stop` is seen, dropping `f` (E22).
fn block_on_until<F: std::future::Future>(f: F, stop: &AtomicBool) -> Option<F::Output> {
    let mut f = std::pin::pin!(f);
    let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
    let mut cx = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return Some(v);
        }
        if stop.load(Ordering::SeqCst) {
            return None;
        }
        std::thread::park();
    }
}

#[cfg(test)]
mod tests;
