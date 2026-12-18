//! The set escalation (Q-11130) against the per-series path it replaced: same marks, same series, same order.

use proptest::prelude::*;

use super::*;

/// The per-series escalation, one pass over the keys each.
fn escalate_one(st: &mut State, series: u32) {
    let mut m = st.rebuild.remove(&series).unwrap_or_default();
    if st.key_count.remove(&series).is_some() {
        st.keys.retain(|k, x| {
            if k.0 == series {
                join(&mut m, *x);
            }
            k.0 != series
        });
    }
    if st.day_count.remove(&series).is_some() {
        let ds: Vec<Day> = st
            .days
            .range((series, i64::MIN)..=(series, i64::MAX))
            .map(|(d, _)| *d)
            .collect();
        for d in ds {
            join(&mut m, st.days.remove(&d).expect("listed"));
        }
    }
    st.rebuild.insert(series, m);
}

/// The day bound escalating one series at a time.
fn bound_one_by_one(st: &mut State) {
    let (keys_max, days_max) = st.bounds();
    if st.keys.len() > keys_max {
        let s = largest(widen(&st.key_count), st.keys.len(), keys_max / 2);
        st.fold_keys(&s.into_iter().collect());
    }
    if st.days.len() > days_max {
        for s in largest(widen(&st.day_count), st.days.len(), days_max / 2) {
            escalate_one(st, s);
        }
    }
}

/// The work bound recounting and escalating the series with most work, one per pass.
fn bound_work_one_by_one(st: &mut State, max: usize) -> Vec<u32> {
    let mut out = Vec::new();
    while st.work() > max {
        let mut by: HashMap<u32, usize> = HashMap::new();
        for (&id, &n) in &st.key_count {
            *by.entry(id).or_default() += n as usize;
        }
        for (&id, &n) in &st.day_count {
            *by.entry(id).or_default() += DAY_WORK * n as usize;
        }
        let Some((_, id)) = by
            .into_iter()
            .map(|(id, w)| (w, id))
            .max_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)))
        else {
            break;
        };
        escalate_one(st, id);
        out.push(id);
    }
    out
}

fn pos(s: u64) -> LogPos {
    LogPos {
        generation: 1,
        sequence: s,
    }
}

#[derive(Clone, Debug)]
enum Step {
    Begin(Vec<(u32, i64, i64)>),
    Settle(u32, i64, i64, u8),
    Rebuild(u32),
}

fn step() -> impl Strategy<Value = Step> {
    let key = (0..24u32, 0..5i64, 0..12i64);
    prop_oneof![
        6 => prop::collection::vec(key.clone(), 1..12).prop_map(Step::Begin),
        3 => (key, 0..3u8).prop_map(|((s, d, i), o)| Step::Settle(s, d, i, o)),
        1 => (0..24u32).prop_map(Step::Rebuild),
    ]
}

/// A set grown by `steps`, folding past `fold` keys and never escalating.
fn grown(steps: &[Step], fold: usize) -> State {
    let mut st = State {
        bounds: Some((fold, usize::MAX)),
        ..State::default()
    };
    let key = |s: u32, d: i64, i: i64| (s, d * DAY + i * QUARTER);
    for (n, step) in steps.iter().enumerate() {
        match step {
            Step::Begin(ks) => {
                for &(s, d, i) in ks {
                    st.mark(key(s, d, i)).pending += 1;
                }
                st.bound();
            }
            Step::Settle(s, d, i, o) => {
                let last = match o {
                    0 => Ok(Some(pos(n as u64 + 1))),
                    1 => Ok(None),
                    _ => Err(()),
                };
                st.settle_at(key(*s, *d, *i), |m| m.settle(last));
            }
            Step::Rebuild(s) => {
                st.escalate(*s);
                st.rebuild.get_mut(s).expect("escalated").pending += 1;
            }
        }
    }
    st
}

proptest! {
    #[test]
    fn the_set_escalation_of_the_day_bound_ends_as_escalating_one_series_at_a_time(
        steps in prop::collection::vec(step(), 1..60),
        fold in 4..40usize,
        days in 0..16usize,
    ) {
        let mut st = grown(&steps, fold);
        st.bounds = Some((fold, days));
        let mut old = st.clone();
        st.bound();
        bound_one_by_one(&mut old);
        prop_assert_eq!(st, old);
    }

    #[test]
    fn the_work_bound_escalates_the_same_series_in_the_same_order_as_one_per_pass(
        steps in prop::collection::vec(step(), 1..60),
        fold in 4..40usize,
        max in 0..600usize,
    ) {
        let mut st = grown(&steps, fold);
        let mut old = st.clone();
        let got = st.bound_work(max);
        let want = bound_work_one_by_one(&mut old, max);
        prop_assert_eq!(got, want);
        prop_assert_eq!(st, old);
    }
}
