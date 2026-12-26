//! Releases of log segments in the consumer crash differential (roadmap 5.5 step 3): a consumer whose cursor lies in
//! a released segment is sent a resync in place of a replay on both backends, over crashes and power losses.

use kvik::{Reader, ReaderConfig};
use proptest::test_runner::RngSeed;

use super::*;
use crate::common::crash_bridge::Released;

#[derive(Default)]
pub struct Tally {
    freed: AtomicU64,
    behind: AtomicU64,
    replayed: AtomicU64,
    crashes: AtomicU64,
}

impl Tally {
    pub fn crashed(&self, p: &Pair) {
        self.crashes
            .fetch_add(u64::from(p.released_segments() > 0), Ordering::Relaxed);
    }
}

const BEHIND: &str = "resync CursorBehindLog";

/// `Step::Release` on both backends.
pub fn on_both(p: &mut Pair, d: &mut Side, m: &mut Side, ids: &[SeriesId], away: bool, t: &Tally) {
    let consumers = d.cs.drain(..).flatten().collect();
    m.cs.clear();
    let Released { segments, facts } = p.release(consumers, ids);
    t.freed
        .fetch_add(u64::from(segments > 0), Ordering::Relaxed);
    for side in [&mut *d, &mut *m] {
        side.out.push(format!("released {facts} facts"));
    }
    if away {
        d.cs = vec![None, None];
        m.cs = vec![None, None];
        return;
    }
    let from = d.out.len();
    let resets = AtomicU64::new(0);
    d.resume(p.d(), ids, &resets, false);
    let replayed = m.resume(p.m(), ids, &resets, false);
    if p.released_segments() > 0 {
        t.replayed.fetch_add(replayed, Ordering::Relaxed);
    }
    let behind = d.out[from..].iter().filter(|l| l.contains(BEHIND)).count();
    t.behind.fetch_add(behind as u64, Ordering::Relaxed);
}

fn agree(history: &[Step]) -> Vec<String> {
    let (m, d) = history_on_both(history, &super::Tally::default(), Compare::Lag);
    assert_eq!(m, d);
    d
}

const RELEASE: Step = Step::Release { away: false };
const AWAY: Step = Step::Release { away: true };
/// A `Step::Register` started at the time of the first step.
const EARLY: u8 = 145;

/// The lines of consumer `c` among the last resumes.
fn last_resume<'a>(out: &'a [String], c: &str) -> Vec<&'a str> {
    let from = out
        .iter()
        .rposition(|l| l.starts_with(&format!("take {c} ")))
        .unwrap();
    let mine = format!("{c}: ");
    out[from..]
        .iter()
        .filter_map(|l| l.strip_prefix(&mine))
        .collect()
}

#[test]
fn a_release_on_both_backends_frees_the_same_facts() {
    let mut p = Pair::new("release-frees-the-same");
    let ids = define_all(&p);
    let mut freed = Vec::new();
    for n in 1..=3 {
        for v in 0..n {
            let r = p.reading(ids[0], f64::from(v));
            block_on(p.d().emit(std::slice::from_ref(&r))).unwrap();
            block_on(p.m().emit(&[r])).unwrap();
            p.advance(Duration::from_secs(1));
        }
        freed.push(p.release(Vec::new(), &ids));
    }
    let want = [(0, 0), (1, 1), (1, 2)].map(|(segments, facts)| Released { segments, facts });
    assert_eq!(freed, want, "all but the highest sealed segment");
    assert_eq!(positions(p.d(), &ids).len(), 6, "every fact still reads");
}

#[test]
fn a_consumer_behind_a_released_segment_gets_cursor_behind_log_and_no_replay_on_both_backends() {
    let out = agree(&[
        Step::Route(0, 0),
        Step::Emit(0, 1),
        AWAY,
        Step::Emit(0, 2),
        RELEASE,
    ]);
    let got = last_resume(&out, "c0");
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(got[0].starts_with("resync CursorBehindLog fa=None last=true"));
}

#[test]
fn a_consumer_past_the_released_segments_replays_what_it_has_not_confirmed_on_both_backends() {
    let out = agree(&[
        Step::Route(0, 0),
        Step::Emit(0, 1),
        RELEASE,
        Step::Emit(0, 2),
        RELEASE,
    ]);
    assert!(out.contains(&"released 1 facts".to_string()), "{out:?}");
    let got = last_resume(&out, "c0");
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(got[0].starts_with("fact @2") && got[0].ends_with("r=true"));
    assert!(got[1].starts_with("resync Resume"));
}

/// Q-11001.
#[test]
fn a_fact_committed_after_a_cursor_behind_log_resync_is_live_on_both_backends() {
    let out = agree(&[
        Step::Route(0, 0),
        Step::Emit(0, 1),
        AWAY,
        Step::Emit(0, 2),
        RELEASE,
        Step::Emit(0, 3),
    ]);
    assert!(out.iter().any(|l| l.contains(BEHIND)));
    let last = out.last().unwrap();
    assert!(
        last.starts_with("c0: fact @3") && last.ends_with("r=false"),
        "{last}"
    );
}

#[test]
fn a_condition_that_became_true_in_a_released_segment_is_a_transition_in_the_resync_on_both_backends()
 {
    let out = agree(&[
        Step::Emit(1, 1),
        Step::Route(0, 4),
        Step::Drain(0, 5),
        Step::Restart,
        Step::Emit(1, 7),
        AWAY,
        Step::Emit(0, 2),
        RELEASE,
    ]);
    let got = last_resume(&out, "c0");
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(got[0].starts_with(BEHIND), "{got:?}");
    assert!(got[0].contains("Some(Some(True)), Some(true)"), "{got:?}");
}

/// Q-10448.
#[test]
fn a_reset_point_between_a_released_cursor_and_the_head_lowers_forget_above_on_both_backends() {
    let out = agree(&[
        Step::Emit(0, 1),
        Step::Crash {
            ops: 0,
            power: true,
            lose: 0,
        },
        RELEASE,
        Step::Emit(0, 2),
        RELEASE,
        Step::Register(0, EARLY),
        Step::Route(0, 0),
        Step::Drain(0, 5),
        Step::Emit(0, 3),
    ]);
    assert!(
        out.iter()
            .any(|l| l.contains("resync CursorBehindLog fa=Some(1)")),
        "{out:?}"
    );
}

/// Q-8090.
#[test]
fn a_consumer_started_at_a_time_inside_a_released_prefix_resyncs_as_the_model_does() {
    let out = agree(&[
        Step::Emit(0, 1),
        RELEASE,
        Step::Emit(0, 2),
        RELEASE,
        Step::Register(0, EARLY),
        Step::Route(0, 0),
        Step::Drain(0, 5),
        Step::Emit(0, 3),
    ]);
    assert!(
        out.iter()
            .any(|l| l.contains("resync CursorBehindLog fa=None")),
        "{out:?}"
    );
}

/// Q-12808.
#[test]
fn a_fact_committed_before_the_first_poll_of_a_start_in_a_released_segment_is_in_the_resync_on_both_backends()
 {
    let out = agree(&[
        Step::Emit(0, 1),
        RELEASE,
        Step::Emit(0, 2),
        RELEASE,
        Step::Register(0, EARLY),
        Step::Route(0, 0),
        Step::Emit(0, 3),
    ]);
    let last = out.last().unwrap();
    assert!(last.contains(BEHIND), "no fact follows it: {last}");
}

/// Q-12808.
#[test]
fn a_fact_committed_before_the_first_poll_of_a_resume_in_a_released_segment_is_in_the_resync_on_both_backends()
 {
    let mut p = Pair::new("release-commit-before-poll");
    let ids = define_all(&p);
    let take = |s: &Store| block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    let emit = |p: &Pair| {
        let r = p.reading(ids[0], 1.0);
        for s in [p.d(), p.m()] {
            block_on(s.emit(std::slice::from_ref(&r))).unwrap();
        }
        p.advance(Duration::from_secs(1));
    };
    for s in [p.d(), p.m()] {
        block_on(take(s).route(Funnel::facts(Select::Ids(vec![ids[0]])))).unwrap();
    }
    for _ in 0..2 {
        emit(&p);
        p.release(Vec::new(), &ids);
    }
    assert!(p.released_segments() > 0);
    let taken = [take(p.d()), take(p.m())];
    emit(&p);
    for (s, mut c) in [p.d(), p.m()].into_iter().zip(taken) {
        let mut got = Vec::new();
        while let Some(d) = c.try_next().unwrap() {
            block_on(c.confirm(d.id)).unwrap();
            got.push(d);
        }
        assert_eq!(got.len(), 1, "the resync alone: {got:?}");
        assert_eq!(resync(&got[0]).unwrap().cause, ResyncCause::CursorBehindLog);
        assert_eq!(Some(&got[0].position), positions(s, &ids).last());
    }
}

/// Q-12810: the recovery entry of a torn tail is in a compacted file only, and the power loss leaves no seed.
#[test]
fn a_possible_loss_in_a_released_segment_stays_listed_after_a_power_loss() {
    let mut p = Pair::new("release-possible-loss");
    let ids = define_all(&p);
    let r = p.reading(ids[0], 1.0);
    let told = p.crash(Vec::new(), 1, r, false, 0, &ids);
    assert!(told.reset, "a torn tail");
    let losses = p.d().losses();
    assert_eq!(losses.len(), 1);
    for v in 0..2 {
        let r = p.reading(ids[0], f64::from(v));
        block_on(p.d().emit(std::slice::from_ref(&r))).unwrap();
        block_on(p.m().emit(&[r])).unwrap();
        p.release(Vec::new(), &ids);
    }
    assert!(p.released_segments() > 0);
    assert_eq!(p.d().losses(), losses, "after the release");
    let r = p.reading(ids[0], 2.0);
    p.crash(Vec::new(), 0, r, true, 0, &ids);
    assert_eq!(p.d().losses(), losses, "after the power loss");
    let process = ReaderConfig::new(&p.w.dir).env(p.w.config().env);
    let process = Reader::open(process).unwrap();
    assert_eq!(process.losses(), losses, "to a reader process");
}

/// The bridge restarts the model at a crash without a power loss: a consumer away since the start before resumes over
/// the fact the crash interrupted.
#[test]
fn a_consumer_away_over_a_release_and_a_crash_resumes_to_the_crashs_own_fact_on_both_backends() {
    let out = agree(&[
        Step::Route(0, 0),
        Step::Emit(0, 0),
        RELEASE,
        Step::Emit(0, 0),
        AWAY,
        Step::Crash {
            ops: 3,
            power: false,
            lose: 0,
        },
    ]);
    let got = last_resume(&out, "c0");
    assert_eq!(got.len(), 3, "{got:?}");
    assert!(got[1].starts_with("fact @3") && got[2].starts_with("resync Resume"));
}

const POWER_LOSS: Step = Step::Crash {
    ops: 0,
    power: true,
    lose: 0,
};
const KILL: Step = Step::Crash {
    ops: 0,
    power: false,
    lose: 0,
};
/// A reading above the thresholds of series 2, in a compacted file only after these steps.
const HIGH_READING_RELEASED: [Step; 4] = [Step::Emit(2, 22), RELEASE, Step::Emit(0, 0), RELEASE];

fn triggers(out: &[String]) -> usize {
    out.iter().filter(|l| l.contains("trigger")).count()
}

#[test]
fn a_condition_routed_two_starts_after_a_power_loss_sees_the_released_reading_on_both_backends() {
    let mut history = HIGH_READING_RELEASED.to_vec();
    history.extend([POWER_LOSS, KILL, Step::Route(0, 5), Step::Drain(0, 5)]);
    let out = agree(&history);
    assert_eq!(triggers(&out), 1, "{out:?}");
}

#[test]
fn a_condition_routed_after_a_power_loss_and_a_clean_restart_sees_the_released_reading_on_both_backends()
 {
    let mut history = HIGH_READING_RELEASED.to_vec();
    history.extend([
        POWER_LOSS,
        Step::Restart,
        Step::Route(0, 5),
        Step::Drain(0, 5),
    ]);
    let out = agree(&history);
    assert_eq!(triggers(&out), 1, "{out:?}");
}

#[test]
fn a_condition_routed_before_the_release_reports_the_released_reading_two_starts_after_a_power_loss()
 {
    let mut history = vec![Step::Route(0, 5)];
    history.extend(HIGH_READING_RELEASED);
    history.extend([POWER_LOSS, KILL]);
    let out = agree(&history);
    let got = last_resume(&out, "c0");
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(got[0].contains("Some(Some(True))"), "{got:?}");
}

/// Histories with a run of emits, a release, more emits and a release by construction, so that a segment is freed,
/// and sometimes a third release.
fn steps_with_release() -> impl Strategy<Value = Vec<Step>> {
    let emits = || {
        prop::collection::vec(
            (0usize..3, any::<u8>()).prop_map(|(i, v)| Step::Emit(i, v)),
            1..4,
        )
    };
    let some = |n| prop::collection::vec(step(), 0..n);
    let release = || any::<bool>().prop_map(|away| vec![Step::Release { away }]);
    let third = prop_oneof![
        3 => Just(Vec::new()),
        1 => (emits(), release()).prop_map(|(e, r)| [e, r].concat()),
    ];
    (
        (some(10), emits(), release()),
        (some(6), emits(), release()),
        (some(8), third, some(6)),
    )
        .prop_map(|(a, b, c)| [a.0, a.1, a.2, b.0, b.1, b.2, c.0, c.1, c.2].concat())
}

const PARTS: u32 = 4;
/// Q-12807: a part's cases at most.
const PART_CASES: u32 = 256;

/// Part `part` of a property over releases: the configured cases from `(part - 1) * PART_CASES` on, on a stream of
/// its own; `None` when that is none.
pub fn part_config(part: u32) -> Option<ProptestConfig> {
    assert!((1..=PARTS).contains(&part));
    let config = ProptestConfig::default();
    let cases = config
        .cases
        .saturating_sub((part - 1) * PART_CASES)
        .min(PART_CASES);
    let rng_seed = match config.rng_seed {
        RngSeed::Fixed(s) => RngSeed::Fixed(s.wrapping_add(u64::from(part))),
        random => random,
    };
    (cases > 0).then_some(ProptestConfig {
        cases,
        failure_persistence: None,
        // A history waits on real clocks: a failure is shrunk in minutes.
        max_shrink_iters: 256,
        rng_seed,
        ..config
    })
}

fn deliveries_follow_the_model(part: u32) {
    let Some(config) = part_config(part) else {
        return;
    };
    let cases = config.cases;
    let t = super::Tally::default();
    TestRunner::new(config)
        .run(&steps_with_release(), |history| {
            let (m, d) = history_on_both(&history, &t, Compare::Lag);
            prop_assert_eq!(m, d);
            Ok(())
        })
        .unwrap();
    let r = t.releases;
    let n = |a: AtomicU64| a.into_inner();
    let (freed, behind, replayed, crashes) = (n(r.freed), n(r.behind), n(r.replayed), n(r.crashes));
    assert!(freed > 0, "some release frees a segment");
    if cases >= 32 {
        assert!(behind > 0, "some resume begins behind the log");
        assert!(replayed > 0, "some resume after a release replays a fact");
        assert!(crashes > 0, "some crash follows a release");
    }
}

macro_rules! parts {
    ($property:ident: $($name:ident: $part:literal,)*) => {$(
        #[test]
        fn $name() {
            $property($part);
        }
    )*};
}
pub(crate) use parts;

parts! {
    deliveries_follow_the_model:
    deliveries_after_releases_and_crashes_follow_the_model_1: 1,
    deliveries_after_releases_and_crashes_follow_the_model_2: 2,
    deliveries_after_releases_and_crashes_follow_the_model_3: 3,
    deliveries_after_releases_and_crashes_follow_the_model_4: 4,
}
