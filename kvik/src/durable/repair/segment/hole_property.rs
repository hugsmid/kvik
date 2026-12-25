//! Whatever is zeroed, cut or removed, every position ends up in a verified batch, in a compacted file or in a recorded
//! loss, and in no loss that one of the others holds (`docs/spec.md` §8 Corrupt block; I-9, I-16).

use std::sync::OnceLock;

use proptest::prelude::*;

use super::tests::{Base, Direct, Kept, base};
use super::*;

#[derive(Clone, Copy, Debug)]
pub(super) enum Harm {
    Zero,
    /// Cut at this share, in 256ths, of the file.
    Cut(u8),
    Remove,
}

fn harm() -> impl Strategy<Value = Harm> {
    prop_oneof![
        Just(Harm::Zero),
        any::<u8>().prop_map(Harm::Cut),
        Just(Harm::Remove),
    ]
}

/// One or two harmed segments, by index among those that may be harmed; the lowest is one case in three.
pub(super) fn harms() -> impl Strategy<Value = Vec<(usize, Harm)>> {
    let at = prop_oneof![1 => Just(0usize), 2 => 1..5usize];
    prop::collection::vec((at, harm()), 1..=2)
}

pub(super) fn listing() -> impl Strategy<Value = Kept> {
    prop_oneof![
        Just(Kept::Unlisted),
        Just(Kept::Listed),
        Just(Kept::Compacted),
        Just(Kept::Part),
    ]
}

fn of(kept: Kept) -> Base {
    static BASES: [OnceLock<Base>; 4] = [const { OnceLock::new() }; 4];
    BASES[kept as usize]
        .get_or_init(|| base("property", kept))
        .fork()
}

/// Of [`Kept::Part`], the segments up to the lowest harmed one are listed first: what is above it is not.
pub(super) fn apply(b: &Base, kept: Kept, harms: &[(usize, Harm)]) {
    if kept == Kept::Part {
        b.list(harms.iter().map(|h| h.0 + 1).min().unwrap_or(0));
    }
    for &(i, h) in harms {
        let f = b.segments[i].0;
        let Some(bytes) = b.bytes(f) else { continue };
        match h {
            Harm::Zero => b.zero(f),
            Harm::Cut(share) => b.cut(f, bytes.len() as u64 * u64::from(share) / 256),
            Harm::Remove => drop(b.remove(f)),
        }
    }
}

/// Reads, examines and waits as long as a harmed neighbour may take after the other.
pub(super) fn settle(d: &mut Direct, seeded: bool) {
    for _ in 0..3 {
        d.read(seeded);
        d.run();
        for secs in [10, 20, 40, 80] {
            d.wait(secs);
        }
    }
}

proptest! {
    #[test]
    fn every_position_is_held_served_or_recorded_lost_and_no_loss_is_of_one_that_is_kept(
        kept in listing(),
        harms in harms(),
        seeded in any::<bool>(),
        crash in prop::option::of(0..8usize),
    ) {
        let b = of(kept);
        apply(&b, kept, &harms);
        let mut kept_too = b.held();
        if kept == Kept::Compacted {
            kept_too.push((1, b.segments[2].1.1));
        }
        if let Some(n) = crash {
            // Each append is a write and a sync; the readers write leases of their own.
            let mut d = b.start(false);
            d.read(seeded);
            d.run();
            d.b.fs.crash_after(n);
            d.wait(10);
            d.wait(20);
            d.b.fs.restart();
        }
        let mut d = b.start(false);
        settle(&mut d, seeded);
        let lost = b.lost();
        prop_assert_eq!(within(&lost, &kept_too), vec![], "recorded and kept: {:?}", lost);
        let all = vec![(1, b.segments.last().unwrap().1.1)];
        let silent = minus(minus(all, &kept_too), &lost);
        prop_assert_eq!(silent, vec![], "recorded: {:?}", lost);
    }
}
