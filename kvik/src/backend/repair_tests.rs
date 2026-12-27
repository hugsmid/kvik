//! Replay of the model's self-repair histories (`model/tests/self_repair`) through [`Store`], compared with the model
//! after every operation (repair-85c step L3, Q-12754).
//!
//! What [`Store`] has a call for goes through it on one side and to the model's call on a twin model on the other:
//! `tick`, `repair_done`, the two acknowledgements, a reopen and the clock. The twin calls `Model::repair` exactly where
//! the store does, after its `tick` and once a start is up (Q-12748).
//!
//! `Store` has no call for these, so they are applied to the model behind the store and to the twin alike:
//! - damage, scrubs, uploads, evictions, objects lost and found, checks of the bucket, copies swapped in, files recorded
//!   lost, sealing, and facts written after the set-up;
//! - lost-range records pushed straight into the manifest (`folds.rs`, and a range that grows): no call writes one;
//! - the drill flag: a drill is a restored directory, and the in-memory backend restores none. Its refusals are seen
//!   through `Store`.
//!
//! The projection: `BackupStalled` and `UploadStalled` are left out (Q-12747), a model `Fatal` is `Health::ReadOnly`, and
//! the model's fault is the failed sync the histories inject, the only one they do.

mod histories;
mod properties;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use km::engine::{
    Alert as ModelAlert, Corruption, FileClass, FileId, Level, Model, Reason as ModelReason,
};
use km::recovery::{Loss, LossState as ModelState, Outcome};
use km::types::{HOUR, MINUTE, Nanos, Position as P, Reading as ModelReading, SECOND, SeriesId};
use kvik_model as km;

use crate::env::{Env, ManualClock};
use crate::health::{
    Alert, Closed, CorruptionId, CorruptionReport, Health, LossReport, LossState, Reason,
};
use crate::{
    Backend, Kind, Position, RepairAcknowledge, RepairConfig, SeriesSpec, Span, Store, StoreConfig,
    Timestamp, ValueType,
};

/// The in-memory backend's calls never wait.
fn block_on<F: std::future::Future>(f: F) -> F::Output {
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    match std::pin::pin!(f).poll(&mut cx) {
        std::task::Poll::Ready(r) => r,
        std::task::Poll::Pending => panic!("a call waited"),
    }
}

fn pos(p: P) -> Position {
    Position::new(p.generation, p.sequence)
}

fn mpos(p: Position) -> P {
    P::new(p.generation, p.sequence)
}

fn nanos(d: Duration) -> Nanos {
    i64::try_from(d.as_nanos()).unwrap()
}

fn manual() -> RepairConfig {
    RepairConfig::default().acknowledge(RepairAcknowledge::Manual)
}

/// A store on the in-memory backend and its twin model.
struct Pair {
    store: Store,
    config: StoreConfig,
    clock: ManualClock,
    twin: Model,
    series: SeriesId,
    /// The wall clock's move while stopped, which the next start sees as a jump.
    slept: Nanos,
}

impl Drop for Pair {
    fn drop(&mut self) {
        super::lock(&super::STORES).remove(&self.config.dir);
    }
}

impl Pair {
    /// One gauge, its definition in a segment of its own so that only facts are lost, and a bucket that answers.
    fn new(repair: RepairConfig) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let clock = ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap());
        let dir = PathBuf::from(format!("kvik-test/repair-replay-{n}"));
        let config = StoreConfig::new(dir, "Europe/London")
            .create_if_missing(true)
            .backend(Backend::Model)
            .env(Env::test(clock.clone()))
            .repair(repair);
        let store = block_on(Store::open(config.clone())).unwrap();
        let value = ValueType::F64;
        let spec = SeriesSpec::new("plant/line-1/power", Kind::Gauge { value }, "kW")
            .expected_interval(Duration::from_secs(10));
        let id = block_on(store.define_series(spec)).unwrap();
        let twin = store
            .with_model(|m| {
                m.disk.bucket.reachable = true;
                m.seal_active();
                m.clone()
            })
            .unwrap();
        let p = Pair {
            store,
            config,
            clock,
            twin,
            series: SeriesId(id.0),
            slept: 0,
        };
        p.compare();
        p
    }

    fn up(&self) -> bool {
        self.twin.is_up()
    }

    /// `f` on the model behind the store and on the twin, for what `Store` has no call for.
    fn both<R: std::fmt::Debug>(&mut self, f: impl Fn(&mut Model) -> R) -> R {
        // Brings the model behind the store to the clock.
        self.store.now();
        let got = self.store.with_model(&f).unwrap();
        let want = f(&mut self.twin);
        assert_eq!(format!("{got:?}"), format!("{want:?}"));
        self.compare();
        want
    }

    fn advance(&mut self, d: Nanos) {
        self.clock
            .advance(Duration::from_nanos(u64::try_from(d).unwrap()));
        if self.up() {
            self.twin.advance(d);
        } else {
            self.slept += d;
        }
        self.compare();
    }

    fn crash(&mut self) {
        self.store.now();
        block_on(self.store.shutdown()).unwrap();
        self.both(Model::crash);
    }

    /// Stops the store, unless it is stopped, and opens it.
    fn restart(&mut self) {
        self.store.now();
        block_on(self.store.shutdown()).unwrap();
        self.store = block_on(Store::open(self.config.clone())).unwrap();
        let r = &self.config.repair;
        self.twin.config.repair = km::engine::RepairConfig {
            manual: r.acknowledge == RepairAcknowledge::Manual,
            resend_wait: nanos(r.resend_wait),
            suspect_after: r.suspect_after,
            suspect_within: nanos(r.suspect_within),
            ..km::engine::RepairConfig::default()
        };
        self.twin.jump_wall(std::mem::take(&mut self.slept));
        self.twin.restart();
        let _ = self.twin.repair();
        self.compare();
    }

    /// Opens a stopped store.
    fn start(&mut self) {
        if !self.up() {
            self.restart();
        }
    }

    /// Self-repair's step; returns how many losses it closed.
    fn tick(&mut self) -> usize {
        self.store.tick().unwrap();
        self.twin.tick().unwrap();
        let n = self.twin.repair().unwrap();
        self.compare();
        n
    }

    fn repair_done(&mut self, p: P) {
        block_on(self.store.repair_done(pos(p))).unwrap();
        self.twin.repair_done(p).unwrap();
        self.compare();
    }

    fn acknowledge_losses(&mut self, ids: &[P]) {
        let api: Vec<Position> = ids.iter().copied().map(pos).collect();
        block_on(self.store.acknowledge_losses(&api)).unwrap();
        self.twin.acknowledge_losses(ids).unwrap();
        self.compare();
    }

    fn acknowledge_corruptions(&mut self, ids: &[Corruption]) {
        let api: Vec<CorruptionId> = ids.iter().map(|c| self.id_of(*c)).collect();
        block_on(self.store.acknowledge_corruptions(&api)).unwrap();
        self.twin.acknowledge_corruptions(ids).unwrap();
        self.compare();
    }

    fn acknowledge_every_loss(&mut self) {
        let ids: Vec<P> = self.twin.losses().iter().map(|l| l.identity).collect();
        self.acknowledge_losses(&ids);
    }

    fn acknowledge_every_corruption(&mut self) {
        let ids: Vec<Corruption> = self.twin.corruptions().iter().map(|c| c.id).collect();
        self.acknowledge_corruptions(&ids);
    }

    /// A sealed segment of three facts, and their positions.
    fn segment(&mut self) -> (FileId, Vec<P>) {
        self.advance(MINUTE);
        let s = self.series;
        self.both(|m| {
            let now = m.wall;
            let readings = (0..3)
                .map(|i| ModelReading::num(s, now + i * SECOND, 1.0))
                .collect();
            let positions = m.ingest(readings).unwrap().positions;
            m.seal_active();
            (holder(m, positions[0]), positions)
        })
    }

    /// Damages the hot copy of `f` and runs a scrub.
    fn damage(&mut self, f: FileId) {
        self.both(|m| {
            m.corrupt_hot(f);
            m.scrub()
        });
    }

    fn upload(&mut self) {
        self.both(Model::upload);
    }

    fn evict(&mut self, f: FileId) {
        self.both(|m| m.disk.hot.remove(&f));
    }

    fn lose(&mut self, f: FileId) {
        self.both(|m| m.lose_object(f));
    }

    fn find(&mut self, f: FileId) {
        self.both(|m| m.find_object(f));
    }

    fn restore(&mut self, f: FileId) -> bool {
        self.both(|m| m.restore_file(f))
    }

    fn check_bucket(&mut self) -> Vec<FileId> {
        self.both(|m| m.check_bucket().unwrap())
    }

    /// Three checks of the bucket 5 minutes apart: an absent object is judged at the third.
    fn judge(&mut self) -> Vec<FileId> {
        let mut judged = self.check_bucket();
        for _ in 0..2 {
            self.advance(5 * MINUTE);
            judged.extend(self.check_bucket());
        }
        judged
    }

    /// The state of the only `data_lost`, as the store reports it.
    fn state(&self) -> LossState {
        let losses: Vec<LossReport> = self.store.losses();
        let data: Vec<_> = losses.iter().filter_map(|l| l.state).collect();
        assert_eq!(data.len(), 1, "{losses:?}");
        data[0]
    }

    /// The reports of the corruptions that alert.
    fn alerting(&self) -> Vec<CorruptionReport> {
        let corruption = |a| match a {
            Alert::Corruption(c) => Some(c),
            _ => None,
        };
        self.store
            .attention()
            .into_iter()
            .filter_map(corruption)
            .collect()
    }

    /// How many corruptions make the storage suspect, as the alert; health must agree.
    fn suspect(&self) -> Option<u32> {
        let alert = self.store.attention().iter().find_map(|a| match a {
            Alert::StorageSuspect { corruptions, .. } => Some(*corruptions),
            _ => None,
        });
        let reason = reasons(&self.store.health()).iter().find_map(|r| match r {
            Reason::StorageSuspect { corruptions, .. } => Some(*corruptions),
            _ => None,
        });
        assert_eq!(alert, reason);
        alert
    }

    fn healthy(&self) -> bool {
        matches!(self.store.health(), Health::Ok)
    }

    fn id_of(&self, c: Corruption) -> CorruptionId {
        match c {
            Corruption::File(f, epoch) => CorruptionId::File {
                kind: match self.twin.disk.files[&f].class {
                    FileClass::Segment => 1,
                    FileClass::Current | FileClass::Revision => 2,
                },
                file_id: f.0,
                epoch,
            },
            Corruption::Range(p) => CorruptionId::Range(pos(p)),
        }
    }

    fn compare(&self) {
        let (s, t) = (&self.store, &self.twin);
        let losses: Vec<Seen> = s.losses().iter().map(seen).collect();
        let want: Vec<Seen> = t.losses().iter().map(seen_model).collect();
        assert_eq!(losses, want);

        let requests: Vec<_> = s
            .repairs()
            .map(|r| {
                assert_eq!(
                    (r.received_after, r.received_before, r.series),
                    (None, None, None)
                );
                (mpos(r.identity), mpos(r.first), mpos(r.last), r.until.0)
            })
            .collect();
        let want: Vec<_> = t
            .resend_requests()
            .iter()
            .map(|r| (r.identity, r.first, r.last, r.until))
            .collect();
        assert_eq!(requests, want);

        let inner = |f: fn(&Model) -> String| {
            assert_eq!(s.with_model(|m| f(m)).unwrap(), f(t));
        };
        inner(|m| format!("{:?}", m.corruptions()));
        inner(|m| format!("{:?}", m.disk.manifest));

        let attention = s.attention();
        assert_eq!(attention, self.attention_of_twin());
        assert_eq!(s.reader().attention(), attention);
        self.compare_health();
    }

    fn attention_of_twin(&self) -> Vec<Alert> {
        let t = &self.twin;
        let reports = t.corruptions();
        let mut out = Vec::new();
        for a in t.attention() {
            match a {
                ModelAlert::Corruption(id) => {
                    let c = reports.iter().find(|c| c.id == id).unwrap();
                    out.push(Alert::Corruption(CorruptionReport {
                        id: self.id_of(id),
                        found_at: Timestamp(c.at.unwrap_or(0)),
                        loss: c.loss.map(pos),
                        repaired: repaired(t, id),
                        kept: None,
                    }));
                }
                ModelAlert::StorageSuspect(corruptions) => out.push(Alert::StorageSuspect {
                    corruptions,
                    within: Span(t.config.repair.suspect_within),
                }),
                ModelAlert::Fault => out.push(Alert::Fault(self.injected_fault())),
                ModelAlert::BackupStalled => {}
            }
        }
        out
    }

    fn injected_fault(&self) -> crate::Fault {
        crate::Fault::SyncFailed {
            path: self.config.dir.clone(),
        }
    }

    fn compare_health(&self) {
        let health = self.store.health();
        if !self.up() {
            assert!(matches!(health, Health::Closed), "{health:?}");
            return;
        }
        let want = self.twin.health();
        let raised: Vec<_> = want
            .reasons
            .iter()
            .filter(|r| **r != ModelReason::UploadStalled)
            .collect();
        let level = match &health {
            Health::Ok => Level::Ok,
            Health::Degraded { .. } => Level::Degraded,
            Health::ReadOnly { .. } => Level::Fatal,
            Health::Closed => panic!("the store is up"),
        };
        let level_of_twin = match want.level {
            // A drill raises nothing in the model; the store says it cannot write.
            _ if self.twin.disk.drill => Level::Fatal,
            Level::Degraded if raised.is_empty() => Level::Ok,
            l => l,
        };
        assert_eq!(level, level_of_twin, "{health:?} {want:?}");
        if want.reasons.contains(&ModelReason::SyncFailed) {
            let Health::ReadOnly { cause, .. } = &health else {
                panic!("{health:?}");
            };
            assert_eq!(*cause, self.injected_fault());
        }
        let got: Vec<ModelReason> = reasons(&health)
            .iter()
            .filter_map(|r| match r {
                Reason::DataLost(l) => Some(ModelReason::DataLost(
                    mpos(l.first.unwrap()),
                    mpos(l.last.unwrap()),
                )),
                Reason::StorageSuspect { corruptions, .. } => {
                    Some(ModelReason::StorageSuspect(*corruptions))
                }
                _ => None,
            })
            .collect();
        let want: Vec<ModelReason> = raised
            .into_iter()
            .filter(|r| {
                matches!(
                    r,
                    ModelReason::DataLost(..) | ModelReason::StorageSuspect(_)
                )
            })
            .cloned()
            .collect();
        assert_eq!(got, want);
        let reader = self.store.reader().health();
        assert_eq!(reasons(&reader).len(), want.len(), "{reader:?}");
    }
}

fn reasons(h: &Health) -> &[Reason] {
    match h {
        Health::Degraded { reasons } | Health::ReadOnly { reasons, .. } => reasons,
        Health::Ok | Health::Closed => &[],
    }
}

/// The hot segment holding `p`.
fn holder(m: &Model, p: P) -> FileId {
    let holds = |f: &&FileId| {
        let x = &m.disk.files[*f];
        x.class == FileClass::Segment && x.entries().any(|e| e.position == p)
    };
    *m.disk.hot.iter().find(holds).unwrap()
}

/// Whether finding `id` no longer stands: a later finding of its file took its place, or the file is neither
/// quarantined, judged lost nor recorded lost by this finding.
fn repaired(m: &Model, id: Corruption) -> bool {
    let Corruption::File(f, epoch) = id else {
        return false;
    };
    let latest = m
        .corruptions()
        .into_iter()
        .filter_map(|c| match c.id {
            Corruption::File(g, e) if g == f => Some(e.unwrap_or(u64::MAX)),
            _ => None,
        })
        .max();
    let d = &m.disk;
    let stands = latest == Some(epoch.unwrap_or(u64::MAX))
        && (d.quarantined.contains(&f) || d.judged_lost.contains(&f));
    let lost = |(g, _, e): (FileId, P, u64)| g == f && Some(e) == epoch;
    !stands && !d.lost_files().into_iter().any(lost)
}

/// A loss as both sides show it.
#[derive(Debug, PartialEq, Eq)]
struct Seen {
    identity: P,
    range: (Option<P>, Option<P>),
    names: [String; 3],
    batches: u32,
    recorded: bool,
    acknowledged: bool,
    absorbed: Vec<P>,
    cursors_missing: usize,
    state: Option<ModelState>,
}

fn seen(l: &LossReport) -> Seen {
    Seen {
        identity: mpos(l.identity),
        range: (l.first.map(mpos), l.last.map(mpos)),
        names: [
            format!("{:?}", l.kind),
            format!("{:?}", l.cause),
            format!("{:?}", l.mark_state),
        ],
        batches: l.readable_commit_blocks,
        recorded: l.recorded,
        acknowledged: l.acknowledged,
        absorbed: l.absorbed.iter().copied().map(mpos).collect(),
        cursors_missing: l.cursors_missing.len(),
        state: l.state.map(|s| match s {
            LossState::Found => ModelState::Found,
            LossState::Copying => ModelState::Copying,
            LossState::AwaitingResend { until } => ModelState::AwaitingResend { until: until.0 },
            LossState::AwaitingOperator => ModelState::AwaitingOperator,
            LossState::Closed(Closed::Restored { positions }) => {
                ModelState::Closed(Outcome::Restored(positions))
            }
            LossState::Closed(Closed::ResendEnded) => ModelState::Closed(Outcome::ResendEnded),
            LossState::Closed(Closed::Operator) => ModelState::Closed(Outcome::Operator),
        }),
    }
}

fn seen_model(l: &Loss) -> Seen {
    Seen {
        identity: l.identity,
        range: (l.first, l.last),
        names: [
            format!("{:?}", l.kind),
            format!("{:?}", l.cause),
            format!("{:?}", l.mark_state),
        ],
        batches: l.tail.batches,
        recorded: l.recorded,
        acknowledged: l.acknowledged,
        absorbed: l.absorbed.clone(),
        cursors_missing: l.cursors_missing.len(),
        state: l.state,
    }
}
