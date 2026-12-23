//! The self-repair matrix on the durable store (`docs/spec.md` §8 Self-repair, Attention): one history on the store
//! and on a twin model, a fault put on the files, every maintenance turn stepped by hand, and the two compared after
//! every step.
//!
//! No thread of the store's own checks, compacts or repairs: the scheduled check, the chunk job and the repair turn
//! here are the store's types over its manifest slot and damage marks.
//!
//! [`seen`] says where the two may differ.

mod base;
mod crashes;
mod grown;
mod histories;
mod restarts;
mod rows;
mod seen;
mod segments;
mod twin;

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use kvik_files::desc::{FileRef, kind};
use kvik_log::fs::Fs;
use kvik_log::setaside::SetAside;
use kvik_log::store::LOG_DIR;
use kvik_log::writer::share::{Background, Next};
use kvik_model::engine::{
    Alert as ModelAlert, Corruption, FileId, Level, Reason as ModelReason, RecordLost as ModelCall,
};
use kvik_model::recovery::{Loss, LossState as ModelState, Outcome as ModelOutcome};
use kvik_model::types::Position as P;

use self::base::{Base, Built, DIR};
use self::seen::{SeenLoss, projected, seen_loss};
use self::twin::{Twin, Twinned};
use super::compact::final_path;
use super::compact::job::{Compactor, Parts as JobParts, Settings};
use super::manifest::listing::{Ctx, Handle as Listing, Lister};
use super::reader::DurableReader;
use super::repair::segment::loss::Recorder;
use super::repair::segment::{Examine, Parts as ExamineParts, SlotSegments};
use super::repair::turn::{ReportsCell, Turn};
use super::scrub::{Handle, Parts as ScrubParts, Scrub, SlotSource};
use super::{LogClock, Writer, lock};
use crate::Timestamp;
use crate::config::{CompactionConfig, RepairAcknowledge, RepairConfig, StoreConfig};
use crate::env::{ManualClock, MemFs};
use crate::health::{
    Alert, Closed, CorruptionId, CorruptionReport, Health, LossReport, LossState, Reason,
};
use crate::lost::{CompactedFile, RecordLost};
use crate::types::{Position, Reading, Value};

const DAY: Duration = Duration::from_secs(24 * 3_600);
const TICK: Duration = Duration::from_nanos(1);

/// The defaults, with more corruptions than a case makes before the storage is suspect.
fn quiet() -> RepairConfig {
    RepairConfig::default().suspect_after(100)
}

/// The maintenance of one open store, stepped by hand.
struct Tasks {
    handle: Arc<Handle>,
    scrub: Scrub,
    examine: Examine,
    job: Compactor,
    turn: Turn,
    /// Whether the start holds the manifest: one that ends read-only does not.
    writes: bool,
}

impl Tasks {
    fn new(w: &Writer, config: &StoreConfig, base: Base) -> Self {
        let slot = w.manifest.as_ref().and_then(|m| m.slot.clone());
        let writes = slot.is_some();
        let source = SlotSource::default();
        let ctx = Listing::default();
        if let Some(slot) = slot {
            assert!(source.0.set(slot.clone()).is_ok());
            let watch = w.log().as_ref().unwrap().watch();
            assert!(ctx.set(Ctx { slot, watch }).is_ok());
        }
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
        let examine = Examine::new(ExamineParts {
            fs: fs.clone(),
            dir: w.dir.clone(),
            store_id: w.store_id,
            clock: config.env.clock.clone(),
            segments: Box::new(SlotSegments {
                slot: source.clone(),
                attached: w.backup.gauge.clone(),
                latch: w.latch.clone(),
                by: Recorder {
                    boot_id: config.env.boot.current().unwrap(),
                    stamp: Some(Default::default()),
                },
                driver: w.driver.clone(),
            }),
            latch: w.latch.clone(),
            check: Some(handle.clone()),
        });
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
            // A run would cover the segments a case damages for having none (Q-13116).
            settings: Settings::of(&settings, base == Base::Sealed, 0),
            env_clock: config.env.clock.clone(),
            boot_id: config.env.boot.current().unwrap(),
            latch: w.latch.clone(),
            gauge: w.backup.gauge.clone(),
        });
        let cell: ReportsCell = Arc::new(OnceLock::from(w.reports.clone()));
        Self {
            handle,
            scrub,
            examine,
            job,
            turn: Turn::new(source, cell),
            writes,
        }
    }

    /// The chunk job from a plan to its next wait, where the start left it a manifest.
    fn job_turn(&mut self) {
        if !self.writes {
            return;
        }
        self.job.replan();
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

    /// The examination until it has nothing to do now: a driven slot rests it one turn, and one never given every
    /// other turn.
    fn examine_turn(&mut self) {
        let rests = if self.writes { 2 } else { 1 };
        let mut idle = 0;
        for _ in 0..1_000 {
            if self.examine.next() == Next::Idle {
                idle += 1;
                if idle == rests {
                    return;
                }
            } else {
                idle = 0;
                self.examine.step();
            }
        }
        panic!("the examination never waits");
    }

    /// Reads compacted file `file_id` again, as after a read elsewhere found it damaged.
    fn check(&mut self, file_id: u64) {
        self.suspect(kind::COMPACTED, file_id);
    }

    fn suspect(&mut self, kind: u8, file_id: u64) {
        self.handle.suspect(kind, file_id);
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
    base: Base,
    fs: MemFs,
    clock: ManualClock,
    config: StoreConfig,
    w: Arc<Writer>,
    tasks: Tasks,
    twin: Twin,
    /// The tail's texts, each alone in its batch, with their positions.
    notes: Vec<(String, Position)>,
    /// The roles damaged and not recorded lost.
    damaged: BTreeSet<usize>,
    /// The segments damaged, and those of them nothing has found since.
    hurt: BTreeSet<usize>,
    unfound: BTreeSet<usize>,
}

impl Pair {
    fn new(base: Base, repair: RepairConfig) -> Self {
        Self::over(base, repair, |fs| Arc::new(fs))
    }

    /// As [`Pair::new`], the store reading and writing through what `wrap` makes of its files.
    fn over(base: Base, repair: RepairConfig, wrap: impl FnOnce(MemFs) -> Arc<dyn Fs>) -> Self {
        let (fs, twin, wall) = Built::get().copy(base);
        let clock = ManualClock::new(wall);
        let mut config = base::config(&fs, &clock, repair);
        config.env.fs = wrap(fs.clone());
        let w = base::open(&config);
        let tasks = Tasks::new(&w, &config, base);
        let mut p = Pair {
            base,
            fs,
            clock,
            config,
            w,
            tasks,
            twin,
            notes: Vec::new(),
            damaged: BTreeSet::new(),
            hurt: BTreeSet::new(),
            unfound: BTreeSet::new(),
        };
        p.opened();
        p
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
        // The start's scan has a thread of its own, and what it met is in health and the losses.
        self.w.wait_scan();
        if self.tasks.writes {
            m.restart();
            m.repair().unwrap();
        } else {
            m.restart_with(true);
        }
        // A start reads a damaged file under a loss's range (Q-11334), and every file when it has no seed (Q-7857).
        let (under, clear): (Vec<usize>, Vec<usize>) =
            self.damaged.iter().partition(|r| self.joins(**r));
        self.twin.unread = under.len() as u64 + self.segments_opened();
        let met = if lock(&self.w.counters).start_seeded {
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
        self.tasks = Tasks::new(&self.w, &self.config, self.base);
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
        let (joins, at) = (self.joins(role), self.range(role).0);
        let starts = |l: &LossReport| l.identity < at && Some(at) <= l.last;
        let below = self.w.losses().iter().any(|l| l.recorded && starts(l));
        let lost = self.w.record_file_lost(call);
        // Under a loss that starts lower the file is recorded lost and the call still fails (Q-13109).
        assert_eq!(lost.is_err(), below, "{lost:?}");
        self.twin.model.corrupt_hot(f.twin);
        let call = ModelCall {
            file: f.twin,
            abandon_sources: false,
        };
        self.twin.model.record_file_lost(call).unwrap();
        // No check reads a retired file.
        self.twin.model.disk.corrupt.remove(&f.twin);
        self.damaged.remove(&role);
        if joins {
            let at = self.twin.of(at);
            let losses = self.twin.model.losses();
            let holds = |l: &&Loss| l.recorded && l.first <= Some(at) && Some(at) <= l.last;
            let identity = losses.iter().find(holds).unwrap().identity;
            self.twin.taken_in.insert(at, identity);
        }
        self.compare();
        let losses = self.w.losses();
        let holds = |l: &&LossReport| l.recorded && l.first <= Some(at) && Some(at) <= l.last;
        losses.iter().find(holds).unwrap().identity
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
        let p = self.twin.loss(identity);
        self.twin.model.repair_done(p).unwrap();
        // The call runs the whole step, which closes every loss that is due.
        self.twin.model.repair().unwrap();
        self.compare();
    }

    fn acknowledge_losses(&mut self, ids: &[Position]) {
        self.w.acknowledge_losses(ids).unwrap();
        let ids: Vec<P> = ids.iter().map(|p| self.twin.loss(*p)).collect();
        self.twin.model.acknowledge_losses(&ids).unwrap();
        self.compare();
    }

    /// Names every finding of the file of `role` seen.
    fn acknowledge_corruptions(&mut self, role: usize) {
        let f = self.file(role);
        self.acknowledge_file(kind::COMPACTED, f.file_id, f.twin);
    }

    /// Names every finding of the store's file `file_id` and of the model's `twin` seen.
    fn acknowledge_file(&mut self, kind: u8, file_id: u64, twin: FileId) {
        let every = lock(&self.w.acks).every_corruption();
        let ids: Vec<CorruptionId> = every
            .iter()
            .map(|(c, _)| c.id)
            .filter(|id| matches!(id, CorruptionId::File { kind: k, file_id: f, .. } if (*k, *f) == (kind, file_id)))
            .collect();
        self.w.acknowledge_corruptions(&ids).unwrap();
        let m = &mut self.twin.model;
        let twins: Vec<Corruption> = m.corruptions().iter().map(|c| c.id).collect();
        let of = |c: &Corruption| matches!(c, Corruption::File(g, _) if *g == twin);
        let twins: Vec<Corruption> = twins.into_iter().filter(of).collect();
        assert_eq!(ids.len(), twins.len());
        m.acknowledge_corruptions(&twins).unwrap();
        self.compare();
    }

    fn acknowledge_every_corruption(&mut self) {
        let every = lock(&self.w.acks).every_corruption();
        let ids: Vec<CorruptionId> = every.iter().map(|(c, _)| c.id).collect();
        self.w.acknowledge_corruptions(&ids).unwrap();
        let m = &mut self.twin.model;
        // One only found has no record to name (Q-13108).
        let twins: Vec<Corruption> = m
            .corruptions()
            .iter()
            .filter(|c| c.at.is_some())
            .map(|c| c.id)
            .collect();
        assert_eq!(ids.len(), twins.len());
        m.acknowledge_corruptions(&twins).unwrap();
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
            self.notes.push(((*text).into(), got[0]));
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
        self.read_beside();
        self.compare();
    }

    /// A new reader of the store's process, which shares its marks, reads the log as a query for facts does.
    fn read_beside(&self) {
        settled(|| {
            let r = self.beside()?;
            r.with(|_, _| Ok(())).map_err(|e| e.to_string())?;
            r.losses().map_err(|e| e.to_string())
        });
    }

    fn beside(&self) -> Result<DurableReader, String> {
        let hour = Duration::from_secs(3_600);
        let (clocks, latch) = (self.w.clocks.clone(), self.w.latch.clone());
        let env = &self.config.env;
        DurableReader::open_with(Path::new(DIR), env, (hour, hour), clocks, latch, None)
            .map(|r| r.with_repair(self.config.repair))
            .map_err(|e| e.to_string())
    }

    /// Damages the batch of the tail's text `k` on the store's side; returns the model's batch.
    fn poke_tail(&mut self, k: usize) -> usize {
        let (text, position) = &self.notes[k];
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

    /// A reader opened now, with the writer's `repair` keys, gives each loss the writer's state and asks for the same.
    fn compare_reader(&self) {
        // It would find the damage nothing in the store's process has, and need not meet what that has only found.
        let found = |l: &LossReport| !l.recorded && !self.twin.false_find(l);
        let found = !self.hurt.is_empty() && self.w.losses().iter().any(found);
        if found || !self.unfound.is_empty() || self.refused() {
            return;
        }
        let losses = settled(|| {
            let r = self.reader()?;
            Ok::<_, String>((r.losses().map_err(|e| e.to_string())?, r.attention()))
        });
        let (mut losses, attention) = losses;
        let now = self.clock.wall();
        // Only the writer knows a `repair_done` it wrote no record for (Q-243).
        for l in losses
            .iter_mut()
            .filter(|l| self.w.driver.noted(l.identity))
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
        for found in [&mut losses, &mut writers] {
            found.retain(|l| !self.twin.false_find(l));
        }
        assert_eq!(states(&losses), states(&writers), "a reader's losses");
        // A fault is the writer's own.
        let mut asks = self.w.attention();
        asks.retain(|a| !matches!(a, Alert::Fault(_)));
        assert_eq!(attention, asks, "a reader's attention");
    }

    /// Whether a new reader's first read is refused for a damaged file not recorded lost (Q-13114).
    fn refused(&self) -> bool {
        let first = |r: DurableReader| r.losses().map_err(|e| e.to_string());
        let Err(e) = self.reader().and_then(first) else {
            return false;
        };
        self.excused(&e)
    }

    /// Whether refusal `e` is the one of Q-13114: only once a loss is recorded, and naming a damaged file.
    fn excused(&self, e: &str) -> bool {
        let lost = !self.twin.model.disk.lost_records().is_empty();
        lost && e.contains("could not be read over a released prefix")
            && self.damaged.iter().any(|&role| {
                let f = self.file(role);
                let path = final_path(Path::new(DIR), f.generation, f.file_id);
                e.contains(&*path.to_string_lossy())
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
