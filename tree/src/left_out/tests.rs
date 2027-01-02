use std::collections::BTreeSet;

use kvik_log::manifest::LossCause;
use proptest::prelude::*;

use super::*;

fn at(generation: u32, sequence: u64) -> Position {
    Position {
        generation,
        sequence,
    }
}

const G: u32 = 3;

fn range(first: u64, last: u64) -> LostRange {
    LostRange {
        identity: (G, first),
        first: (G, first),
        last: (G, last),
        file_id: 1,
        offset: 0,
        length: 1,
        cause: LossCause::Corruption,
        boot_id: [0; 16],
        id_floor: 0,
        time_before: None,
        time_after: None,
        extends: false,
        stamp: None,
        positions: None,
    }
}

fn of_file(file_id: u64, first: u64, last: u64) -> LostRange {
    LostRange {
        file_id,
        positions: Some(4),
        ..range(first, last)
    }
}

type Pairs<'a> = &'a [(u64, u64)];

fn left_out(recorded: Pairs, found: Pairs, whole: Pairs) -> LeftOut {
    let recorded: Vec<_> = recorded.iter().map(|&(a, z)| range(a, z)).collect();
    let mut read = Spans::default();
    for &(a, z) in whole {
        read.add(at(G, a), at(G, z));
    }
    let found = found.iter().map(|&(a, z)| (at(G, a), at(G, z)));
    LeftOut::new(&recorded, found, &read)
}

const END: Position = Position {
    generation: u32::MAX,
    sequence: u64::MAX,
};

#[test]
fn the_hash_is_of_positions_not_of_records() {
    let one = left_out(&[(10, 19), (30, 30)], &[], &[]);
    for (recorded, found) in [
        (&[(10, 14), (15, 19), (30, 30)][..], &[][..]),
        (&[(30, 30), (10, 19), (10, 19)], &[]),
        (&[(12, 19), (30, 30), (10, 15)], &[]),
        (&[(30, 30)], &[(10, 19)]),
        (&[(10, 12), (30, 30)], &[(13, 19)]),
        (&[], &[(30, 30), (10, 19)]),
    ] {
        let other = left_out(recorded, found, &[]);
        assert_eq!(other, one, "{recorded:?} {found:?}");
        assert_eq!(other.hash_at(END), one.hash_at(END));
    }
    let mut extended = range(10, 19);
    extended.extends = true;
    extended.identity = (G, 1);
    let extended = LeftOut::new(&[extended, range(30, 30)], [], &Spans::default());
    assert_eq!(extended.hash_at(END), one.hash_at(END));
}

#[test]
fn a_swap_of_two_ranges_and_a_partly_read_range_change_the_hash() {
    let two = &[(10, 19), (30, 39)];
    let of = |whole| left_out(two, &[], whole).hash_at(END);
    let hashes = [
        of(&[]),
        of(&[(10, 19)]),
        of(&[(30, 39)]),
        of(&[(10, 14)]),
        of(&[(15, 19)]),
        of(&[(10, 19), (30, 39)]),
    ];
    let distinct: BTreeSet<_> = hashes.iter().collect();
    assert_eq!(distinct.len(), hashes.len(), "{hashes:?}");
    assert_eq!(hashes[5], 0, "all read whole");
    assert_eq!(of(&[(5, 9), (20, 29)]), hashes[0], "beside them");
    assert_eq!(of(&[(5, 14)]), hashes[3], "a batch that begins before it");
    let found = left_out(&[], two, &[(10, 19)]).hash_at(END);
    assert_eq!(found, hashes[1], "a loss found");
}

#[test]
fn positions_above_k_do_not_count() {
    let set = left_out(&[(10, 19), (30, 39)], &[], &[]);
    let cut = |recorded, k| {
        (
            set.hash_at(at(G, k)),
            left_out(recorded, &[], &[]).hash_at(END),
        )
    };
    assert_eq!(set.hash_at(at(G, 9)), 0);
    for (recorded, k) in [
        (&[(10, 10)][..], 10),
        (&[(10, 15)], 15),
        (&[(10, 19)], 19),
        (&[(10, 19)], 29),
        (&[(10, 19), (30, 30)], 30),
        (&[(10, 19), (30, 39)], 100),
    ] {
        let (got, want) = cut(recorded, k);
        assert_eq!(got, want, "a range that straddles {k} is clipped");
    }
    assert_eq!(set.hash_at(at(G - 1, u64::MAX)), 0);
    assert_eq!(set.hash_at(at(G + 1, 0)), set.hash_at(END));
}

#[test]
fn a_record_of_a_compacted_file_is_left_out_whatever_reads_whole() {
    let none = Spans::default();
    let mut whole = Spans::default();
    whole.add(at(G, 0), at(G, 99));
    let file = [of_file(9, 10, 19)];
    let one = LeftOut::new(&file, [], &none);
    assert_eq!(LeftOut::new(&file, [], &whole), one);
    assert_eq!(one.hash_at(at(G, 9)), 0);
    assert_ne!(one.hash_at(at(G, 10)), 0);
    assert_eq!(one.hash_at(at(G, 10)), one.hash_at(END), "never clipped");
    let twice = [file[0].clone(), file[0].clone()];
    assert_eq!(LeftOut::new(&twice, [], &none), one);
    let log = LeftOut::new(&[range(10, 19)], [], &none);
    let other = LeftOut::new(&[of_file(8, 10, 19)], [], &none);
    let both = LeftOut::new(&[file[0].clone(), range(10, 19)], [], &none);
    let hashes = [&one, &log, &other, &both].map(|l| l.hash_at(END));
    let distinct: BTreeSet<_> = hashes.iter().collect();
    assert_eq!(distinct.len(), 4, "{hashes:?}");
}

#[test]
fn nothing_left_out_is_zero_and_no_set_hashes_to_an_older_count() {
    assert_eq!(left_out(&[], &[], &[]).hash_at(END), 0);
    assert_eq!(
        left_out(&[(10, 19)], &[(12, 14)], &[(10, 19)]).hash_at(END),
        0
    );
    assert_eq!(
        left_out(&[(19, 10)], &[], &[]).hash_at(END),
        0,
        "no position"
    );
    for first in 0..2_000 {
        let hash = left_out(&[(first, first + 3)], &[], &[]).hash_at(END);
        assert!(hash >= 1 << 31, "{first}: {hash}");
    }
}

/// The bytes of `format-tree.md` T.12 Losses, put together by hand.
#[test]
fn the_hash_input_is_the_formats() {
    let recorded = [range(0x0102, 0x0304), of_file(0x77, 5, 6)];
    let set = LeftOut::new(&recorded, [], &Spans::default());
    let mut bytes = vec![1];
    bytes.extend([3, 0, 0, 0, 2, 1, 0, 0, 0, 0, 0, 0]);
    bytes.extend([3, 0, 0, 0, 0, 3, 0, 0, 0, 0, 0, 0]);
    bytes.push(2);
    bytes.extend([3, 0, 0, 0, 5, 0, 0, 0, 0, 0, 0, 0]);
    bytes.extend([3, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0]);
    bytes.extend([0x77, 0, 0, 0, 0, 0, 0, 0]);
    bytes.extend([4, 0, 0, 0, 0, 0, 0, 0]);
    let hash = set.hash_at(at(G, 0x0300));
    assert_eq!(hash, crc32c(&bytes) | 0x8000_0000);
    let one = Position {
        generation: 0,
        sequence: 1,
    };
    let mut first = Spans::default();
    first.add(one, one);
    let first = LeftOut::new(&[], first.iter(), &Spans::default());
    assert_eq!(first.hash_at(one), 0xcdfa_fe87, "the example");
    assert_eq!(hash, 0xd92f_760d);
}

/// Taking a batch away leaves its neighbours, and touching spans are one.
#[test]
fn spans_are_split_and_joined_by_position() {
    let pairs = |s: &Spans| {
        s.iter()
            .map(|(a, z)| (a.sequence, z.sequence))
            .collect::<Vec<_>>()
    };
    let mut s = Spans::default();
    assert!(s.add(at(G, 10), at(G, 19)));
    assert!(!s.add(at(G, 12), at(G, 19)));
    assert!(s.remove(at(G, 13), at(G, 14)));
    assert_eq!(pairs(&s), [(10, 12), (15, 19)]);
    assert!(!s.remove(at(G, 13), at(G, 14)));
    assert!(!s.reaches(at(G, 13), at(G, 14)) && s.reaches(at(G, 14), at(G, 15)));
    assert!(s.add(at(G, 13), at(G, 14)));
    assert_eq!(pairs(&s), [(10, 19)]);
    assert!(s.remove(at(G, 0), at(G, 10)) && s.remove(at(G, 19), at(G, u64::MAX)));
    assert_eq!(pairs(&s), [(11, 18)]);
    assert!(!s.add(at(G, 5), at(G, 4)) && !s.remove(at(G, 15), at(G, 14)));
    assert!(s.remove(at(G, 11), at(G, 18)) && s.is_empty());
    assert!(s.add(at(u32::MAX, u64::MAX), at(u32::MAX, u64::MAX)));
}

/// Ranges lost, `.2` as found and not recorded, and ranges read whole.
type Told = (Vec<(u64, u64, bool)>, Vec<(u64, u64)>);

/// Ranges of any split, order and source.
fn told() -> impl Strategy<Value = Told> {
    let lost = prop::collection::vec((0u64..40, 0u64..8, any::<bool>()), 0..8);
    let whole = prop::collection::vec((0u64..40, 0u64..5), 0..4);
    (lost, whole).prop_map(|(lost, whole)| {
        (
            lost.into_iter().map(|(a, n, f)| (a, a + n, f)).collect(),
            whole.into_iter().map(|(a, n)| (a, a + n)).collect(),
        )
    })
}

fn positions((lost, whole): &Told, k: u64) -> BTreeSet<u64> {
    let read = |p: &u64| whole.iter().any(|&(a, z)| a <= *p && *p <= z);
    let all = lost.iter().flat_map(|&(a, z, _)| a..=z);
    all.filter(|p| *p <= k && !read(p)).collect()
}

fn build((lost, whole): &Told) -> LeftOut {
    let of = |f: bool| {
        let some = lost.iter().filter(move |l| l.2 == f);
        some.map(|l| (l.0, l.1)).collect::<Vec<_>>()
    };
    left_out(&of(false), &of(true), whole)
}

proptest! {
    #[test]
    fn equal_sets_of_positions_hash_alike_and_others_do_not(
        one in told(),
        two in told(),
        k in 0u64..50,
    ) {
        let hash = |t| build(t).hash_at(at(G, k));
        let (a, b) = (positions(&one, k), positions(&two, k));
        prop_assert_eq!(hash(&one) == hash(&two), a == b);
        prop_assert_eq!(hash(&one) == 0, a.is_empty());
        // The same positions one by one, from the last, as found.
        let singly: Vec<_> = a.iter().rev().map(|p| (*p, *p, true)).collect();
        let singly = (singly, Vec::new());
        prop_assert_eq!(hash(&singly), hash(&one));
        // One position more or less.
        let mut more = one.clone();
        let p = k.min(39);
        if a.contains(&p) {
            more.1.push((p, p));
        } else {
            more.1.clear();
            more.0 = a.iter().map(|p| (*p, *p, false)).chain([(p, p, false)]).collect();
        }
        prop_assert_ne!(hash(&more), hash(&one));
    }
}
