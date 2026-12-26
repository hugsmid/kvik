//! What a rebuild leaves of any segment, over any damage that spares its header.

use kvik_log::content::{BatchContent, Item};
use kvik_log::facts::{FactFlags, FactRow, Quality, Value};
use kvik_log::header::HEADER_LEN;
use kvik_log::segment::SegmentImage;
use proptest::prelude::*;

use super::tests::{report, settle, state, taken};
use super::*;
use crate::durable::repair::segment::loss_tests::{ID, Store};
use crate::durable::repair::segment::tests::{Rig, T0, sha};

/// Series 2 is an interval series of this length.
const LEN2: i64 = 1_000;

fn intervals() -> HashMap<u32, IntervalLength> {
    let length = IntervalLength::Fixed {
        length: LEN2,
        phase: 0,
    };
    HashMap::from([(2, length)])
}

fn fact(series_id: u32, t: i64) -> Item {
    Item::Fact(FactRow {
        series_id,
        t: T0 + t,
        quality: Quality::Good,
        flags: FactFlags::default(),
        value: Value::F64(t as u64),
        changed_at: None,
    })
}

/// The sealed segment holding `batches`, its batch offsets and where its seal blocks begin.
fn sealed(batches: &[Vec<(u32, i64)>]) -> (Vec<u8>, Vec<u64>, u64) {
    let mut s = SegmentImage::create_ahead(ID, T0, 1 << 16).unwrap();
    s.take_into_use(1).unwrap();
    let mut first = 1;
    let mut offsets = Vec::new();
    for (k, facts) in batches.iter().enumerate() {
        let c = BatchContent {
            first_sequence: first,
            received_at: T0,
            items: facts.iter().map(|&(s, t)| fact(s, t)).collect(),
        };
        first += facts.len() as u64;
        offsets.push(s.append(&c.builder().unwrap(), T0 + k as i64).unwrap());
    }
    let len = s.write_seal_blocks(vec![]).unwrap();
    s.set_len(len);
    let bytes = s.into_bytes();
    let p = plan(&bytes, &ID, &intervals()).unwrap();
    (p.bytes(&bytes), offsets, p.end)
}

#[derive(Clone, Debug)]
enum Hit {
    /// Zeros over the batch at this index of them.
    Batch(prop::sample::Index),
    /// Every bit of a range past the header.
    Range(prop::sample::Index, usize),
    /// One byte of the seal blocks.
    Seal(prop::sample::Index),
}

fn hit() -> impl Strategy<Value = Hit> {
    prop_oneof![
        2 => any::<prop::sample::Index>().prop_map(Hit::Batch),
        2 => (any::<prop::sample::Index>(), 1usize..200).prop_map(|(a, n)| Hit::Range(a, n)),
        1 => any::<prop::sample::Index>().prop_map(Hit::Seal),
    ]
}

fn apply(b: &mut [u8], offsets: &[u64], seal: u64, h: &Hit) {
    let len = b.len();
    match h {
        Hit::Batch(k) => {
            let k = k.index(offsets.len());
            let end = offsets.get(k + 1).copied().unwrap_or(seal);
            b[offsets[k] as usize..end as usize].fill(0);
        }
        Hit::Range(a, n) => {
            let at = HEADER_LEN + a.index(len - HEADER_LEN);
            for x in &mut b[at..(at + n).min(len)] {
                *x = !*x;
            }
        }
        Hit::Seal(a) => {
            let at = seal as usize + a.index(len - seal as usize);
            b[at] ^= 0x5a;
        }
    }
}

type Case = (Vec<Vec<(u32, i64)>>, Vec<Hit>, bool);

fn case() -> impl Strategy<Value = Case> {
    let batch = prop::collection::vec((1u32..4, 0i64..1_000), 1..6);
    (
        prop::collection::vec(batch, 1..13),
        prop::collection::vec(hit(), 0..4),
        any::<bool>(),
    )
}

/// Damages the segment, before or after it is listed, and lets the store settle.
fn check((batches, hits, sealed_bad): Case) -> Result<(), TestCaseError> {
    let (whole, offsets, seal) = sealed(&batches);
    let last = batches.iter().map(|b| b.len() as u64).sum::<u64>();
    let mut old = whole.clone();
    for h in &hits {
        apply(&mut old, &offsets, seal, h);
    }
    let listed = if sealed_bad { &old } else { &whole };
    let s = Store::of(Rig::of("property", (listed.clone(), offsets, seal)));
    s.r.fs
        .sync_dir(&s.r.dir.join(kvik_log::store::LOG_DIR))
        .unwrap();
    s.list_as(((1, 1), (1, last)));
    s.r.restore(&old);
    settle(&s, &mut s.rebuilding(false, intervals(), Some(report(&s))));
    let got = state(&s);
    if old == whole {
        prop_assert_eq!((got.bytes, got.restated), (whole, 0));
        return Ok(());
    }
    let Ok(p) = plan(&old, &ID, &intervals()) else {
        prop_assert_eq!((got.bytes, got.restated), (old, 0), "nothing survives");
        return Ok(());
    };
    prop_assert_eq!(got.restated, 1);
    prop_assert_eq!(&got.bytes, &p.bytes(&old));
    prop_assert_eq!(got.description.hash, sha(&got.bytes));
    for b in &p.batches {
        let r = b.offset as usize..b.end as usize;
        prop_assert_eq!(&got.bytes[r.clone()], &whole[r]);
    }
    let hull = (
        p.batches[0].first_sequence,
        p.batches[p.batches.len() - 1].last_sequence,
    );
    prop_assert_eq!(got.description.range, Some(((1, hull.0), (1, hull.1))));
    for q in 1..=last {
        let kept = p
            .batches
            .iter()
            .any(|b| (b.first_sequence..=b.last_sequence).contains(&q));
        let lost = got
            .losses
            .iter()
            .any(|l| (l.first.1..=l.last.1).contains(&q));
        prop_assert!(kept != lost, "position {} kept {} lost {}", q, kept, lost);
    }
    prop_assert!(taken(&s), "the job takes it");
    prop_assert_eq!(got.finding, None);
    Ok(())
}

proptest! {
    #[test]
    fn a_rebuilt_segment_holds_what_survived_and_its_records_the_rest(c in case()) {
        check(c)?;
    }
}
