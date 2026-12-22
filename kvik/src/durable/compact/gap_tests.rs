use kvik_files::catalogue::Catalogue;
use kvik_files::record::{Body, Record};
use kvik_log::manifest::{LossCause, LostRange};
use kvik_log::scan::InvalidRegion;

use super::*;

const SEG: u64 = 7;
const GEN: u32 = 2;
const SEAL: (u64, u64, u64) = (1, 100, 90);

fn loss(c: &mut Catalogue, epoch: u64, (first, last): (u64, u64), (offset, length): (u64, u64)) {
    loss_on(c, SEG, epoch, (first, last), (offset, length));
}

fn loss_on(
    c: &mut Catalogue,
    file_id: u64,
    epoch: u64,
    (first, last): (u64, u64),
    (offset, length): (u64, u64),
) {
    let extends = epoch > 1 && first == 45;
    let l = LostRange {
        positions: None,
        identity: (GEN, if extends { 40 } else { first }),
        first: (GEN, first),
        last: (GEN, last),
        file_id,
        offset,
        length,
        cause: LossCause::Corruption,
        boot_id: [1; 16],
        id_floor: 0,
        time_before: None,
        time_after: None,
        extends,
        stamp: None,
    };
    c.apply(&Record {
        epoch,
        generation: GEN,
        written_at: 0,
        old_epoch: None,
        body: Body::LostRange(l),
        ignorable: Vec::new(),
    })
    .unwrap();
}

fn region(start: u64, end: u64, before: Option<u64>, after: Option<u64>) -> InvalidRegion {
    InvalidRegion {
        start,
        end,
        last_sequence_before: before,
        first_sequence_after: after,
        cause: kvik_log::scan::LossCause::Corruption,
    }
}

/// One loss: positions 40..=49 at bytes 1000..2000 of the segment.
fn one() -> Gaps {
    let mut c = Catalogue::new();
    loss(&mut c, 1, (40, 49), (1000, 1000));
    Gaps::of(&c, GEN, SEG)
}

#[test]
fn a_region_inside_a_recorded_loss_leaves_out_its_bracket() {
    let r = [region(1000, 2000, Some(39), Some(50))];
    assert_eq!(one().admit(SEG, &r, SEAL), Ok(10));
}

#[test]
fn a_segment_without_regions_leaves_out_nothing_whatever_its_seal() {
    assert_eq!(Gaps::default().admit(SEG, &[], (1, 100, 3)), Ok(0));
}

#[test]
fn a_region_outside_every_recorded_loss_stalls() {
    let r = [region(3000, 3100, Some(39), Some(50))];
    assert_eq!(one().admit(SEG, &r, SEAL), Err(NOT_WHOLE));
}

#[test]
fn a_region_lengthened_past_its_loss_stalls() {
    let r = [region(1000, 2001, Some(39), Some(50))];
    assert_eq!(one().admit(SEG, &r, SEAL), Err(NOT_WHOLE));
}

#[test]
fn a_bracket_one_past_the_loss_positions_stalls_at_either_end() {
    let low = [region(1000, 2000, Some(38), Some(50))];
    assert_eq!(one().admit(SEG, &low, (1, 100, 89)), Err(NOT_WHOLE));
    let high = [region(1000, 2000, Some(39), Some(51))];
    assert_eq!(one().admit(SEG, &high, (1, 100, 89)), Err(NOT_WHOLE));
}

#[test]
fn a_bracket_at_a_seal_end_runs_to_the_seal_first_or_last() {
    let mut c = Catalogue::new();
    loss(&mut c, 1, (1, 9), (64, 500));
    loss(&mut c, 2, (91, 100), (5000, 500));
    let g = Gaps::of(&c, GEN, SEG);
    let r = [
        region(64, 564, None, Some(10)),
        region(5000, 5500, Some(90), None),
    ];
    assert_eq!(g.admit(SEG, &r, (1, 100, 81)), Ok(19));
    assert_eq!(
        g.admit(SEG, &r, (0, 100, 80)),
        Err(NOT_WHOLE),
        "head one wider"
    );
    assert_eq!(
        g.admit(SEG, &r, (1, 101, 81)),
        Err(NOT_WHOLE),
        "end one wider"
    );
}

#[test]
fn a_loss_of_another_segment_does_not_cover_a_region() {
    let r = [region(1000, 2000, Some(39), Some(50))];
    assert_eq!(one().admit(SEG + 1, &r, SEAL), Err(NOT_WHOLE));
    let mut c = Catalogue::new();
    loss(&mut c, 1, (40, 49), (1000, 1000));
    assert_eq!(
        Gaps::of(&c, GEN, SEG + 1).admit(SEG + 1, &r, SEAL),
        Err(NOT_WHOLE)
    );
}

#[test]
fn counts_that_disagree_with_the_seal_stall() {
    let r = [region(1000, 2000, Some(39), Some(50))];
    assert_eq!(one().admit(SEG, &r, (1, 100, 91)), Err(COUNTS));
    assert_eq!(one().admit(SEG, &r, (1, 100, 89)), Err(COUNTS));
}

#[test]
fn an_extended_loss_covers_its_first_bytes_and_its_extension() {
    let mut c = Catalogue::new();
    loss(&mut c, 1, (40, 44), (1000, 500));
    loss(&mut c, 2, (45, 49), (1500, 500));
    let r = [region(1000, 2000, Some(39), Some(50))];
    assert_eq!(Gaps::of(&c, GEN, SEG).admit(SEG, &r, SEAL), Ok(10));
}

proptest::proptest! {
    #[test]
    fn a_region_is_taken_iff_both_keys_hold(
        la in 10u64..50,
        ln in 0u64..20,
        ra in 5u64..80,
        rn in 0u64..30,
        bo in 900u64..1100,
        bl in 1u64..1200,
    ) {
        let mut c = Catalogue::new();
        loss(&mut c, 1, (la, la + ln), (1000, 1000));
        let r = [region(bo, bo + bl, Some(ra - 1), Some(ra + rn + 1))];
        let got = Gaps::of(&c, GEN, SEG).admit(SEG, &r, (1, 200, 200 - (rn + 1)));
        let bytes = bo >= 1000 && bo + bl <= 2000;
        let positions = la <= ra && ra + rn <= la + ln;
        proptest::prop_assert_eq!(got.is_ok(), bytes && positions);
        if let Ok(n) = got {
            proptest::prop_assert_eq!(n, rn + 1);
        }
    }
}

#[test]
fn a_loss_of_another_segment_lends_no_positions() {
    let mut c = Catalogue::new();
    loss(&mut c, 1, (60, 69), (1000, 1000));
    loss_on(&mut c, SEG + 1, 2, (40, 49), (1000, 1000));
    let r = [region(1000, 2000, Some(39), Some(50))];
    assert_eq!(Gaps::of(&c, GEN, SEG).admit(SEG, &r, SEAL), Err(NOT_WHOLE));
}

#[test]
fn a_region_before_sequence_zero_leaves_out_nothing() {
    let r = [region(1000, 2000, None, Some(0))];
    assert_eq!(one().admit(SEG, &r, (0, 100, 101)), Ok(0));
}

#[test]
fn a_bracket_over_every_sequence_stalls_on_its_count_without_overflow() {
    let mut c = Catalogue::new();
    loss(&mut c, 1, (0, u64::MAX), (1000, 1000));
    let r = [region(1000, 2000, None, None)];
    let g = Gaps::of(&c, GEN, SEG);
    assert_eq!(g.admit(SEG, &r, (0, u64::MAX, 0)), Err(COUNTS));
}

#[test]
fn a_repair_hands_each_log_segment_input_its_own_losses() {
    use kvik_files::desc::{FileRef, kind};
    let mut c = Catalogue::new();
    loss(&mut c, 1, (40, 49), (1000, 1000));
    let seg = |file_id, kind| FileRef { kind, file_id };
    let inputs = [
        seg(SEG, kind::LOG_SEGMENT),
        seg(SEG + 1, kind::LOG_SEGMENT),
        seg(SEG, kind::COMPACTED),
    ];
    let got = Gaps::of_inputs(&c, &inputs, &[GEN, GEN, GEN]);
    assert_eq!(
        got,
        [(SEG, Gaps::of(&c, GEN, SEG)), (SEG + 1, Gaps::default())]
    );
    assert_ne!(got[0].1, Gaps::default());
}

#[test]
fn a_bracket_of_one_position_leaves_out_one() {
    let r = [region(1000, 2000, Some(44), Some(46))];
    assert_eq!(one().admit(SEG, &r, (1, 100, 99)), Ok(1));
}

#[test]
fn a_region_between_adjacent_sequences_leaves_out_nothing() {
    let r = [region(1200, 1300, Some(44), Some(45))];
    assert_eq!(one().admit(SEG, &r, (1, 100, 100)), Ok(0));
}

mod rules {
    use kvik_files::corruption::Corruption;
    use kvik_files::desc::{FileClass, FileDescription, FileRef, kind};
    use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
    use kvik_files::record::{Acknowledgement, Body, OUTCOME_READS_CLEAN, Record};
    use sha2::{Digest, Sha256};

    use super::super::super::plan::{Candidate, Plan, plan};
    use super::super::super::{Cause, Stall};
    use super::*;

    const BYTES: &[u8] = b"the segment as described";

    fn described() -> FileDescription {
        FileDescription {
            kind: kind::LOG_SEGMENT,
            class: FileClass::None,
            generation: GEN,
            file_id: SEG,
            range: Some(((GEN, 1), (GEN, 100))),
            hash: Sha256::digest(BYTES).into(),
            inputs: Vec::new(),
        }
    }

    fn rec(epoch: u64, body: Body) -> Record {
        Record {
            epoch,
            generation: GEN,
            written_at: 0,
            old_epoch: None,
            body,
            ignorable: Vec::new(),
        }
    }

    fn sealed() -> Catalogue {
        Catalogue::replay(&[rec(1, Body::Sealed(vec![described()]))]).unwrap()
    }

    fn finding(c: &mut Catalogue, epoch: u64, reason: Reason) {
        let q = Quarantine {
            file: described(),
            reason,
            copy_tried: CopyTried::None,
        };
        c.apply(&rec(epoch, q.to_body())).unwrap();
    }

    fn clear(c: &mut Catalogue, epoch: u64, of: u64) {
        let a = Acknowledgement {
            outcome: Some(OUTCOME_READS_CLEAN),
            seen: vec![Corruption::File {
                file: FileRef {
                    kind: kind::LOG_SEGMENT,
                    file_id: SEG,
                },
                epoch: of,
            }],
            ..Acknowledgement::default()
        };
        c.apply(&rec(epoch, Body::Acknowledgement(a))).unwrap();
    }

    fn planned(g: Gaps) -> Plan {
        let c = Candidate {
            generation: GEN,
            file_id: SEG,
            path: std::path::PathBuf::new(),
            seal: None,
            listed: true,
            range: None,
            gaps: g,
        };
        plan(&[c], &std::collections::BTreeMap::new(), u64::MAX)
    }

    #[test]
    fn j1_an_uncleared_finding_of_damage_on_hot_holds_the_segment_out_of_every_run() {
        let mut c = sealed();
        assert!(!Gaps::of(&c, GEN, SEG).damaged());
        finding(&mut c, 2, Reason::DamagedOnCold);
        assert!(
            !Gaps::of(&c, GEN, SEG).damaged(),
            "a copy elsewhere is damaged"
        );
        finding(&mut c, 3, Reason::DamagedOnHot);
        let g = Gaps::of(&c, GEN, SEG);
        assert!(g.damaged());
        assert_eq!(
            planned(g),
            Plan::Stalled(Stall {
                generation: GEN,
                file_id: SEG,
                cause: Cause::Unreadable("a finding says it is damaged"),
            })
        );
        clear(&mut c, 4, 3);
        assert!(!Gaps::of(&c, GEN, SEG).damaged());
    }

    #[test]
    fn j2_the_hash_is_asked_where_a_loss_names_the_segment_by_file_or_any_finding_names_it() {
        let want = Some(described().hash);
        let mut c = sealed();
        // The steady state pays nothing.
        assert_eq!(Gaps::of(&c, GEN, SEG).hash, None);
        loss_on(&mut c, SEG + 1, 2, (200, 201), (64, 8));
        assert_eq!(Gaps::of(&c, GEN, SEG).hash, None, "another file's loss");
        let mut by_loss = c.clone();
        loss(&mut by_loss, 3, (90, 100), (4000, 100));
        assert_eq!(Gaps::of(&by_loss, GEN, SEG).hash, want);
        // A finding cleared by any outcome still asks: it may have been cleared before the record of a rebuild.
        finding(&mut c, 3, Reason::DamagedInDeep);
        clear(&mut c, 4, 3);
        assert!(c.quarantined().is_empty());
        let g = Gaps::of(&c, GEN, SEG);
        assert_eq!(g.hash, want);
        assert_eq!(g.check_hash(BYTES), Ok(()));
        assert_eq!(
            g.check_hash(b"other bytes"),
            Err(Cause::Unreadable("not the file the catalogue describes"))
        );
    }
}
