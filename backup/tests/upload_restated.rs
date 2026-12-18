//! The upload of a log segment rebuilt in place (self-repair A2.11, F-5, IG-13, IG-18, U1, U8): it goes to the key
//! of the entry's restatement, its copy record carries that restatement, and the first object is never touched.

mod upload_support;

use std::time::Duration;

use kvik_backup::keys::Keys;
use kvik_files::tier::CopyVerified;
use upload_support::*;

fn copies(h: &Harness) -> Vec<(u64, u32)> {
    h.records()
        .iter()
        .filter_map(|r| CopyVerified::from_body(&r.body)?.ok())
        .map(|c| (c.file.file_id, c.copy.restatement))
        .collect()
}

#[test]
fn a_restated_segment_goes_up_under_its_restated_key_and_the_first_object_is_untouched() {
    let mut h = Harness::new();
    let first = h.seal(300);
    h.seal(200);
    let mut now = Duration::default();
    run_idle(&mut h.driver(), &mut now);
    let keys = Keys::new(ID);
    let key0 = keys.file(&first, 0);
    let before = h.sink.mem.objects()[&key0].clone();
    let restated = h.restate(0, 1);
    run_idle(&mut h.driver(), &mut now);
    let key1 = keys.file(&restated, 1);
    assert_ne!(key0, key1);
    assert_eq!(h.puts_of(&key0), 1);
    assert_eq!(h.puts_of(&key1), 1);
    assert_eq!(h.sink.mem.objects()[&key0], before);
    assert_eq!(copies(&h), [(1, 0), (2, 0), (1, 1)]);
    let app = h.app();
    let e = lock(&app)
        .catalogue()
        .file(first.file_ref())
        .cloned()
        .unwrap();
    assert_eq!((e.restatement, e.deep.unwrap().restatement), (1, 1));
    h.check_done();
}

#[test]
fn a_segment_restated_twice_before_its_upload_skips_the_middle_key() {
    let mut h = Harness::new();
    let first = h.seal(300);
    h.restate(0, 1);
    let twice = h.restate(0, 2);
    let mut now = Duration::default();
    run_idle(&mut h.driver(), &mut now);
    let keys = Keys::new(ID);
    for (n, puts) in [(0, 0), (1, 0), (2, 1)] {
        assert_eq!(h.puts_of(&keys.file(&first, n)), puts, "restatement {n}");
    }
    assert_eq!(copies(&h), [(1, 2)]);
    assert_eq!(twice.file_id, first.file_id);
    h.check_done();
}

#[test]
fn a_restated_copy_record_is_vouched_for_under_its_restated_key() {
    use kvik_backup::envelope::Envelope;
    use kvik_backup::fake::TestEnvelope;
    use kvik_files::catalogue::Tier;
    use kvik_files::tier::DeepCopy;
    let mut h = Harness::new();
    h.seal(300);
    let mut now = Duration::default();
    run_idle(&mut h.driver(), &mut now);
    let d = h.restate(0, 1);
    let key1 = Keys::new(ID).file(&d, 1);
    let sealed = TestEnvelope::new(KEY)
        .seal(&key1, &h.segments[0].1)
        .unwrap();
    let copy = DeepCopy {
        size: sealed.len() as u64,
        sha256: sha256(&sealed),
        restatement: 1,
    };
    h.sink.mem.set(&key1, &sealed);
    let body = CopyVerified {
        file: d.clone(),
        tier: Tier::Deep,
        copy,
    }
    .to_body();
    lock(&h.app()).append(body, T0).unwrap();
    run_idle(&mut h.driver(), &mut now);
    assert_eq!(h.puts_of(&key1), 0);
    h.check_done();
}
