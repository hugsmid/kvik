use std::collections::BTreeMap;
use std::path::PathBuf;

use kvik_files::desc::{FileClass, FileDescription};
use kvik_files::record::{Body, Record};
use kvik_log::fs::{Fs, OpenMode, StdFs};
use kvik_log::manifest::encode_initial;
use kvik_log::store::{LOG_DIR, MANIFEST};

use super::super::plan::{Candidate, Plan, candidates, next_run, plan};
use super::super::{Cause, Stall};
use super::{DAY, STORE, batch, put_segment, reading, segment_bytes, temp_dir};
use kvik_log::facts::Value;

fn cand(file_id: u64, first: u64, last: u64, len: u64, listed: bool) -> Candidate {
    let trailer = kvik_log::body::Trailer {
        entry_count: last - first + 1,
        first_sequence: first,
        last_sequence: last,
        first_commit_time: 0,
        last_commit_time: 0,
        batch_count: 1,
        index_offset: 0,
        file_crc32c: 0,
    };
    Candidate {
        generation: 0,
        file_id,
        path: PathBuf::new(),
        seal: Some((len, trailer)),
        listed,
        range: None,
        gaps: Default::default(),
    }
}

fn ids(p: &Plan) -> Vec<u64> {
    match p {
        Plan::Run(r) => r.iter().map(|c| c.file_id).collect(),
        _ => panic!("not a run: {p:?}"),
    }
}

fn three() -> [Candidate; 3] {
    [
        cand(1, 1, 10, 100, true),
        cand(2, 11, 20, 100, true),
        cand(3, 21, 30, 100, true),
    ]
}

#[test]
fn the_planner_starts_at_the_first_segment_above_c_g() {
    let cs = three();
    assert_eq!(ids(&plan(&cs, &BTreeMap::new(), 1000)), vec![1, 2, 3]);
    assert_eq!(
        ids(&plan(&cs, &BTreeMap::from([(0, 10)]), 1000)),
        vec![2, 3]
    );
    assert_eq!(
        ids(&plan(&cs, &BTreeMap::from([(1, 10)]), 1000)),
        vec![1, 2, 3]
    );
    assert_eq!(plan(&cs, &BTreeMap::from([(0, 30)]), 1000), Plan::Idle);
}

#[test]
fn the_planner_stops_once_its_inputs_reach_run_bytes_and_takes_at_least_one() {
    let cs = three();
    assert_eq!(ids(&plan(&cs, &BTreeMap::new(), 200)), vec![1, 2]);
    assert_eq!(ids(&plan(&cs, &BTreeMap::new(), 201)), vec![1, 2, 3]);
    assert_eq!(ids(&plan(&cs, &BTreeMap::new(), 0)), vec![1]);
}

#[test]
fn the_planner_stops_at_a_segment_the_manifest_does_not_list_yet() {
    let mut cs = three();
    cs[1].listed = false;
    assert_eq!(ids(&plan(&cs, &BTreeMap::new(), 1000)), vec![1]);
    assert_eq!(plan(&cs[1..], &BTreeMap::new(), 1000), Plan::Idle);
}

#[test]
fn the_planner_stalls_at_a_segment_straddling_c_g_or_without_a_trailer() {
    let cs = three();
    assert_eq!(
        plan(&cs, &BTreeMap::from([(0, 5)]), 1000),
        Plan::Stalled(Stall {
            generation: 0,
            file_id: 1,
            cause: Cause::Straddles
        })
    );
    assert_eq!(
        plan(&cs, &BTreeMap::from([(0, 15)]), 1000),
        Plan::Stalled(Stall {
            generation: 0,
            file_id: 2,
            cause: Cause::Straddles
        })
    );
    let mut broken = three();
    broken[1].seal = None;
    assert_eq!(ids(&plan(&broken, &BTreeMap::new(), 1000)), vec![1]);
    assert_eq!(
        plan(&broken, &BTreeMap::from([(0, 10)]), 1000),
        Plan::Stalled(Stall {
            generation: 0,
            file_id: 2,
            cause: Cause::Unreadable("no valid trailer")
        })
    );
}

#[test]
fn the_planner_takes_at_most_the_inputs_one_description_names() {
    let cs: Vec<Candidate> = (0..1100u64)
        .map(|i| cand(i + 1, i * 10 + 1, i * 10 + 10, 1, true))
        .collect();
    assert_eq!(ids(&plan(&cs, &BTreeMap::new(), u64::MAX)).len(), 1024);
}

#[test]
fn candidates_are_the_sealed_segments_in_position_order_marked_by_the_manifest() {
    let dir = temp_dir("cands");
    for (g, f) in [(1, 1), (0, 3), (0, 2)] {
        let b = segment_bytes(g, f, &[batch(1, DAY, vec![reading(1, 5, Value::F64(1))])]);
        put_segment(&dir, g, f, &b);
    }
    std::fs::write(
        dir.join(LOG_DIR).join("00000000-0000000000000009.open"),
        [0u8; 64],
    )
    .unwrap();
    let mut m = encode_initial(STORE, 0);
    let desc = FileDescription {
        kind: 1,
        class: FileClass::None,
        generation: 0,
        file_id: 3,
        range: Some(((0, 1), (0, 1))),
        hash: [0; 32],
        inputs: Vec::new(),
    };
    m.extend(
        Record::new(2, 0, 0, Body::Sealed(vec![desc]))
            .encode()
            .unwrap(),
    );
    StdFs
        .open(&dir.join(MANIFEST), OpenMode::CreateNew)
        .unwrap()
        .write_at(&m, 0)
        .unwrap();
    let cs = candidates(&StdFs, &dir, &STORE).unwrap();
    let got: Vec<(u32, u64, bool, bool)> = cs
        .iter()
        .map(|c| (c.generation, c.file_id, c.listed, c.seal.is_some()))
        .collect();
    assert_eq!(
        got,
        vec![(0, 2, false, true), (0, 3, true, true), (1, 1, false, true)]
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn without_a_manifest_no_candidate_is_listed() {
    let dir = temp_dir("nomanifest");
    let b = segment_bytes(0, 1, &[batch(1, DAY, vec![reading(1, 5, Value::F64(1))])]);
    put_segment(&dir, 0, 1, &b);
    let cs = candidates(&StdFs, &dir, &STORE).unwrap();
    assert_eq!(cs.len(), 1);
    assert!(!cs[0].listed);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A manifest listing generation-0 segments as `(file_id, first, last)`.
fn write_manifest(dir: &std::path::Path, listed: &[(u64, u64, u64)]) {
    let descs = listed
        .iter()
        .map(|&(file_id, first, last)| FileDescription {
            kind: 1,
            class: FileClass::None,
            generation: 0,
            file_id,
            range: Some(((0, first), (0, last))),
            hash: [0; 32],
            inputs: Vec::new(),
        })
        .collect();
    let mut m = encode_initial(STORE, 0);
    m.extend(Record::new(2, 0, 0, Body::Sealed(descs)).encode().unwrap());
    StdFs
        .open(&dir.join(MANIFEST), OpenMode::CreateNew)
        .unwrap()
        .write_at(&m, 0)
        .unwrap();
}

/// Segments 1, 2 and 3 of generation 0, one position each at sequences 1, 2 and 3, all listed.
fn listed_three(dir: &std::path::Path) {
    for f in 1..=3u64 {
        let b = segment_bytes(0, f, &[batch(f, DAY, vec![reading(1, 5, Value::F64(1))])]);
        put_segment(dir, 0, f, &b);
    }
    write_manifest(dir, &[(1, 1, 1), (2, 2, 2), (3, 3, 3)]);
}

#[test]
fn a_listed_segment_missing_from_log_stops_the_run_before_it_and_stalls_once_reached() {
    let dir = temp_dir("missing");
    listed_three(&dir);
    std::fs::remove_file(dir.join(LOG_DIR).join("00000000-0000000000000002.kvl")).unwrap();
    let cs = candidates(&StdFs, &dir, &STORE).unwrap();
    assert_eq!(ids(&plan(&cs, &BTreeMap::new(), 1000)), vec![1]);
    assert!(
        matches!(
            plan(&cs, &BTreeMap::from([(0, 1)]), 1000),
            Plan::Stalled(Stall {
                file_id: 2,
                cause: Cause::Unreadable(_),
                ..
            })
        ),
        "{cs:?}"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_listed_segment_at_or_below_c_g_without_a_trailer_is_passed_by_its_manifest_range() {
    let dir = temp_dir("lost-trailer");
    listed_three(&dir);
    let one = dir.join(LOG_DIR).join("00000000-0000000000000001.kvl");
    let len = std::fs::metadata(&one).unwrap().len();
    std::fs::write(&one, vec![0u8; len as usize]).unwrap();
    let cs = candidates(&StdFs, &dir, &STORE).unwrap();
    assert_eq!(ids(&plan(&cs, &BTreeMap::from([(0, 1)]), 1000)), vec![2, 3]);
    std::fs::remove_file(&one).unwrap();
    let cs = candidates(&StdFs, &dir, &STORE).unwrap();
    assert_eq!(ids(&plan(&cs, &BTreeMap::from([(0, 1)]), 1000)), vec![2, 3]);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_description_range_in_another_generation_does_not_pass_a_segment_without_a_trailer() {
    let dir = temp_dir("other-generation");
    let desc = FileDescription {
        kind: 1,
        class: FileClass::None,
        generation: 0,
        file_id: 1,
        range: Some(((1, 1), (1, 1))),
        hash: [0; 32],
        inputs: Vec::new(),
    };
    let mut m = encode_initial(STORE, 0);
    m.extend(
        Record::new(2, 0, 0, Body::Sealed(vec![desc]))
            .encode()
            .unwrap(),
    );
    StdFs
        .open(&dir.join(MANIFEST), OpenMode::CreateNew)
        .unwrap()
        .write_at(&m, 0)
        .unwrap();
    let cs = candidates(&StdFs, &dir, &STORE).unwrap();
    assert_eq!(cs[0].range, None);
    assert!(matches!(
        plan(&cs, &BTreeMap::from([(0, 1)]), 1000),
        Plan::Stalled(Stall { file_id: 1, .. })
    ));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_planner_reads_a_segments_range_from_the_fold_once_a_rebuild_restates_it() {
    use kvik_files::catalogue::Catalogue;
    use kvik_files::record::{Acknowledgement, OUTCOME_REBUILT_IN_PLACE, Restated};
    let dir = temp_dir("fold-range");
    let b = segment_bytes(0, 2, &[batch(2, DAY, vec![reading(1, 5, Value::F64(1))])]);
    put_segment(&dir, 0, 2, &b);
    write_manifest(&dir, &[(2, 2, 9)]);
    let mut cs = candidates(&StdFs, &dir, &STORE).unwrap();
    assert_eq!(cs[0].range, Some((2, 9)), "the raw record");
    let listed = |last| FileDescription {
        kind: 1,
        class: FileClass::None,
        generation: 0,
        file_id: 2,
        range: Some(((0, 2), (0, last))),
        hash: [u8::try_from(last).unwrap(); 32],
        inputs: Vec::new(),
    };
    let c = Catalogue::replay(&[
        Record::new(2, 0, 0, Body::Sealed(vec![listed(9)])),
        Record::new(
            3,
            0,
            0,
            Body::Acknowledgement(Acknowledgement {
                outcome: Some(OUTCOME_REBUILT_IN_PLACE),
                restated: Some(Restated {
                    restatement: 1,
                    description: listed(5),
                }),
                ..Acknowledgement::default()
            }),
        ),
    ])
    .unwrap();
    cs[0].fold(&c);
    assert_eq!(cs[0].range, Some((2, 5)));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Segment 1 compacted, segment 2 absent from `log/` with its whole range recorded lost, segment 3 present: the next
/// run with a `0x2B` record of segment 2 or without it.
fn next_run_past_an_absent_segment(tag: &str, withdrawn: bool) -> Plan {
    use kvik_files::appender::{Appender, Opened};
    use kvik_files::desc::{FileRef, kind};
    use kvik_files::layout::CompactedLayout;
    use kvik_files::record::Publish;
    use kvik_files::withdrawn::SegmentWithdrawn;
    use kvik_log::manifest::{LossCause, LostRange};
    let dir = temp_dir(tag);
    listed_three(&dir);
    std::fs::remove_file(dir.join(LOG_DIR).join("00000000-0000000000000002.kvl")).unwrap();
    let Opened::Ready(mut m) = Appender::open(&StdFs, &dir, STORE, 0).unwrap() else {
        panic!("a whole manifest");
    };
    let two = m
        .catalogue()
        .file(FileRef {
            kind: kind::LOG_SEGMENT,
            file_id: 2,
        })
        .unwrap()
        .description
        .clone();
    let one = FileDescription {
        kind: kind::COMPACTED,
        class: FileClass::Current,
        file_id: 9,
        range: Some(((0, 1), (0, 1))),
        inputs: vec![FileRef {
            kind: kind::LOG_SEGMENT,
            file_id: 1,
        }],
        ..two.clone()
    };
    let layout = CompactedLayout {
        file_id: one.file_id,
        level: 0,
        period_start: 0,
        period_len: DAY,
        run_id: one.file_id,
        run_count: 1,
        min_t: 5,
        max_reach: 5,
        first_commit_time: DAY,
        last_commit_time: DAY,
        fact_count: 1,
        positions: vec![(0, 1)],
        has_entries: false,
        has_set_aside: false,
        complete: true,
        name_range: None,
    };
    m.append(
        Body::Publish(Publish {
            layouts: vec![layout],
            published: vec![one],
            ..Publish::default()
        }),
        0,
    )
    .unwrap();
    let lost = LostRange {
        identity: (0, 2),
        first: (0, 2),
        last: (0, 2),
        file_id: 2,
        offset: 64,
        length: 8,
        cause: LossCause::Corruption,
        boot_id: [1; 16],
        id_floor: 0,
        time_before: None,
        time_after: None,
        extends: false,
        stamp: None,
        positions: None,
    };
    m.append(Body::LostRange(lost), 0).unwrap();
    if withdrawn {
        let w = SegmentWithdrawn {
            file: two,
            finding: None,
        };
        m.append(w.to_body(), 0).unwrap();
    }
    let p = next_run(&StdFs, &dir, &STORE, m.catalogue(), 1000).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    p
}

#[test]
fn the_planner_passes_a_withdrawn_segment() {
    assert_eq!(
        ids(&next_run_past_an_absent_segment("withdrawn", true)),
        vec![3]
    );
}

#[test]
fn the_planner_stalls_at_a_listed_absent_segment_recorded_lost_but_not_withdrawn() {
    let p = next_run_past_an_absent_segment("not-withdrawn", false);
    assert!(
        matches!(p, Plan::Stalled(Stall { file_id: 2, .. })),
        "{p:?}"
    );
}
