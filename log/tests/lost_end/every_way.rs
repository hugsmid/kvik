//! Damage anywhere in a log: a pass, a lookup and the next start name the same lost positions.

use super::*;

/// The batches of one segment, by items, and whether it is sealed once it is left.
pub(super) type Shape = (Vec<usize>, bool);

/// Where a damaged span starts: the segment, the batch and the share of what lies from there on.
#[derive(Clone, Copy, Debug)]
pub(super) struct Place {
    pub(super) segment: u8,
    pub(super) batch: u8,
    /// In the header, not the batch.
    pub(super) header: bool,
    pub(super) at: u16,
    /// Bytes, or to the segment's end.
    pub(super) length: Option<u16>,
    pub(super) fill: Fill,
    /// Batches a live reader took before the damage, of those before it.
    pub(super) read: u8,
}

pub(super) fn shapes() -> impl Strategy<Value = Vec<Shape>> {
    let batches = prop::collection::vec(1usize..=5, 1..=3);
    prop::collection::vec((batches, any::<bool>()), 1..=4)
}

pub(super) fn place() -> impl Strategy<Value = Place> {
    let length = prop_oneof![
        2 => Just(None),
        1 => (1u16..=300).prop_map(Some),
    ];
    let at = prop_oneof![
        3 => any::<u16>(),
        // In the last bytes of the batch, the zeros it ends in.
        2 => (0u16..=12).prop_map(|k| u16::MAX - k),
        1 => Just(0),
    ];
    let fill = prop::sample::select(FILLS.to_vec());
    let header = prop::bool::weighted(0.1);
    (
        any::<u8>(),
        any::<u8>(),
        header,
        at,
        length,
        fill,
        any::<u8>(),
    )
        .prop_map(|(segment, batch, header, at, length, fill, read)| Place {
            segment,
            batch,
            header,
            at,
            length,
            fill,
            read,
        })
}

/// A log of `shapes`, its writer stopped.
pub(super) fn written(shapes: &[Shape], zeros: bool) -> Rig {
    let mut r = Rig::new();
    r.open();
    for (k, (batches, sealed)) in shapes.iter().enumerate() {
        for &n in batches {
            let mut items = r.facts(n);
            if zeros {
                for item in &mut items {
                    let Item::Fact(row) = item else { continue };
                    row.value = Value::F64(0);
                }
            }
            r.write(items);
        }
        if k + 1 < shapes.len() {
            r.pass_seal_interval();
            // The mark leaves the segment at the next commit.
            r.write_facts(1);
            if *sealed {
                r.seal();
            }
        }
    }
    r.assert_no_fault();
    r.w = None;
    r
}

/// The segment and bytes each of `places` damages, but for one in a segment with no batch, and the position up to
/// which a live reader reads first: it stops below all damage, as what it read before is not read again (Q-928).
pub(super) fn spans_of(r: &Rig, places: &[Place]) -> (Vec<(Span, Fill)>, u64) {
    let mark = r.mark();
    let segments: Vec<u64> = r.segments().iter().map(|s| s.0.file_id).collect();
    let segments: Vec<u64> = segments
        .into_iter()
        .filter(|&f| f <= mark.file_id)
        .collect();
    let mut upto = u64::MAX;
    let mut spans = Vec::new();
    for place in places {
        let file_id = segments[usize::from(place.segment) % segments.len()];
        let batches = layout(r, file_id);
        if batches.is_empty() {
            continue;
        }
        let b = &batches[usize::from(place.batch) % batches.len()];
        // `at` u16::MAX - k is k bytes before the batch's end.
        let near_end = u64::from(u16::MAX - place.at);
        let from = if place.header {
            HEADER * u64::from(place.at) / (1 << 16)
        } else if near_end <= 12 {
            b.end - 1 - near_end
        } else {
            b.offset + (b.end - b.offset) * u64::from(place.at) / (1 << 16)
        };
        let end = if file_id == mark.file_id {
            mark.offset
        } else {
            r.fs.read(&r.segment(file_id).1).unwrap().len() as u64
        };
        let to = place.length.map_or(end, |l| end.min(from + u64::from(l)));
        let first = if place.header { &batches[0] } else { b };
        let below = first.content.first_sequence - 1;
        upto = upto.min(below * u64::from(place.read) / 255);
        spans.push(((file_id, from, to), place.fill));
    }
    (spans, upto)
}

/// Whether a start judges the log from its first position: with no batch or trailer left in the newest sealed segment.
pub(super) fn judged_from_the_first(r: &Rig) -> bool {
    let newest = r.segments().into_iter().rfind(|(n, _)| n.sealed);
    newest.is_some_and(|(n, p)| {
        let bytes = r.fs.read(&p).unwrap();
        let s = scan(&bytes, &identity(&n), ScanLimit::End).unwrap();
        s.seal.is_none() && s.batches.is_empty()
    })
}

/// Checks that every way to read a log of `shapes` with `places` damaged names the same positions, and each
/// acknowledged one is read or named, never both.
pub(super) fn check(shapes: &[Shape], places: &[Place], zeros: bool, new_boot: bool) {
    let mut r = written(shapes, zeros);
    let mark = r.mark();
    let (spans, upto) = spans_of(&r, places);
    let mut live = r.reader();
    let mut followed = Seen::default();
    let position = |sequence| Position {
        generation: 0,
        sequence,
    };
    let (u, _) = live.refresh_upto(usize::MAX, position(upto)).unwrap();
    followed.take(&u.events, mark.last_sequence);
    if upto % 2 == 0 {
        look_up(&mut live, &[]);
    }

    for ((file_id, from, to), fill) in spans {
        damage(&r, file_id, (from, to), fill);
    }

    let seen = new_reader(&mut r);
    let named = seen.named();
    for (p, item) in &r.acked {
        assert_ne!(
            seen.read.contains_key(p),
            named.contains(p),
            "{p}: {seen:?}"
        );
        assert!(seen.read.get(p).is_none_or(|i| i == item), "{p}");
    }
    assert!(named.iter().all(|p| r.acked.contains_key(p)), "{seen:?}");
    let total: u64 = seen.lost.iter().map(|(a, z)| z - a + 1).sum();
    assert_eq!(total as usize, named.len(), "once: {seen:?}");
    // A sealed segment's end is a region and a hole over the same positions.
    let lost: BTreeSet<u64> = seen.lost.iter().flat_map(|&(a, z)| a..=z).collect();
    assert_eq!(lost, named, "{seen:?}");

    followed.refresh(&mut live, mark.last_sequence);
    assert_eq!(
        (&followed.read, followed.named()),
        (&seen.read, named.clone())
    );
    followed.refresh(&mut live, mark.last_sequence);
    assert_eq!(followed.lost, seen.lost);

    for reader in [&mut r.reader(), &mut live] {
        let (facts, whole) = look_up(reader, &[]);
        assert!(facts == seen.read && whole == named.is_empty(), "{seen:?}");
        assert_eq!(look_up(reader, &seen.spans), (seen.read.clone(), true));
        for k in 0..seen.spans.len() {
            let mut less = seen.spans.clone();
            less.remove(k);
            assert!(!look_up(reader, &less).1, "{seen:?}");
        }
    }

    let from_the_first = judged_from_the_first(&r);
    r.kill();
    r.boot += u8::from(new_boot);
    let report = r.open();
    let mut after = new_reader(&mut r);
    let found = report.losses.iter().filter(|l| certain(l));
    let mut then: BTreeSet<u64> = found
        .flat_map(|l| l.first.unwrap()..=l.last.unwrap())
        .collect();
    then.extend(after.named());
    if from_the_first {
        then.retain(|p| !seen.read.contains_key(p));
    }
    assert_eq!(then, named, "{report:?} then {after:?}");
    after.read.retain(|p, _| r.acked.contains_key(p));
    assert_eq!(after.read, seen.read);
}

pub(super) fn place_of(segment: u8, header: bool) -> Place {
    Place {
        segment,
        batch: 0,
        header,
        at: 0,
        length: None,
        fill: Fill::Ones,
        read: 0,
    }
}

/// The reader looked everything up before the damage.
#[test]
fn a_segment_damaged_whole_is_one_loss_to_a_lookup_that_read_the_trailer_before_it() {
    let shapes = [(vec![1], false), (vec![1], true), (vec![1], false)];
    let places = [place_of(0, false), place_of(1, true)];
    check(&shapes, &places, false, false);
}

/// The reader found the end of the segment before it whole, before the damage.
#[test]
fn a_segment_damaged_whole_after_a_lookup_is_lost_at_the_end_of_the_one_before_it() {
    let shapes = vec![(vec![1], false); 4];
    let places = [place_of(0, false), place_of(2, true)];
    check(&shapes, &places, false, false);
}

/// The reader read each segment before the damage, and nothing is left above the lowest one's header.
#[test]
fn a_log_damaged_whole_above_its_first_header_is_all_named_to_a_lookup_that_read_it_before() {
    let shapes = vec![(vec![1], false); 3];
    let places = [place_of(1, true), place_of(0, false), place_of(2, true)];
    check(&shapes, &places, false, false);
}

/// The reader kept the seal index of the segment before it, whose seal is then damaged too.
#[test]
fn a_segment_damaged_whole_is_one_loss_to_a_lookup_that_kept_the_index_of_the_one_before_it() {
    let shapes = [
        (vec![1], false),
        (vec![1, 1, 1], false),
        (vec![1], true),
        (vec![1], false),
    ];
    let seal = Place {
        batch: 3,
        at: u16::MAX,
        fill: Fill::Zeros,
        ..place_of(1, false)
    };
    check(&shapes, &[seal, place_of(2, true)], false, false);
}

/// Whether each of `wanted` is complete to a caller that holds the head of the mark's segment lost and nothing else.
fn told_the_marks(r: &Rig, reader: &mut LogReader, wanted: &[Wanted]) -> Vec<bool> {
    let mark = r.mark().file_id;
    let found = reader.lookup(wanted, &|f, a, _| f == mark && a >= HEADER);
    found.unwrap().complete
}

/// The reader holds the index of segment 1, whose end is damaged since: no series asked for there is complete, nor any
/// beside it.
#[test]
fn the_loss_at_the_marks_head_does_not_hold_one_below_a_segment_that_reads() {
    let shapes = [(vec![1, 1], true), (vec![1], true), (vec![1], false)];
    let mut r = written(&shapes, false);
    let mut live = r.reader();
    assert!(look_up(&mut live, &[]).1);
    let spans = spans_of(
        &r,
        &[
            Place {
                batch: 1,
                ..place_of(0, false)
            },
            place_of(2, true),
        ],
    )
    .0;
    for ((file_id, from, to), fill) in spans {
        damage(&r, file_id, (from, to), fill);
    }
    // Of times past those of segment 1.
    let later = every().into_iter().map(|w| Wanted { from: T0 + 3, ..w });
    let wanted: Vec<_> = every().into_iter().chain(later).collect();
    for _ in 0..2 {
        assert_eq!(told_the_marks(&r, &mut live, &wanted), [false; 6]);
    }
}

/// Segment 1 is whole with its seal and not renamed yet; segment 2 is gone, and segment 3 reads.
#[test]
fn the_loss_at_the_marks_head_does_not_hold_a_segment_gone_after_a_whole_one() {
    let mut r = written(
        &[
            (vec![1], true),
            (vec![1], true),
            (vec![1], true),
            (vec![1], false),
        ],
        false,
    );
    let (n, path) = r.segment(1);
    assert!(n.sealed);
    let open = kvik_log::name::SegmentName { sealed: false, ..n };
    r.fs.rename(&path, &path.with_file_name(open.to_string()))
        .unwrap();
    let whole = r.reader();
    assert!(look_up(&mut { whole }, &[]).1);
    r.fs.remove_file(&r.segment(2).1).unwrap();
    damage(&r, 4, (0, u64::MAX), Fill::Ones);
    let mut reader = r.reader();
    for _ in 0..2 {
        assert_eq!(told_the_marks(&r, &mut reader, &every()), [false; 3]);
    }
}

proptest! {
    #[test]
    fn every_way_to_read_a_damaged_log_names_the_same_lost_positions(
        shapes in shapes(),
        places in prop::collection::vec(place(), 1..=3),
        zeros in any::<bool>(),
        new_boot in any::<bool>(),
    ) {
        check(&shapes, &places, zeros, new_boot);
    }
}
