use std::collections::BTreeMap;

use proptest::prelude::*;

use super::*;

fn bound(b: Option<(bool, u16)>) -> Bound<u16> {
    match b {
        None => Bound::Unbounded,
        Some((true, k)) => Bound::Included(k),
        Some((false, k)) => Bound::Excluded(k),
    }
}

/// No node of `m` is empty or holds more than [`NODE`] entries.
fn assert_nodes_fit<K, V>(m: &PMap<K, V>) {
    let mut nodes: Vec<&Node<K, V>> = m.root.as_deref().into_iter().collect();
    while let Some(n) = nodes.pop() {
        assert!((1..=NODE).contains(&node_len(n)), "{} entries", node_len(n));
        if let Node::Branch(cs) = n {
            nodes.extend(cs.iter().map(|(_, c)| &**c));
        }
    }
}

#[derive(Clone, Debug)]
enum Op {
    Insert(u16, u32),
    Remove(u16),
    RemoveRange(u16, u16),
    Snapshot,
    Retain(u16),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        8 => (0u16..600, any::<u32>()).prop_map(|(k, v)| Op::Insert(k, v)),
        3 => (0u16..600).prop_map(Op::Remove),
        1 => (0u16..600, 1u16..300).prop_map(|(k, n)| Op::RemoveRange(k, n)),
        1 => Just(Op::Snapshot),
        1 => (0u16..600).prop_map(Op::Retain),
    ]
}

proptest! {
    #[test]
    fn a_map_and_its_snapshots_read_as_ordered_maps_do(
        ops in prop::collection::vec(op(), 0..400),
        ranges in prop::collection::vec(
            (prop::option::of((any::<bool>(), 0u16..600)), prop::option::of((any::<bool>(), 0u16..600))),
            1..8,
        ),
    ) {
        let mut m = PMap::default();
        let mut b = BTreeMap::new();
        let mut snaps = Vec::new();
        for op in ops {
            match op {
                Op::Insert(k, v) => prop_assert_eq!(m.insert(k, v), b.insert(k, v)),
                Op::Remove(k) => prop_assert_eq!(m.remove(&k), b.remove(&k)),
                Op::RemoveRange(k, n) => {
                    for k in k..k + n {
                        prop_assert_eq!(m.remove(&k), b.remove(&k));
                    }
                }
                Op::Snapshot => snaps.push((m.clone(), b.clone())),
                Op::Retain(above) => {
                    m.retain(|k, _| *k <= above);
                    b.retain(|k, _| *k <= above);
                }
            }
        }
        snaps.push((m, b));
        for (m, b) in &snaps {
            assert_nodes_fit(m);
            prop_assert_eq!(m.len(), b.len());
            prop_assert_eq!(m.last(), b.last_key_value());
            for k in [0u16, 1, 299, 599] {
                prop_assert_eq!(m.get(&k), b.get(&k));
            }
            for (lo, hi) in &ranges {
                let (lo, hi) = (bound(*lo), bound(*hi));
                let empty = match (lo, hi) {
                    (Bound::Included(a) | Bound::Excluded(a), Bound::Included(z) | Bound::Excluded(z)) => {
                        a > z || (a == z && !matches!((lo, hi), (Bound::Included(_), Bound::Included(_))))
                    }
                    _ => false,
                };
                let want: Vec<_> = if empty { Vec::new() } else { b.range((lo, hi)).collect() };
                let got: Vec<_> = m.range(lo.as_ref(), hi.as_ref()).collect();
                prop_assert_eq!(&got, &want);
                let back: Vec<_> = m.range(lo.as_ref(), hi.as_ref()).rev().collect();
                prop_assert_eq!(back, want.into_iter().rev().collect::<Vec<_>>());
            }
        }
    }
}

#[test]
fn a_change_to_a_shared_map_copies_one_node_a_level_and_leaves_the_snapshot_as_it_was() {
    let mut m = PMap::from_sorted((0..100_000u32).map(|k| (k, k)));
    let snap = m.clone();
    let ((), c) = count::during(|| {
        *m.get_mut(&50_000).unwrap() = 7;
        m.insert(100_000, 1);
    });
    let levels = 3; // 64^2 < 100,000 <= 64^3
    assert!(c.copied <= 2 * levels * NODE as u64, "{c:?}");
    assert!(c.allocations <= 2 * 2 * levels, "{c:?}");
    assert_eq!(snap.get(&50_000), Some(&50_000));
    assert_eq!(snap.get(&100_000), None);
    assert_eq!(m.get(&50_000), Some(&7));
    assert_eq!(m.len(), 100_001);
}

#[test]
fn a_removal_from_a_shared_map_copies_a_path_and_a_drained_map_keeps_its_nodes_filled() {
    let full = PMap::from_sorted((0..100_000u32).map(|k| (k, k)));
    let mut m = full.clone();
    let (old, c) = count::during(|| m.remove(&50_000));
    assert_eq!(old, Some(50_000));
    let levels = 3;
    assert!(c.copied <= levels * NODE as u64, "{c:?}");
    assert_eq!(full.get(&50_000), Some(&50_000));
    for k in 0..100_000 {
        if k % 1_000 != 0 {
            m.remove(&k);
        }
    }
    let (n, c) = count::during(|| m.iter().count());
    assert_eq!(n, m.len());
    assert!(c.visited <= 20, "{c:?}");
}

#[test]
fn a_node_a_removal_shrank_does_not_join_a_neighbour_past_what_a_node_holds() {
    let n = NODE as u32;
    let mut m = PMap::from_sorted((0..3 * n).map(|k| (k, ())));
    for k in n..2 * n - 1 {
        m.remove(&k);
        assert_nodes_fit(&m);
    }
    assert_eq!(m.len(), 2 * NODE + 1);
}

#[test]
fn a_copied_node_takes_the_insert_that_follows_without_growing() {
    let mut m = PMap::from_sorted((0..NODE as u32).map(|k| (2 * k, ())));
    let snap = m.clone();
    m.insert(1, ());
    let Some(Node::Branch(cs)) = m.root.as_deref() else {
        panic!("a full leaf split under a branch")
    };
    for (_, c) in cs {
        let Node::Leaf(es) = &**c else {
            panic!("a leaf")
        };
        assert_eq!(es.capacity(), NODE + 1);
    }
    assert_eq!(snap.len(), NODE);
}

#[test]
fn a_range_read_from_either_end_visits_a_path_not_the_map() {
    let visits = |n: u32| {
        let m = PMap::from_sorted((0..n).map(|k| (k, ())));
        let mid = n / 2;
        let (back, b) =
            count::during(|| m.range(Bound::Unbounded, Bound::Included(&mid)).next_back());
        let (front, f) = count::during(|| m.range(Bound::Excluded(&mid), Bound::Unbounded).next());
        assert_eq!((back, front), (Some((&mid, &())), Some((&(mid + 1), &()))));
        (b, f)
    };
    let (small, large) = (visits(1_000), visits(1_000_000));
    for (s, l) in [(small.0, large.0), (small.1, large.1)] {
        // Both ends descend one path; one level more for a thousand times the entries.
        assert!(
            l.visited <= 2 * 4 && l.visited <= s.visited + 4,
            "{s:?} {l:?}"
        );
        assert_eq!(l.allocations, s.allocations, "{s:?} {l:?}");
        assert_eq!(l.allocations, 2);
    }
}

#[test]
fn appended_keys_fill_their_nodes() {
    let mut m = PMap::default();
    for k in 0..(NODE * NODE) as u32 {
        m.insert(k, ());
    }
    let Some(Node::Branch(cs)) = m.root.as_deref() else {
        panic!("a branch")
    };
    assert_eq!(cs.len(), NODE);
}
