//! A store beside identical copies of its sealed segments answers as the same store without them, on generated
//! histories (`docs/format.md` A.12; Q-4162).

mod common;

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use common::durable::num;
use common::strays::{Rig, strays_in};
use common::{at, block_on};
use kvik::env::Fs;
use kvik::{Health, Intent, OpenError, Reader, Reading, Reason, Value, View};
use kvik_log::name::SegmentName;
use proptest::prelude::*;
use proptest::test_runner::{TestCaseError, TestRunner};

/// Where a copy goes.
#[derive(Clone, Copy, Debug)]
enum Place {
    /// Under a free id below the log's own highest, a released segment's among them; just above every id when none is
    /// free. An id the running writer has yet to issue is Q-13691's.
    Below,
    /// Just above the highest id, the store closed for it.
    Above,
    /// Far above the highest id, the store running.
    Far(u64),
    /// Under its original's id in the next generation, the store running.
    Generation,
}

#[derive(Clone, Debug)]
enum Step {
    /// Readings, each (series, seconds, value), with revise intent or not, beside one the store cannot hold yet, so
    /// that the call always commits; and the seal of their segment: the segments then depend on no timer.
    Emit(Vec<(usize, i64, u8)>, bool),
    Seal,
    Settle,
    /// Starts with the clock moved past the holds, until nothing more can be released.
    Release,
    Reopen,
    /// A copy of one of the segments sealed so far, live or released.
    Copy(usize, Place, usize),
}

fn step() -> impl Strategy<Value = Step> {
    let place = prop_oneof![
        2 => Just(Place::Below),
        2 => Just(Place::Above),
        1 => (1u64..5_000).prop_map(Place::Far),
        1 => Just(Place::Generation),
    ];
    prop_oneof![
        3 => (prop::collection::vec((0usize..3, -60i64..60, any::<u8>()), 1..5), any::<bool>())
            .prop_map(|(r, x)| Step::Emit(r, x)),
        2 => Just(Step::Seal),
        1 => Just(Step::Settle),
        2 => Just(Step::Release),
        1 => Just(Step::Reopen),
        3 => (0usize..64, place, 0usize..64)
            .prop_map(|(o, p, f)| Step::Copy(o, p, f)),
    ]
}

/// Copies that outlived their original.
static OUTLIVED: AtomicU64 = AtomicU64::new(0);

/// The store under test, with a reader held through the history.
struct Side {
    rig: Rig,
    held: Reader,
    emits: i64,
}

impl Side {
    fn new(name: &str) -> Side {
        let rig = Rig::with_sealed(name, 2);
        let held = rig.try_reader().unwrap();
        Side {
            rig,
            held,
            emits: 0,
        }
    }

    fn apply(&mut self, step: &Step) -> Result<String, OpenError> {
        match step {
            Step::Emit(readings, revise) => {
                self.emits += 1;
                let new = num(self.rig.series[0], -100 - self.emits, 0.0);
                let readings: Vec<_> = readings
                    .iter()
                    .map(|&(s, t, v)| {
                        Reading::new(self.rig.series[s], at(t), Value::F64(f64::from(v)))
                    })
                    .chain([new])
                    .collect();
                let intent = if *revise {
                    Intent::Revise
                } else {
                    Intent::Normal
                };
                self.rig.w.clock.advance(Duration::from_secs(1));
                let ack = self
                    .rig
                    .sealing(|s| block_on(s.emit_with(&readings, intent)).unwrap());
                return Ok(format!("{:?}", ack.outcomes));
            }
            Step::Seal => self.rig.seal(),
            Step::Settle => self.rig.settle(),
            Step::Release => self.rig.release_all(),
            Step::Reopen | Step::Copy(_, Place::Above, _) => self.rig.try_open()?,
            Step::Copy(..) if self.rig.store.is_none() => self.rig.try_open()?,
            Step::Copy(..) => {}
        }
        Ok(String::new())
    }

    /// Puts the copy `step` names, if it is one; the store is closed for one just above the highest id.
    fn copy(&mut self, step: &Step) {
        let Step::Copy(original, place, free) = step else {
            return;
        };
        let live = self.rig.segments();
        let all: Vec<_> = self.rig.sealed.keys().copied().collect();
        let original = all[original % all.len()];
        let top = self.rig.top();
        let at = |file_id| SegmentName {
            file_id,
            ..original
        };
        let names = self.rig.names();
        let own = names.iter().filter(|n| !self.rig.copies.contains_key(n));
        let below: Vec<_> = (0..own.map(|n| n.file_id).max().unwrap_or(0))
            .map(at)
            .filter(|n| *n != original && !names.iter().any(|x| x.file_id == n.file_id))
            .collect();
        let name = match place {
            Place::Below if !below.is_empty() => below[free % below.len()],
            Place::Below | Place::Above => at(top + 1),
            Place::Far(by) => at(top + 1_000 + by),
            Place::Generation => SegmentName {
                generation: original.generation + 1,
                ..original
            },
        };
        if self.rig.copies.contains_key(&name) {
            return;
        }
        if name.file_id == top + 1 {
            self.rig.close();
        }
        let bytes = self.rig.sealed[&original].clone();
        self.rig.put(name, &bytes);
        if !live.contains(&original) {
            OUTLIVED.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// `said` without the directory, and without a file id, which a copy makes higher.
    fn neutral(&self, said: String) -> String {
        let said = said.replace(&self.rig.w.dir, "");
        match said.split_once("segment ") {
            Some((a, b)) => format!(
                "{a}segment {}",
                b.trim_start_matches(|c: char| c.is_ascii_digit())
            ),
            None => said,
        }
    }

    /// Every answer of the held reader, refreshed, of a fresh one and of the store's own.
    fn answers(&self) -> Vec<String> {
        let fresh = match self.rig.try_reader() {
            Ok(r) => r,
            Err(e) => return vec![self.neutral(format!("open {e:?}"))],
        };
        let own = self.rig.store().reader();
        let held = self.held.refresh().map(|s| s.durable);
        let mut out = vec![self.neutral(format!("refresh {held:?}"))];
        for (who, r) in [("held", &self.held), ("fresh", &fresh), ("own", &own)] {
            let mut say = |what: &str, x: String| {
                out.push(format!("{who} {what}: {}", self.neutral(x)));
            };
            say("losses", format!("{:?}", r.losses()));
            say(
                "durable",
                format!("{:?}", r.snapshot().map(|s| s.state().durable)),
            );
            for &s in &self.rig.series {
                for view in [View::History, View::Current] {
                    let facts = r
                        .facts(s, at(-1_000)..at(100_000), view)
                        .and_then(|f| f.collect::<Result<Vec<_>, _>>());
                    say("facts", format!("{facts:?}"));
                }
                say("live", format!("{:?}", r.live(s)));
                say("at", format!("{:?}", r.at(s, at(0), View::Current)));
            }
        }
        out.push(format!("reports {:?}", self.rig.store().losses()));
        out
    }

    /// Health but for the strays and what follows the job's pace.
    fn health(&self) -> Vec<String> {
        match self.rig.store().health() {
            Health::Degraded { reasons } => reasons
                .iter()
                .filter(|r| {
                    !matches!(
                        r,
                        Reason::StrayFile { .. }
                            | Reason::CompactionBehind { .. }
                            | Reason::TreeBehind { .. }
                    )
                })
                .map(|r| format!("{r:?}"))
                .collect(),
            Health::Ok => Vec::new(),
            h => vec![format!("{h:?}")],
        }
    }
}

/// Q-4046: `live` still asks the log for a fact whose segment was released, in a store without copies too, when the
/// series directory's state holds only its position, which is a matter of timing. `live` is therefore compared only
/// while neither side gives that answer; `stray_copies.rs` compares it across a release where none is met.
fn live_of_a_released_segment(said: &str) -> bool {
    said.contains(" live: Err(NotAvailable")
        && (said.contains("was released") || said.contains("a log segment that may hold"))
}

fn same(history: &[Step]) -> Result<(), TestCaseError> {
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let mut plain = Side::new(&format!("strays-without-{n}"));
    let mut beside = Side::new(&format!("strays-with-{n}"));
    for (k, step) in history.iter().enumerate() {
        beside.copy(step);
        if beside.rig.store.is_none() {
            plain.rig.close();
        }
        let (a, b) = std::thread::scope(|s| {
            let a = s.spawn(|| plain.apply(step));
            let b = beside.apply(step);
            (a.join().unwrap(), b)
        });
        // The releases may have taken one a start more than the other.
        let wall = |s: &Side| s.rig.w.clock.wall().0;
        let ahead = wall(&beside) - wall(&plain);
        let behind = if ahead > 0 { &plain } else { &beside };
        behind
            .rig
            .w
            .clock
            .advance(Duration::from_nanos(ahead.unsigned_abs()));
        prop_assert!(b.is_ok(), "step {k} {step:?}: {:?}", b.err());
        prop_assert_eq!(a.unwrap(), b.unwrap(), "step {} {:?}", k, step);
        let (a, b) = (plain.answers(), beside.answers());
        for (a, b) in a.iter().zip(&b) {
            if live_of_a_released_segment(a) || live_of_a_released_segment(b) {
                continue;
            }
            prop_assert_eq!(a, b, "step {} {:?}", k, step);
        }
        prop_assert_eq!(a.len(), b.len());
        prop_assert_eq!(plain.health(), beside.health(), "step {} {:?}", k, step);
        let named = strays_in(&beside.rig.store().health());
        let put = beside.rig.copy_names();
        // A look at the whole directory names every copy; one put since shows at the next (Q-13694).
        if matches!(
            step,
            Step::Reopen | Step::Release | Step::Settle | Step::Copy(_, Place::Above, _)
        ) {
            prop_assert_eq!(named, put, "step {} {:?}", k, step);
        } else {
            prop_assert!(named.iter().all(|n| put.contains(n)), "step {k} {named:?}");
        }
    }
    beside.rig.copies_unchanged();
    Ok(())
}

fn runner() -> TestRunner {
    TestRunner::new(ProptestConfig {
        failure_persistence: None,
        // A case takes a third of a second or more, most of it waits for the store's threads.
        cases: ProptestConfig::default().cases.min(2_048),
        ..ProptestConfig::default()
    })
}

#[test]
fn every_answer_equals_that_of_the_store_without_copies() {
    runner()
        .run(&prop::collection::vec(step(), 1..12), |h| same(&h))
        .unwrap();
    assert!(
        OUTLIVED.load(Ordering::Relaxed) > 0,
        "no copy outlived its original"
    );
}

/// A call whose generated readings all repeat facts the store holds, alone and around a copy and a release.
#[test]
fn a_call_of_facts_the_store_holds_is_sealed_like_any_other() {
    let repeat = || Step::Emit(vec![(0, 0, 0)], false);
    same(&[repeat()]).unwrap();
    same(&[
        repeat(),
        Step::Copy(0, Place::Above, 0),
        Step::Release,
        repeat(),
    ])
    .unwrap();
}

/// A running store's writer has yet to issue the ids between its own segments and a copy far above them.
#[test]
fn a_copy_below_one_far_above_leaves_the_writer_its_next_ids() {
    same(&[
        Step::Copy(0, Place::Far(1), 0),
        Step::Copy(0, Place::Below, 2),
        Step::Seal,
        Step::Seal,
        Step::Seal,
    ])
    .unwrap();
}

/// Live staleness counts from the last call of the process (spec §5.4), so both stores start again for such a copy.
#[test]
fn a_copy_that_needs_the_store_closed_starts_both_stores_again() {
    let emit = || Step::Emit(vec![(0, 0, 0)], false);
    // The first copy takes id 0, the only free one, so the second needs the store closed.
    let copy = || Step::Copy(0, Place::Below, 0);
    same(&[copy(), emit(), emit(), emit(), emit(), copy()]).unwrap();
}

/// One changed byte of a copy, its original present or released: the opens refuse it, but for a header that no longer
/// decodes, which is left to the segment's own checks (`docs/format.md` A.12).
#[test]
fn a_copy_with_any_byte_changed_is_refused() {
    let mut r = Rig::with_sealed("strays-flipped", 3);
    let original = r.segments()[0];
    let bytes = r.sealed[&original].clone();
    let check = |r: &mut Rig| {
        r.close();
        let name = SegmentName {
            file_id: r.top() + 1,
            ..original
        };
        let held = std::cell::RefCell::new(&mut *r);
        runner()
            .run(&(any::<prop::sample::Index>(), 0u8..8), |(at, bit)| {
                let mut r = held.borrow_mut();
                let mut b = bytes.clone();
                let i = at.index(b.len());
                b[i] ^= 1 << bit;
                r.put(name, &b);
                let decodes =
                    kvik_log::header::FileHeader::decode(&b[..kvik_log::header::HEADER_LEN]);
                let opened = r.try_reader().map(|_| ());
                r.w.fs.remove_file(&r.path(name)).unwrap();
                r.copies.clear();
                if decodes.is_some() {
                    prop_assert!(
                        matches!(opened, Err(OpenError::Misnamed { .. })),
                        "{i}: {opened:?}"
                    );
                } else {
                    prop_assert!(opened.is_ok(), "{i}: {opened:?}");
                }
                Ok(())
            })
            .unwrap();
        r.reopen();
    };
    check(&mut r);
    r.release(original);
    check(&mut r);
}
