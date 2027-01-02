//! End-hold design §5 step 4: a gap segment's release, read across and crashed at each step.

use super::executor::{appender, drive, everything, later, present, releaser, step};
use super::executor_recovery_loss::{acknowledge, on17, seal_and_release_as};
use super::*;
use crate::config::ReaderConfig;
use crate::store::Reader;

fn reader(r: &Rig) -> Reader {
    Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap()
}

fn losses(rd: &Reader) -> Vec<String> {
    rd.losses()
        .iter()
        .map(|l| format!("{:?} {:?} {:?}", l.identity, l.first, l.last))
        .collect()
}

fn facts(rd: &Reader, id: SeriesId) -> Vec<String> {
    let all = crate::time::TimeRange {
        from: Timestamp(i64::MIN),
        to: Timestamp(i64::MAX),
    };
    rd.facts(id, all, crate::read::View::Current)
        .unwrap()
        .map(|f| format!("{:?}", f.unwrap()))
        .collect()
}

/// I-4: the reader's gap comes from the manifest's lost ranges, not from the released segment.
#[test]
fn reads_across_a_released_gap_return_the_kept_rows_and_the_loss() {
    let r = on17("gap-reads");
    let (_, _, d, id) = seal_and_release_as(&r, true);
    assert!(present(&r, &d));
    let rows = everything(&r, id);
    assert!(!rows.is_empty());
    let early = reader(&r);
    let lost = losses(&early);
    assert!(!lost.is_empty(), "the loss is reported before the release");
    assert_eq!(facts(&early, id), rows);
    // An open reader's lease holds the release; the next reader is another process's.
    drop(early);
    let mut a = appender(&r);
    acknowledge(&mut a);
    drive(&mut releaser(), &mut a, &r, &later(&r));
    drop(a);
    assert!(!present(&r, &d), "the gap segment is released");
    assert_eq!(everything(&r, id), rows, "every kept row reads after");
    let late = reader(&r);
    assert_eq!(facts(&late, id), rows, "a reader opened after the release");
    assert_eq!(losses(&late), lost, "the loss is still reported");
}

/// Q-9812: the five release steps, acknowledgement to unlink; the run's own rows are the general run tests'.
#[test]
fn a_power_loss_at_each_step_of_a_gap_release_loses_no_kept_row() {
    for k in 0..5 {
        let mut r = on17(&format!("gap-power-{k}"));
        let (_, _, d, id) = seal_and_release_as(&r, true);
        let rows = everything(&r, id);
        let lost = losses(&reader(&r));
        let mut a = appender(&r);
        acknowledge(&mut a);
        let mut rel = releaser();
        for _ in 0..k {
            let _ = step(&mut rel, &mut a, &r, &later(&r), &Default::default());
        }
        drop(rel);
        drop(a);
        r.power_loss();
        let w = Writer::open(&r.config).unwrap();
        w.shutdown().unwrap();
        drop(w);
        let mut a = appender(&r);
        drive(&mut releaser(), &mut a, &r, &later(&r));
        drop(a);
        assert!(!present(&r, &d), "step {k}");
        assert_eq!(everything(&r, id), rows, "step {k}: every kept row");
        assert_eq!(losses(&reader(&r)), lost, "step {k}: the loss");
    }
}

/// Design §3 "Manifest rebuild after the release": corrupts the loss (0), acknowledgement (1) or gap publish (2)
/// record after a gap release and reopens.
fn probe_rebuild(which: usize) -> Probe {
    rebuild_with(&format!("gap-rebuild-{which}"), &|b: &[Body]| {
        vec![b.iter().rposition(|x| match which {
            0 => matches!(x, Body::LostRange(_)),
            1 => matches!(x, Body::Acknowledgement(_)),
            _ => matches!(x, Body::Publish(p) if !p.left_out.is_empty()),
        })?]
        .into()
    })
    .unwrap()
}

/// Rows and losses before, rows and losses after, and a note.
type Probe = (Vec<String>, Vec<String>, Vec<String>, Vec<String>, String);

/// Corrupts the records `pick` names; `None` when it names none (past the manifest's end).
fn rebuild_with(name: &str, pick: &dyn Fn(&[Body]) -> Option<Vec<usize>>) -> Option<Probe> {
    rebuild_extended(name, false, pick)
}

/// `rebuild_with`, the loss first extended one position down by a second `0x23` of its identity when `extend`.
fn rebuild_extended(
    name: &str,
    extend: bool,
    pick: &dyn Fn(&[Body]) -> Option<Vec<usize>>,
) -> Option<Probe> {
    let r = on17(name);
    let (_, _, d, id) = seal_and_release_as(&r, true);
    let rows = everything(&r, id);
    if extend {
        let mut a = appender(&r);
        let mut l = a.catalogue().losses().find_map(|l| l.log.clone()).unwrap();
        l.first.1 -= 1;
        l.extends = true;
        a.append(Body::LostRange(l), 13).unwrap();
    }
    let lost = losses(&reader(&r));
    let mut a = appender(&r);
    acknowledge(&mut a);
    drive(&mut releaser(), &mut a, &r, &later(&r));
    drop(a);
    assert!(!present(&r, &d), "released");
    let store_id = descriptor_id_of(&r);
    let image = read_image(&manifest_bytes(&r.fs, &r.dir), &store_id).unwrap();
    let kinds: Vec<String> = image
        .records
        .iter()
        .map(|p| format!("{:#x}", p.record.body.record_type()))
        .collect();
    let bodies: Vec<Body> = image
        .records
        .iter()
        .map(|p| p.record.body.clone())
        .collect();
    let picked = pick(&bodies)?;
    for &i in &picked {
        r.fs.poke(
            &r.dir.join(MANIFEST),
            image.records[i].offset as usize + 20,
            b"\xff\xff",
        );
    }
    let i = picked[0];
    let opened = match Writer::open(&r.config) {
        Ok(w) => {
            let h = format!("{:?}", w.health());
            w.shutdown().unwrap();
            h
        }
        Err(e) => {
            return Some((
                rows,
                lost,
                vec![],
                vec![],
                format!("refused {}: {e} kinds {kinds:?}", kinds[i]),
            ));
        }
    };
    let rebuilt = read_image(&manifest_bytes(&r.fs, &r.dir), &store_id).unwrap();
    let extends: Vec<bool> = rebuilt
        .records
        .iter()
        .filter_map(|p| match &p.record.body {
            Body::LostRange(l) => Some(l.extends),
            _ => None,
        })
        .collect();
    let rebuilt_ids: Vec<u32> = rebuilt
        .records
        .iter()
        .filter_map(|p| match &p.record.body {
            Body::Rebuild(b) => Some(b.identities_rebuilt),
            _ => None,
        })
        .collect();
    let rd = reader(&r);
    let after_rows = facts(&rd, id);
    let after_lost = losses(&rd);
    drop(rd);
    let mut a = appender(&r);
    let did = drive(&mut releaser(), &mut a, &r, &later(&r));
    Some((
        rows,
        lost,
        after_rows,
        after_lost,
        format!(
            "health {opened}; release after {did:?}; records {picked:?} of {kinds:?}; identities rebuilt {rebuilt_ids:?}; extends {extends:?}"
        ),
    ))
}

#[test]
fn a_rebuild_after_a_gap_release_still_lists_the_loss_when_its_loss_record_is_corrupt_q9810() {
    let (rows, lost, after_rows, after_lost, note) = probe_rebuild(0);
    assert_eq!(after_rows, rows, "{note}");
    assert_eq!(after_lost, lost, "{note}");
    assert!(!note.contains("DataLost"), "restated acknowledged: {note}");
}

#[test]
fn a_rebuild_after_a_gap_release_still_lists_the_loss_when_its_acknowledgement_is_corrupt() {
    let (rows, lost, after_rows, after_lost, note) = probe_rebuild(1);
    assert_eq!(after_rows, rows, "{note}");
    assert_eq!(after_lost, lost, "{note}");
    assert!(note.contains("DataLost"), "unacknowledged again: {note}");
}

#[test]
fn a_corrupt_gap_publish_record_after_the_release_refuses_the_open_q9691() {
    let (_, _, _, _, note) = probe_rebuild(2);
    assert!(note.starts_with("refused 0x21"), "{note}");
}

#[test]
fn every_record_of_a_gap_released_store_corrupted_in_turn_keeps_the_rows_and_the_loss_or_refuses() {
    for k in 0.. {
        let Some((rows, lost, after_rows, after_lost, note)) =
            rebuild_with(&format!("gap-sweep-{k}"), &|b| {
                (k < b.len()).then(|| vec![k])
            })
        else {
            assert!(k > 5, "the sweep covered only {k} records");
            break;
        };
        if note.starts_with("refused") {
            assert!(
                note.starts_with("refused 0x21") || note.starts_with("refused 0x22"),
                "record {k}: {note}"
            );
            continue;
        }
        assert_eq!(after_rows, rows, "record {k}: {note}");
        assert_eq!(after_lost, lost, "record {k}: {note}");
    }
}

/// Q-9811: with the loss and its acknowledgement both corrupt after the release, the open still lists a loss over
/// the released segment's range, unacknowledged, positions unknown.
#[test]
fn a_rebuild_with_the_loss_and_its_acknowledgement_corrupt_lists_a_loss_over_the_segment_q9811() {
    let (rows, lost, after_rows, after_lost, note) = rebuild_with("gap-both", &|b| {
        Some(vec![
            b.iter().rposition(|x| matches!(x, Body::LostRange(_)))?,
            b.iter()
                .rposition(|x| matches!(x, Body::Acknowledgement(_)))?,
        ])
    })
    .unwrap();
    assert!(!note.starts_with("refused"), "{note}");
    assert_eq!(after_rows, rows, "{note}");
    assert_eq!(lost.len(), 1, "{note}");
    assert_eq!(after_lost.len(), 1, "one loss over the segment: {note}");
    assert!(note.contains("DataLost"), "unacknowledged: {note}");
    assert!(note.contains("identities rebuilt [1]"), "counted: {note}");
}

fn loss_records(b: &[Body]) -> Vec<usize> {
    (0..b.len())
        .filter(|&i| matches!(b[i], Body::LostRange(_)))
        .collect()
}

/// Q-9830: an extended loss restated from its `0x24` keeps its identity, not its lowest position.
#[test]
fn a_rebuild_restates_an_extended_released_loss_under_its_identity_acknowledged_q9830() {
    let (rows, lost, after_rows, after_lost, note) =
        rebuild_extended("gap-extended", true, &|b| Some(loss_records(b))).unwrap();
    assert_eq!(after_rows, rows, "{note}");
    assert!(
        lost[0].contains("sequence: 2 }) Some(Position { generation: 0, sequence: 3"),
        "{lost:?}"
    );
    assert_eq!(after_lost, lost, "{note}");
    assert!(!note.contains("DataLost"), "acknowledged: {note}");
    assert!(
        note.ends_with("extends [false]"),
        "no valid record to extend: {note}"
    );
}

/// Q-9831: with the first `0x23` valid and its extension corrupt, the restated record extends the valid one.
#[test]
fn a_rebuild_restating_a_corrupt_extension_over_a_valid_first_record_writes_extends_q9831() {
    let (rows, lost, after_rows, after_lost, note) =
        rebuild_extended("gap-extension", true, &|b| {
            Some(vec![*loss_records(b).last()?])
        })
        .unwrap();
    assert_eq!(after_rows, rows, "{note}");
    assert_eq!(after_lost, lost, "{note}");
    assert!(!note.contains("DataLost"), "acknowledged: {note}");
    assert!(note.ends_with("extends [false, true]"), "{note}");
}
