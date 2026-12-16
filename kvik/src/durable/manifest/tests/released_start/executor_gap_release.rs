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

#[test]
fn a_power_loss_at_each_step_of_a_gap_release_loses_no_kept_row() {
    for k in 0..5 {
        let r = on17(&format!("gap-power-{k}"));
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
        r.fs.power_loss();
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
fn probe_rebuild(which: usize) -> (Vec<String>, Vec<String>, Vec<String>, Vec<String>, String) {
    let r = on17(&format!("gap-rebuild-{which}"));
    let (_, _, d, id) = seal_and_release_as(&r, true);
    let rows = everything(&r, id);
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
    let i = image
        .records
        .iter()
        .rposition(|p| match which {
            0 => matches!(p.record.body, Body::LostRange(_)),
            1 => matches!(p.record.body, Body::Acknowledgement(_)),
            _ => matches!(&p.record.body, Body::Publish(x) if !x.left_out.is_empty()),
        })
        .unwrap();
    r.fs.poke(
        &r.dir.join(MANIFEST),
        image.records[i].offset as usize + 20,
        b"\xff\xff",
    );
    let opened = match Writer::open(&r.config) {
        Ok(w) => {
            let h = format!("{:?}", w.health());
            w.shutdown().unwrap();
            h
        }
        Err(e) => {
            return (
                rows,
                lost,
                vec![],
                vec![],
                format!("refused: {e} kinds {kinds:?}"),
            );
        }
    };
    let rd = reader(&r);
    let after_rows = facts(&rd, id);
    let after_lost = losses(&rd);
    drop(rd);
    let mut a = appender(&r);
    let did = drive(&mut releaser(), &mut a, &r, &later(&r));
    (
        rows,
        lost,
        after_rows,
        after_lost,
        format!("health {opened}; release after {did:?}; record {i} of {kinds:?}"),
    )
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
    assert!(note.starts_with("refused"), "{note}");
}
