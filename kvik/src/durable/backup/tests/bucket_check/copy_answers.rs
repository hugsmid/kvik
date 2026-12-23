//! What the check answers for a damaged file no copy record names (repair design A1.4, last row; Q-12781).

use kvik_backup::envelope::Envelope;

use super::*;

/// A store with its first segment damaged before any upload, and whether an object of `plain` lies under its key.
pub(super) fn damaged_before_upload(
    r: &Rig,
    s: &Store,
    object: Option<&[u8]>,
) -> (Arc<Watch>, FileDescription) {
    ingest(r, s, 6, 2);
    let d = first_segment(s);
    let sink = Arc::new(Watch::default());
    let plain = r.fs.read(&segment_path(&d)).unwrap();
    if let Some(p) = object {
        let p = if p.is_empty() { &plain } else { p };
        let key = keys(s).file(&d, 0);
        let sealed = ChunkedXChaCha::new([7; 32], w(s).store_id).seal(&key, p);
        sink.mem.set(&key, &sealed.unwrap());
    }
    damage(r, &segment_path(&d));
    attach(s, sink.clone()).unwrap();
    until("the damage was never recorded", || {
        r.clock.advance(Duration::from_millis(10));
        findings(r).contains(&(d.file_ref(), Found::DamagedOnHot))
    });
    (sink, d)
}

#[test]
fn a_file_the_bucket_never_held_has_no_copy_only_by_the_thresholds() {
    let r = Rig::new();
    let s = open(&r);
    let (sink, d) = damaged_before_upload(&r, &s, None);
    let key = keys(&s).file(&d, 0);
    for n in 1..=3 {
        lookups_reach(&s, n);
        idle_steps(&s);
        let want = [CopyAnswer::MayCome, CopyAnswer::NoCopy][usize::from(n == 3)];
        assert_eq!(answer(&s, d.file_ref()), want, "lookup {n}");
        r.clock.advance(6 * MIN);
    }
    let asked = sink.count(Op::Stat, &key);
    r.clock.advance(DAY);
    idle_steps(&s);
    assert_eq!(sink.count(Op::Stat, &key), asked, "answered for the run");
    assert_eq!(copies(&r, d.file_ref()), 0);
    shut(s);
}

#[test]
fn a_bucket_that_does_not_answer_or_has_no_store_descriptor_leaves_a_copy_that_may_come() {
    for down in [true, false] {
        let r = Rig::new();
        let s = open(&r);
        let (sink, d) = damaged_before_upload(&r, &s, None);
        if down {
            sink.mem.kill_at(Some(0));
        } else {
            sink.mem.remove(&keys(&s).store());
        }
        let was = checked(&s).lookups;
        for _ in 0..20 {
            r.clock.advance(10 * MIN);
            idle_steps(&s);
        }
        assert!(checked(&s).lookups > was + 3);
        assert_eq!(answer(&s, d.file_ref()), CopyAnswer::MayCome, "{down}");
        shut(s);
    }
}

#[test]
fn an_object_found_for_a_file_with_no_copy_record_gets_one_only_if_its_plaintext_matches() {
    for ours in [true, false] {
        let r = Rig::new();
        let s = open(&r);
        let object: &[u8] = if ours { b"" } else { b"another plaintext" };
        let (sink, d) = damaged_before_upload(&r, &s, Some(object));
        let key = keys(&s).file(&d, 0);
        if ours {
            until("no copy recorded", || copies(&r, d.file_ref()) == 1);
            // The stall ends with the record: nothing is left to upload for the file.
            wait_idle(&s);
            assert_eq!(answer(&s, d.file_ref()), CopyAnswer::MayCome);
            assert_eq!(backup_reason(&s), None);
        } else {
            until("never judged", || {
                r.clock.advance(MIN);
                answer(&s, d.file_ref()) == CopyAnswer::NoCopy
            });
            assert_eq!(sink.count(Op::Get, &key), 3);
            assert_eq!(copies(&r, d.file_ref()), 0);
        }
        assert_eq!(sink.count(Op::Put, &key), 0);
        shut(s);
    }
}
