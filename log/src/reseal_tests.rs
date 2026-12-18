use std::collections::BTreeMap;

use proptest::prelude::*;

use super::*;
use crate::content::{BatchContent, Item};
use crate::entries::{Entry, MarkState, Recovery};
use crate::facts::{FactFlags, FactRow, Quality, Value};
use crate::scan::{ScanLimit, SealState, scan};
use crate::segment::SegmentImage;

const T0: i64 = 1_767_225_600_000_000_000;
const ID: SegmentIdentity = SegmentIdentity {
    store_id: [7; 16],
    file_id: 3,
    generation: 0,
};
/// Series 2 is an interval series of this length; series 3 and 70 000 are not in the registry (Q-10918).
const LEN2: i64 = 1_000;

fn intervals() -> HashMap<u32, IntervalLength> {
    HashMap::from([(
        2,
        IntervalLength::Fixed {
            length: LEN2,
            phase: 0,
        },
    )])
}

fn reach(series: u32, t: i64) -> i64 {
    if series == 2 { t + LEN2 } else { t }
}

fn fact(series: u32, t: i64) -> Item {
    Item::Fact(FactRow {
        series_id: series,
        t,
        quality: Quality::Good,
        flags: FactFlags::default(),
        value: Value::F64(t as u64),
        changed_at: None,
    })
}

fn recovery() -> Item {
    Item::from(Entry::Recovery(Recovery {
        after: 0,
        stamp: None,
        boot_id: [1; 16],
        tail_bytes: 0,
        readable_commits: 0,
        mark_state: MarkState::Readable,
        id_floor: 0,
        consumers: vec![],
    }))
}

fn alias(id: u32) -> Item {
    Item::from(Entry::Alias {
        id,
        name: format!("a{id}"),
    })
}

/// A sealed segment holding `batches` in order from sequence 1, the k-th committed at `T0 + k`; its seal counts
/// every batch and lists no series. Returns the bytes and each batch's (offset, end).
fn sealed(batches: &[Vec<Item>]) -> (Vec<u8>, Vec<(u64, u64)>) {
    let mut s = SegmentImage::create_ahead(ID, T0, 1 << 16).unwrap();
    s.take_into_use(1).unwrap();
    let mut first = 1;
    let mut at = Vec::new();
    for (k, items) in batches.iter().enumerate() {
        let c = BatchContent {
            first_sequence: first,
            received_at: T0,
            items: items.clone(),
        };
        first += items.len() as u64;
        let o = s.append(&c.builder().unwrap(), T0 + k as i64).unwrap();
        at.push((o, s.write_offset()));
    }
    let len = s.write_seal_blocks(vec![]).unwrap();
    s.set_len(len);
    (s.into_bytes(), at)
}

fn three() -> Vec<Vec<Item>> {
    vec![
        vec![fact(1, 10), fact(2, 11)],
        vec![fact(1, 20), alias(1), fact(3, 21)],
        vec![fact(2, 30), fact(70_000, 31)],
    ]
}

fn flip(b: &mut [u8], at: u64) {
    b[at as usize] ^= 0x5a;
}

/// The batch's commit block: a flip there fails the batch.
fn hit(b: &mut [u8], (o, e): (u64, u64), frac: u64) {
    let _ = o;
    flip(b, e - 8 - frac % 8);
}

fn index_of(p: &Plan, bytes: &[u8]) -> Vec<crate::body::IndexRecord> {
    let r = scan(bytes, &ID, ScanLimit::End).unwrap();
    let _ = p;
    r.seal.unwrap().index.flatten().unwrap().records
}

#[test]
fn a_head_loss_takes_the_first_sequence_from_the_first_kept_batch() {
    let (mut b, at) = sealed(&three());
    hit(&mut b, at[0], 0);
    let p = plan(&b, &ID, &intervals()).unwrap();
    assert_eq!(p.summary.first_sequence, 3);
    assert_eq!(p.summary.first_commit_time, T0 + 1);
    assert_eq!(p.summary.last_sequence, 7);
    assert_eq!(p.zeroed, vec![(HEADER_LEN as u64, at[1].0)]);
}

#[test]
fn a_tail_loss_ends_the_file_at_the_last_kept_batch() {
    let (mut b, at) = sealed(&three());
    hit(&mut b, at[2], 3);
    let p = plan(&b, &ID, &intervals()).unwrap();
    assert_eq!(p.end, at[1].1);
    assert_eq!(
        (p.summary.last_sequence, p.summary.last_commit_time),
        (5, T0 + 1)
    );
    assert!(p.zeroed.is_empty());
    assert!(p.len() < b.len() as u64);
}

#[test]
fn a_dropped_batch_is_not_counted() {
    let (mut b, at) = sealed(&three());
    hit(&mut b, at[1], 1);
    let p = plan(&b, &ID, &intervals()).unwrap();
    assert_eq!(p.summary.entry_count, 4);
    assert_eq!(p.summary.batch_count, 2);
    assert_eq!((p.summary.first_sequence, p.summary.last_sequence), (1, 7));
    assert_eq!(p.zeroed, vec![at[1]]);
}

#[test]
fn a_series_that_lost_every_fact_has_no_index_record() {
    let (mut b, at) = sealed(&three());
    hit(&mut b, at[1], 2);
    let p = plan(&b, &ID, &intervals()).unwrap();
    let rebuilt = p.bytes(&b);
    let series: Vec<u32> = index_of(&p, &rebuilt).iter().map(|r| r.series_id).collect();
    assert_eq!(series, vec![1, 2, 70_000]);
}

#[test]
fn an_entry_only_in_a_dropped_batch_clears_the_entries_flag() {
    let (mut b, at) = sealed(&three());
    hit(&mut b, at[1], 4);
    let p = plan(&b, &ID, &intervals()).unwrap();
    let rebuilt = p.bytes(&b);
    let r = scan(&rebuilt, &ID, ScanLimit::End).unwrap();
    assert_eq!(r.seal.unwrap().index.flatten().unwrap().flags, 0);
}

#[test]
fn an_interval_series_reaches_by_its_length_and_an_unregistered_one_by_its_time() {
    let (b, _) = sealed(&three());
    let p = plan(&b, &ID, &intervals()).unwrap();
    let records = index_of(&p, &p.bytes(&b));
    let two = records.iter().find(|r| r.series_id == 2).unwrap();
    assert_eq!((two.min_t, two.max_t), (11, 30 + LEN2));
    let three = records.iter().find(|r| r.series_id == 3).unwrap();
    assert_eq!((three.min_t, three.max_t), (21, 21));
}

#[test]
fn damage_in_the_seal_blocks_alone_keeps_every_batch() {
    let (mut b, at) = sealed(&three());
    let n = b.len() as u64;
    flip(&mut b, n - 20);
    let p = plan(&b, &ID, &intervals()).unwrap();
    assert_eq!(p.batches.len(), 3);
    assert_eq!(p.end, at[2].1);
}

#[test]
fn no_kept_batch_is_no_plan() {
    let (mut b, at) = sealed(&three());
    for &a in &at {
        hit(&mut b, a, 0);
    }
    assert_eq!(plan(&b, &ID, &intervals()), Err(PlanError::NoBatch));
}

#[test]
fn an_invalid_header_is_no_plan() {
    let (mut b, _) = sealed(&three());
    flip(&mut b, 8);
    assert_eq!(plan(&b, &ID, &intervals()), Err(PlanError::Header));
}

#[test]
fn the_pieces_read_the_whole_file() {
    let (mut b, at) = sealed(&three());
    hit(&mut b, at[1], 0);
    let p = plan(&b, &ID, &intervals()).unwrap();
    let whole = p.bytes(&b);
    for piece in [1usize, 7, 64, 1 << 20] {
        let mut got = Vec::new();
        let mut buf = vec![0u8; piece];
        loop {
            let n = p.read_at(&b, got.len() as u64, &mut buf);
            if n == 0 {
                break;
            }
            got.extend_from_slice(&buf[..n]);
        }
        assert_eq!(got, whole, "piece {piece}");
    }
}

#[derive(Clone, Debug)]
enum Hit {
    None,
    Flip(u64),
    Zero,
    Range(u64, u64),
}

fn batch_items() -> impl Strategy<Value = Vec<Item>> {
    prop_oneof![
        4 => proptest::collection::vec(
            (prop_oneof![Just(1u32), Just(2), Just(3), Just(70_000)], 0i64..1_000)
                .prop_map(|(s, t)| fact(s, t)),
            1..5,
        ),
        1 => proptest::collection::vec(
            prop_oneof![
                (0i64..1_000).prop_map(|t| fact(1, t)),
                (1u32..4).prop_map(alias),
            ],
            1..4,
        ),
        1 => Just(vec![recovery()]),
    ]
}

fn hit_of() -> impl Strategy<Value = Hit> {
    prop_oneof![
        3 => Just(Hit::None),
        2 => any::<u64>().prop_map(Hit::Flip),
        1 => Just(Hit::Zero),
        1 => (any::<u64>(), 1u64..64).prop_map(|(a, n)| Hit::Range(a, n)),
    ]
}

/// A segment of 1 to 12 batches, the damage of each (one batch spared), and a flip in the seal blocks.
fn damaged() -> impl Strategy<Value = (Vec<Vec<Item>>, Vec<Hit>, usize, Option<u64>)> {
    proptest::collection::vec((batch_items(), hit_of()), 1..13).prop_flat_map(|v| {
        let n = v.len();
        let (items, hits): (Vec<_>, Vec<_>) = v.into_iter().unzip();
        (
            Just(items),
            Just(hits),
            0..n,
            proptest::option::of(any::<u64>()),
        )
    })
}

fn apply(b: &mut [u8], at: &[(u64, u64)], hits: &[Hit], spared: usize, seal: Option<u64>) {
    for (k, (&(o, e), h)) in at.iter().zip(hits).enumerate() {
        if k == spared {
            continue;
        }
        match *h {
            Hit::None => {}
            Hit::Flip(f) => hit(b, (o, e), f),
            Hit::Zero => b[o as usize..e as usize].fill(0),
            Hit::Range(a, n) => {
                let w = e - o;
                let s = o + a % w;
                for p in s..(s + n).min(e) {
                    b[p as usize] = !b[p as usize];
                }
            }
        }
    }
    if let Some(f) = seal {
        let s = at.last().unwrap().1;
        let len = b.len() as u64;
        flip(b, s + f % (len - s));
    }
}

proptest! {
    #[test]
    fn the_plan_keeps_every_verified_batch_and_seals_as_counted(
        (batches, hits, spared, seal) in damaged()
    ) {
        let (mut b, at) = sealed(&batches);
        let old = b.clone();
        apply(&mut b, &at, &hits, spared, seal);
        let p = plan(&b, &ID, &intervals()).unwrap();
        let rebuilt = p.bytes(&b);
        prop_assert_eq!(rebuilt.len() as u64, p.len());
        prop_assert_eq!(&rebuilt[..HEADER_LEN], &b[..HEADER_LEN]);
        // IG-1: each kept batch is an undamaged batch, bit for bit at its offset.
        let kept: Vec<usize> = p
            .batches
            .iter()
            .map(|k| at.iter().position(|a| a.0 == k.offset).expect("a batch written"))
            .collect();
        let undamaged: Vec<usize> = (0..at.len())
            .filter(|&k| k == spared || matches!(hits[k], Hit::None))
            .collect();
        prop_assert_eq!(&kept, &undamaged);
        for (&i, k) in kept.iter().zip(&p.batches) {
            prop_assert_eq!(at[i], (k.offset, k.end));
            prop_assert_eq!(&rebuilt[k.offset as usize..k.end as usize], &old[k.offset as usize..k.end as usize]);
        }
        for p_ in HEADER_LEN as u64..p.end {
            let in_kept = p.batches.iter().any(|k| k.offset <= p_ && p_ < k.end);
            let in_zero = p.zeroed.iter().any(|&(a, z)| a <= p_ && p_ < z);
            prop_assert!(in_kept != in_zero, "{}", p_);
            if in_zero {
                prop_assert_eq!(rebuilt[p_ as usize], 0);
            }
        }
        // Counts and range: the sums over V, its hull.
        let entries: u64 = p.batches.iter().map(|k| k.last_sequence + 1 - k.first_sequence).sum();
        prop_assert_eq!(p.summary.entry_count, entries);
        prop_assert_eq!(p.summary.batch_count, p.batches.len() as u64);
        prop_assert_eq!(p.summary.first_sequence, p.batches[0].first_sequence);
        prop_assert_eq!(p.summary.last_sequence, p.batches.last().unwrap().last_sequence);
        prop_assert_eq!(p.summary.first_commit_time, T0 + kept[0] as i64);
        prop_assert_eq!(p.summary.last_commit_time, T0 + *kept.last().unwrap() as i64);
        // The rebuilt file is a whole seal over V.
        let r = scan(&rebuilt, &ID, ScanLimit::End).unwrap();
        let s = r.seal.as_ref().expect("sealed");
        prop_assert_eq!(s.state, SealState::Sealed);
        prop_assert!(s.file_crc_matches(&rebuilt));
        prop_assert_eq!(s.start, p.end);
        prop_assert_eq!(s.end, p.len());
        prop_assert!(r.tail.is_none());
        let t = s.trailer;
        prop_assert_eq!(
            (t.entry_count, t.first_sequence, t.last_sequence, t.batch_count),
            (entries, p.summary.first_sequence, p.summary.last_sequence, p.batches.len() as u64)
        );
        let offsets: Vec<u64> = r.batches.iter().map(|b| b.offset).collect();
        let want: Vec<u64> = p.batches.iter().map(|k| k.offset).collect();
        prop_assert_eq!(offsets, want);
        for g in &r.regions {
            prop_assert!(p.zeroed.iter().any(|&(a, z)| a <= g.start && g.end <= z), "{:?}", g);
        }
        // The index is a tree by series over V's facts.
        let mut tree: BTreeMap<u32, (u32, i64, i64)> = BTreeMap::new();
        let mut has_entries = false;
        for &i in &kept {
            for item in &batches[i] {
                match item {
                    Item::Fact(f) => {
                        let e = tree.entry(f.series_id).or_insert((0, f.t, reach(f.series_id, f.t)));
                        e.0 += 1;
                        e.1 = e.1.min(f.t);
                        e.2 = e.2.max(reach(f.series_id, f.t));
                    }
                    Item::Entry(_) => has_entries = true,
                }
            }
        }
        let index = s.index.clone().flatten().expect("an index");
        let got: BTreeMap<u32, (u32, i64, i64)> = index
            .records
            .iter()
            .map(|x| (x.series_id, (x.fact_count, x.min_t, x.max_t)))
            .collect();
        prop_assert_eq!(got, tree);
        prop_assert_eq!(index.flags & crate::body::INDEX_HAS_ENTRIES != 0, has_entries);
        // IG-2: the plan of the rebuilt file is that file.
        let again = plan(&rebuilt, &ID, &intervals()).unwrap();
        prop_assert_eq!(again.bytes(&rebuilt), rebuilt);
    }
}

#[test]
fn a_word_of_junk_between_two_kept_batches_is_zeroed() {
    let mut s = SegmentImage::create_ahead(ID, T0, 4096).unwrap();
    s.take_into_use(1).unwrap();
    let a = BatchContent {
        first_sequence: 1,
        received_at: T0,
        items: vec![fact(1, 10)],
    };
    s.append(&a.builder().unwrap(), T0).unwrap();
    let a_end = s.write_offset();
    let b_at = a_end + 8;
    let b = BatchContent {
        first_sequence: 2,
        received_at: T0,
        items: vec![fact(1, 20)],
    }
    .encode(&ID, b_at, T0 + 1)
    .unwrap();
    let mut bytes = s.into_bytes();
    bytes[a_end as usize..b_at as usize].fill(0xff);
    bytes[b_at as usize..b_at as usize + b.len()].copy_from_slice(&b);
    let p = plan(&bytes, &ID, &intervals()).unwrap();
    assert_eq!(p.batches.len(), 2);
    assert_eq!(p.zeroed, vec![(a_end, b_at)]);
    let rebuilt = p.bytes(&bytes);
    assert!(
        rebuilt[a_end as usize..b_at as usize]
            .iter()
            .all(|&x| x == 0)
    );
    let r = scan(&rebuilt, &ID, ScanLimit::End).unwrap();
    assert!(r.seal.unwrap().file_crc_matches(&rebuilt));
}
