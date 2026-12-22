//! The self-repair matrix on the durable store (`docs/spec.md` §8 Self-repair, Attention): one history on the store
//! and on a twin model, a fault put on the files, every maintenance turn stepped by hand, and the two compared after
//! every step.
//!
//! No thread of the store's own checks, compacts or repairs: the scheduled check, the chunk job and the repair turn
//! here are the store's types over its manifest slot and damage marks.
//!
//! [`projected`] and [`projected_twin`] say where the two may differ.

mod base;
mod rows;
mod twin;

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use kvik_files::desc::kind;
use kvik_log::setaside::SetAside;
use kvik_log::store::LOG_DIR;
use kvik_log::writer::share::{Background, Next};
use kvik_model::engine::{
    Alert as ModelAlert, Corruption, FileId, Level, Reason as ModelReason, RecordLost as ModelCall,
};
use kvik_model::recovery::{Loss, LossState as ModelState, Outcome as ModelOutcome};
use kvik_model::types::Position as P;

use self::base::{Base, Built, DIR};
use self::twin::{Twin, Twinned};
use super::compact::final_path;
use super::compact::job::{Compactor, Parts as JobParts, Settings};
use super::manifest::listing::{Ctx, Handle as Listing, Lister};
use super::reader::DurableReader;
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
    twin: Twin,
    /// The tail's texts, each alone in its batch, with their positions.
    notes: Vec<(String, Position)>,
    /// The roles damaged and not recorded lost.
    damaged: BTreeSet<usize>,
}

impl Pair {
    fn new(base: Base, repair: RepairConfig) -> Self {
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
            twin,
            notes: Vec::new(),
            damaged: BTreeSet::new(),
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
        m.restart();
        m.repair().unwrap();
        self.tasks.job_turn();
        self.compare();
    }

    /// Stops the store, does `stopped` and opens it with `repair`.
    fn restart_after(&mut self, repair: RepairConfig, stopped: impl FnOnce(&mut Self)) {
        self.w.shutdown().unwrap();
        self.twin.model.crash();
        stopped(self);
        self.config.repair = repair;
        self.w = base::open(&self.config);
        self.tasks = Tasks::new(&self.w, &self.config);
        self.opened();
    }

    fn file(&self, role: usize) -> Twinned {
        self.twin.files[role]
    }

    /// Flips bytes of the file of `role`; nothing has read them yet.
    fn damage(&mut self, role: usize) {
        let f = self.file(role);
        let path = final_path(Path::new(DIR), f.generation, f.file_id);
        self.fs.poke(&path, 64, b"XXXXXXXX");
        self.damaged.insert(role);
        self.compare();
    }

    /// The check finds the file of `role` damaged, and the chunk job's turn writes the finding.
    fn check(&mut self, role: usize) {
        let f = self.file(role);
        self.tasks.check(f.file_id);
        self.tasks.job_turn();
        self.twin.model.corrupt_hot(f.twin);
        assert_eq!(self.twin.model.scrub(), [f.twin]);
        self.compare();
    }

    /// Records the file of `role` lost; returns the loss's identity.
    fn record_lost(&mut self, role: usize) -> Position {
        let f = self.file(role);
        let call = RecordLost {
            file: CompactedFile {
                generation: f.generation,
                file_id: f.file_id,
            },
            accept_unreadable: false,
            abandon_sources: false,
        };
        let lost = self.w.record_file_lost(call).unwrap();
        self.twin.model.corrupt_hot(f.twin);
        let call = ModelCall {
            file: f.twin,
            abandon_sources: false,
        };
        self.twin.model.record_file_lost(call).unwrap();
        self.damaged.remove(&role);
        self.compare();
        lost.report.identity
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
        self.twin.model.repair_done(p).unwrap();
        self.compare();
    }

    fn acknowledge_losses(&mut self, ids: &[Position]) {
        self.w.acknowledge_losses(ids).unwrap();
        let ids: Vec<P> = ids.iter().map(|p| self.twin.of(*p)).collect();
        self.twin.model.acknowledge_losses(&ids).unwrap();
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
            let t = Built::get().wall.0 + self.notes.len() as i64;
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
        let batch = self.twin.batch_of(self.twin.of(*position));
        self.twin.model.corrupt_open_batch(batch).unwrap();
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
        assert_eq!(store, twin, "the store on the left, the model on the right");
        self.compare_reader();
    }

    /// What the store shows, in the model's positions and by role.
    fn seen(&self) -> Seen {
        assert_eq!(self.clock.wall().0, self.twin.model.wall);
        let of = |p: Position| self.twin.of(p);
        let mut losses: Vec<SeenLoss> = settled(|| {
            let (losses, error) = self.w.loss_reports();
            error.map_or(Ok(losses), Err)
        })
        .iter()
        .map(|l| seen_loss(l, &self.twin))
        .collect();
        losses.sort_by(SeenLoss::order);
        let mut requests: Vec<_> = self
            .w
            .resend_requests()
            .iter()
            .map(|r| (of(r.identity), of(r.first), of(r.last), r.until.0))
            .collect();
        requests.sort();
        let every = lock(&self.w.acks).every_corruption();
        let numbers = |c: &CorruptionReport| self.finding(c, &every);
        let mut corruptions: Vec<_> = every.iter().map(|(c, seen)| (numbers(c), *seen)).collect();
        corruptions.sort();
        let mut attention: Vec<_> = self
            .w
            .attention()
            .iter()
            .map(|a| match a {
                Alert::Corruption(c) => Asks::Corruption(numbers(c)),
                Alert::StorageSuspect { corruptions, .. } => Asks::StorageSuspect(*corruptions),
                a => panic!("no case raises {a:?}"),
            })
            .collect();
        attention.sort();
        let (level, reasons) = projected(&self.w.health(), &self.twin);
        Seen {
            losses,
            requests,
            corruptions,
            attention,
            level,
            reasons,
        }
    }

    /// The store's corruption `c` by its file's role and its place among that file's findings.
    fn finding(&self, c: &CorruptionReport, every: &[(CorruptionReport, bool)]) -> Finding {
        let name = match &c.id {
            CorruptionId::File {
                kind: k,
                file_id,
                epoch,
            } => {
                assert_eq!(*k, kind::COMPACTED, "no case damages a listed segment");
                let before = every.iter().filter(|(o, _)| match &o.id {
                    CorruptionId::File {
                        file_id: f,
                        epoch: e,
                        ..
                    } => f == file_id && e < epoch,
                    _ => false,
                });
                Name::File(role(&self.twin, *file_id), before.count())
            }
            CorruptionId::Range(p) => Name::Range(self.twin.of(*p)),
            id => panic!("no case makes {id:?}"),
        };
        assert_eq!(c.kept, None);
        Finding {
            name,
            found_at: c.found_at.0,
            loss: c.loss.map(|p| self.twin.of(p)),
            repaired: c.repaired,
        }
    }

    /// What the model shows.
    fn seen_twin(&self) -> Seen {
        let m = &self.twin.model;
        let mut requests: Vec<_> = m
            .resend_requests()
            .iter()
            .map(|r| (r.identity, r.first, r.last, r.until))
            .collect();
        requests.sort();
        let reports = m.corruptions();
        let finding = |id: Corruption| {
            let c = reports.iter().find(|c| c.id == id).unwrap();
            let name = match id {
                Corruption::File(f, epoch) => {
                    let earlier = |c: &&kvik_model::engine::CorruptionReport| matches!(c.id, Corruption::File(g, e) if g == f && e < epoch);
                    Name::File(self.twin.role_of(f), reports.iter().filter(earlier).count())
                }
                Corruption::Range(p) => Name::Range(p),
            };
            Finding {
                name,
                found_at: c.at.unwrap(),
                loss: c.loss,
                repaired: repaired(&self.twin, id),
            }
        };
        let mut corruptions: Vec<_> = reports.iter().map(|c| (finding(c.id), c.seen)).collect();
        corruptions.sort();
        let mut attention: Vec<_> = m
            .attention()
            .iter()
            .map(|a| match a {
                ModelAlert::Corruption(id) => Asks::Corruption(finding(*id)),
                ModelAlert::StorageSuspect(n) => Asks::StorageSuspect(*n),
                a => panic!("no case raises {a:?}"),
            })
            .collect();
        attention.sort();
        let (losses, level, reasons) = projected_twin(&self.twin);
        Seen {
            losses,
            requests,
            corruptions,
            attention,
            level,
            reasons,
        }
    }

    /// A reader opened now, with the writer's `repair` keys, gives each loss the writer's state and asks for the same.
    fn compare_reader(&self) {
        if self.refused() {
            return;
        }
        let losses = settled(|| {
            let r = self.reader()?;
            Ok::<_, String>((r.losses().map_err(|e| e.to_string())?, r.attention()))
        });
        let (losses, attention) = losses;
        let states = |ls: &[LossReport]| {
            let mut v: Vec<SeenLoss> = ls.iter().map(|l| seen_loss(l, &self.twin)).collect();
            v.sort_by(SeenLoss::order);
            v
        };
        assert_eq!(
            states(&losses),
            states(&self.w.losses()),
            "a reader's losses"
        );
        assert_eq!(attention, self.w.attention(), "a reader's attention");
    }

    /// Whether a new reader's first read is refused for a damaged file not recorded lost (Q-13114): only once a loss is recorded,
    /// and naming the file.
    fn refused(&self) -> bool {
        let first = |r: DurableReader| r.losses().map_err(|e| e.to_string());
        let Err(e) = self.reader().and_then(first) else {
            return false;
        };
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

/// The role of the store's file `file_id`.
fn role(twin: &Twin, file_id: u64) -> usize {
    let mut files = twin.files.iter();
    files.position(|f| f.file_id == file_id).unwrap()
}

/// What either side shows.
#[derive(Debug, PartialEq, Eq)]
struct Seen {
    losses: Vec<SeenLoss>,
    requests: Vec<(P, P, P, i64)>,
    corruptions: Vec<(Finding, bool)>,
    attention: Vec<Asks>,
    level: Level,
    reasons: BTreeSet<Raised>,
}

#[derive(Debug, PartialEq, Eq)]
struct SeenLoss {
    identity: P,
    range: (Option<P>, Option<P>),
    kind: String,
    cause: String,
    recorded: bool,
    acknowledged: bool,
    absorbed: Vec<P>,
    state: Option<ModelState>,
}

impl SeenLoss {
    fn order(&self, other: &Self) -> std::cmp::Ordering {
        (self.identity, &self.kind).cmp(&(other.identity, &other.kind))
    }
}

/// A corruption's name on either side: epochs differ, so a finding is known by its place among its file's.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Name {
    File(usize, usize),
    Range(P),
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Finding {
    name: Name,
    found_at: i64,
    loss: Option<P>,
    repaired: bool,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Asks {
    Corruption(Finding),
    StorageSuspect(u32),
}

/// A health reason the two are compared by.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Raised {
    DataLost(P, P),
    StorageSuspect(u32),
    Damaged(usize),
}

/// The store's level and reasons. A reason it does not list fails the case: it is either a fault or needs a rule here.
fn projected(h: &Health, twin: &Twin) -> (Level, BTreeSet<Raised>) {
    let (level, reasons) = match h {
        Health::Ok => (Level::Ok, &[][..]),
        Health::Degraded { reasons } => (Level::Degraded, &reasons[..]),
        h => panic!("the store is up and writes: {h:?}"),
    };
    let raised = reasons
        .iter()
        .map(|r| match r {
            Reason::DataLost(l) => {
                Raised::DataLost(twin.of(l.first.unwrap()), twin.of(l.last.unwrap()))
            }
            Reason::StorageSuspect { corruptions, .. } => Raised::StorageSuspect(*corruptions),
            Reason::CompactedFileDamaged { file_id, .. } => Raised::Damaged(role(twin, *file_id)),
            r => panic!("no rule for {r:?}"),
        })
        .collect();
    (level, raised)
}

/// The model's losses, level and reasons as the store gives them. A quarantined compacted file is
/// `CompactedFileDamaged`, which only degrades, until it is recorded lost (Q-13107). A loss the engine closed is
/// acknowledged although its file's finding is not seen (Q-13111).
fn projected_twin(twin: &Twin) -> (Vec<SeenLoss>, Level, BTreeSet<Raised>) {
    let m = &twin.model;
    let engine_closed = |l: &Loss| {
        use ModelOutcome::{ResendEnded, Restored};
        matches!(l.state, Some(ModelState::Closed(ResendEnded | Restored(_))))
    };
    let all = m.losses();
    let mut losses: Vec<SeenLoss> = all.iter().map(seen_model_loss).collect();
    let mut closed = BTreeSet::new();
    for (seen, l) in losses
        .iter_mut()
        .zip(&all)
        .filter(|(_, l)| engine_closed(l))
    {
        seen.acknowledged = true;
        closed.insert(Raised::DataLost(l.first.unwrap(), l.last.unwrap()));
    }
    losses.sort_by(SeenLoss::order);
    let lost: BTreeSet<FileId> = m.disk.lost_files().iter().map(|l| l.0).collect();
    let raised: BTreeSet<Raised> = m
        .health()
        .reasons
        .iter()
        .filter_map(|r| match r {
            ModelReason::DataLost(a, z) => Some(Raised::DataLost(*a, *z)),
            ModelReason::StorageSuspect(n) => Some(Raised::StorageSuspect(*n)),
            ModelReason::Quarantined(f) => {
                (!lost.contains(f)).then(|| Raised::Damaged(twin.role_of(*f)))
            }
            r => panic!("no rule for {r:?}"),
        })
        .filter(|r| !closed.contains(r))
        .collect();
    let level = if raised.is_empty() {
        Level::Ok
    } else {
        Level::Degraded
    };
    (losses, level, raised)
}

/// Whether the model's finding `id` no longer stands: a later finding of its file took its place, or the file is
/// neither quarantined nor recorded lost by this finding.
fn repaired(twin: &Twin, id: Corruption) -> bool {
    let Corruption::File(f, Some(epoch)) = id else {
        return false;
    };
    let m = &twin.model;
    let later = |c: &kvik_model::engine::CorruptionReport| matches!(c.id, Corruption::File(g, Some(e)) if g == f && e > epoch);
    let stands = m.disk.quarantined.contains(&f) && !m.corruptions().iter().any(later);
    let lost = m.disk.lost_files();
    !stands && !lost.iter().any(|(g, _, e)| *g == f && *e == epoch)
}

fn seen_loss(l: &LossReport, twin: &Twin) -> SeenLoss {
    let of = |p: Position| twin.of(p);
    let state = |s| match s {
        LossState::Found => ModelState::Found,
        LossState::Copying => ModelState::Copying,
        LossState::AwaitingResend { until } => ModelState::AwaitingResend { until: until.0 },
        LossState::AwaitingOperator => ModelState::AwaitingOperator,
        LossState::Closed(c) => ModelState::Closed(match c {
            Closed::Restored { positions } => ModelOutcome::Restored(positions),
            Closed::ResendEnded => ModelOutcome::ResendEnded,
            Closed::Operator => ModelOutcome::Operator,
        }),
    };
    SeenLoss {
        identity: of(l.identity),
        range: (l.first.map(of), l.last.map(of)),
        kind: format!("{:?}", l.kind),
        cause: format!("{:?}", l.cause),
        recorded: l.recorded,
        acknowledged: l.acknowledged,
        absorbed: l.absorbed.iter().copied().map(of).collect(),
        state: l.state.map(state),
    }
}

fn seen_model_loss(l: &Loss) -> SeenLoss {
    SeenLoss {
        identity: l.identity,
        range: (l.first, l.last),
        kind: format!("{:?}", l.kind),
        cause: format!("{:?}", l.cause),
        recorded: l.recorded,
        acknowledged: l.acknowledged,
        absorbed: l.absorbed.clone(),
        state: l.state,
    }
}
