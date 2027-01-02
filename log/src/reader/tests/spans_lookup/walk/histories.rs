//! Single histories, each through a reader with a summary and one without.

use super::*;

#[test]
fn a_segment_of_an_older_generation_released_after_a_restore_is_released() {
    history(vec![(Op::Restore, Some(ALL)), (Op::Release(1), None)]);
}

#[test]
fn a_segment_released_above_the_restored_ones_is_released() {
    let write = (Op::Write(3, 40, 0), None);
    history(vec![
        write,
        (Op::Seal, None),
        (Op::Restore, None),
        write,
        (Op::Seal, None),
        write,
        (Op::Seal, Some(ALL)),
        (Op::ReleaseOwn(1), Some(ALL)),
    ]);
    // The one below it is damaged once it is in the summary.
    history(vec![
        (Op::Restore, Some(ALL)),
        (Op::Damage(17, Part::Header, 0), None),
        (Op::Seal, Some(ALL)),
        (Op::ReleaseOwn(1), None),
    ]);
    // One of the two is not in the summary yet.
    history(vec![
        (Op::Restore, None),
        (Op::Seal, None),
        (Op::Write(1, 1, 0), Some(ALL)),
        (Op::Seal, None),
        (Op::ReleaseOwn(2), None),
    ]);
}

#[test]
fn a_release_of_every_sealed_segment_is_said() {
    history(vec![(Op::Restore, None), (Op::Release(3), None)]);
}

/// Between them one is gone with no record, and the summary holds none of them.
#[test]
fn segments_released_below_and_above_one_that_is_gone_are_released() {
    history(vec![
        (Op::Write(1, 24, 0), None),
        (
            Op::Release(2),
            Some(Ask {
                upto: Some(0),
                ..ALL
            }),
        ),
        (Op::Remove(0), None),
        (Op::Seal, None),
        (Op::Release(1), None),
    ]);
}

/// The one gone with no record is of an older generation, and the reader stood before both.
#[test]
fn a_segment_released_above_one_of_before_a_restore_that_is_gone_is_released() {
    let ask = Ask { series: 1, ..ALL };
    let ops = |times, k| {
        vec![
            (Op::Restore, Some(Ask { times, ..ask })),
            (Op::Remove(k), None),
            (Op::Damage(8_351, Part::Trailer, 0), None),
            (Op::Seal, Some(ask)),
            (Op::ReleaseOwn(1), None),
        ]
    };
    // The second reads facts of the one that goes.
    for (times, k) in [Some((0, 0)), None]
        .into_iter()
        .flat_map(|t| (0..3).map(move |k| (t, k)))
    {
        history(ops(times, k));
        let whole = ops(times, k).into_iter();
        history(whole.filter(|o| !matches!(o.0, Op::Damage(..))).collect());
    }
    history(vec![
        (Op::Seal, None),
        (Op::Restore, None),
        (
            Op::Seal,
            Some(Ask {
                upto: Some(11_085),
                ..ask
            }),
        ),
        (Op::Write(2, 68, 0), None),
        (Op::Remove(9_394), None),
        (Op::Seal, None),
        (Op::ReleaseOwn(1), None),
    ]);
}

/// Facts were taken from the last of the three segments alone.
#[test]
fn a_segment_gone_just_above_a_released_prefix_leaves_with_it() {
    for k in 700..740 {
        let at = |k| Ask {
            series: 1,
            times: Some((k, k + 3)),
            ..ALL
        };
        history(vec![
            (Op::Restore, Some(at(2_000))),
            (Op::Remove(1), None),
            (Op::Release(1), Some(at(k))),
        ]);
    }
}

/// Q-13864: it was found back by a [`LogReader::position_at`], which builds no summary, and was gone again when a lookup
/// built one.
#[test]
fn a_segment_gone_again_before_the_summary_is_built_is_read_once_it_is_back() {
    for block_len in [None, Some(2)] {
        let ops = vec![
            (Op::Remove(0), one(Some(0)), vec![]),
            (Op::Release(1), None, vec![]),
            (Op::Remove(0), None, vec![(0, 0)]),
            (Op::Return(0), None, vec![(0, 0)]),
            (Op::Remove(0), None, vec![]),
            (Op::Seal, one(None), vec![]),
            (Op::Return(0), one(None), vec![]),
        ];
        through_as_of(ops, (4 << 20, block_len)).unwrap();
    }
}

/// Q-13864: after a restore, before anything is written, the mark names no segment, and the last one is above it.
#[test]
fn the_last_segment_that_is_back_under_a_mark_of_no_segment_is_read() {
    history(vec![
        (Op::Restore, at(0)),
        (Op::Remove(1), at(800)),
        (Op::Return(0), None),
        (Op::Remove(2), at(800)),
        (Op::Return(0), None),
    ]);
    let ops = vec![
        (Op::Restore, None, vec![]),
        (Op::Return(0), one(Some(0)), vec![]),
        (Op::Remove(9_346), None, vec![(25_956, 0)]),
        (Op::Return(0), None, vec![]),
        (Op::Remove(33_689), one(None), vec![]),
        (Op::Return(0), None, vec![]),
    ];
    through_as_of(ops, (4 << 20, None)).unwrap();
}

/// Q-13864: no lookup met that the lowest was gone before another, back, had the summary built again.
#[test]
fn a_segment_gone_unnoticed_when_the_summary_is_built_again_is_read_once_it_is_back() {
    history(vec![
        (Op::Seal, at(800)),
        (Op::Remove(0), None),
        (Op::Remove(1), at(1_500)),
        (Op::Return(1), at(1_500)),
        (Op::Return(0), Some(ALL)),
    ]);
}

/// Q-13452: the map taken under the mark is dropped, and the gap after the segment cannot be judged (Q-7517).
#[test]
fn a_segment_mapped_under_the_mark_and_sealed_with_a_damaged_trailer_reads_as_in_a_new_reader() {
    let one = Ask { series: 1, ..ALL };
    history(vec![
        (Op::Write(2, 4, 0), Some(one)),
        (Op::Seal, None),
        (Op::Damage(27, Part::Trailer, 0), None),
    ]);
}

/// Q-13453: the summary has known where the damaged segment ended, so that it cannot note the gap beside it.
#[test]
fn a_segment_lost_beside_one_that_no_longer_reads_holds_back_a_reader_with_a_summary() {
    let mut h = History::new();
    let mut lives = [Lives::new(h.w.reader()), Lives::walks(h.w.reader())];
    let first = Ask {
        series: 1,
        times: Some((0, 0)),
        ..ALL
    };
    for (op, ask) in [
        (Op::Damage(0, Part::Header, 0), None),
        (Op::Seal, None),
        (Op::Seal, Some(first)),
        (Op::Damage(56_655, Part::Trailer, 0), None),
        (Op::Seal, None),
        (Op::ReleaseOwn(1), None),
    ] {
        h = h.apply(op);
        if let Some(ask) = ask {
            check(&mut h, &mut lives, ask).unwrap();
        }
    }
    let at = h.facts[0].committed;
    check_as_of(&mut h, &mut lives, at).unwrap();
    h = h.apply(Op::Lose(21_534));
    let id = *h.lost.first().unwrap();
    assert!(lives.iter().all(|l| !l.took.contains(&id)));
    for at in [i64::MIN, i64::MAX] {
        check_as_of(&mut h, &mut lives, at).unwrap();
    }
    assert!(h.w.reader().position_at(i64::MIN, &NONE).unwrap().complete);
    let [by_summary, by_walk] = &mut lives;
    assert!(!find(by_summary, i64::MIN).unwrap().complete);
    assert!(find(by_walk, i64::MIN).unwrap().complete);
}

/// Q-13453: the released prefix has one end for all generations, here that of the newer one.
#[test]
fn a_segment_lost_above_a_prefix_released_in_two_generations_holds_back_only_readers_that_took_from_it()
 {
    let one = Ask { series: 1, ..ALL };
    let mut h = History::new();
    let mut lives = [Lives::new(h.w.reader()), Lives::walks(h.w.reader())];
    for (op, ask) in [
        (Op::Seal, None),
        (Op::Restore, Some(one)),
        (Op::Release(1), None),
        (Op::Seal, None),
        (Op::ReleaseOwn(1), Some(one)),
        (Op::Lose(0), None),
    ] {
        h = h.apply(op);
        if let Some(ask) = ask {
            check(&mut h, &mut lives, ask).unwrap();
        }
    }
    let id = *h.lost.first().unwrap();
    let mark = h.w.mark().segment();
    for at in [i64::MIN, i64::MAX] {
        check_as_of(&mut h, &mut lives, at).unwrap();
    }
    check(&mut h, &mut lives, ALL).unwrap();
    for l in &mut lives {
        assert!(l.took.contains(&id));
        assert!(!l.r.wholly_lost(id, 0, mark).unwrap());
        assert!(!find(l, i64::MIN).unwrap().complete);
    }
    let mut new = h.w.reader();
    assert!(new.position_at(i64::MIN, &NONE).unwrap().complete);
}

/// The mark's own file id is below the restored segments' until the first write.
#[test]
fn a_segment_above_a_restored_mark_is_read_once_it_is_back() {
    let one = Ask { series: 1, ..ALL };
    let bounded = Ask {
        times: Some((0, 15_141)),
        above: Some(20_187),
        ..one
    };
    let ops = vec![
        (Op::Restore, Some(bounded), vec![]),
        (Op::Lose(0), None, vec![]),
        (Op::Remove(1), Some(one), vec![]),
        (Op::Return(0), None, vec![]),
    ];
    through_as_of(ops, (4 << 20, None)).unwrap();
}

/// The reader took the manifest in before the loss: with it, the segment below ends where its batches do.
#[test]
fn a_loss_recorded_since_is_not_taken_for_a_lost_tail_below_it() {
    let ops = vec![
        (Op::Restore, None, vec![]),
        (Op::Lose(1), None, vec![]),
        (Op::Damage(0, Part::Trailer, 0), None, vec![]),
    ];
    through_as_of(ops, (4 << 20, None)).unwrap();
}

/// Found absent once, and back when the one below it loses its end.
#[test]
fn a_segment_that_is_back_bounds_the_damaged_one_below_it() {
    for k in 0..4 {
        let ops = vec![
            (Op::Seal, None, vec![]),
            (Op::Seal, None, vec![]),
            (Op::Remove(52_273), None, vec![(0, 0)]),
            (Op::Return(0), None, vec![]),
            (Op::Seal, None, vec![]),
            (Op::Damage(k, Part::Trailer, 0), None, vec![]),
        ];
        through_as_of(ops, (4 << 20, None)).unwrap();
    }
}

/// The last batch of the one released was recorded lost before, and the reader stood then.
#[test]
fn a_fact_cut_off_before_the_release_of_its_segment_is_not_missed() {
    let one = Ask { series: 1, ..ALL };
    let times = Some((53_168, 5_858));
    history(vec![
        (Op::Drop(18_382), Some(one)),
        (Op::ReleaseOwn(2), Some(Ask { times, ..one })),
    ]);
}

/// The reader that lives on holds the index of the file replaced: what the new one's damage leaves whole is judged by
/// the new index in the same call.
#[test]
fn a_range_beside_the_damage_of_a_replaced_segment_is_complete_at_once() {
    history(vec![
        (Op::Damage(0, Part::Header, 0), one(None)),
        (Op::Drop(0), None),
        (Op::Damage(0, Part::Batches, 0), at(14867)),
    ]);
}

/// The same with a segment of batches of one fact, read through its series batches: at its first fact, which the damage
/// hit, at some between and at the one of the batch dropped.
#[test]
fn a_range_beside_the_damage_of_a_replaced_segment_read_by_its_series_is_complete_at_once() {
    let mut writes = 0;
    let mut h = History::new();
    while h.w.sealed().len() < 5 {
        h = h.apply(Op::Write(1, 1, 0));
        h.settle();
        writes += 1;
    }
    let n = h.w.sealed()[4].file_id;
    let of = |k: &usize| h.facts[*k].file_id == n;
    let of: Vec<usize> = (0..h.facts.len()).filter(of).collect();
    let (first, last) = (of[0], of[of.len() - 1]);
    assert_eq!(
        h.facts[last].at.sequence - h.facts[first].at.sequence,
        (last - first) as u64
    );
    for k in [first, first + 1, first + 9, last - 1, last] {
        let mut ops = vec![(Op::Write(1, 1, 0), None); writes];
        let mut ask = at(k as u16).unwrap();
        ask.series = 1 << h.facts[k].series_id;
        ops.extend([
            (Op::Damage(0, Part::Header, 0), one(None)),
            (Op::Drop(3), None),
            (Op::Damage(3, Part::Batches, 0), Some(ask)),
        ]);
        history(ops);
    }
}

/// The damaged segment below the lost one is of the generation before, so that there is no gap between them to note.
#[test]
fn a_segment_lost_just_after_a_restore_holds_back_no_reader_over_the_damaged_one_below_it() {
    let one = Ask { series: 1, ..ALL };
    let ops = vec![
        (Op::Release(2), None, vec![]),
        (Op::Restore, None, vec![]),
        (Op::Seal, Some(one), vec![]),
        (Op::Damage(19_862, Part::Trailer, 0), None, vec![]),
        (Op::Lose(14_491), None, vec![]),
    ];
    for block_len in [None, Some(2)] {
        through_as_of(ops.clone(), (4 << 20, block_len)).unwrap();
    }
}

/// Q-13864, what is left: the summary never held the segment that is back, and neither it nor the one lost above it
/// leaves a gap over the lowest that is held. Whether the loss is recorded in part makes no difference.
#[test]
fn a_segment_lost_in_part_above_one_that_the_summary_never_held_is_judged_as_one_removed() {
    let few = Some(Ask {
        series: 1,
        times: Some((24_783, 0)),
        ..ALL
    });
    for op in [Op::LosePart(0, false), Op::LosePart(0, true), Op::Remove(0)] {
        let ops = vec![
            (Op::Lose(0), None, vec![]),
            (Op::Remove(0), None, vec![]),
            (Op::Remove(0), None, vec![]),
            (Op::Return(1), few, vec![]),
            (op, None, vec![]),
            (Op::Return(0), one(None), vec![]),
        ];
        through_as_of(ops, (4 << 20, None)).unwrap();
    }
}

/// Q-13864: the summary was built while the second of the released segments was away, and nothing asked of the lookup
/// needs the first.
#[test]
fn a_segment_back_and_released_since_the_summary_was_built_is_told_released() {
    let ask = |times, above| {
        Some(Ask {
            series: 1,
            times,
            above,
            upto: None,
        })
    };
    let removed = vec![
        (Op::Restore, None),
        (Op::Remove(2), ask(None, Some(1_440))),
        (Op::Remove(1), None),
        (Op::Write(1, 6, 0), ask(None, None)),
        (Op::Return(0), None),
        (Op::Release(2), ask(Some((721, 20_245)), None)),
    ];
    history(removed);
}

/// Q-13864: the lost one is forgotten once chosen, and only then is the gap judged in which the other is back.
#[test]
fn a_segment_back_beside_one_found_lost_while_the_segments_are_read_is_read_in_the_same_lookup() {
    let above = Some(63_622);
    history(vec![
        (Op::Remove(1), one(None)),
        (Op::Write(1, 50, 0), None),
        (Op::Lose(1), None),
        (Op::Return(0), Some(Ask { above, ..ALL })),
    ]);
}

/// A segment gone just above one that was zeroed.
#[test]
fn a_segment_gone_above_a_zeroed_one_is_missed_by_a_reader_that_had_both() {
    let all = |times| Ask {
        series: 1,
        times,
        above: None,
        upto: None,
    };
    history(vec![
        (Op::Write(3, 42, 0), Some(all(None))),
        (Op::Seal, Some(all(None))),
        (Op::Remove(9043), None),
        (Op::Damage(23708, Part::Body, 0), None),
        (Op::Write(3, 91, 0), Some(all(Some((26988, 0))))),
    ]);
}

/// The lowest segment is gone with no record, and those above it, the last of their generation, are then released: no
/// hole is named below one of them (Q-13248).
#[test]
fn a_lowest_segment_gone_below_a_released_generation_leaves_no_hole() {
    let of = |times| Ask {
        series: 1,
        times,
        above: None,
        upto: None,
    };
    history(vec![
        (Op::Restore, Some(of(Some((22351, 35329))))),
        (Op::Remove(56097), None),
        (Op::Seal, None),
        (Op::Write(1, 1, 0), None),
        (Op::Write(1, 52, 0), Some(of(None))),
        (Op::Release(2), Some(of(Some((7495, 1441))))),
    ]);
    // One of them leaves before the restore.
    history(vec![
        (Op::Remove(23038), None),
        (Op::Release(1), None),
        (Op::Seal, None),
        (Op::Restore, Some(of(None))),
        (Op::Release(2), Some(of(Some((14420, 11536))))),
    ]);
}

/// Those above a released one are gone with no record, the last of them after the reader last looked (Q-13248).
#[test]
fn segments_gone_with_no_record_above_a_released_one_leave_no_hole() {
    let of = |times| Ask {
        series: 1,
        times,
        above: None,
        upto: None,
    };
    history(vec![
        (Op::Remove(32701), None),
        (Op::Restore, None),
        (Op::Release(1), Some(of(Some((2163, 8652))))),
        (Op::Remove(0), None),
        (Op::Write(3, 11, 0), Some(of(Some((6588, 2196))))),
    ]);
}

/// Q-7517: a gap is not judged below a segment whose header does not read, so only a reader that holds the zeroed one's
/// trailer knows of its positions.
#[test]
fn a_zeroed_segment_below_one_with_a_damaged_header_is_told_by_its_trailer_alone() {
    let mut h = History::new();
    for _ in 0..3 {
        h.seal();
    }
    h = h
        .apply(Op::Release(2))
        .apply(Op::Damage(3, Part::Header, 51));
    let mut lives = [Lives::new(h.w.reader()), Lives::walks(h.w.reader())];
    let ask = Ask { series: 1, ..ALL };
    check(&mut h, &mut lives, ask).unwrap();
    let zeroed = h.w.sealed()[2].file_id;
    h = h.apply(Op::Damage(2, Part::Body, 0));
    let last = h
        .facts
        .iter()
        .rfind(|f| f.file_id == zeroed)
        .copied()
        .unwrap();
    let held = find(&mut lives[0], last.committed).unwrap();
    let fresh = h.w.reader().position_at(last.committed, &NONE).unwrap();
    assert_eq!((held.position, held.complete), (Some(last.at), true));
    assert!(fresh.position < held.position && !fresh.complete);
    check_as_of(&mut h, &mut lives, last.committed).unwrap();
}

/// The lowest is gone, and lost but for a position, so that it stays: the gap past the released one is not let go too,
/// noted or, where that one's trailer did not read, not.
#[test]
fn a_segment_gone_above_a_released_one_leaves_a_hole_to_a_reader_that_holds_one_gone_below_it() {
    let one = |series| Some(Ask { series, ..ALL });
    history(vec![
        (Op::Remove(953), one(1)),
        (Op::Seal, None),
        (Op::LosePart(11_082, false), None),
        (
            Op::Release(1),
            Some(Ask {
                series: 4,
                times: Some((721, 49_026)),
                ..ALL
            }),
        ),
    ]);
    history(vec![
        (Op::Damage(19_666, Part::Trailer, 0), None),
        (Op::Write(1, 2, 0), one(1)),
        (Op::LosePart(7_244, false), one(1)),
        (Op::LosePart(8_876, false), None),
        (
            Op::Release(1),
            Some(Ask {
                series: 2,
                above: Some(16_505),
                ..ALL
            }),
        ),
    ]);
}

/// Recorded lost but for its end, then back, cut short and gone: the records together cover all of it.
#[test]
fn a_segment_recorded_lost_in_parts_before_and_after_it_was_back_is_no_hole() {
    history(vec![
        (Op::Remove(10_427), None),
        (Op::Seal, None),
        (Op::Tell(0, false), None),
        (Op::Return(0), Some(ALL)),
        (Op::Drop(11_742), None),
        (Op::LosePart(53_730, false), Some(ALL)),
    ]);
}

/// Beside a segment whose seal is cut off, one that left and is back since is no hole.
#[test]
fn a_reader_that_found_a_segment_gone_beside_a_damaged_one_is_whole_once_it_is_back() {
    let one = Some(Ask { series: 1, ..ALL });
    let mut ops = vec![
        (Op::Damage(48_450, Part::Cut, 1_983), None),
        (Op::Remove(44_440), one),
        (Op::Return(0), None),
    ];
    let as_of = ops.iter().cloned().map(|(op, ask)| (op, ask, vec![]));
    through_as_of(as_of.collect(), (4 << 20, None)).unwrap();
    ops[2].1 = one;
    history(ops);
}

/// The one back is not in the summary, and what decides was cut from it since: the listing says so.
#[test]
fn a_time_in_a_segment_that_is_back_and_cut_since_is_answered_as_a_new_reader_does() {
    let ops = vec![
        (Op::Remove(3_287), Some(Ask { series: 1, ..ALL }), vec![]),
        (Op::Return(0), None, vec![]),
        (Op::Damage(42_964, Part::Cut, 0), None, vec![(32_984, 0)]),
    ];
    through_as_of(ops, (4 << 20, None)).unwrap();
}

/// The last lookup reads the segment in use and is cut short, so it gives nothing of it; the restore takes that segment.
#[test]
fn a_reader_whose_lookup_was_cut_short_stands_by_what_it_read_over_a_restore() {
    let one = Some(Ask { series: 1, ..ALL });
    let ops = vec![
        (Op::Remove(195), None, vec![]),
        (Op::Lose(21_438), one, vec![]),
        (Op::LosePart(0, false), None, vec![]),
        (Op::Seal, None, vec![(0, 0)]),
        (Op::Return(0), None, vec![]),
        (Op::Write(1, 1, 0), one, vec![]),
        (Op::Restore, None, vec![]),
        (Op::Tell(0, false), None, vec![]),
    ];
    through_as_of(ops, (448, None)).unwrap();
}

/// The summary, built while that one was away, holds only the damaged one below the loss (Q-13453).
#[test]
fn a_time_beside_a_lost_segment_is_answered_once_the_one_between_it_and_a_damaged_one_is_back() {
    let ops = vec![
        (Op::Seal, None, vec![]),
        (Op::Remove(48_517), Some(Ask { series: 1, ..ALL }), vec![]),
        (Op::Damage(44_844, Part::Trailer, 0), None, vec![]),
        (Op::Lose(59_950), None, vec![]),
        (Op::Return(0), None, vec![]),
    ];
    through_as_of(ops, (4 << 20, None)).unwrap();
    // Two are lost side by side.
    let ops = vec![
        (Op::Seal, None, vec![]),
        (Op::Seal, None, vec![]),
        (Op::Remove(1), Some(Ask { series: 1, ..ALL }), vec![]),
        (Op::Damage(0, Part::Trailer, 0), None, vec![]),
        (Op::Lose(1), None, vec![]),
        (Op::Lose(1), None, vec![]),
        (Op::Return(0), None, vec![]),
    ];
    through_as_of(ops, (4 << 20, None)).unwrap();
}

/// Q-13864: the summary, built while that one was away, notes no gap below the lowest of a generation, and the time is
/// asked down to a damaged segment of the one before.
#[test]
fn a_time_in_the_first_segment_after_a_restore_that_is_back_is_answered_as_a_new_reader_does() {
    // The next one of its generation is sealed, or still the mark's.
    for last in [Op::Seal, Op::Write(1, 1, 0)] {
        let ops = vec![
            (Op::Restore, None, vec![]),
            (Op::Seal, None, vec![]),
            (Op::Remove(39_579), None, vec![]),
            (
                Op::Damage(3_395, Part::Body, 0),
                Some(Ask { series: 1, ..ALL }),
                vec![],
            ),
            (Op::Return(0), None, vec![]),
            (last, None, vec![(24_333, 0)]),
        ];
        through_as_of(ops, (4 << 20, None)).unwrap();
    }
}

/// Q-13864: as above, with the clock set back at the restore, so that the time is asked down to a segment lost above one
/// that no longer reads. The next lookup has the one that is back too.
#[test]
fn a_time_in_the_first_segment_after_a_restore_that_is_back_is_answered_over_a_lost_one() {
    let mut h = History::new();
    let old = h.w.sealed();
    let mut l = Lives::new(h.w.reader());
    h = h.apply(Op::Restore);
    h.w.clock
        .wall
        .fetch_sub(1_000_000 * MINUTE, Ordering::SeqCst);
    h = h.apply(Op::Seal).apply(Op::Remove(3));
    let back = *h.removed.first().unwrap();
    assert!(old.iter().all(|n| n.file_id < back));
    // It takes facts from the first segment alone.
    let first = h.facts[0];
    let wanted = [Wanted {
        series_id: first.series_id,
        from: first.t,
        to: first.t,
    }];
    assert_eq!(l.r.lookup(&wanted, &NONE).unwrap().facts.len(), 1);
    for op in [Op::Damage(1, Part::Trailer, 0), Op::Lose(2), Op::Return(0)] {
        h = h.apply(op);
    }
    assert!(h.damaged.contains(&old[1].file_id) && h.lost.contains(&old[2].file_id));
    let of: Vec<_> = h.facts.iter().filter(|f| f.file_id == back).collect();
    let at = of[0].committed;
    let want = h.w.reader().position_at(at, &NONE).unwrap();
    assert!(want.complete && want.position >= Some(of[0].at));
    assert_eq!(l.r.position_at(at, &NONE).unwrap(), want);
    let all: Vec<_> = (0..4).map(all_of).collect();
    let got = l.r.lookup(&all, &NONE).unwrap();
    let found = got.facts.iter().filter(|f| f.position.generation == 1);
    assert!(found.count() >= of.len());
}

/// The one released had no end that reads, one above it was gone before the summary was built, and one below it, which
/// facts were taken from, stays: only the end of the release says that positions are missing past it.
#[test]
fn a_segment_gone_above_a_released_one_that_had_no_end_is_missed() {
    let one = |times| {
        Some(Ask {
            series: 1,
            times,
            ..ALL
        })
    };
    let mut h = History::new();
    h.seal();
    let gone = h.w.sealed()[2].file_id;
    let of = (0..h.facts.len()).filter(|k| h.facts[*k].file_id == gone);
    let of: Vec<u16> = of.map(|k| k as u16).collect();
    for k in [of[0], of[of.len() / 2], of[of.len() - 1]] {
        history(vec![
            (Op::Seal, None),
            (Op::Damage(1, Part::Trailer, 0), None),
            (Op::Remove(2), one(None)),
            (Op::Remove(0), None),
            (Op::Release(1), one(Some((k, k + 3)))),
        ]);
    }
}
