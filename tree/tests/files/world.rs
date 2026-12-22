//! Generated worlds of one day: parts over three series and every level, some unlisted, with floors, an open floor
//! and covered ranges, for the set and merge tests.

use std::collections::BTreeMap;

use kvik_log::header::FileHeader;
use kvik_log::mark::ResetStamp;
use kvik_tree::part::{Class, Entry, Part, Run};
use kvik_tree::root::{self, Covered, Floor, Root};
use kvik_tree::set::{Key, Seen, part_ref, rollups};
use kvik_tree::{Kind, LEVELS, MINUTE, Node, Params, merge as merge_nodes};
use proptest::prelude::*;

use super::{DAY, T0, node, part_header, pos, width};

pub const KINDS: [Kind; 3] = [Kind::Gauge, Kind::Counter, Kind::State];

pub fn kind_of(series: u64) -> Kind {
    KINDS[(series % 3) as usize]
}

pub fn params_of(series: u64) -> Option<Params> {
    Some(Params::new(kind_of(series), Some(5 * MINUTE)))
}

pub fn empty_root() -> Root {
    Root {
        header: FileHeader::new(root::KIND, 3, 100, T0 + DAY, super::STORE),
        seq: 100,
        checkpoint: pos(3, 10_000),
        lost: 0,
        reset: ResetStamp {
            sequence: 1,
            nonce: 7,
        },
        next_file_id: 1_000,
        floor: 0,
        levels: LEVELS.to_vec(),
        parts: Vec::new(),
        covered: Vec::new(),
        floors: Vec::new(),
        retired: Vec::new(),
    }
}

/// Lists `parts` in `root`, from their encodings.
pub fn listing(root: &mut Root, parts: &[Part]) {
    root.parts = parts
        .iter()
        .map(|p| part_ref(p, &p.encode().unwrap()))
        .collect();
    root.parts.sort_by_key(|r| r.file_id);
}

/// One generated entry: key indices, form (node, empty marker, stale without or with a node) and a seed.
pub type GenEntry = (u64, u8, i64, u8, u32);

pub fn entry_of(&(series, level, idx, form, seed): &GenEntry) -> (u64, u8, Entry) {
    let w = width(level);
    let start = T0 + idx.rem_euclid(DAY / w) * w;
    let n = || Some(node(kind_of(series), start, w, 1 + seed % 4, seed));
    let (stale, node) = match form % 8 {
        0..5 => (false, n()),
        5 => (false, None),
        6 => (true, None),
        _ => (true, n()),
    };
    let entry = Entry {
        start,
        stale,
        as_of: pos(3, u64::from(seed % 500)),
        node,
    };
    (series, level, entry)
}

pub fn part_of(file_id: u64, seq: u64, entries: &[GenEntry]) -> Part {
    let mut by: BTreeMap<(u64, u8), BTreeMap<i64, Entry>> = BTreeMap::new();
    for g in entries {
        let (s, l, e) = entry_of(g);
        by.entry((s, l)).or_default().insert(e.start, e);
    }
    Part {
        header: part_header(file_id),
        seq,
        class: Class::Delta,
        period_start: T0,
        period_len: DAY as u64,
        through: pos(3, seq * 10),
        levels: LEVELS.to_vec(),
        runs: by
            .into_iter()
            .map(|((series, level), e)| Run {
                series,
                level,
                entries: e.into_values().collect(),
            })
            .collect(),
    }
}

/// Parts of one day over three series and every level, some unlisted; floors, an open floor and covered ranges.
#[derive(Clone, Debug)]
pub struct World {
    pub root: Root,
    pub parts: Vec<Part>,
}

pub fn world(unique: bool) -> impl Strategy<Value = World> {
    let entry = (
        1u64..4,
        prop_oneof![1 => 1u8..5, 2 => Just(2u8)],
        0i64..12,
        any::<u8>(),
        any::<u32>(),
    );
    let part = (1u64..9, any::<bool>(), prop::collection::vec(entry, 0..20));
    let floor = prop::option::of((0u64..9, prop::bool::weighted(0.2)));
    (
        prop::collection::vec(part, 1..7),
        0u64..4,
        prop::collection::vec(floor, 3),
        prop::collection::vec(
            prop_oneof![
                Just(None),
                Just(Some((0, 1_440))),
                (0i64..8, 1i64..9).prop_map(Some)
            ],
            4,
        ),
    )
        .prop_map(move |(ps, global, floors, cov)| {
            let parts: Vec<Part> = ps
                .iter()
                .enumerate()
                .map(|(i, (seq, _, e))| {
                    let seq = if unique { seq * 8 + i as u64 } else { *seq };
                    part_of(10 + i as u64, seq, e)
                })
                .collect();
            let listed: Vec<Part> = parts
                .iter()
                .zip(&ps)
                .enumerate()
                .filter(|(i, (_, (_, unlisted, _)))| *i == 0 || !unlisted)
                .map(|(_, (p, _))| p.clone())
                .collect();
            let mut root = empty_root();
            listing(&mut root, &listed);
            root.floor = global;
            root.floors = floors
                .iter()
                .enumerate()
                .filter_map(|(i, f)| {
                    f.map(|(seq, rebuilding)| Floor {
                        series: i as u64 + 1,
                        seq,
                        rebuilding,
                    })
                })
                .collect();
            root.covered = cov
                .iter()
                .zip(LEVELS)
                .filter_map(|(c, l)| {
                    c.map(|(a, n)| {
                        let k = DAY / l.width;
                        let a = a.min(k - 1);
                        Covered {
                            level: l.id,
                            from: T0 + a * l.width,
                            to: T0 + (a + n).min(k) * l.width,
                        }
                    })
                })
                .collect();
            World { root, parts }
        })
}

pub fn merged_over(p: &Params, a: i64, b: i64, nodes: &[&Node]) -> Node {
    let mut acc = Node::empty(p.kind, a, a);
    for n in nodes {
        if acc.end < n.start {
            acc = merge_nodes(p, &acc, &Node::empty(p.kind, acc.end, n.start));
        }
        acc = merge_nodes(p, &acc, n);
    }
    if acc.end < b {
        acc = merge_nodes(p, &acc, &Node::empty(p.kind, acc.end, b));
    }
    acc
}

/// T2 over a visible state: in every covered roll-up span of a served series, the entry is present exactly when a
/// visible child is, stale when one is, and otherwise the merge of the children at their highest version.
pub fn check_rollups(
    root: &Root,
    vis: &BTreeMap<Key, Seen>,
    series: &[u64],
    params: impl Fn(u64) -> Params,
) {
    for (parent, child) in rollups(&root.levels) {
        for c in root.covered.iter().filter(|c| c.level == parent.id) {
            for x in (c.from..c.to).step_by(parent.width as usize) {
                for &s in series {
                    let kids: Vec<&Seen> = vis
                        .range((s, child.id, x)..(s, child.id, x + parent.width))
                        .map(|(_, v)| v)
                        .collect();
                    let got = vis.get(&(s, parent.id, x));
                    if kids.is_empty() {
                        assert!(
                            got.is_none(),
                            "{s} {} {x}: roll-up without a child",
                            parent.id
                        );
                        continue;
                    }
                    let got =
                        got.unwrap_or_else(|| panic!("{s} {} {x}: roll-up missing", parent.id));
                    assert_eq!(got.as_of, kids.iter().map(|k| k.as_of).max().unwrap());
                    if kids.iter().any(|k| k.stale) {
                        assert!(got.stale && got.node.is_none());
                        continue;
                    }
                    let p = params(s);
                    let nodes: Vec<&Node> = kids.iter().map(|k| k.node.as_ref().unwrap()).collect();
                    let want = merged_over(&p, x, x + parent.width, &nodes);
                    assert_eq!(got.node.as_ref(), Some(&want));
                }
            }
        }
    }
}
