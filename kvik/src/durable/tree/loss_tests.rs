//! A tree checkpointed before a start recorded a loss at or below its K (`spec.md` §5.6, Q-12906): its nodes may hold
//! facts the loss took, so no read is answered from it and the job discards it.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use kvik_log::directory::Family;
use kvik_log::fs::Fs;
use kvik_log::reader::{LogReader, ReadEvent};
use kvik_tree::root::Root;

use super::job::HAND_STEPPED_AT_OPEN;
use super::rebuild_tests::{covers_everything, newest_root};
use super::tests::{Store, later};
use crate::config::{CompactionConfig, LogConfig, ReaderConfig, StoreConfig, TreeConfig};
use crate::durable::reader::DurableReader;
use crate::durable::windows::nodes::NODES_USED;
use crate::durable::{Writer, buckets_of, windows};
use crate::env::{Env, FixedBootId};
use crate::read::{
    Aggregate, Aggregated, Answer, CalendarPeriod, CalendarWindow, ChartData, LiveEvent,
    LiveOptions, Query, Resolution, Selection, Updated, View, Window,
};
use crate::time::{LocalDate, Span, TimeRange, Timestamp, ZoneName};
use crate::types::Intent;
use crate::{LiveSession, Reader};

const HOUR: Duration = Duration::from_secs(3_600);

/// The start that meets the damage: after a reboot it also resets the mark, so the root is served only once it is
/// republished under the new stamp (Q-12457); on the same boot the stamp stays and the root fits as it is.
#[derive(Clone, Copy, Debug)]
enum Start {
    Rebooted,
    SameBoot,
}

const STARTS: [Start; 2] = [Start::Rebooted, Start::SameBoot];

fn env(st: &Store, boot: u8) -> Env {
    let mut env = Env::test(st.clock.clone());
    env.fs = Arc::new(st.fs.clone());
    env.background_timers = false;
    env.boot = Arc::new(FixedBootId::new(Some([boot; 16])));
    env
}

/// Opens the store over the damage, its tree job not stepped. The series directories go, as a start or a reader
/// seeded above the damage would not meet it (Q-1002).
fn meet(st: &mut Store, how: Start) {
    meet_with(st, how, open);
}

fn meet_with(st: &mut Store, how: Start, open: impl Fn(&Store, u8) -> Arc<Writer>) {
    let store = kvik_log::directory::generations(&st.fs, &st.dir, Family::Series);
    for (_, p) in store {
        st.fs.remove_file(&p).unwrap();
    }
    let boot = match how {
        Start::Rebooted => {
            st.fs.power_loss();
            2
        }
        Start::SameBoot => 1,
    };
    st.w = open(st, boot);
    assert_eq!(recorded(&st.w), 1, "{how:?}: the start records the loss");
}

/// Compaction is off, as a compacted copy would outlive the damaged batch (Q-10445).
fn open(st: &Store, boot: u8) -> Arc<Writer> {
    open_with(st, boot, true)
}

fn open_with(st: &Store, boot: u8, tree: bool) -> Arc<Writer> {
    let config = StoreConfig::new(&st.dir, "Etc/UTC")
        .compaction(CompactionConfig::default().enabled(false))
        .tree(TreeConfig::default().enabled(tree))
        .log(LogConfig {
            segment_size: 16 << 20,
            ..LogConfig::default()
        })
        .env(env(st, boot));
    HAND_STEPPED_AT_OPEN.set(true);
    let w = Writer::open(&config);
    HAND_STEPPED_AT_OPEN.set(false);
    w.unwrap()
}

fn recorded(w: &Writer) -> usize {
    let r = w.reader().unwrap();
    let v = r.snapshot().unwrap();
    let n = v.lost_ranges().len();
    r.end(v).unwrap();
    n
}

fn step(st: &Store, by: Duration) {
    let job = st.w.tree.clone().unwrap();
    job.step(st.synced(), later(by), false);
    assert_eq!(job.behind(), None);
}

fn reader(st: &Store) -> Arc<DurableReader> {
    Arc::new(DurableReader::open(&st.dir, &env(st, 1), HOUR, HOUR).unwrap())
}

/// Damages the last batch of facts but one in the log.
fn damage(st: &Store) {
    let mut log = LogReader::open(kvik_log::reader::ReaderConfig::new(
        &st.dir,
        Arc::new(st.fs.clone()),
        Arc::new(kvik_log::writer::SystemClock::default()),
        Some([1; 16]),
        [0xac; 16],
    ))
    .unwrap();
    let events = log.refresh().unwrap().events;
    let _ = log.close();
    let (file_id, offset) = events
        .iter()
        .filter_map(|e| match e {
            ReadEvent::Batch(b) => Some(b),
            _ => None,
        })
        .filter(|b| {
            let items = &b.content.items;
            items
                .iter()
                .any(|i| matches!(i, kvik_log::content::Item::Fact(_)))
        })
        .nth_back(1)
        .map(|b| (b.file_id, b.offset))
        .expect("a batch of facts");
    let segment = st
        .fs
        .paths()
        .into_iter()
        .find(|p| {
            p.starts_with(st.dir.join("log"))
                && p.to_string_lossy().contains(&format!("{file_id:016x}"))
        })
        .unwrap();
    st.fs.poke(&segment, offset as usize + 40, b"XXXXXXXX");
}

/// A read of the store's series.
#[derive(Clone, Debug)]
enum Ask {
    Window(Window, Aggregate),
    Chart(TimeRange, Resolution),
}

/// What an ask gave from a reader as it stands, then with the tree out of its way; and the nodes the first used.
struct Given {
    ask: Ask,
    got: String,
    want: String,
    used: u64,
}

fn ask(st: &Store, r: &Arc<DurableReader>, a: &Ask) -> Given {
    let read = || match a {
        Ask::Window(w, agg) => format!("{:?}", windows::window_of(r, &[st.id], w, agg)),
        Ask::Chart(range, step) => format!("{:?}", buckets_of(r, &[st.id], *range, *step)),
    };
    let before = NODES_USED.get();
    let got = read();
    let used = NODES_USED.get() - before;
    r.no_tree.store(true, Ordering::Relaxed);
    let want = read();
    r.no_tree.store(false, Ordering::Relaxed);
    let ask = a.clone();
    Given {
        ask,
        got,
        want,
        used,
    }
}

const TODAY: CalendarPeriod = CalendarPeriod::Day(LocalDate {
    year: 2026,
    month: 1,
    day: 5,
});

fn last_hours(st: &Store, n: i64) -> TimeRange {
    let now = st.clock.wall();
    TimeRange::new(now + Span::from_secs(-n * 3_600), now)
}

fn day_asks(st: &Store) -> Vec<Ask> {
    let today = || Window::calendar(CalendarWindow::Period(TODAY));
    let mut asks: Vec<Ask> = [Aggregate::Count, Aggregate::Last, Aggregate::Max]
        .into_iter()
        .map(|a| Ask::Window(today(), a))
        .collect();
    asks.extend([900, 3_600].map(|step| {
        Ask::Chart(
            last_hours(st, 10),
            Resolution::Step(Duration::from_secs(step)),
        )
    }));
    asks
}

/// [`ask`] of each read of the day: from `r` as it stands, without the tree, and the nodes used.
fn day(st: &Store, r: &Arc<DurableReader>) -> (Vec<String>, Vec<String>, u64) {
    let all: Vec<Given> = day_asks(st).iter().map(|a| ask(st, r, a)).collect();
    let used = all.iter().map(|g| g.used).sum();
    let (got, want) = all.into_iter().map(|g| (g.got, g.want)).unzip();
    (got, want, used)
}

fn root(st: &Store) -> Root {
    newest_root(&st.fs, &st.dir)
}

/// A shut store whose tree holds every fact, the last batch but one with the day's greatest values.
fn whole(name: &str) -> Store {
    let mut st = Store::new_hand(name);
    let readings: Vec<(u64, Option<f64>)> = (1..=100)
        .map(|k| (7 * 3_600 + k * 60, Some(k as f64)))
        .collect();
    st.emit(Intent::Normal, &readings);
    st.emit(
        Intent::Normal,
        &[(4 * 3_600, Some(900.0)), (3 * 3_600, Some(1_000.0))],
    );
    st.emit(Intent::Normal, &[(2 * 3_600, Some(5.0))]);
    st.stop();
    assert!(covers_everything(&root(&st)));
    st
}

/// [`whole`], served from the tree, its last batch but one then damaged. Gives the root and the day's reads before the
/// damage.
fn damaged(name: &str) -> (Store, Root, Vec<String>) {
    let st = whole(name);
    let tree = root(&st);
    let (got, want, used) = day(&st, &reader(&st));
    assert!(used > 0, "the tree serves the day before the damage");
    assert_eq!(got, want);
    damage(&st);
    (st, tree, got)
}

/// The reads of `r` equal the facts', which are no longer `before`.
fn assert_facts(st: &Store, r: &Arc<DurableReader>, before: &[String], at: &str) {
    let (got, want, _) = day(st, r);
    assert_ne!(want, before, "{at}: the facts no longer hold the batch");
    assert_eq!(got, want, "{at}");
}

#[test]
fn a_window_after_a_start_that_records_a_loss_gives_what_the_facts_give() {
    for how in STARTS {
        let (mut st, _, before) = damaged(&format!("loss-window-{how:?}"));
        meet(&mut st, how);
        let held = reader(&st);
        let check = |r: &Arc<DurableReader>, at: &str| {
            assert_facts(&st, r, &before, &format!("{how:?}, {at}"));
        };
        check(&held, "before the job's first step");
        step(&st, Duration::ZERO);
        check(&held, "after it");
        check(&reader(&st), "a reader opened after it");
        check(&st.w.reader().unwrap(), "the store's own reader");
        st.w.shutdown().unwrap();
    }
}

#[test]
fn a_reader_holding_the_root_from_before_the_loss_takes_facts_once_the_start_records_it() {
    let (mut st, tree, before) = damaged("loss-held");
    meet(&mut st, Start::SameBoot);
    let r = reader(&st);
    r.set_tree_list_every(HOUR);
    r.hold_tree_root(tree);
    assert_facts(&st, &r, &before, "within the listing interval");
    st.w.shutdown().unwrap();
}

#[test]
fn the_tree_is_discarded_at_the_start_that_records_a_loss_below_its_checkpoint() {
    for how in STARTS {
        let (mut st, tree, _) = damaged(&format!("loss-discard-{how:?}"));
        meet(&mut st, how);
        step(&st, Duration::ZERO);
        let now = root(&st);
        assert!(now.floor > tree.seq, "{how:?}: the floor is {}", now.floor);
        assert!(now.parts.is_empty() && now.covered.is_empty(), "{how:?}");
        assert_eq!((tree.lost, now.lost), (0, 1), "{how:?}");
        st.w.shutdown().unwrap();
    }
}

/// Each of `asks` equals the facts', which no longer give `before`; with `served`, each from the tree.
fn assert_asks(st: &Store, r: &Arc<DurableReader>, asks: &[(Ask, String)], served: bool, at: &str) {
    for (a, before) in asks {
        let g = ask(st, r, a);
        let at = format!("{at}: {:?}", g.ask);
        assert_ne!(&g.want, before, "{at}: the facts no longer hold the batch");
        assert_eq!(g.got, g.want, "{at}");
        assert!(g.used > 0 || !served, "{at}: from the tree");
    }
}

/// `asks` of a store whose tree served each of them before the damage, at every point after the start that records
/// the loss until the rebuilt tree serves them again.
fn assert_after_a_loss(name: &str, asks: impl Fn(&Store) -> Vec<Ask>) {
    for how in STARTS {
        let mut st = whole(&format!("{name}-{how:?}"));
        let r = reader(&st);
        let asks: Vec<(Ask, String)> = asks(&st)
            .into_iter()
            .map(|a| {
                let g = ask(&st, &r, &a);
                assert!(g.used > 0, "{a:?}: from the tree before the damage");
                assert_eq!(g.got, g.want, "{a:?}");
                (a, g.got)
            })
            .collect();
        damage(&st);
        meet(&mut st, how);
        let held = reader(&st);
        let at = |what: &str| format!("{how:?}, {what}");
        assert_asks(&st, &held, &asks, false, &at("before the job's first step"));
        step(&st, Duration::ZERO);
        assert_asks(&st, &held, &asks, false, &at("after it"));
        st.w.reader().unwrap();
        st.w.settle_store().unwrap();
        assert_asks(&st, &held, &asks, true, &at("rebuilt"));
        st.w.shutdown().unwrap();
    }
}

#[test]
fn buckets_after_a_recorded_loss_equal_the_fact_path_at_every_step() {
    assert_after_a_loss("loss-buckets", |st| {
        let mut res: Vec<Resolution> = [60, 300, 900, 1_800, 3_600, 4 * 3_600, 86_400]
            .map(|s| Resolution::Step(Duration::from_secs(s)))
            .into();
        res.push(Resolution::Auto { max_points: 20 });
        res.into_iter()
            .map(|x| Ask::Chart(last_hours(st, 48), x))
            .collect()
    });
}

#[test]
fn calendar_days_and_months_after_a_recorded_loss_equal_the_fact_path() {
    assert_after_a_loss("loss-calendar", |_| {
        let month = CalendarPeriod::Month {
            year: 2026,
            month: 1,
        };
        let spans = [
            CalendarWindow::Period(TODAY),
            CalendarWindow::Period(month),
            CalendarWindow::Day(0),
            CalendarWindow::SinceMidnight,
            CalendarWindow::ThisMonth,
        ];
        let zones = [None, Some("Asia/Kolkata"), Some("America/New_York")];
        let mut asks = Vec::new();
        for window in spans {
            for zone in zones {
                for a in [Aggregate::Count, Aggregate::Max] {
                    let w = Window::Calendar {
                        window,
                        zone: zone.map(ZoneName::new),
                    };
                    asks.push(Ask::Window(w, a));
                }
            }
        }
        asks
    });
}

/// What the consumer of a live chart and a live calendar day holds; the day's coverage moves with `now`, so only its
/// value and count are kept.
type Live = (Option<ChartData>, Option<(Option<Aggregated>, u64)>);

/// Every batch of a while that outlasts the session's waits, applied to `held`.
fn drain(st: &Store, s: &mut LiveSession, held: &mut Live) {
    for _ in 0..16 {
        st.clock.advance(Duration::from_secs(1));
        for (_, e) in s
            .next(Duration::ZERO)
            .unwrap()
            .into_iter()
            .flat_map(|b| b.events)
        {
            match e {
                LiveEvent::Opened(Answer::Buckets(c))
                | LiveEvent::Updated(Updated::Chart { chart: c, .. }) => held.0 = Some(c),
                LiveEvent::Opened(Answer::Calendar(w))
                | LiveEvent::Updated(Updated::Window { result: w, .. }) => {
                    held.1 = Some((w.value, w.count));
                }
                LiveEvent::Reset { .. } | LiveEvent::Gap { .. } => {}
                e => panic!("{e:?}"),
            }
        }
    }
}

/// A reader process outlives only a start on its own boot.
#[test]
fn a_live_chart_after_a_recorded_loss_gives_what_a_new_chart_gives_from_facts() {
    let mut st = whole("loss-live");
    let range = last_hours(&st, 10);
    let step = Resolution::Step(Duration::from_secs(900));
    let id = st.id;
    let open = |r: &Reader| {
        let mut s = r.session();
        let chart = Query::Buckets {
            series: id,
            range,
            resolution: step,
        };
        let day = Query::Calendar {
            series: id,
            period: TODAY,
            zone: None,
            aggregate: Aggregate::Max,
        };
        for q in [chart, day] {
            s.open(q, LiveOptions::default()).unwrap();
        }
        s
    };
    let process = |st: &Store| Reader::open(ReaderConfig::new(&st.dir).env(env(st, 1))).unwrap();
    let r = process(&st);
    let mut kept = open(&r);
    let mut held = Live::default();
    let used = NODES_USED.get();
    drain(&st, &mut kept, &mut held);
    assert!(NODES_USED.get() > used, "opened from the tree");
    let before = held.clone();
    damage(&st);
    meet(&mut st, Start::SameBoot);
    for at in ["before the job's first step", "after it"] {
        let facts = reader(&st);
        facts.no_tree.store(true, Ordering::Relaxed);
        let today = Window::calendar(CalendarWindow::Period(TODAY));
        let chart = buckets_of(&facts, &[st.id], range, step).unwrap().remove(0);
        let day = windows::window_of(&facts, &[st.id], &today, &Aggregate::Max)
            .unwrap()
            .remove(0);
        let want: Live = (Some(chart), Some((day.value, day.count)));
        assert_ne!(want.0, before.0, "{at}");
        assert_ne!(want.1, before.1, "{at}");
        drain(&st, &mut kept, &mut held);
        assert_eq!(held, want, "{at}: the chart open since before the loss");
        for (who, r) in [("the same reader", &r), ("a new reader", &process(&st))] {
            let mut new = Live::default();
            drain(&st, &mut open(r), &mut new);
            assert_eq!(new, want, "{at}: a new chart of {who}");
        }
        self::step(&st, Duration::ZERO);
    }
    st.w.shutdown().unwrap();
}

#[test]
fn live_state_and_facts_never_ask_the_tree() {
    let st = whole("loss-no-tree-path");
    let r = Reader::open(ReaderConfig::new(&st.dir).env(env(&st, 1))).unwrap();
    let served = || r.durable().unwrap().unwrap().tree_counts().served;
    let all = last_hours(&st, 48);
    let at = st.clock.wall() + Span::from_secs(-3 * 3_600);
    r.live(st.id).unwrap();
    for view in [View::Current, View::History] {
        r.at(st.id, at, view).unwrap();
        assert!(r.facts(st.id, all, view).unwrap().count() > 0);
        assert!(r.facts_of(&[st.id], all, view).unwrap().count() > 0);
    }
    assert_eq!(served(), 0);
    let mut s = r.session();
    for q in [
        Query::Latest(Selection::all()),
        Query::Tail {
            sel: Selection::all(),
            start: crate::Start::Time(Timestamp(0)),
        },
        Query::At {
            series: st.id,
            t: at,
            view: View::Current,
        },
        Query::Facts {
            sel: Selection::all(),
            range: all,
            view: View::Current,
        },
        Query::Window {
            series: st.id,
            window: Window::rolling(HOUR * 12),
            aggregate: Aggregate::Max,
        },
    ] {
        s.open(q, LiveOptions::default()).unwrap();
    }
    // Opening a live window reads it once to check it, and gives nothing from that read.
    let opened = served();
    let mut events = 0;
    for _ in 0..8 {
        st.clock.advance(Duration::from_millis(200));
        events += s
            .next(Duration::ZERO)
            .unwrap()
            .map_or(0, |b| b.events.len());
    }
    assert!(events >= 5, "each live read opened");
    assert_eq!(served(), opened);
    r.buckets(st.id, all, Resolution::Step(HOUR)).unwrap();
    assert!(served() > opened, "a chart asks it");
}

#[test]
fn a_follower_holding_the_root_drops_it_once_a_start_records_a_loss_below_it() {
    let mut st = whole("loss-follower");
    let r = reader(&st);
    r.set_tree_list_every(HOUR);
    let (before, _, used) = day(&st, &r);
    assert!(used > 0, "the root is held");
    damage(&st);
    meet(&mut st, Start::SameBoot);
    assert_facts(&st, &r, &before, "before the job's first step");
    step(&st, Duration::ZERO);
    assert_facts(&st, &r, &before, "after it");
    st.w.shutdown().unwrap();
}

#[test]
fn a_reader_of_a_store_reopened_with_the_tree_off_does_not_serve_the_root_from_before_the_loss() {
    let (mut st, tree, before) = damaged("loss-tree-off");
    meet_with(&mut st, Start::SameBoot, |st, boot| {
        open_with(st, boot, false)
    });
    assert!(st.w.tree.is_none());
    assert_eq!(root(&st), tree, "the root stays on disk");
    assert_facts(&st, &reader(&st), &before, "a reader process");
    assert_facts(&st, &st.w.reader().unwrap(), &before, "the store's own");
    st.w.shutdown().unwrap();
}

/// Not after a reboot: the second start would refuse the root for its stamp (Q-12526).
#[test]
fn a_loss_recorded_by_a_start_that_stopped_before_the_tree_began_discards_it_at_the_next_start() {
    let (mut st, tree, before) = damaged("loss-late");
    meet(&mut st, Start::SameBoot);
    assert!(!st.w.tree.as_ref().unwrap().started());
    st.w.shutdown().unwrap();
    assert_eq!(root(&st), tree, "no tree began");
    st.w = open(&st, 1);
    assert_facts(&st, &reader(&st), &before, "the second start");
    step(&st, Duration::ZERO);
    let now = root(&st);
    assert!(now.floor > tree.seq && now.covered.is_empty(), "{now:?}");
    assert_facts(&st, &reader(&st), &before, "after the discard");
    st.w.shutdown().unwrap();
}

#[test]
fn a_tree_rebuilt_after_a_recorded_loss_is_kept_by_the_next_start() {
    for how in STARTS {
        let (mut st, _, before) = damaged(&format!("loss-rebuilt-{how:?}"));
        meet(&mut st, how);
        st.w.reader().unwrap();
        st.w.settle_store().unwrap();
        let rebuilt = root(&st);
        assert!(covers_everything(&rebuilt), "{how:?}: {rebuilt:?}");
        st.stop();
        for boot in [1, 2] {
            st.w = open(&st, boot);
            step(&st, Duration::ZERO);
            let at = format!("{how:?}, boot {boot}");
            assert_eq!(root(&st).floor, rebuilt.floor, "{at}: kept");
            let (got, want, used) = day(&st, &reader(&st));
            assert!(used > 0, "{at}: the rebuilt tree serves");
            assert_eq!(got, want, "{at}");
            assert_ne!(got, before, "{at}");
            st.w.shutdown().unwrap();
        }
    }
}

/// Q-13287: accepted as it is; a change to it is to be deliberate.
#[test]
fn a_reader_over_damage_no_start_has_recorded_answers_a_day_from_the_tree_with_the_lost_facts() {
    let (st, _, before) = damaged("loss-unrecorded");
    let r = reader(&st);
    let (got, want, used) = day(&st, &r);
    assert!(!r.seeded(), "it read the whole log, the damage with it");
    let v = r.snapshot().unwrap();
    assert!(v.lost_ranges().is_empty());
    r.end(v).unwrap();
    assert!(used > 0, "from the tree");
    assert_eq!(got, before, "with the lost facts");
    assert_ne!(want, before, "the facts are without them");
    assert!(before[0].contains("count: 103") && want[0].contains("count: 101"));
}
