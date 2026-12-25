//! What the check takes for a file on no local disk (`spec.md` §8 Self-repair): one that is not there, never one that
//! cannot be read.

use kvik_log::manifest::{LossCause, LostRange};

use super::*;
use crate::durable::backup::check::on_disk;

fn ranges(r: &Rig) -> Vec<LostRange> {
    let of = records(r).into_iter().filter_map(|x| match x.body {
        Body::LostRange(l) => Some(l),
        _ => None,
    });
    of.collect()
}

fn name(d: &FileDescription) -> String {
    let p = segment_path(d);
    p.file_name().unwrap().to_str().unwrap().to_owned()
}

/// Two objects are lost: the first segment's bytes are damaged, which stalls the uploads and lets the check run on;
/// the second's file is whole and fails every open.
#[test]
fn a_whole_file_that_does_not_open_is_no_lost_range_and_goes_up_again() {
    let r = Rig::new();
    let s = open(&r);
    let sink = attached(&r, &s);
    let c = catalogue(&s);
    let (a, b) = {
        let of = segments(&c);
        (of[0].description.clone(), of[1].description.clone())
    };
    let bytes = r.fs.read(&segment_path(&a)).unwrap();
    for d in [&a, &b] {
        sink.mem.remove(&keys(&s).file(d, 0));
    }
    damage(&r, &segment_path(&a));
    r.fs.fail_opens(Some(&name(&b)));
    r.clock.advance(30 * DAY);
    until("the objects were never judged", || {
        r.clock.advance(MIN);
        let of = findings(&r);
        [&a, &b]
            .iter()
            .all(|d| of.contains(&(d.file_ref(), Found::LostInBucket)))
    });
    let looked = checked(&s);
    r.clock.advance(30 * DAY);
    pass_after(&s, &looked);
    let meets = |l: &LostRange| {
        let (first, last) = b.range.unwrap();
        l.first <= last && first <= l.last
    };
    assert!(!ranges(&r).iter().any(meets), "{:?}", ranges(&r));
    r.fs.fail_opens(None);
    r.fs.poke(&segment_path(&a), 0, &bytes);
    until("the file never went up again", || {
        copies(&r, b.file_ref()) == 2
    });
    assert!(!ranges(&r).iter().any(meets));
    shut(s);
}

/// The threshold passes between the two objects' third lookups, so the file that does not open is judged and queued
/// while the other object is not judged yet.
#[test]
fn a_file_that_does_not_open_does_not_stop_the_check_of_the_rest() {
    let r = Rig::new();
    let s = open(&r);
    let sink = attached(&r, &s);
    let (a, b) = {
        let c = catalogue(&s);
        let of = segments(&c);
        (of[0].description.clone(), of[1].description.clone())
    };
    let [of_a, of_b] = [&a, &b].map(|d| keys(&s).file(d, 0));
    let before = [&of_a, &of_b].map(|k| sink.count(Op::Stat, k));
    for k in [&of_a, &of_b] {
        sink.mem.remove(k);
    }
    r.fs.fail_opens(Some(&name(&b)));
    r.clock.advance(30 * DAY);
    let looked = |n| {
        until("no lookup of both", || {
            sink.count(Op::Stat, &of_a) == before[0] + n
                && sink.count(Op::Stat, &of_b) == before[1] + n
        });
    };
    looked(1);
    r.clock.advance(MIN);
    looked(2);
    sink.hold(Op::Stat, &of_a);
    r.clock.advance(MIN);
    sink.wait_held();
    r.clock.advance(10 * MIN);
    sink.free();
    until("the rest was never judged", || findings(&r).len() == 2);
    let lost = |d: &FileDescription| (d.file_ref(), Found::LostInBucket);
    assert_eq!(findings(&r), [lost(&b), lost(&a)]);
    r.fs.fail_opens(None);
    wait_idle(&s);
    shut(s);
}

#[test]
fn a_removed_file_lost_in_the_bucket_is_a_lost_range_of_cause_3() {
    let r = Rig::new();
    let s = open(&r);
    let sink = attached(&r, &s);
    let d = first_segment(&s);
    sink.mem.remove(&keys(&s).file(&d, 0));
    r.fs.remove_file(&segment_path(&d)).unwrap();
    r.clock.advance(30 * DAY);
    until("no lost range", || {
        r.clock.advance(MIN);
        !ranges(&r).is_empty()
    });
    let l = ranges(&r);
    assert_eq!(l.len(), 1, "{l:?}");
    assert_eq!((l[0].first, l[0].last), d.range.unwrap());
    assert_eq!(l[0].cause, LossCause::LostInBucket);
    assert!(findings(&r).contains(&(d.file_ref(), Found::LostInBucket)));
    shut(s);
}

#[test]
fn a_segment_and_a_compacted_file_are_on_disk_until_they_are_not_found() {
    let r = Rig::new();
    let s = open_with(&r, compaction_on);
    ingest(&r, &s, 6, 2);
    until_published(&r, &s, 0);
    let c = catalogue(&s);
    shut(s);
    let compacted = |e: &&kvik_files::catalogue::FileEntry| e.description.kind == kind::COMPACTED;
    let whole = c.live().find(compacted).unwrap().description.clone();
    let seg = segments(&c)[0].description.clone();
    for (d, path) in [(&seg, segment_path(&seg)), (&whole, compacted_path(&whole))] {
        let on = || on_disk(&r.fs, Path::new(SRC), &c, d.file_ref());
        assert!(on(), "{path:?}");
        r.fs.fail_opens(path.file_name().unwrap().to_str());
        assert!(on(), "{path:?} does not open");
        r.fs.fail_opens(None);
        r.fs.remove_file(&path).unwrap();
        assert!(!on(), "{path:?} is removed");
    }
}

/// Q-12777, where the other content comes after the judgement and the new upload meets it.
#[test]
fn an_upload_that_meets_other_content_stalls_the_rest_only_until_the_check_finds_it() {
    let r = Rig::new();
    let s = open(&r);
    let sink = attached(&r, &s);
    let d = first_segment(&s);
    let key = keys(&s).file(&d, 0);
    sink.mem.remove(&key);
    sink.hold(Op::Put, &key);
    r.clock.advance(30 * DAY);
    until("never judged", || {
        r.clock.advance(MIN);
        findings(&r) == [(d.file_ref(), Found::LostInBucket)]
    });
    sink.wait_held();
    sink.mem.set(&key, b"another writer's bytes");
    // The next upload step asks for the object first, finds it taken and ends the stall.
    sink.hold(Op::Stat, &key);
    sink.free_only(Op::Put);
    until("never stalled", || backup_reason(&s).is_some());
    sink.free();
    let a = block_on(s.define_series(gauge("site/c/power"))).unwrap();
    emit(&s, a, 1_000, 1.0);
    r.seal(&s, SRC);
    until("the other content was never found", || {
        r.clock.advance(Duration::from_secs(3_600));
        findings(&r).last() == Some(&(d.file_ref(), Found::DamagedInDeep))
    });
    until("a later segment never went up", || {
        segments(&catalogue(&s))
            .iter()
            .all(|e| e.description == d || e.verified.contains(&Tier::Deep))
    });
    until("the stall never ended", || backup_reason(&s).is_none());
    assert_eq!(findings(&r).len(), 2);
    shut(s);
}
