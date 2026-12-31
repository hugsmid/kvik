//! `kvik verify` on sealed segments a start sealed over recorded losses (format.md A.4, A.9; Q-10931).

mod verify_support;

use kvik_files::record::{AckedLoss, Acknowledgement};
use kvik_log::body::SegmentIndex;
use kvik_log::segment::{SealSummary, encode_seal};
use proptest::prelude::*;
use verify_support::*;

const OPEN3: &str = "log/00000000-0000000000000003.open";
const FIRST: u64 = 4;

fn fact(seq: u64) -> Item {
    Item::Fact(FactRow {
        series_id: 1,
        t: T0 + seq as i64 * S,
        quality: Quality::Good,
        flags: FactFlags::default(),
        value: LogValue::F64((seq as f64).to_bits()),
        changed_at: None,
    })
}

/// Segment 2 with one fact per batch from `FIRST`, the batches marked in `damaged` overwritten with `fill`, sealed
/// at the end of its last kept batch as a start seals (trailing damaged batches dropped, unless `keep_tail`). Returns
/// the bytes and the kept range.
fn sealed_over(
    damaged: &[bool],
    fill: u8,
    keep_tail: bool,
    generation: u32,
) -> (Vec<u8>, (u64, u64)) {
    let id = SegmentIdentity {
        store_id: STORE_ID,
        file_id: 2,
        generation,
    };
    let mut img = SegmentImage::create_ahead(id, 1, 1 << 20).unwrap();
    img.take_into_use(FIRST).unwrap();
    for (i, _) in damaged.iter().enumerate() {
        let seq = FIRST + i as u64;
        let c = BatchContent {
            first_sequence: seq,
            received_at: T0 + seq as i64 * S,
            items: vec![fact(seq)],
        };
        img.append(&c.builder().unwrap(), T0 + seq as i64 * S)
            .unwrap();
    }
    let spans: Vec<(u64, u64)> = scan(img.bytes(), &id, ScanLimit::End)
        .unwrap()
        .batches
        .iter()
        .map(|b| (b.offset, b.end()))
        .collect();
    let kept: Vec<usize> = (0..damaged.len()).filter(|&i| !damaged[i]).collect();
    for (i, &(from, to)) in spans.iter().enumerate() {
        if damaged[i] {
            img.bytes_mut()[from as usize..to as usize].fill(fill);
        }
    }
    let (k0, k1) = (*kept.first().unwrap(), *kept.last().unwrap());
    let seq = |i: usize| FIRST + i as u64;
    let time = |i: usize| T0 + seq(i) as i64 * S;
    let summary = SealSummary {
        entry_count: kept.len() as u64,
        first_sequence: seq(k0),
        last_sequence: seq(k1),
        first_commit_time: time(k0),
        last_commit_time: time(k1),
        batch_count: kept.len() as u64,
    };
    let index = SegmentIndex {
        flags: 0,
        records: vec![IndexRecord {
            series_id: 1,
            fact_count: kept.len() as u32,
            min_t: time(k0),
            max_t: time(k1),
        }],
    };
    let end = if keep_tail {
        spans.last().unwrap().1
    } else {
        spans[k1].1
    } as usize;
    let mut bytes = img.into_bytes();
    bytes.truncate(end);
    let seal = encode_seal(&bytes, &summary, &index).unwrap();
    bytes.extend_from_slice(&seal);
    (bytes, (seq(k0), seq(k1)))
}

/// How `store_with` records its losses and seals segment 2.
#[derive(Clone, Copy, Default)]
struct Shape {
    generation: u32,
    segment_generation: u32,
    file_scoped: bool,
    acknowledged: bool,
    keep_tail: bool,
    other_file: bool,
    last_in_generation_1: bool,
    descending_identities: bool,
    /// The first this many losses are of cause 3, lost in the bucket.
    in_bucket: usize,
}

/// A store whose segment 2 is `sealed_over(damaged, fill)`, an open segment 3 after it, and one log-scoped `0x23`
/// of generation 0 per range in `losses`.
fn store_over(damaged: &[bool], fill: u8, losses: &[(u64, u64)]) -> GoldenStore {
    store_with(damaged, fill, losses, Shape::default())
}

/// As `store_over`, the losses and seal shaped by `shape`.
fn store_with(damaged: &[bool], fill: u8, losses: &[(u64, u64)], shape: Shape) -> GoldenStore {
    let g = GoldenStore::new();
    let (kvl2, range) = sealed_over(damaged, fill, shape.keep_tail, shape.segment_generation);
    let kvl2_hash: [u8; 32] = Sha256::digest(&kvl2).into();
    let sg = shape.segment_generation;
    g.write(&format!("log/{sg:08x}-0000000000000002.kvl"), &kvl2);
    let next = FIRST + damaged.len() as u64;
    let (open_bytes, mark_off) = build_open_segment(
        sg,
        3,
        next,
        T0 + next as i64 * S,
        T0 + next as i64 * S,
        vec![fact(next)],
        4096,
    );
    g.write(&format!("log/{sg:08x}-0000000000000003.open"), &open_bytes);
    let mut mark_bytes = vec![0u8; MARK_LEN];
    mark_bytes[..128].copy_from_slice(
        &MarkSlot {
            generation: sg,
            store_id: STORE_ID,
            boot_id: BOOT_ID,
            counter: 2,
            file_id: 3,
            offset: mark_off,
            last_sequence: next,
            max_series_id: 1,
            stamp: ResetStamp::default(),
        }
        .encode(),
    );
    g.write("log/MARK", &mark_bytes);

    let mut man = encode_initial(STORE_ID, T0);
    let seg = |file_id, generation, range, hash| FileDescription {
        kind: man_kind::LOG_SEGMENT,
        class: FileClass::None,
        generation,
        file_id,
        range: Some(range),
        hash,
        inputs: Vec::new(),
    };
    let sealed = ManBody::Sealed(vec![
        seg(1, 0, ((0, 1), (0, 3)), g.kvl1_hash),
        seg(
            2,
            shape.segment_generation,
            (
                (shape.segment_generation, range.0),
                (shape.segment_generation, range.1),
            ),
            kvl2_hash,
        ),
    ]);
    man.extend_from_slice(&ManRecord::new(2, 0, T0, sealed).encode().unwrap());
    for (i, &(first, last)) in losses.iter().enumerate() {
        let lgen = if shape.last_in_generation_1 && i + 1 == losses.len() {
            1
        } else {
            shape.generation
        };
        let body = ManBody::LostRange(LostRange {
            identity: (
                lgen,
                if shape.descending_identities {
                    1000 - first
                } else {
                    first
                },
            ),
            first: (lgen, first),
            last: (lgen, last),
            file_id: if shape.other_file { 99 } else { 2 },
            offset: if shape.file_scoped { 0 } else { 64 },
            length: 128,
            cause: if i < shape.in_bucket {
                LossCause::LostInBucket
            } else {
                LossCause::Corruption
            },
            boot_id: BOOT_ID,
            id_floor: 1,
            time_before: Some(T0),
            time_after: Some(T0 + 60 * S),
            extends: false,
            stamp: None,
            positions: shape.file_scoped.then_some(1),
        });
        man.extend_from_slice(&ManRecord::new(3 + i as u64, 0, T0, body).encode().unwrap());
    }
    if shape.acknowledged {
        let lgen = shape.generation;
        let ack = Acknowledgement {
            losses: losses
                .iter()
                .map(|&(first, last)| AckedLoss {
                    identity: (lgen, first),
                    first: (lgen, first),
                    last: (lgen, last),
                })
                .collect(),
            rebuild: None,
            outcome: None,
            restored: None,
            seen: Vec::new(),
            restated: None,
        };
        let rec = ManRecord::new(
            3 + losses.len() as u64,
            0,
            T0,
            ManBody::Acknowledgement(ack),
        );
        man.extend_from_slice(&rec.encode().unwrap());
    }
    g.write("MANIFEST", &man);
    for rel in [
        "derived/logdir-0000000000000001.root",
        "derived/logdir-00000000-0000000000000001.grp",
        "derived/series-0000000000000001.sdir",
        "derived/status-0000000000000001.stat",
        "data/00000000-0000000000000001.kvc",
        "data/00000000-0000000000000001.kvi",
        "registry/00000000-0000000000000001.reg",
        "registry/labels/00000000-0000000000000000-0000000000000005-0000000000000001.lab",
        "tree/00000000-0000000000000001.kvt",
        "tree/root-0000000000000001.kvr",
    ] {
        g.remove(rel);
    }
    g
}

fn verify(g: &GoldenStore) -> (String, bool) {
    let (out, res) = g.run("verify --no-lease --format jsonl");
    (out, res.is_ok())
}

fn gen_of(out: &str) -> u32 {
    u32::from(out.contains("log/00000001-0000000000000002.kvl"))
}

fn seg2_row(out: &str) -> (String, String, String, String) {
    find_row(
        out,
        &format!("log/{:08x}-0000000000000002.kvl", gen_of(out)),
    )
}

#[test]
fn a_start_sealed_over_a_recorded_loss_at_the_head_verifies_clean_with_a_note() {
    let g = store_over(&[true, false, false, false], 0, &[(4, 4)]);
    let (out, ok) = verify(&g);
    assert!(ok, "{out}");
    let (_, result, clause, detail) = seg2_row(&out);
    assert_eq!((result.as_str(), clause.as_str()), ("ok", "A.4"), "{out}");
    assert!(
        detail.contains("1 lost range(s)") && detail.contains("4-4"),
        "{detail}"
    );
}

#[test]
fn a_start_sealed_over_a_recorded_loss_in_the_middle_verifies_clean_with_a_note() {
    let g = store_over(&[false, true, true, false], 0, &[(5, 6)]);
    let (out, ok) = verify(&g);
    assert!(ok, "{out}");
    let (_, result, _, detail) = seg2_row(&out);
    assert_eq!(result, "ok");
    assert!(
        detail.contains("1 lost range(s)") && detail.contains("5-6"),
        "{detail}"
    );
}

#[test]
fn a_start_sealed_over_a_recorded_loss_at_the_tail_verifies_clean() {
    let g = store_over(&[false, false, true, true], 0, &[(6, 7)]);
    let (out, ok) = verify(&g);
    assert!(ok, "{out}");
}

#[test]
fn a_damaged_middle_of_non_zero_bytes_covered_by_a_loss_verifies_clean() {
    let g = store_over(&[false, true, false], 0xff, &[(5, 5)]);
    let (out, ok) = verify(&g);
    assert!(ok, "{out}");
}

#[test]
fn a_start_sealed_over_a_loss_at_the_head_without_its_record_fails() {
    let g = store_over(&[true, false, false], 0, &[]);
    let (out, ok) = verify(&g);
    assert!(!ok);
    assert_eq!(seg2_row(&out).1, "error", "{out}");
}

#[test]
fn a_start_sealed_over_a_loss_in_the_middle_without_its_record_fails() {
    let g = store_over(&[false, true, false], 0, &[]);
    let (out, ok) = verify(&g);
    assert!(!ok);
    assert_eq!(seg2_row(&out).1, "error", "{out}");
}

#[test]
fn a_start_sealed_over_a_loss_at_the_tail_without_its_record_fails() {
    let g = store_over(&[false, false, true], 0, &[]);
    let (out, ok) = verify(&g);
    assert!(!ok);
    assert_eq!(find_row(&out, OPEN3).1, "error", "{out}");
}

#[test]
fn a_middle_region_a_loss_covers_only_in_part_fails() {
    let g = store_over(&[false, true, true, false], 0, &[(5, 5)]);
    let (out, ok) = verify(&g);
    assert!(!ok);
    assert_eq!(seg2_row(&out).1, "error", "{out}");
}

#[test]
fn a_region_split_across_two_touching_losses_verifies_clean_with_a_note() {
    let g = store_over(&[false, true, true, false], 0, &[(5, 5), (6, 6)]);
    let (out, ok) = verify(&g);
    assert!(ok, "{out}");
    let (_, result, _, detail) = seg2_row(&out);
    assert_eq!(result, "ok");
    assert!(detail.contains("5-6"), "{detail}");
}

#[test]
fn touching_losses_merge_whatever_order_their_identities_fall_in() {
    let shape = Shape {
        descending_identities: true,
        ..Shape::default()
    };
    let g = store_with(&[false, true, true, false], 0, &[(5, 5), (6, 6)], shape);
    let (out, ok) = verify(&g);
    assert!(ok, "{out}");
    assert!(seg2_row(&out).3.contains("5-6"), "{out}");
}

#[test]
fn a_head_region_resealed_under_one_loss_then_rotted_under_a_touching_one_verifies_clean() {
    let g = store_over(&[true, true, true, false, false], 0, &[(4, 5), (6, 6)]);
    let (out, ok) = verify(&g);
    assert!(ok, "{out}");
    let (_, result, _, detail) = seg2_row(&out);
    assert_eq!(result, "ok");
    assert!(detail.contains("4-6"), "{detail}");
}

#[test]
fn a_region_under_two_overlapping_losses_verifies_clean() {
    let g = store_over(&[false, true, true, true, false], 0, &[(5, 6), (6, 7)]);
    let (out, ok) = verify(&g);
    assert!(ok, "{out}");
}

#[test]
fn a_region_under_a_loss_with_a_smaller_one_inside_it_verifies_clean() {
    let g = store_over(&[false, true, true, true, false], 0, &[(5, 7), (6, 6)]);
    let (out, ok) = verify(&g);
    assert!(ok, "{out}");
}

#[test]
fn a_loss_of_another_generation_does_not_join_a_touching_one() {
    let shape = Shape {
        last_in_generation_1: true,
        ..Shape::default()
    };
    let g = store_with(&[false, true, true, false], 0, &[(5, 5), (6, 6)], shape);
    let (out, ok) = verify(&g);
    assert!(!ok);
    assert_eq!(seg2_row(&out).1, "error", "{out}");
}

#[test]
fn a_region_under_two_losses_with_a_hole_between_fails() {
    let g = store_over(&[false, true, true, true, false], 0, &[(5, 5), (7, 7)]);
    let (out, ok) = verify(&g);
    assert!(!ok);
    assert_eq!(seg2_row(&out).1, "error", "{out}");
}

#[test]
fn a_file_scoped_loss_does_not_cover_a_region() {
    let shape = Shape {
        file_scoped: true,
        ..Shape::default()
    };
    let g = store_with(&[false, true, false, false], 0, &[(5, 5)], shape);
    let (out, ok) = verify(&g);
    assert!(!ok);
    assert_eq!(seg2_row(&out).1, "error", "{out}");
}

#[test]
fn a_wide_file_scoped_loss_does_not_cover_a_region() {
    let shape = Shape {
        file_scoped: true,
        ..Shape::default()
    };
    let g = store_with(&[false, true, false, false], 0, &[(1, 9)], shape);
    let (out, ok) = verify(&g);
    assert!(!ok);
    assert_eq!(seg2_row(&out).1, "error", "{out}");
}

#[test]
fn a_loss_of_another_generation_over_the_same_sequences_does_not_cover_a_region() {
    let shape = Shape {
        generation: 1,
        ..Shape::default()
    };
    let g = store_with(&[false, true, false, false], 0, &[(5, 5)], shape);
    let (out, ok) = verify(&g);
    assert!(!ok);
    assert_eq!(seg2_row(&out).1, "error", "{out}");
}

#[test]
fn a_loss_of_the_segments_own_non_zero_generation_covers_a_region() {
    let shape = Shape {
        generation: 1,
        segment_generation: 1,
        ..Shape::default()
    };
    let g = store_with(&[false, true, false, false], 0, &[(5, 5)], shape);
    let (out, ok) = verify(&g);
    assert!(ok, "{out}");
    assert!(seg2_row(&out).3.contains("5-5"), "{out}");
}

#[test]
fn an_acknowledged_loss_still_covers_a_region() {
    let shape = Shape {
        acknowledged: true,
        ..Shape::default()
    };
    let g = store_with(&[false, true, false, false], 0, &[(5, 5)], shape);
    let (out, ok) = verify(&g);
    assert!(ok, "{out}");
    assert!(seg2_row(&out).3.contains("5-5"), "{out}");
}

#[test]
fn a_region_after_the_last_batch_fails_whatever_loss_covers_it() {
    let shape = Shape {
        keep_tail: true,
        ..Shape::default()
    };
    for (fill, losses) in [(0xff, [(6, 6)]), (0, [(6, 6)]), (0xff, [(6, 60)])] {
        let g = store_with(&[false, false, true], fill, &losses, shape);
        let (out, ok) = verify(&g);
        assert!(!ok, "{out}");
        assert_eq!(seg2_row(&out).1, "error", "{out}");
    }
}

#[test]
fn a_log_scoped_loss_naming_another_segment_covers_by_position() {
    let shape = Shape {
        other_file: true,
        ..Shape::default()
    };
    let g = store_with(&[false, true, false], 0, &[(5, 5)], shape);
    let (out, ok) = verify(&g);
    assert!(ok, "{out}");
}

#[test]
fn a_loss_in_another_part_of_the_log_does_not_cover_a_region() {
    let g = store_over(&[false, true, false, false], 0, &[(6, 7)]);
    let (out, ok) = verify(&g);
    assert!(!ok);
    assert_eq!(seg2_row(&out).1, "error", "{out}");
}

#[test]
fn a_covered_middle_region_verifies_clean_under_quick() {
    let g = store_over(&[false, true, false], 0, &[(5, 5)]);
    let (out, res) = g.run("verify --no-lease --quick --format jsonl");
    assert!(res.is_ok(), "{out}");
}

#[test]
fn an_uncovered_middle_region_fails_under_quick() {
    let g = store_over(&[false, true, false], 0, &[]);
    let (out, res) = g.run("verify --no-lease --quick --format jsonl");
    assert!(res.is_err(), "{out}");
}

/// The row of segment 2, positions 4 to 7, with its file gone and `losses` recorded.
fn missing(losses: &[(u64, u64)], shape: Shape) -> (String, String, String, String) {
    let g = store_with(&[false; 4], 0, losses, shape);
    g.remove("log/00000000-0000000000000002.kvl");
    let (out, ok) = verify(&g);
    let row = find_row(&out, "log/00000000-0000000000000002.kvl");
    assert_eq!(ok, row.1 == "ok", "{out}");
    row
}

#[test]
fn a_missing_listed_segment_passes_with_a_note_when_losses_in_the_bucket_cover_it_whole() {
    for losses in [
        &[(4, 7)][..],
        &[(3, 9)],
        &[(4, 5), (6, 7)],
        &[(6, 7), (4, 6)],
    ] {
        let shape = Shape {
            in_bucket: losses.len(),
            ..Shape::default()
        };
        let (_, result, clause, detail) = missing(losses, shape);
        assert_eq!((&*result, &*clause), ("ok", "A.14"), "{losses:?}");
        assert!(detail.contains("4-7"), "{detail}");
    }
}

#[test]
fn a_missing_listed_segment_fails_when_losses_in_the_bucket_leave_a_position_out() {
    let bucket = |in_bucket| Shape {
        in_bucket,
        ..Shape::default()
    };
    let elsewhere = Shape {
        generation: 1,
        ..bucket(1)
    };
    for (losses, shape) in [
        (&[][..], bucket(0)),
        (&[(4, 6)], bucket(1)),
        (&[(5, 7)], bucket(1)),
        (&[(4, 5), (7, 7)], bucket(2)),
        // Damage in the file, whole or in part, says nothing of why the file is gone (Q-13548).
        (&[(4, 7)], bucket(0)),
        (&[(4, 5), (6, 7)], bucket(1)),
        (&[(4, 7)], elsewhere),
    ] {
        let (_, result, clause, _) = missing(losses, shape);
        assert_eq!((&*result, &*clause), ("error", "A.14"), "{losses:?}");
    }
}

fn log_loss(first: u64, last: u64) -> LostRange {
    LostRange {
        identity: (0, first),
        first: (0, first),
        last: (0, last),
        file_id: 1,
        offset: 64,
        length: 128,
        cause: LossCause::Corruption,
        boot_id: BOOT_ID,
        id_floor: 1,
        time_before: Some(T0),
        time_after: Some(T0 + 60 * S),
        extends: false,
        stamp: None,
        positions: None,
    }
}

const KVL1: &str = "log/00000000-0000000000000001.kvl";
const KVL2: &str = "log/00000000-0000000000000002.kvl";

/// Flips a byte of the first batch of the segment `rel`.
fn damage(g: &GoldenStore, rel: &str) {
    let mut bytes = g.read(rel);
    bytes[kvik_log::header::HEADER_LEN + 40] ^= 0xFF;
    g.write(rel, &bytes);
}

/// Segment 1 holds positions 1 to 3 and live compacted file 1 the facts at 2 and 3; position 1 is recorded lost
/// if `lost`.
fn held_by_a_file(lost: bool) -> GoldenStore {
    let g = GoldenStore::new();
    if lost {
        let mut man = g.read("MANIFEST");
        let epoch = kvik_log::manifest::read_manifest(&man, &STORE_ID)
            .unwrap()
            .last_epoch()
            + 1;
        let body = ManBody::LostRange(log_loss(1, 1));
        man.extend_from_slice(&ManRecord::new(epoch, 0, T0, body).encode().unwrap());
        g.write("MANIFEST", &man);
    }
    g
}

#[test]
fn a_damaged_or_missing_segment_fails_and_says_so_where_its_facts_are_held_elsewhere() {
    let kvc = "00000000-0000000000000001.kvc";
    for (gone, held) in [(false, true), (true, true), (false, false), (true, false)] {
        let g = held_by_a_file(held);
        if gone {
            g.remove(KVL1);
        } else {
            damage(&g, KVL1);
        }
        let (out, ok) = verify(&g);
        let (_, result, clause, detail) = find_row(&out, KVL1);
        assert_eq!(result, "error", "{out}");
        assert!(!ok, "{out}");
        assert_eq!(detail.contains(kvc), held, "{detail}");
        assert_eq!(detail.contains("held elsewhere"), held, "{detail}");
        assert_eq!(detail.contains("put back"), held, "{detail}");
        if gone {
            assert_eq!(clause, "A.14", "{out}");
            assert!(detail.contains("missing on disk"), "{detail}");
        }
    }
}

#[test]
fn a_damaged_segment_whose_positions_are_all_recorded_lost_is_a_note() {
    let g = store_over(&[false; 4], 0, &[(4, 7)]);
    damage(&g, KVL2);
    let (out, ok) = verify(&g);
    let (_, result, _, detail) = seg2_row(&out);
    assert_eq!(result, "ok", "{out}");
    assert!(detail.contains("all recorded as lost"), "{detail}");
    assert!(ok, "{out}");
}

#[test]
fn a_damaged_segment_with_a_position_nothing_holds_is_an_error() {
    for losses in [&[][..], &[(4, 6)], &[(4, 4)], &[(5, 7)]] {
        let g = store_over(&[false; 4], 0, losses);
        damage(&g, KVL2);
        let (out, ok) = verify(&g);
        assert_eq!(seg2_row(&out).1, "error", "{losses:?} {out}");
        assert!(!ok, "{out}");
    }
    // Position 4 lies between the segments, outside the range listed for the second.
    let g = store_over(&[true, false, false, false], 0, &[(5, 7)]);
    damage(&g, KVL2);
    let (out, ok) = verify(&g);
    assert_eq!(seg2_row(&out).1, "error", "{out}");
    assert!(!ok, "{out}");
}

/// Maximal runs of damaged batches as position ranges.
fn runs(damaged: &[bool]) -> Vec<(u64, u64)> {
    let mut out: Vec<(u64, u64)> = Vec::new();
    for (i, &d) in damaged.iter().enumerate() {
        let p = FIRST + i as u64;
        match out.last_mut() {
            Some(r) if d && r.1 + 1 == p => r.1 = p,
            _ if d => out.push((p, p)),
            _ => {}
        }
    }
    out
}

fn layout() -> impl Strategy<Value = (Vec<bool>, Vec<u8>, u8)> {
    (2usize..8)
        .prop_flat_map(|n| {
            (
                prop::collection::vec(any::<bool>(), n),
                0..n,
                prop::collection::vec(0u8..5, n),
                prop_oneof![Just(0u8), Just(0xffu8)],
            )
        })
        .prop_map(|(mut damaged, keep, cover, fill)| {
            damaged[keep] = false;
            (damaged, cover, fill)
        })
}

proptest! {
    #[test]
    fn a_sealed_segment_verifies_clean_exactly_when_every_lost_position_is_recorded(
        (damaged, cover, fill) in layout()
    ) {
        let mut losses = Vec::new();
        for (run, mode) in runs(&damaged).into_iter().zip(cover) {
            match mode {
                0 => losses.push(run),
                1 if run.1 > run.0 => losses.push((run.0, run.1 - 1)),
                2 if run.1 > run.0 => {
                    losses.push((run.0, run.0));
                    losses.push((run.0 + 1, run.1));
                }
                3 if run.1 > run.0 + 1 => {
                    losses.push((run.0, run.0));
                    losses.push((run.1, run.1));
                }
                _ => {}
            }
        }
        let recorded = |p: u64| losses.iter().any(|&(f, l)| f <= p && p <= l);
        let all_covered = runs(&damaged).iter().all(|&(f, l)| (f..=l).all(recorded));
        let g = store_over(&damaged, fill, &losses);
        let (out, ok) = verify(&g);
        prop_assert_eq!(ok, all_covered, "{}", out);
    }
}
