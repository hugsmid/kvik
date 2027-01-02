//! A gate replay after a start seeded over a released prefix gives the timer transitions under the ids they were first
//! delivered with (`spec.md` §6 Gates, Resume; Q-13406 to Q-13409).

use super::*;
use crate::config::{ConditionsConfig, ReplayMax};
use crate::consume::{DeliveryKind, ResyncPart, Select, Start};
use crate::durable::pause::{Hold, Point};
use crate::gate::{Gate, GateState, Input, Level, Transition};
use crate::series::ValueType;
use crate::store::{Consumer, Store};
use kvik_log::directory::cadence::SERIES_INTERVAL;
use kvik_log::entries::{Entry, Label, LabelOp};

mod lost;
mod model;

const WEEK: Duration = Duration::from_secs(7 * 86_400);

fn block_on<F: std::future::Future>(f: F) -> F::Output {
    let mut f = std::pin::pin!(f);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
        std::thread::yield_now();
    }
}

/// What a consumer was sent: each transition with whether it was flagged `replayed`, and the resyncs.
#[derive(Default)]
struct Sent {
    transitions: Vec<(Transition, bool)>,
    resyncs: Vec<ResyncPart>,
}

impl Sent {
    /// The transitions, every one of them flagged `replayed`.
    fn replayed(self) -> Vec<Transition> {
        self.transitions
            .into_iter()
            .map(|(t, replayed)| {
                assert!(replayed, "not flagged: {t:?}");
                t
            })
            .collect()
    }
}

/// A store with a text series `note` that moves no gate, a gauge, and the consumer `c`.
struct Bench {
    r: Rig,
    s: Store,
    w: Arc<Writer>,
    note: SeriesId,
    gauge: SeriesId,
    next: i64,
}

impl Bench {
    fn new(name: &str) -> Bench {
        Bench::sealing_after(name, SEAL)
    }

    fn sealing_after(name: &str, seal: Duration) -> Bench {
        super::super::super::super::LOG_ON_ENV_CLOCK.set(true);
        listing::LISTS.set(false);
        let mut r = rig(name, true);
        r.config.log.min_sync_interval = Duration::ZERO;
        r.config.log.seal_interval = seal;
        r.config.log.segment_size = 16 << 20;
        r.config = r
            .config
            .clone()
            .conditions(ConditionsConfig::default().replay_max(ReplayMax::new(WEEK, 1_000_000)));
        let s = block_on(Store::open(r.config.clone())).unwrap();
        let w = s.writer().unwrap().clone();
        let note = define(&w);
        let kind = Kind::Gauge {
            value: ValueType::F64,
        };
        let gauge = w.define(&SeriesSpec::new("a/b/level", kind, "%")).unwrap();
        Bench {
            r,
            s,
            w,
            note,
            gauge,
            next: 10_000,
        }
    }

    fn consumer(&self) -> Consumer {
        block_on(self.s.consumer("c", Start::Now, Select::None)).unwrap()
    }

    /// A gate with a hold of 120 s and one that is stale after 300 s.
    fn watch(&self, c: &Consumer) {
        let held = Level::above(70.0)
            .clear(65.0)
            .hold_up(Duration::from_secs(120));
        block_on(c.watch("held", Gate::levels(Input::value(self.gauge), [held]))).unwrap();
        let quiet = Gate::levels(Input::value(self.gauge), [Level::above(1_000.0)])
            .stale_after(Duration::from_secs(300));
        block_on(c.watch("quiet", quiet)).unwrap();
    }

    fn level(&self, v: f64) {
        let r = Reading::new(self.gauge, self.r.clock.wall(), Value::F64(v));
        wait(self.w.emit(&[r], Intent::Normal, true).unwrap());
    }

    /// A batch no gate reads, `secs` after the last.
    fn note_after(&mut self, secs: u64) {
        self.r.clock.advance(Duration::from_secs(secs));
        self.next += 1;
        emit(&self.w, self.note, self.next, "NOTE");
    }

    /// Seals `n` segments, each with a series directory over it.
    fn seal(&mut self, n: usize) {
        let sealed = |w: &Writer| w.log().as_ref().unwrap().stats().sealed_segments;
        for _ in 0..n {
            let before = sealed(&self.w);
            self.note_after(0);
            let last = self.w.stats().log.durable;
            // The directory covers what was read back, here also while the delivery thread is held.
            self.w.run_timers();
            self.note_after(SEAL.as_secs() + 1);
            until("a segment sealed", || {
                self.r.clock.advance(Duration::from_millis(100));
                sealed(&self.w) > before
            });
            // The directory of the seal before may have been written this late.
            self.r.clock.advance(SERIES_INTERVAL);
            until("a directory over it", || {
                self.r.clock.advance(Duration::from_millis(100));
                seed_through(&self.r) >= Some(last)
            });
        }
    }

    fn label_after(&self, secs: u64) {
        self.r.clock.advance(Duration::from_secs(secs));
        let label = Entry::Label(Label {
            id: self.note.0,
            from: None,
            items: vec![("k".into(), LabelOp::Set("v".into()))],
        });
        self.w.commit_given(label).unwrap();
    }

    fn drain(&self, c: &mut Consumer, confirm: bool) -> Sent {
        // Not a tick, which writes the cursor files due.
        self.w.run_timers();
        let mut sent = Sent::default();
        while let Some(d) = c.try_next().unwrap() {
            match d.kind {
                DeliveryKind::Transition(t) => sent.transitions.push((t, d.flags.replayed)),
                DeliveryKind::Resync(p) => sent.resyncs.push(p),
                _ => {}
            }
            if confirm {
                block_on(c.confirm(d.id)).unwrap();
            }
        }
        sent
    }

    /// What `c` is sent now, for the first time and left unconfirmed.
    fn first(&self, c: &mut Consumer) -> Vec<Transition> {
        let sent = self.drain(c, false);
        assert!(sent.transitions.iter().all(|(_, replayed)| !replayed));
        sent.transitions.into_iter().map(|(t, _)| t).collect()
    }

    /// Enough facts for a clean stop to leave a series directory through its last position (`format.md` A.18).
    fn bulk(&mut self) {
        let n = kvik_log::directory::cadence::SHUTDOWN_POSITIONS as i64 + 10;
        let rows: Vec<Reading> = (0..n)
            .map(|k| Reading::new(self.note, Timestamp(1_000_000 + k), Value::Text("N".into())))
            .collect();
        for part in rows.chunks(20_000) {
            wait(self.w.emit(part, Intent::Normal, true).unwrap());
        }
    }

    /// Batches with a hold and a staleness falling due between them; the last batch is a fact of the gauge.
    fn timers_between_batches(&mut self) {
        self.level(80.0);
        self.note_after(60);
        self.note_after(120);
        self.note_after(60);
        self.note_after(200);
        self.r.clock.advance(Duration::from_secs(5));
        self.level(50.0);
    }

    /// Stops the store, cleanly or not, removes the segments `gone` and starts it again.
    fn restart(self, gone: &[FileDescription], stop: Stop, whole: bool) -> Bench {
        let down = self.stop(stop);
        unlink(&down.r, gone);
        let b = down.start(whole);
        assert_eq!(b.w.stats().ingest.start_seeded, !whole);
        b
    }

    fn stop(self, stop: Stop) -> Down {
        let Bench {
            r,
            s,
            w,
            note,
            gauge,
            next,
        } = self;
        match stop {
            Stop::Clean => block_on(s.shutdown()).unwrap(),
            Stop::Kill(hold) => {
                r.fs.crash_after(0);
                w.hub.as_ref().unwrap().close();
                drop(hold);
            }
        }
        let hub = Arc::downgrade(w.hub.as_ref().unwrap());
        drop((w, s));
        until("the store's threads ended", || hub.upgrade().is_none());
        r.fs.restart();
        Down {
            r,
            note,
            gauge,
            next,
        }
    }
}

/// A [`Bench`] with its store stopped.
struct Down {
    r: Rig,
    note: SeriesId,
    gauge: SeriesId,
    next: i64,
}

impl Down {
    fn start(self, whole: bool) -> Bench {
        crate::durable::seed::WHOLE.set(whole);
        let s = block_on(Store::open(self.r.config.clone()));
        crate::durable::seed::WHOLE.set(false);
        let s = s.unwrap();
        let w = s.writer().unwrap().clone();
        Bench {
            r: self.r,
            s,
            w,
            note: self.note,
            gauge: self.gauge,
            next: self.next,
        }
    }
}

enum Stop {
    Clean,
    Kill(Option<Hold>),
}

/// Whether the seeded start finds a batch above its seed.
#[derive(Clone, Copy, PartialEq)]
enum Above {
    Nothing,
    Batches,
}

/// The last position a series directory covers.
fn seed_through(r: &Rig) -> Option<crate::types::Position> {
    use kvik_log::directory::{Family, read_latest, series::SeriesDirectory};
    let store_id = descriptor_id_of(r);
    let decode = |b: &[u8]| SeriesDirectory::decode(b, &store_id);
    let found = read_latest(&*r.config.env.fs, &r.dir, Family::Series, decode).ok()?;
    found.map(|(_, d)| crate::durable::index::pos(d.through))
}

/// Unconfirmed transitions as first delivered and as replayed after a restart, the lowest two segments released
/// below the checkpoint; `during` is what happens after it.
fn first_and_again(
    name: &str,
    above: Above,
    whole: bool,
    during: impl Fn(&mut Bench),
) -> (Vec<Transition>, Vec<Transition>) {
    let mut b = Bench::new(name);
    let mut c = b.consumer();
    b.watch(&c);
    b.drain(&mut c, true);
    b.seal(3);
    let gone = compact_and_release(&b.r, &b.w, 2, true);
    if above == Above::Nothing {
        b.bulk();
    }
    b.level(50.0);
    b.drain(&mut c, true);
    during(&mut b);
    let mut first = b.first(&mut c);
    let last = b.w.stats().log.durable;
    assert!(
        first.iter().any(|t| t.id.due.is_some() && t.id.at < last),
        "no timer before the last batch: {first:?}"
    );
    if above == Above::Batches {
        // The seed is the end of the segment sealed here.
        b.seal(1);
        b.note_after(1);
        first.extend(b.first(&mut c));
    }
    drop(c);
    let head = b.w.stats().log.durable;
    let b = b.restart(&gone, Stop::Clean, whole);
    let through = seed_through(&b.r).unwrap();
    match above {
        Above::Nothing => assert_eq!(through, head),
        Above::Batches => assert!(through >= last && through < head),
    }
    let mut c = b.consumer();
    let sent = b.drain(&mut c, false);
    assert_eq!(b.s.stats().delivery.gates_reseeded, 0);
    drop(c);
    block_on(b.s.shutdown()).unwrap();
    (first, sent.replayed())
}

#[test]
fn a_replay_over_a_seeded_start_gives_timer_transitions_under_their_first_ids_with_no_batch_above_the_seed()
 {
    let (first, again) = first_and_again(
        "gate-replay-none-above",
        Above::Nothing,
        false,
        Bench::timers_between_batches,
    );
    assert_eq!(again, first);
}

#[test]
fn a_replay_over_a_seeded_start_gives_timer_transitions_under_their_first_ids_with_a_batch_above_the_seed()
 {
    let (first, again) = first_and_again(
        "gate-replay-above",
        Above::Batches,
        false,
        Bench::timers_between_batches,
    );
    assert_eq!(again, first);
}

#[test]
fn a_replay_over_a_start_from_the_whole_kept_log_gives_timer_transitions_under_their_first_ids() {
    for (name, above) in [
        ("gate-replay-whole-none", Above::Nothing),
        ("gate-replay-whole", Above::Batches),
    ] {
        let (first, again) = first_and_again(name, above, true, Bench::timers_between_batches);
        assert_eq!(again, first, "{name}");
    }
}

/// Q-1582, Q-13408: a label change is no item of the replay, and still moves the frontier a timer's id names.
fn label_moves_the_frontier(name: &str, whole: bool) {
    let (first, again) = first_and_again(name, Above::Batches, whole, |b| {
        // Unconfirmed, so the checkpoint is before the label.
        b.level(80.0);
        b.note_after(130);
        b.level(50.0);
        b.level(80.0);
        b.label_after(60);
        b.note_after(120);
        b.note_after(1);
    });
    assert_eq!(again, first);
}

#[test]
fn a_timer_after_a_label_change_is_replayed_under_its_first_id_over_a_seeded_start() {
    label_moves_the_frontier("gate-replay-label-seeded", false);
}

#[test]
fn a_timer_after_a_label_change_is_replayed_under_its_first_id_over_the_whole_kept_log() {
    label_moves_the_frontier("gate-replay-label-whole", true);
}

fn behind(b: &Bench) -> Consumer {
    block_on(b.s.consumer("behind", Start::Now, Select::None)).unwrap()
}

/// A store started again with a gate's checkpoint in `c`'s cursor file, `during` after it, and `c` not taken in this
/// run. The records since before the checkpoint are held for another consumer, which confirmed none of them.
fn with_records_held(name: &str, mut during: impl FnMut(&mut Bench, &mut Consumer)) -> Bench {
    let mut b = Bench::new(name);
    let other = behind(&b);
    let notes = crate::consume::Funnel::facts(Select::Ids(vec![b.note]));
    block_on(other.route(notes)).unwrap();
    let mut c = b.consumer();
    b.watch(&c);
    b.level(50.0);
    b.drain(&mut c, true);
    during(&mut b, &mut c);
    drop((c, other));
    let b = b.restart(&[], Stop::Clean, true);
    b.drain(&mut behind(&b), false);
    b
}

/// Holds that fall due after a label change.
fn label_then_timer(b: &mut Bench) {
    b.level(80.0);
    b.label_after(60);
    b.note_after(120);
    b.level(50.0);
    b.label_after(1);
    b.note_after(1);
}

/// Slow reads of the log other than those of the history a gate is judged on.
fn reads(b: &Bench) -> u64 {
    let judging = b.w.hub().unwrap().run(|d, _| d.gate_reads());
    b.s.stats().delivery.slow_path - judging
}

#[test]
fn a_gate_replay_with_another_consumers_records_held_reads_no_log() {
    let mut first = Vec::new();
    let b = with_records_held("gate-replay-held", |b, c| {
        label_then_timer(b);
        first = b.first(c);
    });
    assert!(first.iter().any(|t| t.id.due.is_some()), "{first:?}");
    let before = reads(&b);
    let mut c = b.consumer();
    let sent = b.drain(&mut c, false);
    assert_eq!(reads(&b), before);
    assert_eq!(sent.replayed(), first);
    drop(c);
    block_on(b.s.shutdown()).unwrap();
}

/// Q-1582 over batches taken in this run: the held records alone tell where each ended, as the live judging had it.
#[test]
fn a_batch_ending_in_a_label_change_moves_a_replays_frontier_without_the_index() {
    let hold = |b: &mut Bench| {
        b.level(80.0);
        b.label_after(60);
        b.note_after(120);
    };
    let mut b = with_records_held("gate-replay-label-live", |_, _| {});
    let mut c = b.consumer();
    b.drain(&mut c, true);
    hold(&mut b);
    let live = b.drain(&mut c, false).transitions;
    let [(live, false)] = &live[..] else {
        panic!("{live:?}");
    };
    assert!(live.id.due.is_some(), "{live:?}");
    drop(c);
    block_on(b.s.shutdown()).unwrap();

    let mut b = with_records_held("gate-replay-label-held", |_, _| {});
    hold(&mut b);
    let before = reads(&b);
    let mut c = b.consumer();
    let sent = b.drain(&mut c, false);
    assert_eq!(reads(&b), before);
    // The resync that ends the resume names what set each state.
    let gates = &sent.resyncs[0].gates;
    let set_by: Vec<_> = gates.iter().map(|g| (g.condition, g.set_by)).collect();
    assert!(
        set_by.contains(&(live.id.condition, Some(live.id))),
        "{set_by:?} {live:?}"
    );
    drop(c);
    block_on(b.s.shutdown()).unwrap();
}

/// Q-13409: with no checkpoint in the cursor file, the replay starts just before the first watch after the cursor,
/// and its bound counts the facts from there.
#[test]
fn a_gate_watched_after_the_last_cursor_write_replays_after_a_kill_over_a_seeded_start() {
    let mut b = Bench::new("gate-replay-no-checkpoint");
    let mut c = b.consumer();
    b.seal(3);
    let gone = compact_and_release(&b.r, &b.w, 2, true);
    block_on(c.route(crate::consume::Funnel::facts(Select::Ids(vec![b.gauge])))).unwrap();
    b.level(20.0);
    b.drain(&mut c, true);
    // The thread that writes the cursor files due.
    let hold = Hold::new(&b.r.dir, Point::DeliverThread);
    b.level(50.0);
    let before_the_watch: Vec<Reading> = (0..1_000)
        .map(|k| Reading::new(b.note, Timestamp(k), Value::Text("N".into())))
        .collect();
    wait(b.w.emit(&before_the_watch, Intent::Normal, true).unwrap());
    b.watch(&c);
    b.timers_between_batches();
    b.seal(1);
    b.note_after(1);
    let first = b.first(&mut c);
    assert_eq!(first[0].from, None, "{first:?}");
    assert!(first.iter().any(|t| t.id.due.is_some()), "{first:?}");
    drop(c);
    let store_id = b.w.store_id;
    let mut down = b.stop(Stop::Kill(Some(hold)));
    unlink(&down.r, &gone);
    let bound = ConditionsConfig::default().replay_max(ReplayMax::new(WEEK, 500));
    down.r.config = down.r.config.clone().conditions(bound);
    let b = down.start(false);
    assert!(b.w.stats().ingest.start_seeded);
    let saved = kvik_log::cursor::read_all_cursors(&*b.r.config.env.fs, &b.r.dir, &store_id)
        .unwrap()
        .remove(0)
        .1
        .unwrap();
    assert!(saved.checkpoint.is_none() && saved.state.gate.is_none());
    assert!(seed_through(&b.r) >= first.last().map(|t| t.id.at));
    let mut c = b.consumer();
    let sent = b.drain(&mut c, false);
    assert_eq!(b.s.stats().delivery.transitions_not_replayed, 0);
    assert_eq!(sent.replayed(), first);
    drop(c);
    block_on(b.s.shutdown()).unwrap();
}

/// A store started from the `whole` kept log or over a seed through its last position, the consumer's checkpoint and
/// unconfirmed transition in a released segment. The gauge has been above the held gate's level for longer than its
/// hold.
fn checkpoint_released(name: &str, whole: bool) -> Bench {
    let mut b = Bench::new(name);
    let mut c = b.consumer();
    b.watch(&c);
    b.level(50.0);
    b.drain(&mut c, true);
    b.level(80.0);
    b.note_after(130);
    let first = b.first(&mut c);
    assert!(first.iter().any(|t| t.id.due.is_some()), "{first:?}");
    drop(c);
    b.seal(3);
    let gone = compact_and_release(&b.r, &b.w, 2, true);
    if !whole {
        b.bulk();
    }
    b.level(80.0);
    b.note_after(130);
    let head = b.w.stats().log.durable;
    let b = b.restart(&gone, Stop::Clean, whole);
    assert!(whole || seed_through(&b.r) == Some(head));
    b
}

/// The gates' states in the only thing a consumer was sent, a resync, with none set by an id.
fn resync_alone(sent: Sent) -> Vec<GateState> {
    assert_eq!(sent.transitions, []);
    assert_eq!(sent.resyncs.len(), 1, "{:?}", sent.resyncs);
    let gates = &sent.resyncs[0].gates;
    assert!(gates.iter().all(|g| g.set_by.is_none()), "{gates:?}");
    gates.iter().map(|g| g.state.clone()).collect()
}

/// Q-13407.
#[test]
fn a_checkpoint_in_a_released_segment_replays_nothing_and_is_counted() {
    for (name, whole) in [
        ("gate-replay-checkpoint-released", false),
        ("gate-replay-checkpoint-released-whole", true),
    ] {
        let b = checkpoint_released(name, whole);
        let mut c = b.consumer();
        let states = resync_alone(b.drain(&mut c, false));
        assert_eq!(states, [GateState::Level(1), GateState::Level(0)], "{name}");
        let d = b.s.stats().delivery;
        assert_eq!(
            (d.transitions_not_replayed, d.gates_reseeded),
            (1, 1),
            "{name}"
        );
        assert_eq!(d.refresh_errors, 0, "{name}");
        drop(c);
        block_on(b.s.shutdown()).unwrap();
    }
}

/// The floor names a batch not yet taken, so the reseed starts at the last commit time taken: the seed's.
#[test]
fn a_reseed_while_a_batch_is_in_flight_after_a_seeded_start_starts_at_the_seeds_commit() {
    let b = checkpoint_released("gate-replay-in-flight", false);
    let above = crate::durable::index::log_pos(b.w.stats().log.durable);
    let floor = (
        b.r.clock.wall().0,
        kvik_log::writer::Position {
            sequence: above.sequence + 1,
            ..above
        },
    );
    let hub = b.w.hub.as_ref().unwrap();
    hub.run(|d, _| d.hold_floor(Some(floor)));
    let mut c = b.consumer();
    let states = resync_alone(b.drain(&mut c, false));
    assert_eq!(states, [GateState::Level(1), GateState::Level(0)]);
    hub.run(|d, _| d.hold_floor(None));
    drop(c);
    block_on(b.s.shutdown()).unwrap();
}
