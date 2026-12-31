//! The self-repair matrix on the durable store (`docs/spec.md` §8 Self-repair, Attention): one history on the store
//! and on a twin model, a fault put on the files, every maintenance turn stepped by hand, and the two compared after
//! every step.
//!
//! No thread of the store's own checks, compacts or repairs: the scheduled check, the chunk job and the repair turn
//! here are the store's types over its manifest slot and damage marks.
//!
//! [`seen`] says where the two may differ.

mod base;
mod bucket;
mod copies;
mod copy_cases;
mod copy_histories;
mod crashes;
mod grown;
mod histories;
mod objects;
mod old_store;
mod restarts;
mod rows;
mod seen;
mod table;
mod twin;

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use kvik_files::desc::{FileRef, kind};
use kvik_log::setaside::SetAside;
use kvik_log::store::LOG_DIR;
use kvik_log::writer::share::{Background, Next};
use kvik_log::writer::{Fault, FaultOp};
use kvik_model::engine::{
    Alert as ModelAlert, Corruption, FileId, Level, ManifestOp, ManifestRecord,
    Reason as ModelReason, RecordLost as ModelCall,
};
use kvik_model::recovery::{Loss, LossState as ModelState, Outcome as ModelOutcome};
use kvik_model::types::Position as P;

use self::base::{Base, Built, DIR};
use self::bucket::{Bucket, Copies};
use self::seen::{SeenLoss, projected, seen_loss};
use self::twin::{Twin, Twinned};
use super::compact::final_path;
use super::compact::job::{Compactor, Parts as JobParts, Settings};
use super::manifest::listing::{Ctx, Handle as Listing, Lister};
use super::read::latest;
use super::reader::DurableReader;
use super::repair::turn::{ReportsCell, Turn};
use super::repair_copy::CopyStep;
use super::scrub::{Handle, Parts as ScrubParts, Scrub, SlotSource};
use super::{LogClock, Writer, lock};
use crate::Timestamp;
use crate::config::{CompactionConfig, RepairAcknowledge, RepairConfig, StoreConfig};
use crate::env::{ManualClock, MemFs};
use crate::error::QueryError;
use crate::health::{
    Alert, Closed, CorruptionId, CorruptionReport, Health, LossReport, LossState, Reason,
};
use crate::lost::{CompactedFile, RecordLost};
use crate::read::Live;
use crate::types::{Position, Reading, SeriesId, Value};

const DAY: Duration = Duration::from_secs(24 * 3_600);
const MIN: Duration = Duration::from_secs(60);
const HOUR: Duration = Duration::from_secs(3_600);
const TICK: Duration = Duration::from_nanos(1);

/// The defaults, with more corruptions than a case makes before the storage is suspect.
fn quiet() -> RepairConfig {
    RepairConfig::default().suspect_after(100)
}

/// The fault of a store that can write no more.
fn disk_gone() -> Fault {
    Fault {
        op: FaultOp::Sync,
        path: DIR.into(),
        kind: std::io::ErrorKind::Other,
        message: "the disk is gone".into(),
    }
}

/// The maintenance of one open store, stepped by hand.
struct Tasks {
    handle: Arc<Handle>,
    scrub: Scrub,
    job: Compactor,
    turn: Turn,
}

impl Tasks {
    fn new(w: &Writer, config: &StoreConfig) -> Self {
        let slot = w.manifest.as_ref().and_then(|m| m.slot.clone()).unwrap();
        let source = SlotSource::default();
        assert!(source.0.set(slot.clone()).is_ok());
        let fs = config.env.fs.clone();
        let handle = Arc::<Handle>::default();
        let scrub = Scrub::new(ScrubParts {
            fs: fs.clone(),
            dir: w.dir.clone(),
            clock: config.env.clock.clone(),
            // No scheduled read falls due in a case: a file is read when it is suspect.
            period: 36_500 * DAY,
            source: Box::new(source.clone()),
            latch: w.latch.clone(),
            handle: handle.clone(),
        });
        let ctx = Listing::default();
        let watch = w.log().as_ref().unwrap().watch();
        assert!(ctx.set(Ctx { slot, watch }).is_ok());
        let clock = Arc::new(LogClock::new(config.env.clock.clone()));
        let on = CompactionConfig::default().enabled(true);
        let mut settings = StoreConfig::default().compaction(on);
        settings.log.release_after = None;
        let job = Compactor::new(JobParts {
            // Its own handle is never set, so it lists nothing.
            lister: Lister::new(
                Listing::default(),
                fs.clone(),
                w.dir.join(LOG_DIR),
                clock.clone(),
            ),
            ctx,
            fs,
            dir: w.dir.clone(),
            store_id: w.store_id,
            generation: 1,
            clock,
            engine: config.env.clock.clone(),
            set_aside: Arc::new(SetAside::new(vec![])),
            settings: Settings::of(&settings, false, 0),
            env_clock: config.env.clock.clone(),
            boot_id: config.env.boot.current().unwrap(),
            latch: w.latch.clone(),
            gauge: w.backup.gauge.clone(),
            copy: w.copy.clone(),
        });
        let cell: ReportsCell = Arc::new(OnceLock::from(w.reports.clone()));
        Self {
            handle,
            scrub,
            job,
            turn: Turn::new(source, cell),
        }
    }

    /// The chunk job from a plan to its next wait.
    fn job_turn(&mut self) {
        self.job.replan();
        self.job_runs();
    }

    /// The chunk job, as its thread asks it, to its next wait.
    fn job_runs(&mut self) {
        for _ in 0..1_000 {
            if self.job.next() == Next::Idle {
                return;
            }
            self.job.step();
        }
        panic!("the chunk job never waits");
    }

    /// One look of the repair turn, and its step when something is due.
    fn repair_turn(&mut self) {
        if self.turn.next() != Next::Idle {
            self.turn.step();
        }
    }

    /// Reads compacted file `file_id` again, as after a read elsewhere found it damaged.
    fn check(&mut self, file_id: u64) {
        self.handle.suspect(kind::COMPACTED, file_id);
        for _ in 0..1_000 {
            if self.scrub.next() == Next::Idle {
                return;
            }
            self.scrub.step();
        }
        panic!("the check never waits");
    }
}

/// A store and its twin model.
struct Pair {
    fs: MemFs,
    clock: ManualClock,
    config: StoreConfig,
    w: Arc<Writer>,
    tasks: Tasks,
    bucket: Option<Arc<Bucket>>,
    /// The parts of the attached backup, made again at every start.
    copies: Option<Copies>,
    twin: Twin,
    /// The tail's texts, each alone in its batch, with their positions and `t`.
    notes: Vec<(String, Position, i64)>,
    /// The roles damaged and not recorded lost.
    damaged: BTreeSet<usize>,
    /// The tail's texts damaged.
    gone: BTreeSet<usize>,
    /// The writer holds the state of every fact: its start read the kept log over nothing released, or was seeded
    /// (Q-13299).
    whole: bool,
    /// A file was recorded lost beside a damaged one: its series may keep the times they had until a start that
    /// continues no directory, also once the damaged file is back (Q-13850).
    bounded: bool,
    kept: bool,
    /// The case wrote a lost range by hand in this run, which no directory of the run counts.
    by_hand: bool,
    met: Met,
}

/// What the new readers of a case met.
#[derive(Clone, Debug, Default)]
struct Met {
    /// Reads of a reader that continued a directory, beside a loss and another file damaged.
    beside: Cell<usize>,
    /// Refusals.
    refused: Cell<usize>,
    /// Series whose newest fact was in a lost file.
    older: Cell<usize>,
}

impl Pair {
    /// With a backup attached on [`Base::Copied`] only.
    fn new(base: Base, repair: RepairConfig) -> Self {
        let bucket = (base == Base::Copied).then(|| Bucket::holding(&Built::get().objects));
        Self::with(base, repair, bucket)
    }

    fn with(base: Base, repair: RepairConfig, bucket: Option<Bucket>) -> Self {
        let built = Built::get();
        let (fs, twin) = built.copy(base);
        let clock = ManualClock::new(built.wall);
        let config = base::config(&fs, &clock, repair);
        let w = base::open(&config);
        let tasks = Tasks::new(&w, &config);
        let mut p = Pair {
            fs,
            clock,
            config,
            w,
            tasks,
            bucket: bucket.map(Arc::new),
            copies: None,
            twin,
            notes: Vec::new(),
            damaged: BTreeSet::new(),
            gone: BTreeSet::new(),
            whole: true,
            bounded: false,
            kept: base == Base::Kept,
            by_hand: false,
            met: Met::default(),
        };
        p.attach();
        p.opened();
        p
    }

    fn attach(&mut self) {
        self.copies = self.bucket.clone().map(|b| {
            let copies = Copies::new(&self.w, b);
            copies.attach(&self.w, &mut self.tasks);
            copies
        });
    }

    /// The twin's start, and the first turn of the chunk job, which gives the damage marks back (Q-13110).
    fn opened(&mut self) {
        let r = &self.config.repair;
        let nanos = |d: Duration| i64::try_from(d.as_nanos()).unwrap();
        let m = &mut self.twin.model;
        m.config.repair = kvik_model::engine::RepairConfig {
            manual: r.acknowledge == RepairAcknowledge::Manual,
            resend_wait: nanos(r.resend_wait),
            suspect_after: r.suspect_after,
            suspect_within: nanos(r.suspect_within),
            ..kvik_model::engine::RepairConfig::default()
        };
        self.twin.forget_the_run();
        self.twin.model.restart();
        if self.copies.is_some() {
            // The step of the open had no backup to answer for the files it guards.
            self.w.tick();
        }
        self.twin.model.repair().unwrap();
        // A start reads a damaged file under a loss's range (Q-11334), and every file when it has no seed (Q-7857).
        let (under, clear): (Vec<usize>, Vec<usize>) =
            self.damaged.iter().partition(|r| self.joins(**r));
        self.twin.unread = self.unread_losses();
        let seeded = lock(&self.w.counters).start_seeded;
        self.whole = self.kept || seeded;
        self.bounded &= seeded;
        self.by_hand = false;
        let met = if seeded {
            under
        } else {
            [under, clear].concat()
        };
        for role in met {
            self.found_in_twin(role);
        }
        self.tasks.job_turn();
        self.compare();
    }

    /// How many recorded losses of a file a damaged one meets, those closed since too: the start reads each range on its
    /// own (Q-11334).
    fn unread_losses(&self) -> u64 {
        let damaged: Vec<_> = self.damaged.iter().map(|r| self.range(*r)).collect();
        let met = |r: &&ManifestRecord| {
            let ManifestOp::FileLost { file, .. } = r.op else {
                return false;
            };
            let (first, last) = self.range(self.twin.role_of(file));
            damaged.iter().any(|(a, z)| first <= *z && *a <= last)
        };
        self.twin.model.disk.manifest.iter().filter(met).count() as u64
    }

    /// Stops the store, does `stopped` and opens it with `repair`.
    fn restart_after(&mut self, repair: RepairConfig, stopped: impl FnOnce(&mut Self)) {
        self.w.shutdown().unwrap();
        self.twin.model.crash();
        stopped(self);
        self.config.repair = repair;
        self.start();
    }

    /// Opens the stopped store.
    fn start(&mut self) {
        self.w = base::open(&self.config);
        self.tasks = Tasks::new(&self.w, &self.config);
        self.attach();
        self.opened();
    }

    fn file(&self, role: usize) -> Twinned {
        self.twin.files[role]
    }

    /// Flips bytes of the file of `role`; nothing has read them yet. The store may be stopped.
    fn poke(&mut self, role: usize) {
        let f = self.file(role);
        let path = final_path(Path::new(DIR), f.generation, f.file_id);
        self.fs.poke(&path, 64, b"XXXXXXXX");
        self.damaged.insert(role);
    }

    fn damage(&mut self, role: usize) {
        self.poke(role);
        self.compare();
    }

    /// The check finds the file of `role` damaged, and the chunk job's turn writes the finding.
    fn check(&mut self, role: usize) {
        let f = self.file(role);
        self.tasks.check(f.file_id);
        self.tasks.job_turn();
        self.found_in_twin(role);
        self.compare();
    }

    /// The model finds the file of `role` damaged, unless it has.
    fn found_in_twin(&mut self, role: usize) {
        let twin = self.file(role).twin;
        self.twin.damaged(twin);
        let m = &mut self.twin.model;
        if !m.disk.quarantined.contains(&twin) {
            m.corrupt_hot(twin);
            assert_eq!(m.scrub(), [twin]);
        }
    }

    fn call(&self, role: usize) -> RecordLost {
        let f = self.file(role);
        RecordLost {
            file: CompactedFile {
                generation: f.generation,
                file_id: f.file_id,
            },
            accept_unreadable: false,
            abandon_sources: false,
        }
    }

    /// Records the file of `role` lost; returns the loss's identity.
    fn record_lost(&mut self, role: usize) -> Position {
        let (f, call) = (self.file(role), self.call(role));
        let (first, last) = self.range(role);
        let lost = self.w.record_file_lost(call).unwrap().report;
        assert!(lost.recorded && lost.first <= Some(first) && Some(last) <= lost.last);
        assert!(self.w.losses().contains(&lost), "{lost:?}");
        if self.twin.judged.contains(&f.twin) {
            // The loss is by the local file's own finding, which the model takes the bucket's for.
            self.found_in_twin(role);
        }
        self.twin.model.corrupt_hot(f.twin);
        let call = ModelCall {
            file: f.twin,
            abandon_sources: false,
        };
        self.twin.record_file_lost(call);
        // No check reads a retired file.
        self.twin.model.disk.corrupt.remove(&f.twin);
        self.damaged.remove(&role);
        self.bounded |= !self.damaged.is_empty();
        self.compare();
        lost.identity
    }

    /// The first and last positions of the file of `role`.
    fn range(&self, role: usize) -> (Position, Position) {
        let f = self.file(role);
        let c = super::acks::catalogue(&self.fs, Path::new(DIR), &self.w.store_id).unwrap();
        let file = FileRef {
            kind: kind::COMPACTED,
            file_id: f.file_id,
        };
        let (a, z) = c.file(file).unwrap().description.range.unwrap();
        (Position::new(a.0, a.1), Position::new(z.0, z.1))
    }

    /// Whether the file of `role` meets the range of a recorded loss.
    fn joins(&self, role: usize) -> bool {
        let (a, z) = self.range(role);
        let meets = |l: &LossReport| l.first <= Some(z) && Some(a) <= l.last;
        self.w.losses().iter().any(|l| l.recorded && meets(l))
    }

    fn lose(&mut self, role: usize) -> Position {
        self.damage(role);
        self.check(role);
        self.record_lost(role)
    }

    fn repair_turn(&mut self) {
        self.tasks.repair_turn();
        self.twin.model.repair().unwrap();
        self.compare();
    }

    fn tick(&mut self) {
        self.w.tick();
        self.twin.model.tick().unwrap();
        self.twin.model.repair().unwrap();
        self.compare();
    }

    fn repair_done(&mut self, identity: Position) {
        self.w.repair_done(identity).unwrap();
        let p = self.twin.of(identity);
        self.twin.repair_done(p);
        // The call runs the whole step, which closes every loss that is due.
        self.twin.model.repair().unwrap();
        self.compare();
    }

    fn acknowledge_losses(&mut self, ids: &[Position]) {
        self.w.acknowledge_losses(ids).unwrap();
        let ids: Vec<P> = ids.iter().map(|p| self.twin.of(*p)).collect();
        self.twin.acknowledge_losses(&ids);
        self.compare();
    }

    /// Names every finding of the file of `role` seen.
    fn acknowledge_corruptions(&mut self, role: usize) {
        let f = self.file(role);
        let every = lock(&self.w.acks).every_corruption();
        let ids: Vec<CorruptionId> = every
            .iter()
            .map(|(c, _)| c.id)
            .filter(|id| matches!(id, CorruptionId::File { file_id, .. } if *file_id == f.file_id))
            .collect();
        self.w.acknowledge_corruptions(&ids).unwrap();
        let m = &mut self.twin.model;
        let twins: Vec<Corruption> = m.corruptions().iter().map(|c| c.id).collect();
        let of = |c: &Corruption| matches!(c, Corruption::File(g, _) if *g == f.twin);
        let twins: Vec<Corruption> = twins.into_iter().filter(of).collect();
        assert_eq!(ids.len(), twins.len());
        m.acknowledge_corruptions(&twins).unwrap();
        self.compare();
    }

    fn acknowledge_every_corruption(&mut self) {
        let every = lock(&self.w.acks).every_corruption();
        let ids: Vec<CorruptionId> = every.iter().map(|(c, _)| c.id).collect();
        self.w.acknowledge_corruptions(&ids).unwrap();
        // One only found has no record to name (Q-13108).
        let twins: Vec<Corruption> = (self.twin.shown().corruptions())
            .iter()
            .filter(|c| c.at.is_some())
            .map(|c| c.id)
            .collect();
        assert_eq!(ids.len(), twins.len());
        self.twin.model.acknowledge_corruptions(&twins).unwrap();
        self.compare();
    }

    /// Moves both clocks of both sides; the store may be stopped.
    fn pass(&mut self, d: Duration) {
        self.clock.advance(d);
        let d = i64::try_from(d.as_nanos()).unwrap();
        self.twin.model.advance(d);
    }

    fn advance(&mut self, d: Duration) {
        self.pass(d);
        self.compare();
    }

    /// Appends each text in a batch of its own.
    fn tail(&mut self, texts: &[&str]) {
        for text in texts {
            // Later than every fact the history holds, and distinct.
            let t = self.clock.wall().0 + self.notes.len() as i64;
            let value = Value::Text((*text).into());
            let r = Reading::new(Built::get().note, Timestamp(t), value);
            let got = base::commit(&self.w, &[r], None);
            self.twin.note(t, &got);
            self.notes.push(((*text).into(), got[0], t));
        }
        self.compare();
    }

    /// Damages the batch of the tail's text `k` in the open segment of a stopped store.
    fn damage_tail(&mut self, k: usize) {
        let batch = self.poke_tail(k);
        self.twin.model.corrupt_open_batch(batch).unwrap();
    }

    /// Damages the batch of the tail's text `k` in the open segment, and a reader of the store's process meets it
    /// (Q-13108).
    fn damage_tail_read(&mut self, k: usize) {
        let batch = self.poke_tail(k);
        self.twin.damage_open(batch);
        let hour = Duration::from_secs(3_600);
        settled(|| {
            let (clocks, latch) = (self.w.clocks.clone(), self.w.latch.clone());
            let env = &self.config.env;
            DurableReader::open_with(Path::new(DIR), env, (hour, hour), clocks, latch, None)
                .map_err(|e| e.to_string())?
                .losses()
                .map_err(|e| e.to_string())
        });
        self.compare();
    }

    /// Damages the batch of the tail's text `k` on the store's side; returns the model's batch.
    fn poke_tail(&mut self, k: usize) -> usize {
        let (text, position, _) = &self.notes[k];
        let log = Path::new(DIR).join(LOG_DIR);
        let open = |p: &std::path::PathBuf| {
            p.starts_with(&log) && p.extension().is_some_and(|e| e == "open")
        };
        let holds = |p: std::path::PathBuf| {
            let b = self.fs.read(&p)?;
            let at = b.windows(text.len()).position(|x| x == text.as_bytes())?;
            Some((p, at))
        };
        let mut found = self.fs.paths().into_iter().filter(open).filter_map(holds);
        let (path, at) = found.next().unwrap();
        self.fs.poke(&path, at, b"X");
        self.gone.insert(k);
        self.twin.batch_of(self.twin.of(*position))
    }

    /// The state of the only `data_lost`.
    fn state(&self) -> LossState {
        let states: Vec<_> = self.w.losses().iter().filter_map(|l| l.state).collect();
        assert_eq!(states.len(), 1, "{states:?}");
        states[0]
    }

    fn suspect(&self) -> Option<u32> {
        self.w.attention().iter().find_map(|a| match a {
            Alert::StorageSuspect { corruptions, .. } => Some(*corruptions),
            _ => None,
        })
    }

    /// How many corruptions alert.
    fn alerting(&self) -> usize {
        let corruption = |a: &&Alert| matches!(a, Alert::Corruption(_));
        self.w.attention().iter().filter(corruption).count()
    }

    fn compare(&self) {
        if let Some(c) = &self.copies {
            c.refresh(&self.w);
        }
        let live = base::live_files(&self.fs, &self.w.store_id);
        let lost = self.twin.model.disk.lost_files();
        for f in &self.twin.files {
            let same = |d: &&kvik_files::desc::FileDescription| {
                (d.generation, d.file_id) == (f.generation, f.file_id)
            };
            let live = live.iter().any(|d| same(&d));
            let lost = lost.iter().any(|(g, ..)| *g == f.twin);
            assert_ne!(live, lost, "{f:?}: live {live}, lost {lost}");
        }
        let (store, twin) = (self.seen(), self.seen_twin());
        let sides = "the store on the left, the model on the right";
        assert_eq!(store.losses, twin.losses, "{sides}");
        assert_eq!(store.corruptions, twin.corruptions, "{sides}");
        assert_eq!(store.reasons, twin.reasons, "{sides}");
        assert_eq!(store, twin, "{sides}");
        self.compare_reader();
    }

    /// A reader opened now, with the writer's `repair` keys, gives each loss the writer's state and asks for the same,
    /// and no live value of a lost file.
    fn compare_reader(&self) {
        let Some(r) = self.new_reader() else {
            self.met.refused.set(self.met.refused.get() + 1);
            return;
        };
        let (mut losses, attention) = (settled(|| r.losses()), r.attention());
        self.compare_live(&r);
        let now = self.clock.wall();
        // Only the writer knows a `repair_done` it wrote no record for (Q-243).
        for l in losses
            .iter_mut()
            .filter(|l| self.w.driver.noted(l.identity) && !self.asks_the_bucket(l))
        {
            let waits = matches!(l.state, Some(LossState::AwaitingResend { until }) if now < until);
            if waits {
                l.state = Some(LossState::AwaitingOperator);
            }
        }
        let states = |ls: &[LossReport]| {
            let mut v: Vec<SeenLoss> = ls.iter().map(|l| seen_loss(l, &self.twin)).collect();
            v.sort_by(SeenLoss::order);
            v
        };
        let mut writers = self.w.losses();
        // Nor what the bucket said in the writer's run (Q-12877): the reader's state is the recorded one.
        // Marked over the whole loss, as both do: one served in its lower part is reported by the rest of its range.
        let mut asked = BTreeSet::new();
        let (mut whole, ..) = self.w.reports.held_reports();
        lock(&self.w.acks).mark(&mut whole, &self.config.repair, now.0);
        for l in writers.iter_mut().filter(|l| self.asks_the_bucket(l)) {
            asked.insert(self.twin.of(l.identity));
            let recorded = whole.iter().find(|w| w.identity == l.identity).unwrap();
            (l.state, l.acknowledged) = (recorded.state, recorded.acknowledged);
        }
        let mut writers = states(&writers);
        let twins = self.twin.model.losses();
        let mut losses = states(&losses);
        // Each finds a listed file damaged by its own reads (Q-13129).
        let restated = |l: &&mut SeenLoss| {
            asked.contains(&l.identity)
                || l.recorded && !self.twin.model.disk.quarantined.is_empty()
        };
        for l in writers.iter_mut().chain(&mut losses).filter(restated) {
            let Some(twin) = twins.iter().find(|t| t.identity == l.identity) else {
                continue;
            };
            let listed = self.twin.first_listed(twin, l.state);
            assert!(l.range.0 == listed || l.range.0 == twin.first, "{l:?}");
            l.range.0 = listed;
        }
        assert_eq!(losses, writers, "a reader's losses");
        assert_eq!(attention, self.w.attention(), "a reader's attention");
    }

    /// Whether the state of `l` rests on a file still lost under it that the bucket had a copy of.
    fn asks_the_bucket(&self, l: &LossReport) -> bool {
        let bucket = &self.twin.model.disk.bucket;
        let lost = self.twin.model.disk.lost_files();
        let ids: Vec<P> = std::iter::once(&l.identity)
            .chain(&l.absorbed)
            .map(|p| self.twin.of(*p))
            .collect();
        let under =
            |(f, id, _): &(FileId, P, u64)| ids.contains(id) && bucket.objects.contains_key(f);
        l.recorded && !l.acknowledged && lost.iter().any(under)
    }

    /// A new reader that continues a series directory, waited for while the run can write one: a loss makes it due at
    /// once (Q-13718). In a run that can write none, one that reads the kept log; `None` where that, or a reader that met
    /// damage of the log below its directory, is refused for a damaged file not recorded lost (Q-13114).
    fn new_reader(&self) -> Option<Arc<DurableReader>> {
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut failed = 0;
        loop {
            let ended = self.by_hand || self.w.made.fold.broken();
            let first = self
                .reader()
                .and_then(|r| r.losses().map(|_| r).map_err(|e| e.to_string()));
            let why = match first {
                Ok(r) if ended || r.seeded() => return Some(Arc::new(r)),
                Ok(_) => "it reads the kept log".to_string(),
                Err(e) if self.excused(&e) => {
                    if ended || (!self.gone.is_empty() && self.all_counted()) {
                        return None;
                    }
                    e
                }
                Err(e) => {
                    // A lease or a cut that expired in a jump of days, as in `settled`.
                    failed += 1;
                    assert!(failed < 3, "{e}");
                    e
                }
            };
            assert!(Instant::now() < deadline, "no directory serves it: {why}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Whether the newest series directory counts every loss recorded. A reader that takes it and starts in a segment
    /// with a damaged batch below its position reads the compacted files' definitions all the same (Q-13289).
    fn all_counted(&self) -> bool {
        use kvik_log::directory::{Family, generations, series::SeriesDirectory};
        let manifest = Path::new(DIR).join(kvik_log::store::MANIFEST);
        let manifest = self.fs.read(&manifest).unwrap();
        let m = kvik_log::manifest::read_manifest(&manifest, &self.w.store_id).unwrap();
        let lost = kvik_log::writer::lost_entries(m.lost_ranges());
        let newest = generations(&self.fs, Path::new(DIR), Family::Series);
        let bytes = newest.first().and_then(|(_, p)| self.fs.read(p));
        bytes.is_some_and(|b| {
            SeriesDirectory::decode(&b, &self.w.store_id)
                .is_ok_and(|(_, d)| kvik_log::writer::lost_below(&lost, d.through) <= d.lost)
        })
    }

    /// Whether a new reader's first read is refused for a damaged file not recorded lost, whatever the run writes.
    fn refused(&self) -> bool {
        self.new_reader().is_none()
    }

    /// Every fact of the history and the tail that is not lost, and the `t` of those that are, by series.
    fn facts_left(&self, series: SeriesId) -> (Vec<i64>, BTreeSet<i64>) {
        let lost = self.twin.model.disk.lost_files();
        let lost = |role: usize| lost.iter().any(|(g, ..)| *g == self.twin.files[role].twin);
        let past = Built::get().facts.iter().filter(|p| p.series == series);
        let mut all: Vec<(i64, bool)> = past.map(|p| (p.t, p.role.is_some_and(lost))).collect();
        if series == Built::get().note {
            let notes = self.notes.iter().enumerate();
            all.extend(notes.map(|(k, (_, _, t))| (*t, self.gone.contains(&k))));
        }
        let (gone, left): (Vec<_>, Vec<_>) = all.into_iter().partition(|(_, gone)| *gone);
        let times = |v: Vec<(i64, bool)>| v.into_iter().map(|(t, _)| t);
        (times(left).collect(), times(gone).collect())
    }

    /// `live` and the latest `t` of each series in `r` against the facts left; no two facts of a series share a `t`.
    fn compare_live(&self, r: &Arc<DurableReader>) {
        let now = self.clock.wall().0;
        let built = Built::get();
        // A run that ended its directories, or a start over the kept log alone, may give an older value or none
        // (Q-13299).
        let broken = r.with_latest(|v| Ok(v.latest().broken())).unwrap();
        assert!(!broken || !self.gone.is_empty() || self.by_hand);
        let whole = self.whole && r.seeded() && !broken;
        let named = |e: &str| {
            self.damaged.iter().any(|&role| {
                let f = self.file(role);
                e.contains(&*final_path(Path::new(DIR), f.generation, f.file_id).to_string_lossy())
            })
        };
        if r.seeded() && !self.damaged.is_empty() && self.w.losses().iter().any(|l| l.recorded) {
            self.met.beside.set(self.met.beside.get() + 1);
        }
        for series in [built.power, built.note, built.spare] {
            let (left, gone) = self.facts_left(series);
            let newest = left.iter().copied().filter(|t| *t <= now).max();
            if gone.iter().any(|t| Some(*t) > newest) {
                self.met.older.set(self.met.older.get() + 1);
            }
            let mut tries = 0;
            let got = loop {
                match r.with_latest(|v| latest::live(r, v, series, now)) {
                    Err(QueryError::CutExpired) if tries < 3 => tries += 1,
                    got => break got,
                }
            };
            let got = match got {
                Ok(Live::Value(v)) => Some(v.fact.t.0),
                Ok(Live::None) => None,
                Err(e) if named(&e.to_string()) => continue,
                // Met damage in the kept log, which holds no definition of a released prefix (Q-13289).
                Err(QueryError::UnknownSeries) if broken => continue,
                got => panic!("{series:?}: {got:?}"),
            };
            assert!(got.is_none_or(|t| !gone.contains(&t)), "a lost value");
            if whole {
                assert_eq!(got, newest, "live of {series:?}");
            } else {
                assert!(got <= newest, "live of {series:?}: {got:?}, {newest:?}");
            }
            let latest = r
                .with_latest(|v| v.latest().series(&series.into()))
                .unwrap()
                .latest_t
                .map(|t| t.0);
            let of_left = left.iter().copied().max();
            if whole && !self.bounded {
                assert_eq!(latest, of_left, "the latest t of {series:?}");
            } else if whole {
                assert!(latest >= of_left, "{series:?}: {latest:?}, {of_left:?}");
            }
        }
    }

    /// Whether refusal `e` is the one of Q-13114: only once a loss is recorded, and naming a damaged file.
    fn excused(&self, e: &str) -> bool {
        let lost = !self.twin.model.disk.lost_records().is_empty();
        lost && e.contains("could not be read over a released prefix")
            && self.damaged.iter().any(|&role| {
                let f = self.file(role);
                let path = final_path(Path::new(DIR), f.generation, f.file_id);
                // As the error gives it: quoted, with the separators of Windows escaped.
                e.contains(&format!("{path:?}"))
            })
    }

    fn reader(&self) -> Result<DurableReader, String> {
        let hour = Duration::from_secs(3_600);
        DurableReader::open(Path::new(DIR), &self.config.env, hour, hour)
            .map(|r| r.with_repair(self.config.repair))
            .map_err(|e| e.to_string())
    }
}

/// `f` until it answers: a lease or a cut that expired in a jump of days is taken again at the next read.
fn settled<T, E: std::fmt::Display>(mut f: impl FnMut() -> Result<T, E>) -> T {
    let mut last = String::new();
    for _ in 0..3 {
        match f() {
            Ok(t) => return t,
            Err(e) => last = e.to_string(),
        }
    }
    panic!("{last}")
}
