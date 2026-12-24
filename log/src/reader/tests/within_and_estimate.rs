use super::parts_and_lookup::{names, passed_over, reader, store};
use super::*;
use crate::facts::Value;

#[test]
fn a_lookup_within_a_budget_below_what_it_keeps_overflows_and_one_with_room_to_grow_finds_everything()
 {
    let (fs, log) = store(40);
    let wanted = [Wanted {
        series_id: 3,
        from: 0,
        to: 40,
    }];
    let mut r = reader(&fs, 3);
    let whole = r.lookup(&wanted, &|_, _, _| false).unwrap();
    assert!(!whole.overflowed && whole.complete[0]);
    let texts: u64 = whole
        .facts
        .iter()
        .map(|f| match &f.row.value {
            Value::Text(s) => s.len() as u64,
            _ => 0,
        })
        .sum();
    let bytes = (whole.facts.capacity() * std::mem::size_of::<FoundFact>()) as u64 + texts;
    let within = |budget| Within {
        budget,
        ..Within::default()
    };
    let short = r
        .lookup_within(&wanted, &|_, _, _| false, within(bytes - 1))
        .unwrap();
    assert!(short.overflowed);
    assert!(short.facts.len() < whole.facts.len());
    // Room for the vector's last move too: its old buffer and its new one.
    let exact = r
        .lookup_within(&wanted, &|_, _, _| false, within(bytes * 3 / 2))
        .unwrap();
    assert!(!exact.overflowed);
    assert_eq!(exact.facts, whole.facts);
    log.shutdown().unwrap();
}

#[test]
fn a_lookup_within_positions_keeps_only_the_facts_between_them() {
    let (fs, log) = store(40);
    let wanted = [Wanted {
        series_id: 3,
        from: 0,
        to: 40,
    }];
    let mut r = reader(&fs, 3);
    let whole = r.lookup(&wanted, &|_, _, _| false).unwrap();
    assert!(whole.facts.len() > 4);
    let (a, z) = (whole.facts[1].position, whole.facts[3].position);
    let some = r
        .lookup_within(
            &wanted,
            &|_, _, _| false,
            Within {
                above: Some(a),
                upto: Some(z),
                ..Within::default()
            },
        )
        .unwrap();
    assert!(some.complete[0] && !some.overflowed);
    assert_eq!(some.facts, whole.facts[2..=3].to_vec());
    log.shutdown().unwrap();
}

#[test]
fn an_estimate_counts_what_a_lookup_finds_from_seal_indexes_and_the_tallies_of_unsealed_segments() {
    let (fs, log) = store(200);
    let mut r = reader(&fs, 3);
    let wanted = [
        Wanted {
            series_id: 7,
            from: 50,
            to: 149,
        },
        Wanted {
            series_id: 11,
            from: 0,
            to: 199,
        },
    ];
    assert_eq!(r.estimate(&wanted), None);
    let found = r.lookup(&wanted, &|_, _, _| false).unwrap();
    let n = found.facts.len() as u64;
    assert_eq!(n, 300);
    assert!(names(&fs).iter().any(|s| !s.sealed) && names(&fs).iter().any(|s| s.sealed));
    let e = r.estimate(&wanted).unwrap();
    assert!(e.abs_diff(n) <= n / 20, "{e} for {n}");
    let none = Wanted {
        series_id: 500,
        from: 0,
        to: 199,
    };
    assert_eq!(r.estimate(&[none]), Some(0));
    log.shutdown().unwrap();
}

#[test]
fn an_estimate_over_a_range_only_the_unsealed_segment_holds_counts_its_tally() {
    let (fs, log) = store(200);
    let mut r = reader(&fs, 3);
    let all = Wanted {
        series_id: 11,
        from: 0,
        to: 199,
    };
    r.lookup(&[all], &|_, _, _| false).unwrap();
    let sealed_to = r
        .sealed_max_t(all.series_id)
        .expect("a sealed segment holding the series");
    let from = sealed_to + 1;
    let tail = Wanted { from, ..all };
    let n = r.lookup(&[tail], &|_, _, _| false).unwrap().facts.len() as u64;
    assert!(n >= 3, "{n} facts in the open segment");
    let e = r.estimate(&[tail]).unwrap();
    assert!(e.abs_diff(n) <= n / 20, "{e} for {n}");
    log.shutdown().unwrap();
}

#[test]
fn room_for_the_expected_facts_is_taken_at_once_so_a_budget_doubling_overflows_holds_them() {
    let (fs, log) = store(60);
    let wanted = [Wanted {
        series_id: 5,
        from: 0,
        to: 59,
    }];
    let mut r = reader(&fs, 3);
    let whole = r.lookup(&wanted, &|_, _, _| false).unwrap();
    let n = whole.facts.len() as u64;
    assert_eq!(n, 60);
    let budget = n * std::mem::size_of::<FoundFact>() as u64;
    let doubling = r
        .lookup_within(
            &wanted,
            &|_, _, _| false,
            Within {
                budget,
                ..Within::default()
            },
        )
        .unwrap();
    assert!(doubling.overflowed);
    let expected = r
        .lookup_within(
            &wanted,
            &|_, _, _| false,
            Within {
                budget,
                expect: n,
                ..Within::default()
            },
        )
        .unwrap();
    assert!(!expected.overflowed);
    assert_eq!(expected.facts, whole.facts);
    assert_eq!(expected.facts.capacity() as u64, n);
    log.shutdown().unwrap();
}

#[test]
fn a_second_lookup_above_a_position_inside_a_mapped_batch_keeps_the_rest_of_that_batch() {
    let (fs, log) = store(40);
    let wanted = [Wanted {
        series_id: 3,
        from: i64::MIN,
        to: i64::MAX,
    }];
    let mut r = reader(&fs, 3);
    let whole = r.lookup(&wanted, &|_, _, _| false).unwrap();
    // A revision call holds series 3 twice: at t = call, then at t = 0 later in the same batch.
    let splits: Vec<Position> = whole
        .facts
        .iter()
        .filter(|f| f.row.t % 5 == 4)
        .map(|f| f.position)
        .collect();
    assert_eq!(splits.len(), 8);
    for above in splits {
        let got = r
            .lookup_within(
                &wanted,
                &|_, _, _| false,
                Within {
                    above: Some(above),
                    ..Within::default()
                },
            )
            .unwrap();
        assert!(got.complete[0] && !got.overflowed);
        let expected: Vec<_> = whole
            .facts
            .iter()
            .filter(|f| f.position > above)
            .cloned()
            .collect();
        assert_eq!(got.facts, expected, "above {above:?}");
    }
    log.shutdown().unwrap();
}

#[test]
fn a_lookup_from_a_sealed_segments_last_time_of_the_series_reads_that_segment() {
    let (fs, log) = store(200);
    let all = Wanted {
        series_id: 11,
        from: i64::MIN,
        to: i64::MAX,
    };
    let mut r = reader(&fs, 3);
    let whole = r.lookup(&[all], &|_, _, _| false).unwrap();
    let from = r
        .sealed_max_t(all.series_id)
        .expect("a sealed segment holding the series");
    let got = reader(&fs, 4)
        .lookup(&[Wanted { from, ..all }], &|_, _, _| false)
        .unwrap();
    assert!(got.complete[0]);
    let expected: Vec<_> = whole
        .facts
        .iter()
        .filter(|f| f.row.t >= from)
        .cloned()
        .collect();
    assert_eq!(got.facts.first().map(|f| f.row.t), Some(from));
    assert_eq!(got.facts, expected);
    log.shutdown().unwrap();
}

#[test]
fn a_lookup_under_a_new_reset_stamp_or_generation_drops_the_segment_maps_and_one_under_the_same_keeps_them()
 {
    let (fs, log) = store(40);
    log.shutdown().unwrap();
    let path = Path::new("s")
        .join(crate::store::LOG_DIR)
        .join(crate::store::MARK);
    let wanted = [Wanted {
        series_id: 3,
        from: i64::MIN,
        to: i64::MAX,
    }];
    let moved: [fn(crate::mark::MarkSlot) -> crate::mark::MarkSlot; 3] = [
        |m| m,
        |m| crate::mark::MarkSlot {
            stamp: crate::mark::ResetStamp {
                sequence: m.last_sequence,
                nonce: 7,
            },
            ..m
        },
        |m| crate::mark::MarkSlot {
            generation: m.generation + 1,
            ..m
        },
    ];
    let original = fs.read(&path).unwrap();
    for (k, change, at) in (0..6).map(|i| (i / 2, moved[i / 2], i % 2 == 1)) {
        fs.poke(&path, 0, &original);
        let mut r = reader(&fs, 3);
        r.lookup(&wanted, &|_, _, _| false).unwrap();
        assert!(r.caches.maps_held() > 0);
        let (_, m) = crate::mark::read_mark(&fs.read(&path).unwrap(), &[1; 16])
            .unwrap()
            .unwrap();
        let next = crate::mark::MarkSlot {
            counter: m.counter + 1,
            ..change(m)
        };
        fs.poke(&path, 0, &crate::mark::encode_mark_file([Some(next), None]));
        if at {
            r.lookup_at(&[], &|_, _, _| false).unwrap();
        } else {
            r.lookup(&[], &|_, _, _| false).unwrap();
        }
        assert_eq!(
            r.caches.maps_held() > 0,
            k == 0,
            "change {k}, lookup_at {at}"
        );
    }
}

/// Q-10420.
#[test]
fn a_region_taken_as_lost_and_then_not_is_scanned_again_and_one_never_taken_as_lost_is_not() {
    let (fs, log) = store(300);
    log.shutdown().unwrap();
    let first = names(&fs).into_iter().find(|n| n.sealed).unwrap();
    let path = Path::new("s")
        .join(crate::store::LOG_DIR)
        .join(first.to_string());
    let everything = [Wanted {
        series_id: 5,
        from: i64::MIN,
        to: i64::MAX,
    }];
    let none = |_: u64, _: u64, _: u64| false;
    let whole = reader(&fs, 31).lookup(&everything, &none).unwrap();
    let good = fs.read(&path).unwrap()[HEADER_LEN + 40];
    let poke = |b: u8| fs.poke(&path, HEADER_LEN + 40, &[b]);
    for taken_as_lost in [true, false] {
        poke(good ^ 0xFF);
        let region = passed_over(&fs, first.file_id);
        let lost = |id: u64, a: u64, z: u64| {
            taken_as_lost && id == first.file_id && region.0 <= a && z <= region.1
        };
        let mut r = reader(&fs, 32);
        let got = r.lookup(&everything, &lost).unwrap();
        assert_eq!(got.complete, [taken_as_lost]);
        assert!(got.facts.len() < whole.facts.len());
        poke(good);
        for _ in 0..2 {
            let got = r.lookup(&everything, &none).unwrap();
            assert_eq!(got.complete, [taken_as_lost]);
            assert_eq!(got.facts == whole.facts, taken_as_lost);
        }
    }
}
