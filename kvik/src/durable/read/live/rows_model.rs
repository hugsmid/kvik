//! Live `Facts` and `At` against the static reads at each batch's cut and against the model backend's session, which
//! computes each batch again from its head (I6), over interleavings of in-order, late and repeated facts, entries,
//! restarts, resets and reader-process polls; each durable session holds a `Tail` of one row a batch, so cuts fall
//! inside rounds and the writer's own session catches up from the start after every restart.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use proptest::prelude::*;
use proptest::test_runner::{TestCaseError, TestRunner};

use super::rows_cases::{at_is_static, facts_are_static, facts_q, static_facts};
use super::tests::{Held, S, T0, TICK, World, apply, gauge};
use crate::config::{Backend, LogConfig, MarkSync, StoreConfig};
use crate::durable::tests::block_on;
use crate::env::Env;
use crate::read::{LiveId, LiveOptions, Query, Selection, View, row_key};
use crate::series::{Kind, SeriesSpec};
use crate::time::{TimeRange, Timestamp};
use crate::types::{Quality, Reading, SeriesId, Value};
use crate::{LiveSession, Reader, Select, Store};

#[derive(Clone, Debug)]
enum Step {
    /// Readings (series drawn, seconds from now, value code, quality code).
    Emit(Vec<(u8, i64, u8, u8)>),
    /// A reading again at the time of the k-th fact emitted, with a new value.
    Again(u8, u8),
    Define(u8),
    Alias(u8),
    Retire(u8),
    Advance(u64),
    Restart,
    /// A fact the durable sessions see, voided by a power loss with the mark unsynced; the model never has it.
    Reset,
    Poll,
}

fn steps() -> impl Strategy<Value = Vec<Step>> {
    let reading = (
        any::<u8>(),
        prop_oneof![3 => prop::sample::select(vec![-90i64, -30, -1, 0, 20]), 1 => -400i64..60],
        any::<u8>(),
        any::<u8>(),
    );
    let step = prop_oneof![
        8 => prop::collection::vec(reading, 1..5).prop_map(Step::Emit),
        3 => (any::<u8>(), any::<u8>()).prop_map(|(k, v)| Step::Again(k, v)),
        2 => any::<u8>().prop_map(Step::Define),
        1 => any::<u8>().prop_map(Step::Alias),
        2 => any::<u8>().prop_map(Step::Retire),
        2 => prop_oneof![Just(0u64), 1u64..40].prop_map(Step::Advance),
        1 => Just(Step::Restart),
        1 => Just(Step::Reset),
        4 => Just(Step::Poll),
    ];
    prop::collection::vec(step, 1..20)
}

/// The live reads every session opens: `Facts` in both views with small row limits, over a selection that entries
/// change and over a range ending near the start, and `At`s before the start and ahead of every fact.
fn queries(ids: &[SeriesId]) -> Vec<(Query, LiveOptions)> {
    let few = LiveOptions::default().max_rows(2);
    vec![
        (facts_q(Selection::all(), View::Current), few),
        (
            facts_q(
                Selection::new([Select::Names("h/*/*".into()), Select::Names("x/*/*".into())]),
                View::History,
            ),
            LiveOptions::default().max_rows(3),
        ),
        (
            Query::Facts {
                sel: Select::Ids(vec![ids[0], ids[1]]).into(),
                range: TimeRange::new(Timestamp(T0 - 120 * S), Timestamp(T0 + 10 * S)),
                view: View::Current,
            },
            few,
        ),
        (
            Query::At {
                series: ids[0],
                t: Timestamp(T0 - 20 * S),
                view: View::Current,
            },
            few,
        ),
        (
            Query::At {
                series: ids[1],
                t: Timestamp(i64::MAX),
                view: View::History,
            },
            few,
        ),
    ]
}

/// Event kinds the sessions sent, counted so the property is known to reach each; and the cuts inside a round.
const KINDS: [&str; 5] = ["corrected", "joined", "left", "appended", "reset"];
static SEEN: [std::sync::atomic::AtomicU64; 5] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 5];
static INSIDE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

struct Watched {
    session: LiveSession,
    reads: Vec<(LiveId, Query)>,
    held: BTreeMap<LiveId, Held>,
}

impl Watched {
    /// The session of [`queries`], beside a `Tail` of every series at one row a batch from `tail` when given.
    fn new(r: &Reader, ids: &[SeriesId], tail: Option<crate::Start>) -> Self {
        let mut session = r.session();
        if let Some(start) = tail {
            let q = Query::Tail {
                sel: Selection::all(),
                start,
            };
            session.open(q, LiveOptions::default().max_rows(1)).unwrap();
        }
        let reads = queries(ids)
            .into_iter()
            .map(|(q, o)| (session.open(q.clone(), o).unwrap(), q))
            .collect();
        Watched {
            session,
            reads,
            held: BTreeMap::new(),
        }
    }

    /// Every batch until a call brings none, each checked against the static reads of `check` at its cut: `At`
    /// exactly, `Facts` up to its last row; and every `Facts` whole at the end.
    fn drain(&mut self, w: &World, check: Option<&Reader>) {
        let mut cut = None;
        let mut settled = false;
        for _ in 0..400 {
            w.clock.advance(TICK);
            let Some(b) = self.session.next(Duration::ZERO).unwrap() else {
                // During catch-up a call may bring nothing with more to come (Q-11140).
                if self
                    .session
                    .durable_mut()
                    .is_some_and(|d| d.catch.is_some())
                {
                    continue;
                }
                // A reader process's poll within a second of its last full refresh reads the mark alone (S13), and
                // the mark may not yet hold the last commits: one call after a full refresh is due ends the drain.
                if !settled {
                    settled = true;
                    w.clock.advance(Duration::from_secs(1));
                    continue;
                }
                if let (Some(r), Some(c)) = (check, cut) {
                    self.check(r, c, true);
                }
                return;
            };
            apply(&mut self.held, &b);
            for k in super::tests::kinds(&b) {
                if let Some(i) = KINDS.iter().position(|x| *x == k) {
                    SEEN[i].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            }
            cut = Some(b.durable);
            if let Some(r) = check {
                self.check(r, b.durable, false);
            }
        }
        panic!("no end of batches");
    }

    /// At a cut inside a round the reads by id in the current view are checked as of the cut: entries later in
    /// the round may change a selection by name, which no static read gives as of a position.
    fn check(&self, r: &Reader, cut: crate::Position, whole: bool) {
        let snap = r.snapshot().unwrap();
        let inside = cut < snap.state().durable;
        if inside {
            INSIDE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        for (k, (id, q)) in self.reads.iter().enumerate() {
            let Some(h) = self.held.get(id) else { continue };
            match q {
                Query::At {
                    series,
                    t,
                    view: View::Current,
                } if inside => {
                    let want = snap.at(*series, *t, View::AsOf(cut)).unwrap();
                    assert_eq!(h.at.as_ref().expect("opened"), &want);
                }
                Query::Facts { sel, range, .. } if inside && k == 2 => {
                    let got = h.facts.as_ref().expect("opened");
                    let last = got.last().map(row_key);
                    let mut want = static_facts(&snap, sel, *range, View::AsOf(cut));
                    want.retain(|f| last.is_some_and(|l| row_key(f) <= l));
                    assert_eq!(got, &want);
                }
                _ if inside => {}
                Query::At { .. } => at_is_static(r, q, cut, h),
                _ => facts_are_static(r, q, cut, h, whole),
            }
        }
    }

    fn state(&self) -> Vec<Held> {
        self.reads
            .iter()
            .map(|(id, _)| {
                let h = &self.held[id];
                Held {
                    facts: h.facts.clone(),
                    at: h.at.clone(),
                    ..Held::default()
                }
            })
            .collect()
    }
}

struct Rig {
    w: World,
    store: Option<Store>,
    model: Store,
    ids: Vec<SeriesId>,
    names: usize,
    /// A text series the `Reset` step writes and voids; with `resettable`, the case's log syncs its mark hourly.
    note: SeriesId,
    resettable: bool,
    resets: u8,
    /// Each reading emitted, for `Again`.
    emitted: Vec<(SeriesId, Timestamp)>,
    far: (Reader, Watched),
    own: Option<Watched>,
    mine: Watched,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.own = None;
        if let Some(s) = self.store.take() {
            let _ = block_on(s.shutdown());
        }
    }
}

/// The writer's session catches up from the start whenever it opens.
const CATCH_UP: crate::Start = crate::Start::Time(Timestamp(0));

fn next() -> u64 {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    N.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
}

impl Rig {
    fn new(resettable: bool) -> Self {
        let mut w = World::new(&format!("rows-model-{}", next()));
        if resettable {
            w.log = LogConfig {
                segment_size: 16 << 20,
                mark_sync: MarkSync::Interval(Duration::from_secs(3_600)),
                ..LogConfig::default()
            };
        }
        let store = w.open();
        let model = block_on(Store::open(
            StoreConfig::new(PathBuf::from(format!("rows-model/{}", next())), "Etc/UTC")
                .create_if_missing(true)
                .backend(Backend::Model)
                .env(Env::test(w.clock.clone())),
        ))
        .unwrap();
        let mut ids = Vec::new();
        for k in 0..2 {
            let spec = gauge(&format!("h/d{k}/power"));
            let d = block_on(store.define_series(spec.clone())).unwrap();
            assert_eq!(block_on(model.define_series(spec)).unwrap(), d);
            ids.push(d);
        }
        let spec = SeriesSpec::new("z/r/note", Kind::Text, "");
        let note = block_on(store.define_series(spec.clone())).unwrap();
        assert_eq!(block_on(model.define_series(spec)).unwrap(), note);
        let r = w.reader();
        let far = Watched::new(&r, &ids, Some(crate::Start::Now));
        let own = Some(Watched::new(&store.reader(), &ids, Some(CATCH_UP)));
        let mine = Watched::new(&model.reader(), &ids, None);
        Rig {
            w,
            store: Some(store),
            model,
            ids,
            names: 2,
            note,
            resettable,
            resets: 0,
            emitted: Vec::new(),
            far: (r, far),
            own,
            mine,
        }
    }

    fn store(&self) -> &Store {
        self.store.as_ref().expect("open")
    }

    fn emit(&mut self, readings: Vec<Reading>) -> Result<(), TestCaseError> {
        let d = block_on(self.store().emit(&readings));
        let m = block_on(self.model.emit(&readings));
        prop_assert_eq!(d.is_ok(), m.is_ok(), "{:?} {:?}", d, m);
        if d.is_ok() {
            self.emitted
                .extend(readings.iter().map(|r| (r.series, r.t)));
        }
        Ok(())
    }

    fn step(&mut self, s: &Step) -> Result<(), TestCaseError> {
        let pick = |ids: &[SeriesId], k: u8| ids[usize::from(k) % ids.len()];
        match s {
            Step::Emit(rs) => {
                let now = self.w.clock.wall().0;
                let readings = rs
                    .iter()
                    .map(|&(i, secs, v, q)| {
                        let quality =
                            [Quality::Good, Quality::Good, Quality::Suspect, Quality::Bad]
                                [usize::from(q % 4)];
                        Reading::new(
                            pick(&self.ids, i),
                            Timestamp(now + secs * S),
                            Value::F64(f64::from(v % 7)),
                        )
                        .with_quality(quality)
                    })
                    .collect();
                self.emit(readings)?;
            }
            Step::Again(k, v) => {
                if !self.emitted.is_empty() {
                    let (id, t) = self.emitted[usize::from(*k) % self.emitted.len()];
                    self.emit(vec![Reading::new(
                        id,
                        t,
                        Value::F64(f64::from(*v % 7) + 0.5),
                    )])?;
                }
            }
            Step::Define(k) => {
                let spec = gauge(&format!(
                    "{}/n{}/power",
                    ["h", "x", "y"][usize::from(k % 3)],
                    self.names
                ));
                self.names += 1;
                let d = block_on(self.store().define_series(spec.clone()));
                let m = block_on(self.model.define_series(spec));
                prop_assert_eq!(d.is_ok(), m.is_ok());
                if let (Ok(d), Ok(m)) = (d, m) {
                    prop_assert_eq!(d, m);
                    self.ids.push(d);
                }
            }
            Step::Alias(i) => {
                let id = pick(&self.ids, *i);
                let n = format!("x/a{}/power", self.names);
                self.names += 1;
                let d = block_on(self.store().alias(id, &n));
                let m = block_on(self.model.alias(id, &n));
                prop_assert_eq!(d.is_ok(), m.is_ok(), "{:?} {:?}", d, m);
            }
            Step::Retire(i) => {
                // The two the `At`s and the id selection read stay.
                if self.ids.len() > 2 {
                    let id = self.ids[2 + usize::from(*i) % (self.ids.len() - 2)];
                    let at = self.w.clock.wall();
                    let d = block_on(self.store().retire(id, at));
                    let m = block_on(self.model.retire(id, at));
                    prop_assert_eq!(d.is_ok(), m.is_ok(), "{:?} {:?}", d, m);
                }
            }
            Step::Advance(secs) => self.w.clock.advance(Duration::from_secs(*secs)),
            Step::Restart => {
                self.own = None;
                let s = self.store.take().expect("open");
                block_on(s.shutdown()).unwrap();
                let s = self.w.open();
                self.own = Some(Watched::new(&s.reader(), &self.ids[..2], Some(CATCH_UP)));
                self.store = Some(s);
            }
            Step::Reset if self.resettable => {
                self.resets += 1;
                let text = format!("RESET-{:03}", self.resets);
                let r = Reading::new(self.note, self.w.clock.wall(), Value::Text(text.clone()));
                block_on(self.store().emit(&[r])).unwrap();
                self.drain_durable();
                self.own = None;
                let s = self.store.take().expect("open");
                self.w.fs.crash_after(0);
                drop(s);
                self.w.fs.power_loss();
                self.w.boot.set(Some([self.resets.wrapping_add(1); 16]));
                self.w.damage(text.as_bytes());
                let s = self.w.open();
                self.own = Some(Watched::new(&s.reader(), &self.ids[..2], Some(CATCH_UP)));
                self.store = Some(s);
                // A reader process finds a reset at its next full refresh, within a second (Q-1015).
                self.w.clock.advance(Duration::from_secs(2));
            }
            Step::Reset => {}
            Step::Poll => self.poll(),
        }
        Ok(())
    }

    /// Brings every session to the head: the durable ones checked against the static reads at each cut, then all
    /// three against each other.
    fn poll(&mut self) {
        self.drain_durable();
        self.mine.drain(&self.w, None);
        let snap = self.model.reader().snapshot().unwrap();
        self.mine
            .check(&self.model.reader(), snap.state().durable, true);
        // The start after a reset writes entries of its own, so the stores' positions part from there.
        let same = |a: Vec<Held>, b: Vec<Held>| {
            if self.resets == 0 {
                assert_eq!(a, b);
            } else {
                assert_eq!(unplaced(a), unplaced(b));
            }
        };
        same(self.far.1.state(), self.mine.state());
        if let Some(own) = &self.own {
            same(own.state(), self.mine.state());
        }
    }

    /// Brings the durable sessions to the head, each batch checked against the static reads at its cut.
    fn drain_durable(&mut self) {
        let (r, far) = &mut self.far;
        far.drain(&self.w, Some(r));
        if let Some(own) = &mut self.own {
            own.drain(&self.w, Some(r));
        }
    }
}

type Unplaced = (SeriesId, Timestamp, Value, Quality);
type Shown = (Option<Vec<Unplaced>>, Option<Option<Unplaced>>);

/// What each read holds with the positions left out.
fn unplaced(held: Vec<Held>) -> Vec<Shown> {
    let f = |x: &crate::types::Fact| (x.series, x.t, x.value.clone(), x.quality);
    held.iter()
        .map(|h| {
            (
                h.facts.as_ref().map(|v| v.iter().map(f).collect()),
                h.at.as_ref().map(|a| a.as_ref().map(f)),
            )
        })
        .collect()
}

fn run(resettable: bool, steps: &[Step]) -> Result<(), TestCaseError> {
    let mut rig = Rig::new(resettable);
    rig.poll();
    for s in steps {
        rig.step(s)?;
    }
    rig.poll();
    Ok(())
}

#[test]
fn live_facts_and_at_equal_the_static_reads_at_every_cut_and_the_model_after_every_step() {
    // Each case opens two stores, two readers and three sessions: a quarter of the configured cases.
    let cases = (ProptestConfig::default().cases / 4).max(16);
    let mut runner = TestRunner::new(ProptestConfig {
        cases,
        failure_persistence: None,
        ..ProptestConfig::default()
    });
    runner
        .run(&(any::<bool>(), steps()), |(r, s)| run(r, &s))
        .unwrap();
    for (k, what) in SEEN.iter().zip(KINDS) {
        assert!(
            k.load(std::sync::atomic::Ordering::Relaxed) > 0,
            "no {what} event was generated"
        );
    }
    assert!(
        INSIDE.load(std::sync::atomic::Ordering::Relaxed) > 0,
        "no cut inside a round"
    );
}

#[test]
fn a_late_fact_after_a_restart_and_a_series_defined_then_retired_reach_both_sessions_as_the_model_has_them()
 {
    run(
        false,
        &[
            Step::Emit(vec![(0, 0, 1, 0), (1, -30, 2, 0)]),
            Step::Poll,
            Step::Restart,
            Step::Emit(vec![(0, -90, 3, 0), (1, 20, 4, 3)]),
            Step::Again(0, 5),
            Step::Poll,
            Step::Define(0),
            Step::Emit(vec![(2, -1, 1, 0)]),
            Step::Poll,
            Step::Retire(0),
            Step::Poll,
        ],
    )
    .unwrap();
}

#[test]
fn a_reset_with_no_write_after_it_reaches_every_session_at_the_reader_process_refresh() {
    run(
        true,
        &[
            Step::Emit(vec![(119, -90, 0, 0)]),
            Step::Poll,
            Step::Reset,
            Step::Poll,
        ],
    )
    .unwrap();
}

#[test]
fn a_reader_process_session_shows_a_commit_past_an_unmoved_mark_once_its_next_full_refresh_is_due()
{
    run(
        false,
        &[
            Step::Define(0),
            Step::Retire(0),
            Step::Emit(vec![(107, -90, 0, 0)]),
            Step::Again(0, 0),
            Step::Restart,
            Step::Emit(vec![(9, -90, 0, 0)]),
        ],
    )
    .unwrap();
}

#[test]
fn a_writer_session_catching_up_after_a_restart_over_a_retired_series_reaches_the_head() {
    run(
        false,
        &[
            Step::Define(0),
            Step::Retire(0),
            Step::Emit(vec![(21, -90, 0, 0)]),
            Step::Emit(vec![(29, -90, 0, 0)]),
            Step::Restart,
            Step::Emit(vec![(0, -90, 0, 106)]),
        ],
    )
    .unwrap();
}
