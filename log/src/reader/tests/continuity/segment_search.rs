//! The segment search over unreadable and garbled segments (Q-9880, Q-10840 to Q-10842).

use super::*;
use crate::reader::WantedAt;

fn first(spans: &Spans, n: &SegmentName) -> Position {
    Position {
        generation: 0,
        sequence: spans[&n.file_id].0,
    }
}

fn at(sequence: u64) -> WantedAt {
    WantedAt {
        series_id: 0,
        t: 0,
        position: Position {
            generation: 0,
            sequence,
        },
    }
}

// Q-10840: only the segment just above the holder might hold a position the unreadable one could cover.
#[test]
fn a_position_below_an_unreadable_segment_is_found_unless_the_unreadable_one_is_next_above() {
    let (fs, all, spans) = stopped();
    let last = names(&fs).last().unwrap().file_id;
    let mut bad = Vec::new();
    for (i, gone) in all.iter().enumerate() {
        fs.fail_reads(Some(&gone.to_string()));
        for (j, n) in all[..i].iter().enumerate() {
            for seq in [spans[&n.file_id].0, spans[&n.file_id].1] {
                let got = reader(&fs, 90).segment_holding(seq, 0, last, &mut Default::default());
                let right = if j + 1 == i {
                    got.is_err()
                } else {
                    matches!(got, Ok(Some(k)) if k == n.file_id)
                };
                if !right {
                    bad.push((gone.file_id, n.file_id, seq, got));
                }
            }
        }
    }
    fs.fail_reads(None);
    assert!(bad.is_empty(), "{bad:?}");
}

#[test]
fn a_lookup_at_a_position_two_or_more_segments_below_an_unreadable_one_is_complete() {
    let (fs, all, spans) = stopped();
    let mut bad = Vec::new();
    for (i, gone) in all.iter().enumerate() {
        fs.fail_reads(Some(&gone.to_string()));
        for n in &all[..i.saturating_sub(1)] {
            let got = reader(&fs, 91).lookup_at(&[at(spans[&n.file_id].0)], &|_, _, _| false);
            if !got.as_ref().is_ok_and(|l| l.complete == [true]) {
                bad.push((gone.file_id, n.file_id, got.map(|l| l.complete)));
            }
        }
    }
    fs.fail_reads(None);
    assert!(bad.is_empty(), "{bad:?}");
}

// Q-10841: the three-newest shortcut hands an unreadable file to the full search.
#[test]
fn a_seed_two_or_more_segments_below_an_unreadable_one_starts_in_its_segment() {
    let (fs, all, spans) = stopped();
    let mut bad = Vec::new();
    for (i, gone) in all.iter().enumerate() {
        fs.fail_reads(Some(&gone.to_string()));
        for n in &all[..i.saturating_sub(1)] {
            let mut r = reader(&fs, 94);
            let got = r.start_after(first(&spans, n));
            if !matches!(got, Ok(true)) || r.view.file_id != n.file_id {
                bad.push((gone.file_id, n.file_id, got, r.view.file_id));
            }
        }
    }
    fs.fail_reads(None);
    assert!(bad.is_empty(), "{bad:?}");
}

// Q-10842: a present segment whose header does not decode is unreadable, not absent.
#[test]
fn a_lookup_at_a_position_in_a_garbled_header_segment_fails() {
    let (fs, all, spans) = stopped();
    let gone = all[2];
    fs.poke(&segment_path(gone), 0, &[0xFF; 16]);
    let got = reader(&fs, 93).lookup_at(&[at(spans[&gone.file_id].0)], &|_, _, _| false);
    assert!(
        got.is_err(),
        "{:?}",
        got.map(|l| (l.complete, l.facts.len()))
    );
}

#[test]
fn a_garbled_header_fails_the_search_only_where_it_might_hold_the_sequence() {
    let (fs, all, spans) = stopped();
    let last = names(&fs).last().unwrap().file_id;
    let gone = all[2];
    fs.poke(&segment_path(gone), 0, &[0xFF; 16]);
    let r = reader(&fs, 92);
    let search = |seq| r.segment_holding(seq, 0, last, &mut Default::default());
    for n in [all[1], gone] {
        let got = search(spans[&n.file_id].1);
        assert!(got.is_err(), "last of {n}: {got:?}");
    }
    for n in [all[0], all[3], all[4]] {
        for seq in [spans[&n.file_id].0, spans[&n.file_id].1] {
            assert_eq!(search(seq).unwrap(), Some(n.file_id), "{seq} in {n}");
        }
    }
}
