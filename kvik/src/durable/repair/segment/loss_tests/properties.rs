//! The records of generated damage hold every lost position, and the plan over them is admitted.

use super::*;

/// One damaged stretch: the batch it starts in, where in it, and its length; and whether it zeroes or flips.
fn damage() -> impl proptest::strategy::Strategy<Value = Vec<(usize, usize, usize, bool)>> {
    let one = (0usize..3, 0usize..1 << 16, 1usize..240, proptest::bool::ANY);
    proptest::collection::vec(one, 0..4)
}

/// Where the file is cut, if it is: the start of a batch, or of the seal blocks.
fn cut() -> impl proptest::strategy::Strategy<Value = Option<usize>> {
    proptest::option::of(0usize..4)
}

/// A generated store after the examination: damage in the batches, the trailer and the header, and a cut, over losses
/// an earlier start recorded with or without the segment's bytes.
fn generated(
    spots: &[(usize, usize, usize, bool)],
    (trailer, header, sealed_bad): (bool, bool, bool),
    cut: Option<usize>,
    prior: Option<(u64, u64, bool)>,
) -> Store {
    let s = Store::new("loss-generated");
    let whole = s.r.bytes();
    if !sealed_bad {
        s.list();
    }
    for &(b, at, len, zero) in spots {
        let a = s.r.offsets[b] as usize;
        let z = s.r.offsets.get(b + 1).map_or(s.r.seal, |o| *o) as usize;
        let at = a + at % (z - a);
        let end = (at + len).min(s.r.seal as usize);
        let new: Vec<u8> = whole[at..end]
            .iter()
            .map(|x| if zero { 0 } else { !x })
            .collect();
        s.r.fs.poke(&s.r.path(), at, &new);
    }
    if trailer {
        s.r.damage_seal();
    }
    if header {
        s.r.fs.poke(&s.r.path(), 20, &[!whole[20]]);
    }
    if let Some(b) = cut {
        s.cut(s.r.offsets.get(b).map_or(s.r.seal, |o| *o));
    }
    if sealed_bad {
        s.list();
    }
    if let Some((first, more, named)) = prior {
        let last = (first + more).min(12);
        s.recorded((first, last), if named { SEG } else { 3 }, (0, 0));
    }
    s.examined();
    s
}

type Whole = (bool, bool, bool);

fn whole_file() -> impl proptest::strategy::Strategy<Value = Whole> {
    proptest::prelude::any::<Whole>()
}

fn prior() -> impl proptest::strategy::Strategy<Value = Option<(u64, u64, bool)>> {
    proptest::option::of((1u64..=12, 0u64..12, proptest::bool::ANY))
}

proptest::proptest! {
    /// I-20: every described position is in a kept batch or a recorded range naming the segment, and every byte
    /// before the old seal blocks in a kept batch or that range's bytes.
    #[test]
    fn after_the_region_records_every_position_is_held_or_recorded(
        spots in damage(), w in whole_file(), cut in cut(), prior in prior(),
    ) {
        let s = generated(&spots, w, cut, prior);
        let bytes = s.r.bytes();
        let kept = scan(&bytes, &ID, ScanLimit::End).unwrap().batches;
        let c = s.catalogue();
        for p in 1..=12u64 {
            let held = kept.iter().any(|b| {
                (b.commit.first_sequence..=b.commit.last_sequence).contains(&p)
            });
            proptest::prop_assert!(held || names_position(&c, p), "position {}", p);
        }
        let mut at = HEADER_LEN as u64;
        let end = s.r.seal.min(bytes.len() as u64);
        for (a, z) in kept.iter().map(|b| (b.offset, b.end())).chain([(end, end)]) {
            if at < a {
                proptest::prop_assert!(names_bytes(&c, at, a), "bytes {}..{}", at, a);
            }
            at = z;
        }
        if kept.len() == 3 {
            proptest::prop_assert_eq!(s.losses().len(), usize::from(prior.is_some()));
        }
    }

    /// The rebuilt file's regions pass the job's admission, so the rebuild ends.
    #[test]
    fn after_the_region_records_the_plan_is_admitted(
        spots in damage(), w in whole_file(), cut in cut(), prior in prior(),
    ) {
        let s = generated(&spots, w, cut, prior);
        let old = s.r.bytes();
        let kept = scan(&old, &ID, ScanLimit::End).unwrap().batches.len();
        match plan(&old, &ID, &HashMap::new()) {
            Err(PlanError::Header) => proptest::prop_assert!(w.1),
            Err(PlanError::NoBatch) => proptest::prop_assert_eq!(kept, 0),
            Err(e) => proptest::prop_assert!(false, "{}", e),
            Ok(p) => {
                let new = p.bytes(&old);
                let regions = scan(&new, &ID, ScanLimit::End).unwrap().regions;
                let seal = (p.summary.first_sequence, p.summary.last_sequence, p.summary.entry_count);
                let gaps = Gaps::of(&s.catalogue(), 1, SEG);
                proptest::prop_assert!(gaps.admit(SEG, &regions, seal).is_ok(), "{:?}", regions);
            }
        }
    }
}

fn names_position(c: &Catalogue, p: u64) -> bool {
    c.losses()
        .filter(|l| l.log_spans.iter().any(|x| x.0 == SEG))
        .filter_map(|l| l.log.as_ref())
        .any(|l| (l.first.1..=l.last.1).contains(&p))
}

fn names_bytes(c: &Catalogue, start: u64, end: u64) -> bool {
    let mut r = crate::durable::loss::Regions::default();
    for &(f, o, n) in c.losses().flat_map(|l| &l.log_spans) {
        r.insert(f, o, o + n);
    }
    r.covers(SEG, start, end)
}
