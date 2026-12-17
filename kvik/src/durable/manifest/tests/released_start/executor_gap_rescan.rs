//! Spec §7 step 3 over a gap segment compacted but not released: its loss's own record corrupt (Q-10030).

use super::executor::{appender, drive, everything, later, present, releaser};
use super::executor_recovery_loss::{on17, seal_and_release_as};
use super::*;
use crate::config::ReaderConfig;
use crate::durable::release_executor::Did;
use crate::store::Reader;
use kvik_files::release::{Held, open_log_loss};

fn losses(r: &Rig) -> Vec<String> {
    Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone()))
        .unwrap()
        .losses()
        .iter()
        .map(|l| format!("{:?} {:?} {:?}", l.identity, l.first, l.last))
        .collect()
}

/// Compacts the gap segment over its loss, leaves it held `LossOpen`, then corrupts the loss's `0x23` record.
/// Returns the rows, the readers' losses and the open loss before the corruption.
fn corrupt_the_loss_of_a_compacted_held_segment(name: &str) -> (Rig, FileDescription, Before) {
    let r = on17(name);
    let (_, did, d, id) = seal_and_release_as(&r, true);
    let before = Before {
        id,
        rows: everything(&r, id),
        lost: losses(&r),
        open: open_log_loss(appender(&r).catalogue(), d.range.unwrap()),
    };
    assert!(
        matches!(did.last(), Some(Did::Held(Held::LossOpen(_)))),
        "{did:?}"
    );
    let store_id = descriptor_id_of(&r);
    let image = read_image(&manifest_bytes(&r.fs, &r.dir), &store_id).unwrap();
    let i = image
        .records
        .iter()
        .rposition(|p| matches!(p.record.body, Body::LostRange(_)))
        .unwrap();
    r.fs.poke(
        &r.dir.join(MANIFEST),
        image.records[i].offset as usize + 20,
        b"\xff\xff",
    );
    (r, d, before)
}

struct Before {
    id: SeriesId,
    rows: Vec<String>,
    lost: Vec<String>,
    open: Option<kvik_log::manifest::RecordPosition>,
}

#[test]
fn a_rebuild_records_the_loss_of_a_compacted_unreleased_gap_segment_again_q10030() {
    let (r, d, before) = corrupt_the_loss_of_a_compacted_held_segment("gap-rescan");
    assert!(before.open.is_some());
    let w = Writer::open(&r.config).unwrap();
    w.shutdown().unwrap();
    let mut a = appender(&r);
    let open = open_log_loss(a.catalogue(), d.range.unwrap());
    assert!(open.is_some(), "the loss is open in the manifest again");
    assert_eq!(open, before.open, "recorded under its first position");
    assert_eq!(everything(&r, before.id), before.rows);
    assert_eq!(losses(&r), before.lost);
    let did = drive(&mut releaser(), &mut a, &r, &later(&r));
    assert!(matches!(did.last(), Some(Did::Held(_))), "{did:?}");
    assert!(present(&r, &d));
}

/// Once the copy sources answer that they hold none, the rebuild is final: the segment must still be held.
#[test]
fn a_final_rebuild_over_the_corrupt_loss_of_a_compacted_gap_segment_still_holds_its_release_q10030()
{
    let (r, d, _) = corrupt_the_loss_of_a_compacted_held_segment("gap-rescan-final");
    Writer::open(&r.config).unwrap().shutdown().unwrap();
    let mut a = appender(&r);
    for gap in a.pending().to_vec() {
        kvik_files::rebuild::resolve(
            &mut a,
            gap,
            &kvik_files::rebuild::Answer::HoldsNone,
            &kvik_files::rebuild::Answer::HoldsNone,
        )
        .unwrap();
    }
    assert!(!a.holds());
    let did = drive(&mut releaser(), &mut a, &r, &later(&r));
    assert!(
        matches!(did.last(), Some(Did::Held(Held::LossOpen(_)))),
        "{did:?}"
    );
    assert!(present(&r, &d));
}
