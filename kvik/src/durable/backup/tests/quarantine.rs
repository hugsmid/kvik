//! A-12 (Q-11571): a damaged segment under a backup stalls the upload and is never released.

use super::*;

#[test]
fn a_quarantined_segment_stalls_the_upload_naming_the_file_and_is_never_released_while_a_backup_holds_it()
 {
    let r = Rig::new();
    let s = open(&r);
    ingest(&r, &s, 6, 2);
    let d = segments(&catalogue(&s))[0].description.clone();
    let p = segment_path(&d);
    let len = r.fs.read(&p).unwrap().len();
    r.fs.poke(&p, len / 2, &[0; 64]);
    attach(&s, Arc::new(MemSink::new())).unwrap();
    until("never stalled", || {
        r.clock.advance(Duration::from_secs(60));
        matches!(backup_reason(&s), Some(Reason::BackupStalled { .. }))
    });
    let Some(Reason::BackupStalled { error, .. }) = backup_reason(&s) else {
        unreachable!()
    };
    assert!(
        error.contains(&format!("file_id: {}", d.file_id)),
        "{error}"
    );
    until("never quarantined", || {
        r.clock.advance(Duration::from_secs(600));
        let _ = s.tick();
        catalogue(&s).quarantined().contains_key(&d.file_ref())
    });
    for _ in 0..30 {
        r.clock.advance(Duration::from_secs(86_400));
        let _ = s.tick();
    }
    assert!(r.fs.read(&p).is_some(), "the file stays");
    assert!(!catalogue(&s).released().contains_key(&d.file_ref()));
    shut(s);
}
