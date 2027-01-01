//! The running store's manifest writer (chunk track design 4.1 C1a; `spec.md` §7 Manifest): one [`Appender`],
//! opened once the log's start has made its own repair and lost-range writes (Q-3573), held by one driver at a time
//! (M-1) and refusing a record that names a position above the synced mark (M-2).

use std::collections::BTreeSet;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use kvik_files::appender::{
    AcknowledgeError, AppendError, Appender, OpenError as AppenderOpenError, Opened, Settled,
};
use kvik_files::catalogue::Catalogue;
use kvik_files::image::ReadError;
use kvik_files::rebuild::Answer;
use kvik_files::record::Body;
use kvik_log::fs::Fs;
use kvik_log::manifest::RecordPosition;
use kvik_log::store::{LEASES_DIR, MANIFEST};
use kvik_log::writer::{Fault as LogFault, FaultOp, Position as LogPos};

use super::compact::{Output, PublishError, clean_data, publish, retiring};
use super::lock;
use super::loss::Latch;

/// The synced mark as `(generation, sequence)`.
pub(crate) type MarkSource = Box<dyn Fn() -> RecordPosition + Send>;

/// Why the store's manifest cannot take a record.
#[derive(Debug, thiserror::Error)]
pub(crate) enum DriveError {
    /// The appender refused or failed; an I/O failure is the store's write failure.
    #[error(transparent)]
    Append(#[from] AppendError),
    /// A run's outputs were not published and were removed; the run is planned again.
    #[error(transparent)]
    Publish(PublishError),
    /// M-2: the record names a position above the synced mark.
    #[error("the record names {named:?}, above the synced mark {synced:?}")]
    AboveMark {
        /// The highest position the record names.
        named: RecordPosition,
        /// The synced mark when it was refused.
        synced: RecordPosition,
    },
}

/// Why the chunk job may not run in this process although the manifest opened or was found unusable.
#[derive(Debug)]
pub(crate) enum Hold {
    /// The catalogue's rule is undecided or a provisional rebuild holds runs (design 4.1 C1a).
    Undecided,
    /// A corrupt record: no appender in this run; the rebuild is not wired yet (Q-3631).
    Corrupt,
    /// Valid records that contradict each other (Q-3631).
    Contradicts(String),
    /// The start's clean-up of `data/` failed (Q-3632).
    CleanUp(io::Error),
}

impl Hold {
    /// The health reason; an undecided rule raises none, as a rebuild it waits for has its own (Q-13231).
    pub(crate) fn reason(&self) -> Option<crate::Reason> {
        use crate::health::ManifestHold as C;
        let cause = match self {
            Hold::Undecided => return None,
            Hold::Corrupt => C::Corrupt,
            Hold::Contradicts(detail) => C::Contradicts {
                detail: detail.clone(),
            },
            Hold::CleanUp(e) => C::CleanUp {
                error: e.to_string(),
            },
        };
        Some(crate::Reason::ManifestHeld { cause })
    }
}

pub(crate) fn log_pos((generation, sequence): RecordPosition) -> LogPos {
    LogPos {
        generation,
        sequence,
    }
}

/// The highest position `body` names, if any (M-2).
pub(crate) fn highest_named(body: &Body) -> Option<RecordPosition> {
    let ranges = |d: &[kvik_files::desc::FileDescription]| {
        d.iter()
            .filter_map(|d| d.range.map(|r| r.1))
            .collect::<Vec<_>>()
    };
    let named: Vec<RecordPosition> = match body {
        Body::Sealed(d) => ranges(d),
        Body::Publish(p) => [ranges(&p.published), ranges(&p.retired)].concat(),
        Body::LostRange(l) => vec![l.identity, l.first, l.last],
        Body::Acknowledgement(a) => a
            .losses
            .iter()
            .flat_map(|l| [l.identity, l.first, l.last])
            .collect(),
        Body::Empty | Body::Rebuild(_) | Body::Other { .. } => Vec::new(),
    };
    named.into_iter().max()
}

/// The appender with the store's rules around it.
pub(crate) struct StoreManifest {
    appender: Appender,
    synced: MarkSource,
    /// The store's own fault: a failed manifest write is the store's write failure (`spec.md` §3 Write or sync
    /// failure).
    fault: Arc<Mutex<Option<LogFault>>>,
    /// Announced after each synced record, the driver still held (reader cuts design 3.3, Q-7250).
    pub(crate) published: kvik_log::published::Published,
    /// What the catalogue says is acknowledged and seen, refreshed whenever a driver gives the slot back.
    acks: Arc<Mutex<super::acks::Acks>>,
    /// What health and stats say of rebuilds, refreshed with `acks`.
    rebuilds: Arc<Mutex<Rebuilds>>,
    /// The damaged segments health names, refreshed with `acks`.
    damaged: Arc<Mutex<DamagedSegments>>,
    /// Told of each lost range recorded.
    latch: Arc<Latch>,
}

/// The rebuilds the catalogue holds, for health and stats (restore design Amendment 3 C.2 step 6).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Rebuilds {
    /// The latest unacknowledged rebuild's identity epoch, and whether it is provisional.
    pub(crate) unacknowledged: Option<(u64, bool)>,
    /// The number of rebuild records.
    pub(crate) count: u64,
    /// A provisional rebuild holds uploads (`spec.md` §7 Deep unreachable).
    pub(crate) holds: bool,
}

impl Rebuilds {
    fn of(c: &Catalogue, holds: bool) -> Self {
        Self {
            unacknowledged: c
                .rebuilds()
                .filter(|r| !r.acknowledged)
                .max_by_key(|r| r.epoch)
                .map(|r| (r.identity_epoch, holds)),
            count: c.rebuilds().count() as u64,
            holds,
        }
    }
}

impl std::fmt::Debug for StoreManifest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreManifest")
            .field("appender", &self.appender)
            .finish_non_exhaustive()
    }
}

impl StoreManifest {
    /// Appends `body` and syncs it; refused when it names a position above the synced mark (M-2).
    pub(crate) fn append(&mut self, body: Body, written_at: i64) -> Result<u64, DriveError> {
        self.check_mark(&body)?;
        let lost = match &body {
            Body::LostRange(l) => Some((log_pos(l.first), log_pos(l.last))),
            _ => None,
        };
        let r = self.appender.append(body, written_at);
        let epoch = self.on_result(r)?;
        self.published.announce(epoch);
        if let Some((first, last)) = lost {
            self.latch.note_recorded(first, last);
        }
        Ok(epoch)
    }

    /// Whether [`StoreManifest::append`] of `body` would be refused now; writes nothing.
    pub(crate) fn check_append(&self, body: Body, written_at: i64) -> Result<(), DriveError> {
        self.check_mark(&body)?;
        Ok(self.appender.check_append(body, written_at)?)
    }

    /// Appends a `0x26` reason 1 naming log segment `file_id`, built from the catalogue's entry at the append: only
    /// while it is listed, live and on hot with `hash` and no uncleared reason 1 record names it.
    /// `Ok(None)` when there is nothing to write.
    pub(crate) fn quarantine_segment(
        &mut self,
        file_id: u64,
        hash: [u8; 32],
        written_at: i64,
    ) -> Result<Option<u64>, DriveError> {
        use kvik_files::catalogue::Tier;
        use kvik_files::desc::{FileRef, kind};
        use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
        let f = FileRef {
            kind: kind::LOG_SEGMENT,
            file_id,
        };
        let c = self.appender.catalogue();
        if c.damaged_on_hot(f) {
            return Ok(None);
        }
        let Some(e) = c
            .file(f)
            .filter(|e| e.is_live() && e.tier == Tier::Hot && e.description.hash == hash)
            .filter(|_| !c.released().contains_key(&f))
        else {
            return Ok(None);
        };
        let q = Quarantine {
            file: e.description.clone(),
            reason: Reason::DamagedOnHot,
            copy_tried: if e.deep.is_some() {
                CopyTried::Deep
            } else {
                CopyTried::None
            },
        };
        self.append(q.to_body(), written_at).map(Some)
    }

    /// Acknowledges losses and names corruptions seen in one record, if anything is left to name.
    pub(crate) fn acknowledge(
        &mut self,
        losses: Vec<kvik_files::record::AckedLoss>,
        seen: Vec<kvik_files::corruption::Corruption>,
        written_at: i64,
    ) -> Result<bool, AppendError> {
        let r = self.appender.acknowledge(losses, seen, written_at);
        self.on_result(r)
    }

    /// Acknowledges the rebuild of `epoch` (P-12): nothing is written when it is acknowledged already or no rebuild
    /// record has it (Q-8298).
    pub(crate) fn acknowledge_rebuild(
        &mut self,
        epoch: u64,
        written_at: i64,
    ) -> Result<bool, AcknowledgeError> {
        match self.appender.acknowledge_rebuild(epoch, written_at) {
            Err(AcknowledgeError::UnknownRebuild(_)) => Ok(false),
            Err(AcknowledgeError::Append(e)) => self.on_result(Err(e)).map_err(Into::into),
            r => r,
        }
    }

    /// Replaces the synced mark's source.
    #[cfg(test)]
    pub(crate) fn set_synced(&mut self, synced: MarkSource) {
        self.synced = synced;
    }

    /// M-2.
    fn check_mark(&self, body: &Body) -> Result<(), DriveError> {
        if let Some(named) = highest_named(body) {
            let synced = (self.synced)();
            if named > synced {
                return Err(DriveError::AboveMark { named, synced });
            }
        }
        Ok(())
    }

    fn on_result<T>(&mut self, r: Result<T, AppendError>) -> Result<T, AppendError> {
        if let Err(AppendError::Io(e)) = &r {
            let path = self.appender.path().to_path_buf();
            lock(&self.fault).get_or_insert_with(|| manifest_fault(&path, FaultOp::Sync, e));
        }
        r
    }

    /// Publishes a run's outputs and settles the record (chunk track design 4.1 C1c1); refused unchanged when the
    /// record names a position above the synced mark (M-2).
    pub(crate) fn publish(
        &mut self,
        fs: &dyn Fs,
        dir: &Path,
        outputs: &[Output],
        retired: &[kvik_files::desc::FileDescription],
        written_at: i64,
    ) -> Result<u64, DriveError> {
        self.check_mark(&retiring(outputs, retired))?;
        let epoch = match publish(fs, dir, &mut self.appender, outputs, retired, written_at) {
            Ok(e) => e,
            Err(PublishError::Unsure(e)) => {
                return Err(self.on_result::<()>(Err(e)).unwrap_err().into());
            }
            Err(e) => return Err(DriveError::Publish(e)),
        };
        // The publish record is synced whether or not its settle is.
        self.published.announce(epoch);
        let r = self.appender.settle(epoch, written_at);
        self.on_result(r)?;
        Ok(epoch)
    }

    /// Appends an empty record after `epoch` unless a synced one follows it already (spec §7).
    pub(crate) fn settle(&mut self, epoch: u64, written_at: i64) -> Result<Settled, DriveError> {
        let r = self.appender.settle(epoch, written_at);
        Ok(self.on_result(r)?)
    }

    /// The appender, read only.
    pub(crate) fn appender(&self) -> &Appender {
        &self.appender
    }
}

impl super::release_executor::Records for StoreManifest {
    fn appender(&self) -> &Appender {
        &self.appender
    }
    fn append(&mut self, body: Body, written_at: i64) -> io::Result<u64> {
        StoreManifest::append(self, body, written_at).map_err(io::Error::other)
    }
    fn settle(&mut self, epoch: u64, written_at: i64) -> io::Result<()> {
        let r = self.appender.settle(epoch, written_at);
        self.on_result(r).map(|_| ()).map_err(io::Error::other)
    }
    fn fault(&mut self, path: &Path, e: &io::Error) {
        lock(&self.fault).get_or_insert_with(|| manifest_fault(path, FaultOp::Sync, e));
    }
}

#[derive(Debug)]
enum State {
    Free(Box<StoreManifest>),
    Driven,
    Closed,
}

/// The one place the store's manifest is held between drivers (M-1).
#[derive(Debug)]
pub(crate) struct Slot {
    state: Mutex<State>,
    freed: Condvar,
    /// The appender's last epoch as of the last driver given back.
    epoch: AtomicU64,
    /// Rung when a driver gives the slot back with the last epoch moved: the upload thread's wake (backup-81d 3.1).
    pub(crate) moved: Arc<Bell>,
}

/// A wake that is not lost when rung before the wait: each wait returns once the count passes what it saw.
#[derive(Debug, Default)]
pub(crate) struct Bell {
    rung: Mutex<u64>,
    cv: Condvar,
}

impl Bell {
    /// Rings: every waiter returns.
    pub(crate) fn ring(&self) {
        *lock(&self.rung) += 1;
        self.cv.notify_all();
    }

    /// The count now, for a later [`Bell::wait`].
    pub(crate) fn seen(&self) -> u64 {
        *lock(&self.rung)
    }

    /// Waits until rung after `seen` or `timeout` passes; whether it was rung.
    pub(crate) fn wait(&self, seen: u64, timeout: Duration) -> bool {
        let g = lock(&self.rung);
        let (g, _) = self
            .cv
            .wait_timeout_while(g, timeout, |n| *n == seen)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *g != seen
    }
}

/// Why a driver could not take the slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Busy {
    /// Another driver holds it.
    Driven,
    /// The store is shutting down or has shut down.
    Closed,
}

/// The slot taken: the only handle that appends while it lives; given back when dropped.
pub(crate) struct Driver {
    slot: Arc<Slot>,
    manifest: Option<Box<StoreManifest>>,
}

impl std::ops::Deref for Driver {
    type Target = StoreManifest;
    fn deref(&self) -> &StoreManifest {
        self.manifest.as_ref().expect("held until drop")
    }
}

impl std::ops::DerefMut for Driver {
    fn deref_mut(&mut self) -> &mut StoreManifest {
        self.manifest.as_mut().expect("held until drop")
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        if let Some(m) = self.manifest.take() {
            *lock(&m.acks) = super::acks::Acks::of(m.appender.catalogue());
            *lock(&m.rebuilds) = Rebuilds::of(m.appender.catalogue(), m.appender.holds());
            *lock(&m.damaged) = DamagedSegments::of(m.appender.catalogue());
            let last = m.appender.catalogue().last_epoch();
            *lock(&self.slot.state) = State::Free(m);
            self.slot.freed.notify_all();
            // The next driver may have given the slot back already, with a later epoch.
            if self.slot.epoch.fetch_max(last, Ordering::SeqCst) < last {
                self.slot.moved.ring();
            }
        }
    }
}

impl Slot {
    fn new(m: StoreManifest) -> Arc<Self> {
        let epoch = AtomicU64::new(m.appender.catalogue().last_epoch());
        Arc::new(Self {
            state: Mutex::new(State::Free(Box::new(m))),
            freed: Condvar::new(),
            epoch,
            moved: Arc::default(),
        })
    }

    /// The appender's last epoch as of the last driver given back.
    pub(crate) fn last_epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }

    /// Takes the slot, never waiting: a step that finds it held is not taken (M-1).
    pub(crate) fn drive(self: &Arc<Self>) -> Result<Driver, Busy> {
        let mut s = lock(&self.state);
        match std::mem::replace(&mut *s, State::Driven) {
            State::Free(m) => Ok(Driver {
                slot: self.clone(),
                manifest: Some(m),
            }),
            other => {
                let busy = match other {
                    State::Closed => Busy::Closed,
                    _ => Busy::Driven,
                };
                *s = other;
                Err(busy)
            }
        }
    }

    /// Takes the slot, waiting while another driver holds it: for a caller's one write, never for a job step.
    /// Takes under the one lock it waited under, so it can only be refused by `Busy::Closed`.
    pub(crate) fn wait(self: &Arc<Self>) -> Result<Driver, Busy> {
        let mut s = lock(&self.state);
        loop {
            match std::mem::replace(&mut *s, State::Driven) {
                State::Free(m) => {
                    return Ok(Driver {
                        slot: self.clone(),
                        manifest: Some(m),
                    });
                }
                State::Closed => {
                    *s = State::Closed;
                    return Err(Busy::Closed);
                }
                State::Driven => {
                    s = self
                        .freed
                        .wait(s)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
            }
        }
    }

    /// Waits for the driver to give the slot back, then closes the manifest: no driver takes it again.
    pub(crate) fn close(&self) {
        let mut s = lock(&self.state);
        while matches!(*s, State::Driven) {
            s = self
                .freed
                .wait(s)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        *s = State::Closed;
    }
}

/// The store's manifest after the start: the slot, unless the manifest could not be opened for appends, and why the
/// chunk job is held.
#[derive(Debug)]
pub(crate) struct Manifest {
    /// The slot; `None` with no appender in this run.
    pub(crate) slot: Option<Arc<Slot>>,
    /// Set when runs are held in this process.
    pub(crate) hold: Option<Hold>,
    /// The catalogue's rebuilds; default where it could not be read.
    pub(crate) rebuilds: Arc<Mutex<Rebuilds>>,
    /// The catalogue's damaged segments; empty where it could not be read.
    pub(crate) damaged: Arc<Mutex<DamagedSegments>>,
}

impl Manifest {
    /// Closes the slot, if any (M-1).
    pub(crate) fn close(&self) {
        if let Some(slot) = &self.slot {
            slot.close();
        }
    }
}

/// Why the manifest's appender did not open.
#[derive(Debug)]
pub(crate) enum OpenFailure {
    /// The store's write failure.
    Fault(LogFault),
    /// A record of an unknown critical element: the open fails as a version refusal.
    Unsupported,
}

impl From<LogFault> for OpenFailure {
    fn from(f: LogFault) -> Self {
        Self::Fault(f)
    }
}

/// An appender opened in the start, before the log's threads run, waiting for the synced mark's source.
pub(crate) struct Opening {
    appender: Option<Appender>,
    hold: Option<Hold>,
}

/// The fault of a failed manifest operation.
fn manifest_fault(path: &Path, op: FaultOp, e: &io::Error) -> LogFault {
    LogFault {
        op,
        path: path.to_path_buf(),
        kind: e.kind(),
        message: e.to_string(),
    }
}

/// Opens the appender after the log's start (Q-3573) and cleans `data/` with `manifest_valid` (design 4.1 C1a):
/// not corrupt, no rebuild holding it, the catalogue's rule decided. An I/O failure or no epoch left is the store's
/// write failure.
#[cfg(test)]
pub(crate) fn open(fs: &dyn Fs, dir: &Path, store_id: [u8; 16]) -> Result<Opening, OpenFailure> {
    open_after(fs, dir, store_id, None)
}

/// [`open`] after this open's rebuild, if any (restore design Amendment 3 C.2 step 4a): a rebuild with no copy source
/// is made final, its held outputs stay held, and no unnamed compacted file is removed.
pub(crate) fn open_after(
    fs: &dyn Fs,
    dir: &Path,
    store_id: [u8; 16],
    rebuilt: Option<&Rebuilt>,
) -> Result<Opening, OpenFailure> {
    let path = dir.join(MANIFEST);
    let leases = dir.join(LEASES_DIR);
    let lease_epoch = kvik_log::lease::highest_epoch(fs, &leases, &store_id)
        .map_err(|e| manifest_fault(&leases, FaultOp::Write, &e))?;
    let (appender, valid) = match Appender::open(fs, dir, store_id, lease_epoch) {
        Ok(Opened::Ready(mut a)) => {
            // No copy source exists at this base (Q-8272): each gap is answered "holds none", which appends nothing.
            // Before `valid`, or every rebuilt open holds as provisional.
            for gap in a.pending().to_vec() {
                kvik_files::rebuild::resolve(&mut a, gap, &Answer::HoldsNone, &Answer::HoldsNone)
                    .map_err(|e| manifest_fault(&path, FaultOp::Write, &io::Error::other(e)))?;
            }
            if let Some(r) = rebuilt {
                a.hold_unlocated(r.held.iter().copied());
            }
            let valid = !a.holds() && !a.compaction().holds_compaction();
            (Some(*a), valid)
        }
        Ok(Opened::Corrupt(_)) => (None, false),
        Err(AppenderOpenError::Io(e)) => {
            return Err(manifest_fault(&path, FaultOp::Write, &e).into());
        }
        Err(AppenderOpenError::EpochsExhausted) => {
            let e =
                io::Error::other("no manifest epoch is left above the manifest's and the leases'");
            return Err(manifest_fault(&path, FaultOp::Write, &e).into());
        }
        Err(AppenderOpenError::Read(ReadError::Unsupported(_))) => {
            return Err(OpenFailure::Unsupported);
        }
        Err(e @ (AppenderOpenError::Read(_) | AppenderOpenError::Catalogue(_))) => {
            let mut hold = Some(Hold::Contradicts(e.to_string()));
            if let Err(e) = clean_data(fs, dir, &Catalogue::default(), false, &BTreeSet::new()) {
                hold.get_or_insert(Hold::CleanUp(e));
            }
            return Ok(Opening {
                appender: None,
                hold,
            });
        }
    };
    let empty = Catalogue::default();
    let catalogue = appender.as_ref().map_or(&empty, Appender::catalogue);
    let mut hold = match (&appender, valid) {
        (None, _) => Some(Hold::Corrupt),
        (Some(_), false) => Some(Hold::Undecided),
        (Some(_), true) => None,
    };
    // Read by `clean_data` only with a valid manifest, never after a rebuild today: kept for a later change of that flag.
    let none = BTreeSet::new();
    let held = rebuilt.map_or(&none, |r| &r.held);
    // An open that rebuilt removes no compacted file (`clean_data`: "no rebuild in this start").
    if let Err(e) = clean_data(fs, dir, catalogue, valid && rebuilt.is_none(), held) {
        hold.get_or_insert(Hold::CleanUp(e));
    }
    Ok(Opening { appender, hold })
}

impl Opening {
    /// Whether runs are held in this process.
    pub(crate) fn holds(&self) -> bool {
        self.hold.is_some()
    }

    /// The slot, once the log's threads give the synced mark.
    pub(crate) fn start(
        self,
        synced: MarkSource,
        fault: Arc<Mutex<Option<LogFault>>>,
        published: kvik_log::published::Published,
        acks: Arc<Mutex<super::acks::Acks>>,
        latch: Arc<Latch>,
    ) -> Manifest {
        let (rebuilds, damaged) = match &self.appender {
            Some(a) => read(a.catalogue(), a.holds(), &acks, &latch),
            None => Default::default(),
        };
        Manifest {
            slot: self.appender.map(|appender| {
                Slot::new(StoreManifest {
                    appender,
                    synced,
                    fault,
                    published,
                    acks,
                    rebuilds: rebuilds.clone(),
                    damaged: damaged.clone(),
                    latch,
                })
            }),
            hold: self.hold,
            rebuilds,
            damaged,
        }
    }
}

/// Gives `acks` and `latch` what the catalogue names, and what health says of it.
fn read(
    c: &Catalogue,
    holds: bool,
    acks: &Mutex<super::acks::Acks>,
    latch: &Latch,
) -> (Arc<Mutex<Rebuilds>>, Arc<Mutex<DamagedSegments>>) {
    *lock(acks) = super::acks::Acks::of(c);
    let records = c.losses().flat_map(|l| {
        let files = l.files.iter().map(|f| &f.record);
        l.log.iter().chain(files)
    });
    latch.seed_recorded(records.map(|r| (log_pos(r.first), log_pos(r.last))));
    (
        Arc::new(Mutex::new(Rebuilds::of(c, holds))),
        Arc::new(Mutex::new(DamagedSegments::of(c))),
    )
}

impl Manifest {
    /// Of a start that ends read-only before it opens the manifest: what it names, with no slot (Q-13121).
    pub(crate) fn unopened(
        c: &Catalogue,
        acks: &Mutex<super::acks::Acks>,
        latch: &Latch,
    ) -> Manifest {
        let (rebuilds, damaged) = read(c, false, acks, latch);
        Manifest {
            slot: None,
            hold: None,
            rebuilds,
            damaged,
        }
    }
}

mod corrupt_start;
mod hole_loss;
pub(crate) mod listing;
mod local_scan;
mod sealed_losses;
pub(crate) mod segment_loss;
pub(crate) mod unlisted;
pub(crate) use corrupt_start::{Rebuilt, rebuild_if_corrupt};
pub(crate) use segment_loss::{DamagedSegments, findings, segment_findings};

#[cfg(test)]
pub(in crate::durable) mod tests;
