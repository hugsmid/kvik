//! The self-repair matrix on the durable store (`docs/spec.md` §8 Self-repair, Attention): one history on the store
//! and on a twin model, a fault put on the files, every maintenance turn stepped by hand, and the two compared after
//! every step.
//!
//! No thread of the store's own checks, compacts or repairs: the scheduled check, the examination of a damaged segment,
//! the chunk job and the repair turn here are the store's types over its manifest slot and damage marks.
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
mod reader;
mod restarts;
mod rows;
mod seen;
mod segments;
mod table;
mod twin;

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use kvik_files::desc::{FileRef, kind};
use kvik_log::fs::Fs;
use kvik_log::manifest::LostRange;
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
use self::reader::{Met, settled};
use self::twin::{Twin, Twinned};
use super::compact::final_path;
use super::compact::job::{Compactor, Parts as JobParts, Settings};
use super::manifest::listing::{Ctx, Handle as Listing, Lister};
use super::read::latest;
use super::reader::DurableReader;
use super::repair::segment::loss::Recorder;
use super::repair::segment::{Examine, Parts as ExamineParts, SlotSegments};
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
            rebuild: None,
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
            copy: w.copy.clone(),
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

    /// The chunk job from a plan to its next wait, where the start left it a manifest. A plan that meets the manifest
    /// held by a thread of the store takes no mark in, so it is made again.
    fn job_turn(&mut self) {
        if !self.writes {
            return;
        }
        until_free(|| {
            self.job.replan();
            self.job_runs();
            !self.job.met_it_held()
        });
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
        until_free(|| {
            let put_off = self.turn.met_it_held();
            if self.turn.next() == Next::Idle {
                return !put_off;
            }
            self.turn.step();
            !self.turn.met_it_held()
        });
    }

    /// The examination until it has nothing to do now. Where the start was never given the manifest, its first rest.
    fn examine_turn(&mut self) {
        until_free(|| {
            let put_off = self.writes && self.examine.met_it_held();
            if self.examine.next() == Next::Idle {
                return !put_off;
            }
            self.examine.step();
            false
        });
    }

    /// Reads compacted file `file_id` again, as after a read elsewhere found it damaged.
    fn check(&mut self, file_id: u64) {
        self.suspect(kind::COMPACTED, file_id);
    }

    fn suspect(&mut self, kind: u8, file_id: u64) {
        self.handle.suspect(kind, file_id);
        until_free(|| {
            let put_off = self.writes && self.scrub.met_it_held();
            if self.scrub.next() == Next::Idle {
                return !put_off;
            }
            self.scrub.step();
            false
        });
    }
}

/// Runs `turn` until it says that it is done: a thread of the store may hold the manifest between two of them.
fn until_free(mut turn: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !turn() {
        assert!(Instant::now() < deadline, "the turn never ends");
        std::thread::sleep(Duration::from_micros(50));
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
    /// The segments damaged, and those of them nothing has found since.
    hurt: BTreeSet<usize>,
    unfound: BTreeSet<usize>,
    /// The positions damaged in the open segment.
    cut: BTreeSet<Position>,
}

impl Pair {
    /// With a backup attached on [`Base::Copied`] only.
    fn new(base: Base, repair: RepairConfig) -> Self {
        Self::over(base, repair, |fs| Arc::new(fs))
    }

    /// As [`Pair::new`], the store reading and writing through what `wrap` makes of its files.
    fn over(base: Base, repair: RepairConfig, wrap: impl FnOnce(MemFs) -> Arc<dyn Fs>) -> Self {
        let bucket = (base == Base::Copied).then(|| Bucket::holding(&Built::get().objects));
        Self::made(base, repair, bucket, wrap)
    }

    fn with(base: Base, repair: RepairConfig, bucket: Option<Bucket>) -> Self {
        Self::made(base, repair, bucket, |fs| Arc::new(fs))
    }

    fn made(
        base: Base,
        repair: RepairConfig,
        bucket: Option<Bucket>,
        wrap: impl FnOnce(MemFs) -> Arc<dyn Fs>,
    ) -> Self {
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
            hurt: BTreeSet::new(),
            unfound: BTreeSet::new(),
            cut: BTreeSet::new(),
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
        // The start's scan has a thread of its own, and what it met is in health and the losses.
        self.w.wait_scan();
        if self.tasks.writes {
            self.twin.model.restart();
            if self.copies.is_some() {
                // The step of the open had no backup to answer for the files it guards.
                self.w.tick();
            }
            self.twin.model.repair().unwrap();
        } else {
            self.twin.model.restart_with(true);
        }
        // A start reads a damaged file under a loss's range (Q-11334), and every file when it has no seed (Q-7857).
        let seeded = lock(&self.w.counters).start_seeded;
        let compacted = |l: &LostRange| self.twin.files.iter().any(|f| f.file_id == l.file_id);
        let of_segments = self.recorded_lost();
        let of_segments = of_segments.iter().filter(|l| !compacted(&l.0));
        let mut ranges: Vec<_> = of_segments.map(|l| (l.1, l.2)).collect();
        if !seeded {
            let finds = self.w.latch.found();
            ranges.extend(finds.iter().map(|l| (l.first.unwrap(), l.last.unwrap())));
        }
        let holds = |r: usize, l: &(Position, Position)| {
            let (a, z) = self.range(r);
            l.0 <= z && a <= l.1
        };
        let (under, clear): (Vec<usize>, Vec<usize>) = (self.damaged.iter())
            .partition(|r| self.joins(**r) || ranges.iter().any(|l| holds(**r, l)));
        ranges.retain(|l| under.iter().any(|r| holds(*r, l)));
        // The start closes no loss that a find of an examination still owed hides (Q-13122).
        let hid = !self.hidden(&self.w.losses()).is_empty();
        // A start that cannot write counts each damaged batch of the open segment too.
        let met = ranges.len() + self.unrecorded_cuts();
        self.twin.unread = self.unread_losses() + met as u64 + self.segments_opened();
        if hid {
            self.w.drive_repair();
        }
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
        self.tasks = Tasks::new(&self.w, &self.config, self.base);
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

    /// Records the file of `role` lost.
    fn record_lost(&mut self, role: usize) {
        let (f, call) = (self.file(role), self.call(role));
        let (first, last) = self.range(role);
        let over = self.found_over(role);
        let lost = self.w.record_file_lost(call);
        let lost = lost.unwrap().report;
        // Under a find, the report is the find's (Q-13122).
        assert_eq!(lost.recorded, !over, "{lost:?}");
        assert!(lost.first <= Some(first) && Some(last) <= lost.last);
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
        let meets = |(_, first, last): &(_, Position, Position)| *first <= z && a <= *last;
        self.recorded_lost().iter().any(meets)
    }

    /// Whether a find of a damaged segment runs over the file of `role`: its loss becomes part of that report.
    fn found_over(&self, role: usize) -> bool {
        let (a, z) = self.range(role);
        let meets = |l: &LossReport| l.first <= Some(z) && Some(a) <= l.last;
        let finds = self.w.latch.found();
        let shown = |l: &LossReport| self.runs_on(l) && self.stands(l);
        finds.iter().any(|l| meets(l) && shown(l))
    }

    fn lose(&mut self, role: usize) -> Position {
        self.damage(role);
        self.check(role);
        self.record_lost(role);
        self.loss_of(role)
    }

    /// The identity of the recorded loss that holds the file of `role`.
    fn loss_of(&self, role: usize) -> Position {
        let at = self.range(role).0;
        let losses = self.w.losses();
        let holds = |l: &&LossReport| l.recorded && l.first <= Some(at) && Some(at) <= l.last;
        losses.iter().find(holds).unwrap().identity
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
    /// (Q-13108), or the next start where that reader is refused.
    fn damage_tail_read(&mut self, k: usize) {
        let batch = self.poke_tail(k);
        if self.read_beside() {
            self.twin.damage_open(batch);
            self.compare();
        } else {
            let damage = |p: &mut Self| p.twin.model.corrupt_open_batch(batch).unwrap();
            self.restart_after(self.config.repair, damage);
        }
    }

    /// Damages the batch of the tail's text `k` on the store's side; returns the model's batch.
    fn poke_tail(&mut self, k: usize) -> usize {
        let (text, position, _) = self.notes[k].clone();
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
        self.cut.insert(position);
        self.twin.batch_of(self.twin.of(position))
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
        let (mut store, mut twin) = (self.seen(), self.seen_twin());
        for h in self.hidden(&self.w.losses()) {
            twin.hide(self.twin.span(h));
        }
        if self.unread_records() {
            store.blind();
            twin.blind();
        }
        let sides = "the store on the left, the model on the right";
        assert_eq!(store.losses, twin.losses, "{sides}");
        assert_eq!(store.corruptions, twin.corruptions, "{sides}");
        assert_eq!(store.reasons, twin.reasons, "{sides}");
        assert_eq!(store, twin, "{sides}");
        self.compare_reader();
    }
}
