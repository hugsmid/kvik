//! The merge read and written by block against the whole merge (design tree-memory section 5 M5, step 7): the same
//! parts or a refusal for any plan, any split of the work into steps and any order of the inputs (T4), and the
//! roll-ups of T2 in what it publishes.

mod files;

use std::convert::Infallible;

use files::by_block::open;
use files::world::{World, check_rollups, empty_root, listing, params_of, part_of, world};
use files::{DAY, T0, part_header};
use kvik_log::header::FileHeader;
use kvik_tree::part::{self, Class, Entry, Part, PartFile, Run};
use kvik_tree::root::Root;
use kvik_tree::set::merge_stream::{At, MergeOut, MergeStream};
use kvik_tree::set::{Plan, QUARTER, merge, next_root, part_ref, visible};
use kvik_tree::{MINUTE, Params};
use proptest::prelude::*;

/// The outputs as pushed: per period, its place among the outputs and its runs.
#[derive(Default)]
struct Collect {
    outs: Vec<Option<(At, Vec<Run>)>>,
}

impl MergeOut for Collect {
    type Error = Infallible;

    fn push(&mut self, at: At, series: u64, level: u8, e: &Entry) -> Result<(), Infallible> {
        if self.outs.len() <= at.period {
            self.outs.resize_with(at.period + 1, || None);
        }
        let (seen, runs) = self.outs[at.period].get_or_insert_with(|| (at, Vec::new()));
        assert_eq!(*seen, at, "an output keeps its place");
        match runs.last_mut() {
            Some(r) if (r.series, r.level) == (series, level) => {
                assert!(r.entries.last().unwrap().start < e.start, "starts ascend");
                r.entries.push(e.clone());
            }
            last => {
                assert!(
                    last.is_none_or(|r| (r.series, r.level) < (series, level)),
                    "runs ascend"
                );
                runs.push(Run {
                    series,
                    level,
                    entries: vec![e.clone()],
                });
            }
        }
        Ok(())
    }

    fn held(&self) -> usize {
        0
    }
}

/// The streamed merge of `plan` over `parts` (inputs opened in the order given), stepped by `budgets` in turn.
fn streamed(
    root: &Root,
    parts: &[Part],
    plan: &Plan,
    budgets: &[usize],
    params: impl Fn(u64) -> Option<Params>,
) -> Result<Vec<Part>, String> {
    let files: Vec<PartFile> = parts
        .iter()
        .filter(|p| plan.inputs.contains(&p.header.file_id))
        .map(|p| open(&p.encode().unwrap()).0)
        .collect();
    let refs: Vec<&PartFile> = files.iter().collect();
    let mut s =
        MergeStream::new::<Infallible>(root, &refs, plan.clone()).map_err(|e| format!("{e:?}"))?;
    let mut out = Collect::default();
    let mut i = 0;
    while !s
        .step(&refs, &params, &mut out, budgets[i % budgets.len()])
        .map_err(|e| format!("{e:?}"))?
    {
        i += 1;
    }
    let template = part_header(0);
    let made: Vec<(At, Vec<Run>)> = out.outs.into_iter().flatten().collect();
    if let Some((at, _)) = made.first() {
        assert_eq!(at.outputs, made.len(), "every output announced is written");
    }
    Ok(made
        .into_iter()
        .map(|(at, runs)| {
            let (period_start, period_len) = plan.periods[at.period];
            Part {
                header: FileHeader {
                    kind: part::KIND,
                    file_id: root.next_file_id + at.ordinal as u64,
                    ..template
                },
                seq: s.seq(),
                class: Class::Merged,
                period_start,
                period_len,
                through: s.through(),
                levels: root.levels.clone(),
                runs,
            }
        })
        .collect())
}

fn periods() -> impl Strategy<Value = Vec<(i64, u64)>> {
    let q = QUARTER;
    prop_oneof![
        3 => Just(vec![(T0, DAY as u64)]),
        1 => Just(vec![(T0 - DAY, 3 * DAY as u64)]),
        2 => (1i64..96).prop_map(move |k| vec![(T0, (k * q) as u64), (T0 + k * q, (DAY - k * q) as u64)]),
        1 => (1i64..95).prop_map(move |k| vec![(T0, (k * q) as u64), (T0 + (k + 1) * q, (DAY - (k + 1) * q) as u64)]),
        1 => (1i64..12).prop_map(move |h| {
            let w = 120 * MINUTE;
            vec![(T0 - DAY, (DAY + h * w) as u64), (T0 + h * w, (DAY - h * w) as u64)]
        }),
    ]
}

fn plan_of(
    w: &World,
    lo: usize,
    hi: usize,
    rollups: bool,
    periods: Vec<(i64, u64)>,
    minute_from: i64,
) -> Plan {
    let mut seqs: Vec<u64> = w.root.parts.iter().map(|r| r.seq).collect();
    seqs.sort_unstable();
    let (a, b) = (seqs[lo % seqs.len()], seqs[hi % seqs.len()]);
    let (lo, hi) = if rollups {
        (seqs[0], *seqs.last().unwrap())
    } else {
        (a.min(b), a.max(b))
    };
    Plan {
        inputs: w
            .root
            .parts
            .iter()
            .filter(|r| (lo..=hi).contains(&r.seq))
            .map(|r| r.file_id)
            .collect(),
        periods,
        rollups,
        minute_from,
    }
}

proptest! {
    #[test]
    fn a_streamed_merge_equals_the_whole_merge_for_any_steps_and_input_order(
        w in prop_oneof![3 => world(true), 1 => world(false)],
        picks in (0usize..8, 0usize..8),
        rollups in any::<bool>(),
        trim in any::<bool>(),
        periods in periods(),
        minute_from in prop_oneof![
            Just(i64::MIN),
            (0i64..2_880).prop_map(|h| T0 + h * MINUTE / 2),
            (0i64..14).prop_map(|m| T0 + m * MINUTE),
        ],
        budgets in prop::collection::vec(prop_oneof![1usize..6, Just(usize::MAX)], 1..4),
        no_params in any::<bool>(),
    ) {
        let mut w = w;
        if trim {
            w.root.covered.retain(|c| c.level <= 2);
        }
        let plan = plan_of(&w, picks.0, picks.1, rollups, periods, minute_from);
        let params = |s: u64| if no_params && s == 3 { None } else { params_of(s) };
        let want = merge(&w.root, &w.parts, &plan, &part_header(0), params);
        let got = streamed(&w.root, &w.parts, &plan, &budgets, params);
        let mut reversed = w.parts.clone();
        reversed.reverse();
        let again = streamed(&w.root, &reversed, &plan, &[usize::MAX], params);
        match want {
            Ok(want) => {
                prop_assert_eq!(got.as_ref(), Ok(&want));
                prop_assert_eq!(again, Ok(want));
            }
            Err(e) => {
                prop_assert!(got.is_err(), "the whole merge refused with {e:?}, the stream gave {got:?}");
                prop_assert!(again.is_err());
            }
        }
    }

    #[test]
    fn a_streamed_merge_with_rollups_publishes_the_rollups_of_t2(
        w in world(true),
        budgets in prop::collection::vec(1usize..8, 1..3),
    ) {
        let mut w = w;
        w.root.covered.retain(|c| c.level <= 2);
        if visible(&w.root, &w.parts).is_err() {
            return Ok(());
        }
        let plan = plan_of(&w, 0, 0, true, vec![(T0, DAY as u64)], i64::MIN);
        let out = streamed(&w.root, &w.parts, &plan, &budgets, params_of).unwrap();
        let refs: Vec<_> = out.iter().map(|p| part_ref(p, &p.encode().unwrap())).collect();
        let next = next_root(&w.root, &plan, &refs, T0 + 5 * DAY);
        let mut after: Vec<Part> = w
            .parts
            .iter()
            .filter(|p| !plan.inputs.contains(&p.header.file_id))
            .cloned()
            .collect();
        after.extend(out);
        let got = visible(&next, &after).unwrap();
        check_rollups(&next, &got, &[1, 2, 3], |s| params_of(s).unwrap());
    }
}

#[test]
fn a_minute_ending_at_minute_from_is_dropped_by_the_streamed_merge_as_by_the_whole() {
    let parts = vec![part_of(
        10,
        1,
        &[(1, 1, 0, 0, 7), (1, 1, 1, 0, 8), (1, 1, 2, 0, 9)],
    )];
    let mut root = empty_root();
    listing(&mut root, &parts);
    let plan = Plan {
        inputs: vec![10],
        periods: vec![(T0, DAY as u64)],
        rollups: false,
        minute_from: T0 + 2 * MINUTE,
    };
    let want = merge(&root, &parts, &plan, &part_header(0), params_of).unwrap();
    assert_eq!(
        want[0].runs[0].entries.len(),
        1,
        "the minutes ending at or before the cut are dropped"
    );
    assert_eq!(streamed(&root, &parts, &plan, &[2], params_of), Ok(want));
}
