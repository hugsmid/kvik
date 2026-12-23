//! Conditions routed before and after a release, over the number and kinds of the starts that follow it (spec §3
//! Seeded start, Q-13618): whichever file a start takes a series' newest fact from, both backends deliver the same.

use super::release::{part_config, parts};
use super::*;

const RELEASE: Step = Step::Release { away: false };
const STARTS: usize = 4;

/// The history [`Shape::steps`] gives; a condition kind `k` watches series `k % 3`.
#[derive(Clone, Debug)]
struct Shape {
    /// The first segment's reading of each series, by series.
    released: [Option<u8>; 3],
    /// A condition routed in slot 0 before the release, and whether it is drained there.
    before: Option<(u8, bool)>,
    /// The reading that stays in the log.
    kept: (usize, u8),
    starts: Vec<Step>,
    /// The condition routed in slot 1 after the starts.
    after: u8,
    last: (usize, u8),
}

impl Shape {
    fn steps(&self) -> Vec<Step> {
        let mut out: Vec<Step> = (0..3)
            .filter_map(|i| self.released[i].map(|v| Step::Emit(i, v)))
            .collect();
        if let Some((k, drained)) = self.before {
            out.push(Step::Route(0, k));
            if drained {
                out.push(Step::Drain(0, 5));
            }
        }
        out.extend([RELEASE, Step::Emit(self.kept.0, self.kept.1), RELEASE]);
        out.extend(self.starts.iter().cloned());
        out.extend([
            Step::Route(1, self.after),
            Step::Drain(1, 5),
            Step::Emit(self.last.0, self.last.1),
            Step::Drain(1, 5),
        ]);
        out
    }

    /// The first start writes a series directory without a seed, and a later one may seed from it.
    fn starts_after_a_power_loss(&self) -> bool {
        let power = |s: &Step| matches!(s, Step::Crash { power: true, .. });
        self.starts.iter().rev().skip(1).any(power)
    }

    /// The condition routed last watches a series whose only reading, above its threshold, is released.
    fn watches_a_released_high_reading(&self) -> bool {
        let i = usize::from(self.after) % 3;
        self.released[i].is_some_and(|v| v >= 6) && self.kept.0 != i
    }
}

fn shapes() -> impl Strategy<Value = Shape> {
    let value = || prop_oneof![0u8..6, 6u8..8];
    let condition = || 4u8..6;
    let start = prop_oneof![
        Just(Step::Restart),
        (0u8..16, any::<bool>(), 0u8..3).prop_map(|(ops, power, lose)| Step::Crash {
            ops,
            power,
            lose
        }),
    ];
    let starts = (0..=STARTS).prop_flat_map(move |n| prop::collection::vec(start.clone(), n));
    (
        (
            prop::sample::subsequence(vec![0usize, 1, 2], 1..=3),
            prop::array::uniform3(value()),
        ),
        prop::option::of((condition(), any::<bool>())),
        (prop_oneof![3 => Just(0usize), 1 => 1usize..3], value()),
        starts,
        condition(),
        (0usize..3, value()),
    )
        .prop_map(|((series, values), before, kept, starts, after, last)| {
            let mut released = [None; 3];
            for i in series {
                released[i] = Some(values[i]);
            }
            Shape {
                released,
                before,
                kept,
                starts,
                after,
                last,
            }
        })
}

#[derive(Default)]
struct Reached {
    counts: [AtomicU64; STARTS + 1],
    clean: AtomicU64,
    killed: AtomicU64,
    power: AtomicU64,
    before: AtomicU64,
    only_after: AtomicU64,
    /// A start follows a power loss, and the condition routed then fires on a released reading.
    fired: AtomicU64,
}

fn triggers_of(out: &[String], c: &str) -> usize {
    let line = format!("{c}: trigger");
    out.iter().filter(|l| l.starts_with(&line)).count()
}

impl Reached {
    fn add(&self, s: &Shape, out: &[String]) {
        let one = |a: &AtomicU64, yes: bool| a.fetch_add(u64::from(yes), Ordering::Relaxed);
        one(&self.counts[s.starts.len()], true);
        for start in &s.starts {
            one(&self.clean, matches!(start, Step::Restart));
            one(
                &self.killed,
                matches!(start, Step::Crash { power: false, .. }),
            );
            one(
                &self.power,
                matches!(start, Step::Crash { power: true, .. }),
            );
        }
        one(&self.before, s.before.is_some());
        one(&self.only_after, s.before.is_none());
        one(
            &self.fired,
            s.starts_after_a_power_loss()
                && s.watches_a_released_high_reading()
                && triggers_of(out, "c1") > 0,
        );
    }

    fn floors(self) {
        let n = |a: AtomicU64| a.into_inner();
        for (k, c) in self.counts.into_iter().enumerate() {
            assert!(n(c) > 0, "some release is followed by {k} starts");
        }
        assert!(n(self.clean) > 0, "some start is clean");
        assert!(n(self.killed) > 0, "some start follows a kill");
        assert!(n(self.power) > 0, "some start follows a power loss");
        assert!(n(self.before) > 0, "some condition is routed before");
        assert!(n(self.only_after) > 0, "some is routed after alone");
        assert!(
            n(self.fired) > 0,
            "some condition routed two starts after a power loss fires on a released reading"
        );
    }
}

fn conditions_follow_the_model(part: u32) {
    let Some(config) = part_config(part) else {
        return;
    };
    let cases = config.cases;
    let (t, reached) = (Tally::default(), Reached::default());
    TestRunner::new(config)
        .run(&shapes(), |s| {
            let (m, d) = history_on_both(&s.steps(), &t, Compare::Lag);
            reached.add(&s, &d);
            prop_assert_eq!(m, d);
            Ok(())
        })
        .unwrap();
    // About 1 case in 13 reaches the rarest floor.
    if cases >= 128 {
        reached.floors();
    }
}

parts! {
    conditions_follow_the_model:
    conditions_after_a_release_follow_the_model_over_any_starts_1: 1,
    conditions_after_a_release_follow_the_model_over_any_starts_2: 2,
    conditions_after_a_release_follow_the_model_over_any_starts_3: 3,
    conditions_after_a_release_follow_the_model_over_any_starts_4: 4,
}

#[test]
fn conditions_routed_before_and_after_a_release_agree_after_each_number_of_starts() {
    let power_loss = Step::Crash {
        ops: 0,
        power: true,
        lose: 0,
    };
    let of = |first: &Step, then: &Step, n: usize| {
        let mut starts = vec![then.clone(); n];
        starts[0] = first.clone();
        starts
    };
    let mut all = vec![Vec::new()];
    for n in [1, 2, 4] {
        all.push(of(&Step::Restart, &Step::Restart, n));
        all.push(of(&power_loss, &power_loss, n));
        if n > 1 {
            all.push(of(&power_loss, &Step::Restart, n));
        }
    }
    let mut failed = Vec::new();
    for starts in all {
        let s = Shape {
            released: [None, None, Some(6)],
            before: Some((5, true)),
            kept: (0, 0),
            starts,
            after: 5,
            last: (2, 0),
        };
        let (m, d) = history_on_both(&s.steps(), &Tally::default(), Compare::Lag);
        if m != d || triggers_of(&d, "c1") != 2 {
            failed.push(format!("{:?}\nmodel {m:?}\ndurable {d:?}", s.starts));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n\n"));
}
