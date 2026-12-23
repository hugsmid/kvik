//! A gate over a loss recorded below its checkpoint (spec §6 Gates, Resume; §4 Resync; `format.md` A.15 `lost`).

mod common;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::block_on;
use common::world::{World, gauge, ready};
use kvik::{
    Aggregate, ConditionsConfig, Consumer, Delivery, DeliveryKind, Gate, GateState, Input, Level,
    LossKind, Reading, ReplayMax, Select, SeriesId, Start, Store, Value,
};

const LOST: f64 = 1_234.5;
/// The value of a second fact to be lost.
const SECOND: f64 = 2_345.25;

type Gates = Vec<(&'static str, fn(SeriesId) -> Gate)>;

fn value_gate(id: SeriesId) -> Gate {
    Gate::levels(Input::value(id), [Level::above(70.0)])
}

fn window_gate(id: SeriesId) -> Gate {
    Gate::levels(
        Input::window(id, Duration::from_secs(3_600), Aggregate::Max).min_coverage(0),
        [Level::above(70.0)],
    )
}

/// Stale from 5 s after the last arrival.
fn staleness_gate(id: SeriesId) -> Gate {
    value_gate(id).stale_after(Duration::from_secs(5))
}

/// Two levels, the lower with a clear level and a hold, and a staleness no history reaches.
fn combined_gate(id: SeriesId) -> Gate {
    Gate::levels(
        Input::value(id),
        [
            Level::above(70.0)
                .clear(65.0)
                .hold_up(Duration::from_secs(1)),
            Level::above(1_000.0),
        ],
    )
    .stale_after(Duration::from_secs(600))
}

fn every_gate() -> Gates {
    vec![
        ("combined", combined_gate),
        ("staleness", staleness_gate),
        ("value", value_gate),
        ("window", window_gate),
    ]
}

fn hold_gate(id: SeriesId) -> Gate {
    let level = Level::above(70.0).hold_up(Duration::from_secs(3_600));
    Gate::levels(Input::value(id), [level])
}

/// What stops the store between two starts.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Stop {
    /// The process is killed.
    Kill,
    /// The machine starts again with everything written kept.
    Reboot,
    /// Only what was synced is kept.
    Power,
}

const STOPS: [Stop; 3] = [Stop::Kill, Stop::Reboot, Stop::Power];

struct Rig {
    w: World,
    s: Option<Store>,
    c: Option<Consumer>,
    id: SeriesId,
    other: SeriesId,
}

fn take(s: &Store) -> Consumer {
    block_on(s.consumer("c", Start::Now, Select::None)).unwrap()
}

/// A delivery as text: a transition, a resync with its cause, `forget_above` and each gate's level or state with
/// whether `set_by` is given, or a fact's value.
fn text(d: &Delivery) -> String {
    let state = |s: &GateState| match s {
        GateState::Level(n) => n.to_string(),
        s => format!("{s:?}"),
    };
    match &d.kind {
        DeliveryKind::Transition(t) => format!(
            "{}->{}",
            t.from.as_ref().map_or("-".into(), state),
            t.to.as_ref().map_or("-".into(), state)
        ),
        DeliveryKind::Resync(r) => {
            let forget = r
                .forget_above
                .map_or(String::new(), |p| format!(" forget {}", p.sequence));
            let gates: Vec<String> = r
                .gates
                .iter()
                .map(|g| {
                    let set = if g.set_by.is_some() { "+" } else { "" };
                    format!("{}{set}", state(&g.state))
                })
                .collect();
            format!("{:?}{forget} [{}]", r.cause, gates.join(" "))
        }
        DeliveryKind::Fact(f) => format!("fact {:?}", f.value),
        k => format!("{k:?}"),
    }
}

fn texts(ds: &[Delivery]) -> Vec<String> {
    ds.iter().map(text).collect()
}

impl Rig {
    /// A consumer of `gates` on one series, whose start and first fact (50) are confirmed.
    fn new(name: &str, gates: &Gates, conditions: Option<ConditionsConfig>) -> Rig {
        let mut w = World::quiet(name);
        w.conditions = conditions;
        let s = w.open();
        let id = block_on(s.define_series(gauge("hall/air/humidity"))).unwrap();
        let other = block_on(s.define_series(gauge("hall/air/other"))).unwrap();
        let c = take(&s);
        for (n, g) in gates {
            block_on(c.watch(n, g(id))).unwrap();
        }
        let mut r = Rig {
            w,
            s: Some(s),
            c: Some(c),
            id,
            other,
        };
        r.emit(id, 50.0);
        r.pass(2);
        r.confirm_ready();
        r
    }

    fn store(&self) -> &Store {
        self.s.as_ref().unwrap()
    }

    fn emit(&self, id: SeriesId, v: f64) {
        block_on(
            self.store()
                .emit(&[Reading::new(id, self.w.clock.wall(), Value::F64(v))]),
        )
        .unwrap();
    }

    fn pass(&self, secs: u64) {
        self.w.clock.advance(Duration::from_secs(secs));
        self.store().tick().unwrap();
    }

    fn ready(&mut self) -> Vec<Delivery> {
        ready(self.c.as_mut().unwrap())
    }

    fn confirm(&mut self, d: &Delivery) {
        block_on(self.c.as_mut().unwrap().confirm(d.id)).unwrap();
    }

    /// Every delivery up to the end, confirmed as each resync is reached.
    fn confirm_ready(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        loop {
            let ds = self.ready();
            let Some(last) = ds.last() else { return out };
            out.extend(texts(&ds));
            self.confirm(last);
        }
    }

    /// The fact to be lost, and what it moves; confirmed if `confirmed`, which writes a checkpoint above it.
    fn lost_fact(&mut self, confirmed: bool) -> Vec<String> {
        self.emit(self.id, LOST);
        self.pass(2);
        if confirmed {
            return self.confirm_ready();
        }
        texts(&self.ready())
    }

    /// Two facts of a series nothing reads.
    fn quiet_facts(&mut self) {
        for v in [7.0, 8.0] {
            self.w.clock.advance(Duration::from_secs(1));
            self.emit(self.other, v);
        }
        self.store().tick().unwrap();
        assert_eq!(texts(&self.ready()), Vec::<String>::new());
    }

    fn stop(&mut self, how: Stop) {
        let (s, c) = (self.s.take().unwrap(), self.c.take());
        self.w.crash(s, c.into_iter().collect(), how == Stop::Power);
        if how == Stop::Reboot {
            self.w.boot.set(Some([0xB0; 16]));
        }
    }

    fn damage(&self) {
        self.damage_value(LOST);
    }

    /// Turns over a bit of `v` in every segment that holds it.
    fn damage_value(&self, v: f64) {
        let bytes = v.to_le_bytes();
        let segment = |p: &PathBuf| p.extension().is_some_and(|e| e == "open" || e == "kvl");
        let mut hit = 0;
        for p in self.w.fs.paths().into_iter().filter(segment) {
            let b = self.w.fs.read(&p).unwrap();
            if let Some(at) = b.windows(8).position(|x| x == bytes) {
                self.w.fs.poke(&p, at, &[b[at] ^ 0xFF]);
                hit += 1;
            }
        }
        assert!(hit > 0);
    }

    fn open(&mut self) {
        self.s = Some(self.w.open());
    }

    fn take(&mut self) {
        self.c = Some(take(self.store()));
    }

    /// Opens over the damage, which the start records, and takes the consumer.
    fn start(&mut self) {
        self.open();
        let recorded = self
            .store()
            .losses()
            .iter()
            .any(|l| l.kind == LossKind::DataLost && l.recorded);
        assert!(recorded);
        self.take();
    }

    /// Seals the log so far under a series directory, over two kills: the store is open from a start
    /// seeded above it, the consumer not taken.
    fn seal_under_a_directory(&mut self) {
        self.stop(Stop::Kill);
        let mut config = self.w.config();
        config.log.seal_interval = Duration::from_millis(300);
        self.s = Some(block_on(Store::open(config)).unwrap());
        let deadline = Instant::now() + Duration::from_secs(60);
        let covered = |w: &World| {
            kvik_log::directory::list(&*w.fs, Path::new(&w.dir))
                .unwrap()
                .iter()
                .any(|d| d.0 == kvik_log::directory::Family::Series)
        };
        while !covered(&self.w) {
            assert!(Instant::now() < deadline, "no series directory");
            self.emit(self.other, 1.0);
            std::thread::sleep(Duration::from_millis(20));
        }
        self.stop(Stop::Kill);
        self.open();
        assert!(self.seeded());
    }

    fn seeded(&self) -> bool {
        self.store().stats().ingest.start_seeded
    }

    fn reseeded(&self) -> u64 {
        self.store().stats().delivery.gates_reseeded
    }

    /// The position before the lost fact.
    fn before_lost(&self) -> u64 {
        let l = self.store().losses();
        let l = l.iter().find(|l| l.kind == LossKind::DataLost).unwrap();
        l.first.unwrap().sequence - 1
    }

    fn file_checkpoint(&self) -> kvik_log::cursor::Checkpoint {
        self.cursor_file().1.checkpoint.unwrap()
    }

    fn cursor_file(&self) -> (PathBuf, kvik_log::cursor::CursorFile) {
        let path = self
            .w
            .path_with(Path::new("cursors").join("c.cur"))
            .unwrap();
        let bytes = self.w.fs.read(&path).unwrap();
        let store = kvik_log::header::FileHeader::decode(&bytes)
            .unwrap()
            .store_id;
        let file = kvik_log::cursor::decode(&bytes, &store).unwrap();
        (path, file)
    }

    /// Writes the cursor file's state again with `lost` as its checkpoint's count.
    fn write_count(&self, lost: u32) {
        let (path, file) = self.cursor_file();
        let bytes = self.w.fs.read(&path).unwrap();
        let header = kvik_log::header::FileHeader::decode(&bytes).unwrap();
        let checkpoint = kvik_log::cursor::Checkpoint {
            lost,
            ..file.checkpoint.unwrap()
        };
        let record = kvik_log::cursor::Record {
            state: &file.state,
            checkpoint: Some(&checkpoint),
            fresh: true,
        };
        let dir = path.parent().unwrap().parent().unwrap();
        let end = Some(file.end);
        kvik_log::cursor::append_record(&*self.w.fs, dir, header.store_id, 0, 0, record, end)
            .unwrap();
    }
}

fn conditions(interval: u64, facts: u64) -> Option<ConditionsConfig> {
    Some(
        ConditionsConfig::default()
            .replay_max(ReplayMax::new(Duration::from_secs(24 * 3_600), facts))
            .checkpoint_interval(Duration::from_secs(interval)),
    )
}

/// Three starts over a loss below the checkpoint: the first tells of it once, `states` as the gates stand on what is
/// left; the others send the plain resync that ends a resume.
fn three_starts(name: &str, gates: &Gates, moved: &[&str], states: &str, stop: Stop) {
    let mut r = Rig::new(&format!("gates-lost-{name}-{stop:?}"), gates, None);
    assert_eq!(r.lost_fact(true), moved);
    r.quiet_facts();
    r.stop(stop);
    r.damage();
    r.start();
    let before = r.before_lost();
    let got = r.confirm_ready();
    let mut told = vec![
        format!("ResetPoint forget {before} [{states}]"),
        format!("Resume [{states}]"),
    ];
    if stop != Stop::Kill {
        // A start in another boot writes a recovery entry, a reset point at the head: one delivery with the loss's.
        told = vec![format!("Resume forget {before} [{states}]")];
    }
    assert_eq!(got, told, "{stop:?}");
    assert_eq!(r.reseeded(), 1, "{stop:?}");
    for _ in 0..2 {
        r.stop(Stop::Kill);
        r.start();
        let got = r.confirm_ready();
        assert_eq!(got, [format!("Resume [{states}]")], "{stop:?}");
        assert_eq!(r.reseeded(), 0, "{stop:?}");
    }
}

#[test]
fn a_value_gate_whose_checkpoint_is_above_a_loss_recorded_later_reseeds_from_what_is_left() {
    for stop in STOPS {
        three_starts("value", &vec![("g", value_gate)], &["0->1"], "0", stop);
    }
}

#[test]
fn a_window_gate_whose_checkpoint_is_above_a_loss_recorded_later_reseeds_from_what_is_left() {
    for stop in STOPS {
        three_starts("window", &vec![("g", window_gate)], &["0->1"], "0", stop);
    }
}

/// The lost fact is the last arrival: what is left arrived 6 s before the stop.
#[test]
fn a_staleness_gate_whose_last_arrival_is_lost_below_its_checkpoint_is_stale() {
    for stop in STOPS {
        three_starts(
            "staleness",
            &vec![("g", staleness_gate)],
            &["0->1"],
            "Stale",
            stop,
        );
    }
}

#[test]
fn a_gate_with_levels_a_hold_and_staleness_reseeds_from_what_is_left() {
    for stop in STOPS {
        three_starts(
            "combined",
            &vec![("g", combined_gate)],
            &["0->2"],
            "0",
            stop,
        );
    }
}

#[test]
fn a_consumer_of_every_kind_of_gate_is_told_once_of_a_loss_below_its_checkpoint() {
    for stop in STOPS {
        three_starts("every", &every_gate(), &EVERY_MOVED, EVERY_LEFT, stop);
    }
}

const EVERY_MOVED: [&str; 4] = ["0->1", "0->1", "0->2", "0->1"];
const EVERY_LEFT: &str = "0 Stale 0 0";

#[test]
fn a_start_seeded_below_the_loss_it_records_tells_of_it_once() {
    let mut r = Rig::new("gates-lost-seeded-below", &every_gate(), None);
    r.seal_under_a_directory();
    r.take();
    r.confirm_ready();
    assert_eq!(r.lost_fact(true), EVERY_MOVED);
    r.quiet_facts();
    r.stop(Stop::Kill);
    r.damage();
    r.start();
    assert!(r.seeded());
    let told = format!("ResetPoint forget {} [{EVERY_LEFT}]", r.before_lost());
    assert_eq!(r.confirm_ready(), [told, format!("Resume [{EVERY_LEFT}]")]);
    for _ in 0..2 {
        r.stop(Stop::Kill);
        r.start();
        assert!(r.seeded());
        assert_eq!(r.confirm_ready(), [format!("Resume [{EVERY_LEFT}]")]);
        assert_eq!(r.reseeded(), 0);
    }
}

/// The loss is recorded by a start that does not take the consumer, then lies below the seed.
#[test]
fn a_loss_recorded_below_the_seed_is_told_of_at_the_consumers_next_take_once() {
    let mut r = Rig::new("gates-lost-seeded-above", &every_gate(), None);
    assert_eq!(r.lost_fact(true), EVERY_MOVED);
    r.quiet_facts();
    r.stop(Stop::Kill);
    r.damage();
    r.open();
    r.seal_under_a_directory();
    r.take();
    let told = format!("ResetPoint forget {} [{EVERY_LEFT}]", r.before_lost());
    assert_eq!(r.confirm_ready(), [told, format!("Resume [{EVERY_LEFT}]")]);
    r.stop(Stop::Kill);
    r.start();
    assert!(r.seeded());
    assert_eq!(r.confirm_ready(), [format!("Resume [{EVERY_LEFT}]")]);
    assert_eq!(r.reseeded(), 0);
}

/// The transition of the lost fact is unconfirmed, so the checkpoint is before it.
#[test]
fn a_loss_after_the_checkpoint_is_replayed_up_to_and_reseeded_at() {
    for (name, gate) in [
        ("value", value_gate as fn(SeriesId) -> Gate),
        ("window", window_gate),
    ] {
        let mut r = Rig::new(
            &format!("gates-lost-after-{name}"),
            &vec![("g", gate)],
            None,
        );
        assert_eq!(r.lost_fact(false), ["0->1"]);
        r.quiet_facts();
        r.stop(Stop::Kill);
        r.damage();
        r.start();
        let told = format!("ResetPoint forget {} [0]", r.before_lost());
        assert_eq!(r.confirm_ready(), [told.as_str(), "Resume [0]"], "{name}");
        assert_eq!(r.reseeded(), 1, "{name}");
        for _ in 0..2 {
            r.stop(Stop::Kill);
            r.start();
            assert_eq!(r.confirm_ready(), ["Resume [0]"], "{name}");
            assert_eq!(r.reseeded(), 0, "{name}");
        }
    }
}

/// A store with a confirmed transition on the lost fact, stopped and damaged.
fn below(name: &str, conditions: Option<ConditionsConfig>, quiet: bool) -> Rig {
    let mut r = Rig::new(name, &vec![("g", value_gate)], conditions);
    assert_eq!(r.lost_fact(true), ["0->1"]);
    if quiet {
        r.quiet_facts();
    }
    r.stop(Stop::Kill);
    r.damage();
    r
}

/// Invariant 25: the consumer would forget facts it had just been given if they came first.
#[test]
fn a_reset_point_for_a_loss_below_the_checkpoint_comes_before_the_facts_after_the_cursor() {
    let mut r = Rig::new("gates-lost-facts-after", &vec![("g", value_gate)], None);
    block_on(
        r.c.as_ref()
            .unwrap()
            .route(kvik::Funnel::facts(Select::Ids(vec![r.other]))),
    )
    .unwrap();
    assert_eq!(r.lost_fact(true), ["0->1"]);
    for v in [7.0, 8.0] {
        r.w.clock.advance(Duration::from_secs(1));
        r.emit(r.other, v);
    }
    assert_eq!(texts(&r.ready()).len(), 2);
    r.stop(Stop::Kill);
    r.damage();
    r.start();
    let first = r.ready();
    let told = format!("ResetPoint forget {} [0]", r.before_lost());
    assert_eq!(
        texts(&first),
        [told],
        "nothing further until it is confirmed"
    );
    r.confirm(&first[0]);
    let rest = r.confirm_ready();
    assert_eq!(rest, ["fact F64(7.0)", "fact F64(8.0)", "Resume [0]"]);
}

#[test]
fn an_unconfirmed_reset_point_for_a_loss_below_the_checkpoint_comes_again() {
    let mut r = below("gates-lost-again", conditions(10, 1_000), true);
    r.start();
    let told = format!("ResetPoint forget {} [0]", r.before_lost());
    let told = [told.as_str()];
    assert_eq!(texts(&r.ready()), told);
    // At a second take in the run.
    r.c = None;
    r.take();
    assert_eq!(texts(&r.ready()), told);
    // After a crash that follows timed checkpoints.
    for _ in 0..3 {
        r.emit(r.other, 9.0);
        r.pass(11);
    }
    assert_eq!(r.file_checkpoint().lost, 0);
    r.stop(Stop::Kill);
    r.start();
    assert_eq!(texts(&r.ready()), told);
    // After a clean shutdown.
    r.c = None;
    block_on(r.s.take().unwrap().shutdown()).unwrap();
    r.start();
    assert_eq!(r.confirm_ready(), [told[0], "Resume [0]"]);
    assert_eq!(r.file_checkpoint().lost, 1);
    r.stop(Stop::Kill);
    r.start();
    assert_eq!(r.confirm_ready(), ["Resume [0]"]);
}

/// The cursor and the checkpoint are at the head: the checkpoint is written again though its frontier is the same.
#[test]
fn a_store_with_nothing_new_since_the_checkpoint_is_told_of_a_loss_once() {
    let mut r = Rig::new("gates-lost-nothing-new", &vec![("g", value_gate)], None);
    let other = kvik::Funnel::facts(Select::Ids(vec![r.other]));
    block_on(r.c.as_ref().unwrap().route(other)).unwrap();
    assert_eq!(r.lost_fact(true), ["0->1"]);
    r.emit(r.other, 7.0);
    assert_eq!(r.confirm_ready(), ["fact F64(7.0)"]);
    r.c = None;
    block_on(r.s.take().unwrap().shutdown()).unwrap();
    let at = r.cursor_file().1;
    let through = r.file_checkpoint().through;
    assert_eq!(at.state.position, through);
    r.damage();
    r.start();
    let told = format!("Resume forget {} [0]", r.before_lost());
    assert_eq!(r.confirm_ready(), [told]);
    assert_eq!(r.reseeded(), 1);
    assert_eq!(r.file_checkpoint().through, through);
    for _ in 0..2 {
        r.stop(Stop::Kill);
        r.start();
        assert_eq!(r.confirm_ready(), ["Resume [0]"]);
        assert_eq!(r.reseeded(), 0);
    }
}

/// The lost fact is the last of the log: the head is below the cursor and the checkpoint.
#[test]
fn a_loss_at_the_end_of_the_log_below_the_checkpoint_is_told_of_once() {
    let mut r = below("gates-lost-at-the-end", None, false);
    r.start();
    let told = format!("Resume forget {} [0]", r.before_lost());
    assert_eq!(r.confirm_ready(), [told]);
    assert_eq!(r.reseeded(), 1);
    for _ in 0..2 {
        r.stop(Stop::Kill);
        r.start();
        assert_eq!(r.confirm_ready(), ["Resume [0]"]);
        assert_eq!(r.reseeded(), 0);
    }
}

#[test]
fn a_resume_beyond_the_replay_bound_still_tells_of_a_loss_below_its_checkpoint() {
    let mut r = below("gates-lost-bound", conditions(3_600, 1), true);
    r.start();
    let told = format!("ResetPoint forget {} [0]", r.before_lost());
    assert_eq!(r.confirm_ready(), [told.as_str(), "Resume [0]"]);
    let d = r.store().stats().delivery;
    assert_eq!((d.gates_reseeded, d.transitions_not_replayed), (1, 0));
}

/// Q-13656: the state may stand on the lost fact or not; a file from before the count cannot say.
#[test]
fn a_checkpoint_from_before_the_count_reseeds_once() {
    let mut r = below("gates-lost-old-file", None, true);
    r.start();
    r.confirm_ready();
    r.stop(Stop::Kill);
    assert_eq!(r.file_checkpoint().lost, 1);
    r.write_count(0);
    r.start();
    let told = format!("Resume forget {} [0]", r.before_lost());
    assert_eq!(r.confirm_ready(), [told]);
    assert_eq!(r.reseeded(), 1);
    r.stop(Stop::Kill);
    r.start();
    assert_eq!(r.confirm_ready(), ["Resume [0]"]);
    assert_eq!(r.reseeded(), 0);
}

/// The counts are compared for equality; with no loss recorded there is nothing to forget.
#[test]
fn a_checkpoint_that_counts_a_loss_no_longer_recorded_reseeds_once_with_no_reset_point() {
    let mut r = Rig::new("gates-lost-fewer", &vec![("g", value_gate)], None);
    assert_eq!(r.lost_fact(true), ["0->1"]);
    r.stop(Stop::Kill);
    r.write_count(1);
    for reseeded in [1, 0] {
        r.open();
        r.take();
        let got = r.confirm_ready();
        assert_eq!(got, ["Resume [1]"]);
        assert_eq!(r.reseeded(), reseeded);
        r.w.clock.advance(Duration::from_secs(2));
        r.store().tick().unwrap();
        r.stop(Stop::Kill);
    }
}

/// A consumer whose gates were all unwatched holds no state the loss could have given: nothing is sent for it.
#[test]
fn a_consumer_with_no_gate_in_force_is_not_told_of_a_loss_below_its_checkpoint() {
    let mut r = Rig::new("gates-lost-unwatched", &vec![("g", value_gate)], None);
    assert_eq!(r.lost_fact(true), ["0->1"]);
    block_on(r.c.as_ref().unwrap().unwatch("g")).unwrap();
    r.confirm_ready();
    r.stop(Stop::Kill);
    r.damage();
    r.start();
    let got = r.confirm_ready();
    assert!(got.iter().all(|t| !t.contains("forget")), "{got:?}");
}

/// The hold the lost fact began is in the checkpoint, above the cursor: the catch-up meets the loss (Q-13654).
#[test]
fn a_loss_above_the_cursor_and_below_the_checkpoint_ends_the_hold_it_began() {
    for confirmed in [true, false] {
        let name = format!("gates-lost-hold-{confirmed}");
        let mut r = Rig::new(&name, &vec![("g", hold_gate)], conditions(10, 1_000_000));
        assert_eq!(r.lost_fact(false), Vec::<String>::new());
        for _ in 0..3 {
            r.emit(r.other, 9.0);
            r.pass(11);
        }
        let cursor = r.cursor_file().1.state.position.sequence;
        let through = r.file_checkpoint().through.sequence;
        r.stop(Stop::Kill);
        r.damage();
        r.start();
        let before = r.before_lost();
        assert!(cursor <= before && before < through);
        let told = [
            format!("ResetPoint forget {before} [0]"),
            "Resume [0]".into(),
        ];
        if !confirmed {
            assert_eq!(texts(&r.ready()), told[..1]);
            r.stop(Stop::Kill);
            r.start();
        }
        assert_eq!(r.confirm_ready(), told);
        r.emit(r.other, 9.0);
        r.pass(4_000);
        assert_eq!(r.confirm_ready(), Vec::<String>::new());
        for _ in 0..2 {
            r.stop(Stop::Kill);
            r.start();
            assert_eq!(r.confirm_ready(), ["Resume [0]"]);
            assert_eq!(r.reseeded(), 0);
        }
    }
}

/// Q-13654: the count does not say which loss is new, so the consumer forgets above the first.
#[test]
fn a_second_loss_below_a_checkpoint_that_counts_one_is_told_of_once() {
    let mut r = below("gates-lost-second", None, true);
    r.start();
    let told = [
        format!("ResetPoint forget {} [0]", r.before_lost()),
        "Resume [0]".into(),
    ];
    assert_eq!(r.confirm_ready(), told);
    r.emit(r.id, SECOND);
    r.pass(2);
    assert_eq!(r.confirm_ready(), ["0->1"]);
    r.quiet_facts();
    assert_eq!(r.file_checkpoint().lost, 1);
    r.stop(Stop::Kill);
    r.damage_value(SECOND);
    r.start();
    assert_eq!(r.confirm_ready(), told);
    assert_eq!((r.reseeded(), r.file_checkpoint().lost), (1, 2));
    for _ in 0..2 {
        r.stop(Stop::Kill);
        r.start();
        assert_eq!(r.confirm_ready(), ["Resume [0]"]);
        assert_eq!(r.reseeded(), 0);
    }
}

/// A transition judged before the reset point for the first loss is confirmed holds the checkpoint before the second,
/// which ended the log at the start.
#[test]
fn a_checkpoint_held_before_a_recorded_loss_does_not_count_it() {
    let mut r = Rig::new("gates-lost-held", &vec![("g", value_gate)], None);
    assert_eq!(r.lost_fact(true), ["0->1"]);
    r.quiet_facts();
    r.emit(r.id, SECOND);
    r.stop(Stop::Kill);
    r.damage();
    r.damage_value(SECOND);
    r.start();
    r.emit(r.id, 80.0);
    r.pass(2);
    let first = r.ready();
    let told = format!("ResetPoint forget {} [1+]", r.before_lost());
    assert_eq!(texts(&first), [told]);
    r.confirm(&first[0]);
    let c = r.file_checkpoint();
    let starts = r.store().losses();
    let starts: Vec<_> = starts.iter().map(|l| l.first.unwrap().sequence).collect();
    let [_, second] = starts[..] else {
        panic!("{starts:?}");
    };
    assert_eq!((c.through.sequence, c.lost), (second - 1, 1));
    r.stop(Stop::Kill);
    r.start();
    let told = format!("ResetPoint forget {} [1+]", second - 1);
    assert_eq!(r.confirm_ready(), [told.as_str(), "0->1", "Resume [1+]"]);
    assert_eq!(r.file_checkpoint().lost, 2);
}
