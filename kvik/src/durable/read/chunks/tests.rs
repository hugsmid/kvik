use std::collections::BTreeMap;

use proptest::prelude::*;

use super::*;

fn p(generation: u32, sequence: u64) -> LogPos {
    LogPos {
        generation,
        sequence,
    }
}

fn with(through: &[(u32, u64)]) -> Chunks {
    Chunks {
        epoch: 1,
        through: through.iter().copied().collect::<BTreeMap<_, _>>(),
        files: Vec::new(),
        witness: None,
    }
}

fn in_spans(spans: &[(Option<LogPos>, LogPos)], q: LogPos) -> usize {
    spans
        .iter()
        .filter(|(a, z)| a.is_none_or(|a| linear(a) < linear(q)) && linear(q) <= linear(*z))
        .count()
}

#[test]
fn with_nothing_compacted_the_tail_is_the_whole_pass() {
    let c = with(&[]);
    assert_eq!(c.tail_spans(None, p(3, 9)), vec![(None, p(3, 9))]);
    assert_eq!(
        c.tail_spans(Some(p(1, 2)), p(3, 9)),
        vec![(Some(p(1, 2)), p(3, 9))]
    );
}

#[test]
fn the_tail_starts_above_c_g_of_the_first_generation() {
    let c = with(&[(0, 10)]);
    assert_eq!(
        c.tail_spans(None, p(0, 30)),
        vec![(Some(p(0, 10)), p(0, 30))]
    );
    assert!(c.tail_spans(None, p(0, 10)).is_empty());
    assert!(c.compacted(p(0, 10)) && !c.compacted(p(0, 11)) && !c.compacted(p(1, 0)));
}

#[test]
fn a_generation_between_two_compacted_prefixes_keeps_its_uncompacted_part_in_the_tail() {
    let c = with(&[(1, 5), (3, 7)]);
    assert_eq!(
        c.tail_spans(None, p(3, 9)),
        vec![
            (None, p(0, u64::MAX)),
            (Some(p(1, 5)), p(2, u64::MAX)),
            (Some(p(3, 7)), p(3, 9)),
        ]
    );
}

proptest! {
    #[test]
    fn every_position_of_a_pass_is_in_exactly_one_of_the_tail_and_the_chunks(
        through in proptest::collection::btree_map(0u32..4, 0u64..12, 0..4),
        above in proptest::option::of((0u32..4, 0u64..14)),
        upto in (0u32..4, 0u64..14),
    ) {
        let c = Chunks { epoch: 1, through, files: Vec::new(), witness: None };
        let (above, upto) = (above.map(|(g, s)| p(g, s)), p(upto.0, upto.1));
        let spans = c.tail_spans(above, upto);
        for w in spans.windows(2) {
            prop_assert!(linear(w[0].1) <= linear(w[1].0.expect("a bound after the first")));
        }
        for g in 0..4 {
            for s in 0..14 {
                let q = p(g, s);
                let in_pass = above.is_none_or(|a| linear(a) < linear(q)) && linear(q) <= linear(upto);
                let n = in_spans(&spans, q);
                if in_pass {
                    prop_assert_eq!(n + usize::from(c.compacted(q)), 1, "{:?}", q);
                } else {
                    prop_assert_eq!(n, 0, "{:?}", q);
                }
            }
        }
    }
}
