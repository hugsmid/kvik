//! A loss under positions already lost whose record may or may not have reached the disk (Q-13846).

use super::*;

/// The record may be there all the same, so no directory of the run is one judged without it.
#[test]
fn a_loss_under_lost_positions_whose_append_fails_ends_the_directories_of_the_run() {
    let (r, w, ids, _) = files_of("append-nested", true, &[ONE, TWO], &NESTED);
    let files = widest_first(&w);
    lose(&r, &w, &files[0]);
    directory_written(&r, &w);
    assert_eq!(
        candidate(&taken(&r, &w.store_id).unwrap(), ids[1]),
        Some(13)
    );
    // Marked first, so that the call syncs the manifest for the loss alone.
    damage_rows(&r, &w, &files[1]);
    {
        let s = slot(&w);
        let mut d = s.wait().unwrap();
        let [quarantine, _] = w1_w2(d.appender().catalogue(), &files[1]);
        d.append(quarantine, 13).unwrap();
    }
    r.fs.fail_nth(FaultOp::Sync, "MANIFEST", 0, std::io::ErrorKind::Other);
    assert!(w.record_file_lost(call(&files[1])).is_err());
    let m = read_manifest(&manifest_bytes(&r.fs, &r.dir), &w.store_id).unwrap();
    assert_eq!(m.lost_ranges().count(), 2, "on disk, unsynced");
    let none = || directory::generations(&r.fs, &r.dir, Family::Series).is_empty();
    until("the directories removed, then the marker", || {
        r.clock.advance(Duration::from_secs(10));
        none() && !directory::series_voided(&r.fs, &r.dir)
    });
    for _ in 0..20 {
        r.clock.advance(Duration::from_secs(3_600));
        std::thread::sleep(Duration::from_millis(5));
        assert!(none(), "the run writes no more");
    }
    let _ = w.shutdown();
}
