//! Segment record flag bit 2 (`format.md` A.18): live-written and rebuilt records copy A.8 `has_labels`.

mod dirs_rig;

use dirs_rig::*;
use kvik_log::body::INDEX_HAS_LABELS;
use kvik_log::content::Item;
use kvik_log::directory::catalogue::read_index;
use kvik_log::directory::logdir::SegmentRecord;
use kvik_log::entries::{Entry, Label, LabelOp};
use kvik_log::facts::Quality;

fn label(id: u32) -> Item {
    Item::from(Entry::Label(Label {
        id,
        from: None,
        items: vec![("room".into(), LabelOp::Set("a".into()))],
    }))
}

/// Calls of facts, with a label change in every `every`-th call.
fn ingest_with_labels(r: &mut Rig, n: usize, every: usize) {
    for k in 0..n {
        let mut items = vec![fact(1 + (k % 3) as u32, k as i64 * 1_000, Quality::Good)];
        if k % every == 0 {
            items.push(label(1 + (k % 3) as u32));
        }
        r.submit(items);
        r.step();
        r.clock.advance(7 * MS);
    }
}

fn index_bit(r: &Rig, s: &SegmentRecord) -> bool {
    read_index(&r.fs, &sealed_path(s.file_id)).unwrap().flags & INDEX_HAS_LABELS != 0
}

fn listed(r: &Rig) -> Vec<SegmentRecord> {
    r.load().unwrap().segments().cloned().collect()
}

#[test]
fn live_written_and_rebuilt_records_have_bit_2_equal_to_the_index_bit() {
    let mut r = Rig::new(cfg());
    ingest_with_labels(&mut r, 120, 40);
    r.settle();
    let live = listed(&r);
    let bits: Vec<bool> = live.iter().map(|s| index_bit(&r, s)).collect();
    assert!(bits.contains(&true) && bits.contains(&false), "{bits:?}");
    assert_eq!(live.iter().map(|s| s.has_labels).collect::<Vec<_>>(), bits);
    assert_eq!(live, r.sealed(), "of_segment gives the live records");
    for p in r.derived() {
        r.fs.remove_file(&p).unwrap();
    }
    r.open();
    r.settle();
    assert_eq!(
        r.dirs.as_ref().unwrap().stats().described as usize,
        live.len(),
        "every record was described again"
    );
    assert_eq!(listed(&r), live);
}
