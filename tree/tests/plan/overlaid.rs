//! When late data merges a settled period again (Q-12766 to Q-12768).

use kvik_tree::set::Tier;

use super::*;

/// A settled 52-week period long past its due time, its cover whole at every level.
const YEAR: i64 = 364 * DAY;

fn year_start() -> i64 {
    Tier::Weeks52.period(T0).unwrap().0
}

fn sized(r: PartRef, byte_len: u64) -> PartRef {
    PartRef { byte_len, ..r }
}

/// The plans over the settled 52 weeks holding `parts`.
fn year_plans(mut parts: Vec<PartRef>) -> Vec<Plan> {
    let y = year_start();
    parts.sort_by_key(|r| r.file_id);
    let cov = (2..=4).map(|l| all(l, y, y + YEAR)).collect();
    let root = root_with(parts, cov);
    let now = y + 2 * YEAR;
    let plans = plan(&root, now, &POLICY);
    assert_eq!(plans, plan(&root, now, &POLICY), "a pure function");
    plans
}

fn year_part(file_id: u64, seq: u64, byte_len: u64) -> PartRef {
    sized(
        pref(file_id, seq, Class::Merged, year_start(), YEAR),
        byte_len,
    )
}

/// One late delta for each of `bytes`, a day each.
fn late_days(bytes: &[u64]) -> Vec<PartRef> {
    let day = |i: usize| year_start() + i as i64 * DAY;
    (bytes.iter().enumerate())
        .map(|(i, &b)| {
            let id = 10 + i as u64;
            sized(pref(id, id, Class::Delta, day(i), DAY), b)
        })
        .collect()
}

fn takes(plans: &[Plan], id: u64) -> bool {
    plans.iter().any(|p| p.inputs.contains(&id))
}

#[test]
fn a_trickle_of_old_late_data_rewrites_a_year_part_once_per_eighth() {
    let with = |bytes: &[u64]| {
        let mut v = late_days(bytes);
        v.push(year_part(1, 1, 80_000));
        year_plans(v)
    };
    for n in 1..10 {
        assert!(with(&vec![1_000; n]).is_empty(), "{n} late days");
    }
    let mut bytes = vec![1_000; 10];
    bytes[9] = 999;
    assert!(with(&bytes).is_empty(), "a byte below an eighth");
    bytes[9] = 1_000;
    let p = with(&bytes);
    assert_eq!(p.len(), 1);
    assert!(p[0].rollups && takes(&p, 1) && p[0].inputs.len() == 11);
}

#[test]
fn a_merged_period_overlaid_by_thirty_three_small_parts_is_merged_again_and_by_thirty_two_is_not() {
    let with = |n: usize| {
        let mut v = late_days(&vec![1; n]);
        v.push(year_part(1, 1, 1_000_000));
        year_plans(v)
    };
    assert!(with(32).is_empty());
    let p = with(33);
    assert!(p.len() == 1 && p[0].rollups && p[0].inputs.len() == 34);
}

#[test]
fn four_large_parts_over_a_merged_period_wait_and_a_fifth_merges_it() {
    let with = |n: usize| {
        let mut v = late_days(&vec![1_000; n]);
        v.push(year_part(1, 1, 1_000));
        year_plans(v)
    };
    assert!(with(4).is_empty());
    assert!(takes(&with(5), 1));
}

#[test]
fn the_largest_part_of_a_period_is_its_base() {
    let mut v = late_days(&[10; 5]);
    v.push(year_part(1, 1, 1_000_000));
    v.push(year_part(2, 2, 10));
    assert!(
        year_plans(v.clone()).is_empty(),
        "the small part is an overlay, not a base under a large one"
    );
    v.push(year_part(3, 3, 125_000 - 60));
    assert!(takes(&year_plans(v), 1));
}

#[test]
fn a_larger_day_part_starting_with_its_week_is_overlay_not_the_base_of_the_week() {
    let w = year_start();
    let mut parts = vec![
        sized(pref(1, 1, Class::Merged, w, 7 * DAY), 1_000),
        sized(pref(2, 2, Class::Merged, w, DAY), 2_000),
    ];
    parts.extend(late_days(&[1; 5]).split_off(1));
    let cov = (2..=4).map(|l| all(l, w, w + 7 * DAY)).collect();
    let p = plan(&root_with(parts, cov), w + 21 * DAY, &POLICY);
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].inputs, vec![1, 2, 11, 12, 13, 14]);
}

#[test]
fn a_delta_larger_than_every_merged_part_of_its_day_counts_as_overlay_not_as_base() {
    let cov = (2..=4).map(|l| all(l, T0, T0 + DAY)).collect();
    let mut parts: Vec<PartRef> = (1..=5)
        .map(|i| pref(i, i, Class::Merged, T0, DAY))
        .collect();
    parts.push(sized(pref(6, 6, Class::Delta, T0, DAY), 1_000_000));
    let p = plan(&root_with(parts, cov), T0 + 3 * DAY, &POLICY);
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].inputs, vec![1, 2, 3, 4, 5, 6]);
}

#[test]
fn equal_parts_of_one_period_give_one_plan_whatever_their_order() {
    let parts: Vec<PartRef> = (1..=6).map(|i| year_part(i, i, 1_000)).collect();
    let y = year_start();
    let cov: Vec<Covered> = (2..=4).map(|l| all(l, y, y + YEAR)).collect();
    let mut reversed = parts.clone();
    reversed.reverse();
    let of = |v: Vec<PartRef>| plan(&root_with(v, cov.clone()), y + 2 * YEAR, &POLICY);
    let p = of(parts);
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].inputs, vec![1, 2, 3, 4, 5, 6]);
    assert_eq!(p, of(reversed));
}

#[test]
fn overlay_bytes_near_the_greatest_length_do_not_overflow() {
    let mut v = late_days(&[u64::MAX; 5]);
    v.push(year_part(1, 1, u64::MAX));
    assert!(takes(&year_plans(v), 1));
    let mut v = late_days(&[u64::MAX / 64; 5]);
    v.push(year_part(1, 1, u64::MAX));
    assert!(year_plans(v).is_empty());
}

#[test]
fn a_capped_batch_leaves_enough_parts_that_the_period_is_merged_again_whatever_their_bytes() {
    let first = year_plans((1..=70).map(|i| year_part(i, i, 1_000)).collect());
    assert_eq!(first.len(), 1);
    assert!(!first[0].rollups);
    let taken = first[0].inputs.len() as u64;
    assert_eq!(first[0].inputs, (1..=taken).collect::<Vec<_>>());
    let mut left: Vec<PartRef> = (taken + 1..=70).map(|i| year_part(i, i, 1)).collect();
    left.push(year_part(100, taken, 1_000_000));
    let last = year_plans(left.clone());
    assert_eq!(last.len(), 1);
    assert!(last[0].rollups && last[0].inputs.len() == left.len());
}

/// `root`'s parts once `p`'s output, of its inputs' bytes and highest `seq`, takes their place; the bytes written.
fn merge(parts: &mut Vec<PartRef>, p: &Plan, id: u64) -> u64 {
    let ins: Vec<PartRef> = (parts.iter())
        .filter(|r| p.inputs.contains(&r.file_id))
        .copied()
        .collect();
    let seq = ins.iter().map(|r| r.seq).max().unwrap();
    let bytes = ins.iter().map(|r| r.byte_len).sum();
    parts.retain(|r| !p.inputs.contains(&r.file_id));
    parts.push(year_part(id, seq, bytes));
    bytes
}

/// Q-12768: a checkpoint's parts of `n` late days over a period at rest at its most parts.
#[test]
fn a_burst_of_late_days_over_a_period_at_rest_writes_the_base_once() {
    const BASE: u64 = 9_000_000;
    for n in [20, 31, 32, 40, 200] {
        let mut parts = late_days(&vec![300; 32 + n]);
        for r in &mut parts[32..] {
            r.seq = 50;
        }
        parts.push(year_part(1, 1, BASE));
        assert!(year_plans(parts[..32].iter().chain(parts.last()).copied().collect()).is_empty());
        let (mut written, mut passes, mut whole) = (0, 0, false);
        while let [p] = &year_plans(parts.clone())[..] {
            whole = p.rollups;
            passes += 1;
            assert!(passes < 20, "{n}: no rest");
            written += merge(&mut parts, p, 1_000 + passes);
        }
        assert!(whole, "{n}: the last merge writes the roll-ups");
        assert!(written * 10 < BASE * 11, "{n}: {written}");
        assert!(parts.len() <= 33, "{n}: {}", parts.len());
    }
}

/// Parts of the seqs of `seqs`, ascending, each a byte but the base, at `base` of them.
fn around(seqs: &[u64], base: usize, bytes: u64) -> Vec<PartRef> {
    let part = |(i, &seq): (usize, &u64)| {
        let r = year_part(1 + i as u64, seq, 1);
        if i == base { sized(r, bytes) } else { r }
    };
    seqs.iter().enumerate().map(part).collect()
}

#[test]
fn a_capped_batch_never_takes_the_base_with_less_than_its_bytes_and_splits_no_seq() {
    let first = |seqs: &[u64], base, bytes| {
        let parts = around(seqs, base, bytes);
        let mut p = year_plans(parts.clone());
        assert_eq!(p.len(), 1);
        let mut back = parts;
        back.reverse();
        let y = year_start();
        let cov = (2..=4).map(|l| all(l, y, y + YEAR)).collect();
        assert_eq!(plan(&root_with(back, cov), y + 2 * YEAR, &POLICY), p);
        let p = p.remove(0);
        assert_eq!(p.rollups, p.inputs.len() == seqs.len());
        (p.inputs[0], p.inputs[p.inputs.len() - 1], p.inputs.len())
    };
    let seqs: Vec<u64> = (1..=70).collect();
    // Of 70 parts a batch takes at most 37.
    assert_eq!(first(&seqs, 0, 1_000), (2, 38, 37), "the base first");
    assert_eq!(first(&seqs, 20, 1_000), (22, 58, 37), "in the middle");
    assert_eq!(
        first(&seqs, 36, 1_000),
        (1, 36, 36),
        "the longer side is below"
    );
    assert_eq!(
        first(&seqs, 69, 1_000),
        (1, 37, 37),
        "last: never in the run"
    );
    assert_eq!(
        first(&seqs, 20, 36),
        (1, 37, 37),
        "no more than the rest's bytes"
    );
    assert_eq!(first(&seqs, 20, 37), (22, 58, 37));

    let tied = |r: std::ops::Range<usize>| {
        let mut s = seqs.clone();
        let seq = s[r.start];
        s[r].fill(seq);
        s
    };
    assert_eq!(
        first(&tied(18..24), 20, 1_000),
        (25, 61, 37),
        "tied with the base"
    );
    assert_eq!(first(&tied(30..37), 36, 1_000), (38, 70, 33), "from below");
    assert_eq!(first(&tied(34..37), 36, 1_000), (1, 34, 34), "from above");
    assert_eq!(first(&tied(50..60), 0, 1_000), (2, 38, 37));
    assert_eq!(
        first(&tied(30..60), 0, 1_000),
        (2, 30, 29),
        "cut before a tie"
    );
    assert_eq!(
        first(&tied(1..40), 0, 1_000),
        (1, 70, 70),
        "a tie fills the batch"
    );
    assert_eq!(first(&tied(2..41), 0, 1_000), (1, 70, 70), "all but one");
}

/// Equal parts that each outweigh the rest of a batch: the plan is the same in any order.
#[test]
fn two_bases_of_one_size_give_one_batch_whatever_their_order() {
    let mut parts = around(&(1..=70).collect::<Vec<_>>(), 5, 1_000);
    parts[50].byte_len = 1_000;
    let y = year_start();
    let cov: Vec<Covered> = (2..=4).map(|l| all(l, y, y + YEAR)).collect();
    let of = |v: Vec<PartRef>| plan(&root_with(v, cov.clone()), y + 2 * YEAR, &POLICY);
    let p = of(parts.clone());
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].inputs, (7..=43).collect::<Vec<_>>());
    parts.reverse();
    assert_eq!(p, of(parts));
}
