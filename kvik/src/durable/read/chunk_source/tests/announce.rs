//! Reader cuts design 3.3: the writer announces each synced record and the readers of its process follow (RC-3).

use super::*;
use kvik_chunk::file::Level;

/// The epoch of the last record in the store's manifest.
fn manifest_epoch(rig: &ChunkRig) -> u64 {
    let slot = rig
        .w
        .manifest
        .as_ref()
        .and_then(|m| m.slot.clone())
        .unwrap();
    slot.drive().unwrap().appender().next_epoch() - 1
}

#[test]
fn the_round_after_published_takes_a_cut_at_or_above_the_epoch_with_no_new_data() {
    let mut rig = ChunkRig::new("announce-round", 3);
    let own = rig.w.reader().unwrap();
    rig.seal_then(&[(0, 0, 1.0), (1, H, 2.0)]);
    rig.seal_then(&[(0, 2 * H, 3.0)]);
    own.refresh().unwrap();
    let before = own.snapshot().unwrap();
    assert!(rig.compact() > 0);
    let e = manifest_epoch(&rig);
    assert!(e > before.cut().epoch);
    assert_eq!(
        rig.w.published.epoch(),
        e,
        "the publish record is announced"
    );
    own.refresh().unwrap();
    let after = own.snapshot().unwrap();
    assert_eq!(after.state().durable, before.state().durable, "no new data");
    assert!(after.cut().epoch >= e);
    assert!(!after.chunks().files().is_empty());
    own.refresh().unwrap();
    assert!(
        Arc::ptr_eq(&after, &own.snapshot().unwrap()),
        "a view at the announced epoch is kept"
    );
}

#[test]
fn a_held_cut_is_unchanged_by_published_and_reads_the_files_of_its_epoch() {
    let mut rig = three_segments("announce-held");
    let own = rig.w.reader().unwrap();
    own.refresh().unwrap();
    let before = own.snapshot().unwrap();
    let series = ids(&rig);
    let rows = chunk_rows(&own, &before, &whole(&series, &before)).unwrap();
    rig.seal_then(&[(0, 5 * H, 10.0)]);
    assert!(rig.compact() > 0);
    own.refresh().unwrap();
    let after = own.snapshot().unwrap();
    assert!(after.cut().epoch > before.cut().epoch);
    assert_eq!(before.cut().epoch, before.chunks().epoch());
    let again = chunk_rows(&own, &before, &whole(&series, &before)).unwrap();
    assert_eq!(
        again.iter().map(key_of).collect::<Vec<_>>(),
        rows.iter().map(key_of).collect::<Vec<_>>()
    );
}

#[test]
fn a_long_lived_reader_of_the_running_writer_reads_a_merged_file() {
    let mut rig = ChunkRig::new("announce-merge", 2);
    let own = rig.w.reader().unwrap();
    rig.seal_then(&[(0, 0, 1.0), (1, 0, 2.0)]);
    assert!(rig.compact() > 0);
    rig.seal_then(&[(0, 1, 3.0), (1, 2, 4.0)]);
    assert!(rig.compact() > 0);
    own.refresh().unwrap();
    let series = ids(&rig);
    let v = own.snapshot().unwrap();
    let before = chunk_rows(&own, &v, &whole(&series, &v)).unwrap();
    let files_before: Vec<_> = v.chunks().files().iter().map(|f| f.file_id).collect();
    assert!(files_before.len() > 1);
    assert!(rig.merge(Level::Week) > 0);
    own.refresh().unwrap();
    let v = own.snapshot().unwrap();
    let files_after: Vec<_> = v.chunks().files().iter().map(|f| f.file_id).collect();
    assert!(
        files_after.iter().all(|f| !files_before.contains(f)),
        "the merged file replaces its inputs in the writer's own reader"
    );
    let after = chunk_rows(&own, &v, &whole(&series, &v)).unwrap();
    assert_eq!(
        after.iter().map(key_of).collect::<Vec<_>>(),
        before.iter().map(key_of).collect::<Vec<_>>()
    );
}

#[test]
fn an_epoch_announced_before_its_record_is_on_disk_publishes_no_view_above_the_manifest() {
    let rig = three_segments("announce-early");
    let own = rig.w.reader().unwrap();
    own.refresh().unwrap();
    let e = manifest_epoch(&rig);
    rig.w.published.announce(e + 100);
    own.refresh().unwrap();
    let v = own.snapshot().unwrap();
    assert_eq!(v.cut().epoch, e);
    assert_eq!(v.chunks().epoch(), e);
}

/// Q-7011's cost line: with a publish every other minute, the writer's own reader takes `MANIFEST` once in each
/// round after a publish and reads no byte of it in a quiet round (a read of it there fails the round).
#[test]
fn the_writers_reader_reads_the_manifest_only_after_an_announce() {
    let mut rig = ChunkRig::new("announce-cost", 2);
    let own = rig.w.reader().unwrap();
    own.refresh().unwrap();
    let mut takes = 0;
    for m in 0..60i64 {
        let t = (m + 1) * 60_000_000_000;
        let held = own.snapshot().unwrap().cut().epoch;
        if m % 2 == 0 {
            rig.emit(&[(0, t, 1.0), (1, t, 2.0)]);
            rig.fs.fail_reads(Some(kvik_log::store::MANIFEST));
            let r = own.refresh();
            rig.fs.fail_reads(None);
            r.unwrap();
            assert_eq!(own.snapshot().unwrap().cut().epoch, held);
        } else {
            rig.seal_then(&[(0, t, 1.0), (1, t, 2.0)]);
            assert!(rig.compact() > 0);
            own.refresh().unwrap();
            takes += usize::from(own.snapshot().unwrap().cut().epoch > held);
        }
    }
    eprintln!(
        "Q-7011 cost: 0 MANIFEST reads in 30 quiet rounds; {takes} takes in 30 rounds after a publish"
    );
    assert_eq!(takes, 30);
}
