//! A damaged segment with no copy under a damaged compacted file whose own copy may come (Q-13862).

use super::*;

/// Asserts that every loss an alert names is listed, and returns the listed `data_lost`.
fn told(s: &Store, what: &str) -> Vec<crate::LossReport> {
    let mut losses = s.losses();
    losses.retain(|l| l.kind == LossKind::DataLost);
    for c in corruptions(s) {
        let listed = |id| losses.iter().any(|l| l.identity == id);
        assert!(c.loss.is_none_or(listed), "{what}: {c:?} beside {losses:?}");
    }
    losses
}

fn lost_ranges(r: &Rig) -> usize {
    let lost = |x: &Record| matches!(x.body, Body::LostRange(_));
    records(r).iter().filter(|x| lost(x)).count()
}

/// A compacted store whose first segment is damaged and has no copy, and whose compacted file over it is damaged with
/// one; downloads of that file wait.
fn both_damaged() -> (Rig, Store, Arc<Watch>, [FileDescription; 2]) {
    let r = Rig::new();
    let s = open(&r);
    ingest(&r, &s, 8, 4);
    shut(s);
    crate::durable::LOG_ON_ENV_CLOCK.set(true);
    let s = open_with(&r, configured);
    crate::durable::LOG_ON_ENV_CLOCK.set(false);
    let sink = Arc::new(Watch::default());
    attach(&s, sink.clone()).unwrap();
    until_published(&r, &s, 0);
    wait_idle(&s);
    pass_after(&s, &BucketCheckStats::default());
    let seg = first_segment(&s);
    let c = catalogue(&s);
    let over = |e: &&kvik_files::catalogue::FileEntry| {
        let (d, at) = (&e.description, seg.range.unwrap().0);
        d.kind == kind::COMPACTED && d.range.is_some_and(|(a, z)| a <= at && at <= z)
    };
    let holder = c.live().find(over).unwrap().description.clone();
    let key = keys(&s).file(&seg, 0);
    sink.mem.remove(&key);
    sink.refuse(Op::Put, &key);
    r.clock.advance(30 * DAY);
    until("the segment's copy was never judged", || {
        findings(&r) == [(seg.file_ref(), Found::LostInBucket)]
    });
    sink.hold(Op::Get, &keys(&s).file(&holder, 0));
    damage(&r, &compacted_path(&holder));
    damage(&r, &segment_path(&seg));
    let scrub = w(&s).scrub.clone().unwrap();
    scrub.suspect(kind::COMPACTED, holder.file_id);
    until("the holder was never marked", || {
        r.clock.advance(Duration::from_millis(10));
        w(&s).latch.damaged_since(holder.file_id).is_some()
    });
    scrub.suspect(kind::LOG_SEGMENT, seg.file_id);
    until("the segment was never found damaged", || {
        r.clock.advance(Duration::from_millis(10));
        findings(&r).contains(&(seg.file_ref(), Found::DamagedOnHot))
    });
    (r, s, sink, [seg, holder])
}

fn configured(c: StoreConfig) -> StoreConfig {
    let mut c = compaction_on(c).repair(
        RepairConfig::default()
            .lost_tries(1)
            .lost_over(Duration::ZERO),
    );
    c.log.release_after = Some(400 * DAY);
    c.backup(never_stalled())
}

/// Lets the segment's loss fall due again `n` times.
fn retries(r: &Rig, s: &Store, n: u32, mut each: impl FnMut()) {
    for _ in 0..n {
        r.clock.advance(kvik_log::writer::DESCRIBE_RETRY_MAX);
        s.tick().unwrap();
        std::thread::sleep(Duration::from_millis(20));
        each();
    }
}

#[test]
fn a_segment_is_not_recorded_lost_while_the_copy_of_its_damaged_holder_may_come() {
    let (r, s, sink, [seg, holder]) = both_damaged();
    assert_eq!(answer(&s, seg.file_ref()), CopyAnswer::NoCopy);
    assert_eq!(answer(&s, holder.file_ref()), CopyAnswer::MayCome);
    retries(&r, &s, 20, || {
        told(&s, "waiting");
        assert_eq!(lost_ranges(&r), 0, "recorded while the copy may come");
    });
    sink.free();
    until("the holder never came back", || {
        r.clock.advance(Duration::from_secs(60));
        w(&s).latch.damaged_since(holder.file_id).is_none()
    });
    retries(&r, &s, 10, || {
        assert_eq!(told(&s, "back"), []);
        assert_eq!(lost_ranges(&r), 0);
    });
    assert_eq!(answer(&s, seg.file_ref()), CopyAnswer::NoCopy);
    shut(s);
    let s = open_with(&r, configured);
    assert_eq!(told(&s, "after a restart"), []);
    shut(s);
}

#[test]
fn a_segment_is_recorded_lost_once_the_copy_of_its_damaged_holder_is_judged_lost_too() {
    let (r, s, sink, [seg, holder]) = both_damaged();
    sink.mem.remove(&keys(&s).file(&holder, 0));
    sink.free();
    until("never recorded", || {
        r.clock.advance(kvik_log::writer::DESCRIBE_RETRY_MAX);
        s.tick().unwrap();
        told(&s, "judged");
        lost_ranges(&r) > 0
    });
    assert_eq!(answer(&s, holder.file_ref()), CopyAnswer::NoCopy);
    let losses = told(&s, "recorded");
    let first = seg.range.unwrap().0;
    assert!(
        losses
            .iter()
            .any(|l| l.recorded && l.identity.generation == first.0),
        "{losses:?}"
    );
    shut(s);
}
