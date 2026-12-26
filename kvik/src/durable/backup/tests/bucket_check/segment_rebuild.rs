//! A damaged segment whose copy in the bucket is absent, lost or other content: rebuilt in place, sent under the key of
//! its restatement, compacted and released, with no restart (`spec.md` §8 Self-repair, `format.md` A.17 Keys).

use kvik_files::corruption::Corruption;
use kvik_files::record::OUTCOME_REBUILT_IN_PLACE;

use super::copy_answers::damaged_before_upload;
use super::*;
use crate::durable::restore::open_tests::history;

/// A store `make` fills, tried until its first segment holds both definitions and all `facts` before the first seal: in
/// one the timer cuts short, [`damage`] takes a definition or the only batch. Each try has twice the time.
fn whole<T>(facts: u64, make: impl Fn(&Rig, &Store) -> T) -> (Rig, Store, T, FileDescription) {
    for tries in 0..8 {
        let r = Rig::new();
        let s = open_with(&r, |mut c| {
            c.log.seal_interval = Duration::from_millis(400 << tries);
            c
        });
        let t = make(&r, &s);
        let d = first_segment(&s);
        if d.range.unwrap().1.1 == 2 + facts {
            return (r, s, t, d);
        }
        shut(s);
    }
    panic!("the timer cut every first segment");
}

fn never_uploaded() -> (Rig, Store, Arc<Watch>, FileDescription) {
    let (r, s, (sink, _), d) = whole(4, |r, s| damaged_before_upload(r, s, None));
    (r, s, sink, d)
}

/// Each rebuild's record: what it cleared, and the restatement and description it gave the file.
fn rebuilds(r: &Rig) -> Vec<(Vec<Corruption>, u32, FileDescription)> {
    let of = records(r).into_iter().filter_map(|x| match x.body {
        Body::Acknowledgement(a) if a.outcome == Some(OUTCOME_REBUILT_IN_PLACE) => {
            let new = a.restated.unwrap();
            Some((a.seen, new.restatement, new.description))
        }
        _ => None,
    });
    of.collect()
}

fn rebuilt(r: &Rig) {
    until("never rebuilt", || {
        r.clock.advance(MIN);
        rebuilds(r).len() == 1
    });
}

/// Lets passes run until one records `why` about the copy of `d`.
fn judged(r: &Rig, d: &FileDescription, why: Found) {
    until("the copy was never judged", || {
        r.clock.advance(DAY / 4);
        findings(r).contains(&(d.file_ref(), why))
    });
}

/// Has the store find the damage, as an upload or a reader does.
fn suspected(r: &Rig, s: &Store, d: &FileDescription) {
    let f = d.file_ref();
    w(s).scrub.as_ref().unwrap().suspect(f.kind, f.file_id);
    until("the damage was never recorded", || {
        r.clock.advance(Duration::from_secs(1));
        findings(r).contains(&(f, Found::DamagedOnHot))
    });
}

/// The plaintext of the object under `key`.
fn opened(s: &Store, sink: &Watch, key: &str) -> Vec<u8> {
    let sealed = sink.mem.objects()[key].clone();
    let e = ChunkedXChaCha::new([7; 32], w(s).store_id);
    kvik_backup::envelope::Envelope::open(&e, key, &sealed).unwrap()
}

/// The bucket holds the file as it is now, under the key of its first restatement, and no upload is stalled.
fn sent_again(r: &Rig, s: &Store, sink: &Watch, d: &FileDescription) {
    wait_idle(s);
    let (_, n, new) = rebuilds(r).remove(0);
    assert_eq!(n, 1);
    let local = r.fs.read(&segment_path(d)).unwrap();
    assert_eq!(sha(&local), new.hash);
    assert_ne!(new.hash, d.hash);
    assert_eq!(opened(s, sink, &keys(s).file(d, 1)), local);
    let c = catalogue(s);
    let e = c.file(d.file_ref()).unwrap();
    assert_eq!(e.deep.as_ref().unwrap().restatement, 1);
    assert_eq!(e.description, new);
    assert_eq!(backup_reason(s), None);
    assert_eq!(
        (c.hot_finding(d.file_ref()), c.bucket_finding(d.file_ref())),
        (None, None)
    );
    assert_eq!(answer(s, d.file_ref()), CopyAnswer::MayCome);
}

fn data_lost(s: &Store) -> Vec<crate::health::LossReport> {
    let mut l = s.losses();
    l.retain(|l| l.kind == LossKind::DataLost);
    l
}

#[test]
fn a_segment_damaged_before_its_upload_is_rebuilt_and_goes_up_with_the_later_ones() {
    let (r, s, sink, d) = never_uploaded();
    until("the uploads never stalled", || backup_reason(&s).is_some());
    let old = r.fs.read(&segment_path(&d)).unwrap();
    for n in 1..=2 {
        lookups_reach(&s, n);
        idle_steps(&s);
        assert_eq!(rebuilds(&r), [], "a copy may still be found");
        assert_eq!(r.fs.read(&segment_path(&d)).unwrap(), old);
        r.clock.advance(6 * MIN);
    }
    rebuilt(&r);
    sent_again(&r, &s, &sink, &d);
    let first = keys(&s).file(&d, 0);
    assert_eq!(sink.count(Op::Put, &first), 0);
    assert!(!sink.mem.objects().contains_key(&first));
    let through = s.stats().backup.backed_up_through;
    assert!(through.unwrap().sequence > d.range.unwrap().1.1);
    shut(s);
}

#[test]
fn a_segment_damaged_after_its_upload_is_rebuilt_once_its_copy_is_judged_and_leaves_the_old_object()
{
    for lost in [true, false] {
        let (r, s, sink, d) = whole(4, attached);
        let first = keys(&s).file(&d, 0);
        damage(&r, &segment_path(&d));
        suspected(&r, &s, &d);
        for _ in 0..20 {
            r.clock.advance(10 * MIN);
            idle_steps(&s);
        }
        assert_eq!(rebuilds(&r), [], "{lost}: a copy may come");
        let other = b"another object".to_vec();
        if lost {
            sink.mem.remove(&first);
        } else {
            sink.mem.set(&first, &other);
        }
        let puts = sink.count(Op::Put, &first);
        let why = [Found::DamagedInDeep, Found::LostInBucket][usize::from(lost)];
        judged(&r, &d, why);
        rebuilt(&r);
        sent_again(&r, &s, &sink, &d);
        let kept = sink.mem.objects().get(&first).cloned();
        assert_eq!(kept.is_none(), lost);
        assert!(kept.is_none_or(|o| *o == *other), "{lost}: never touched");
        assert_eq!(sink.count(Op::Put, &first), puts, "{lost}");
        shut(s);
    }
}

/// The copy is found damaged first and the local file after it.
#[test]
fn a_rebuild_clears_the_finding_about_the_local_file_and_not_the_one_about_the_copy() {
    let (r, s, sink, d) = whole(4, attached);
    let f = d.file_ref();
    sink.mem.set(&keys(&s).file(&d, 0), b"another object");
    judged(&r, &d, Found::DamagedInDeep);
    let bucket = catalogue(&s).bucket_finding(f).unwrap().0;
    let second = keys(&s).file(&d, 1);
    sink.hold(Op::Put, &second);
    damage(&r, &segment_path(&d));
    suspected(&r, &s, &d);
    let hot = catalogue(&s).hot_finding(f).unwrap();
    assert!(bucket < hot);
    // A later finding about the copy does not take the place of the one about the file.
    let later = append(&s, finding(&d, Found::DamagedInDeep));
    assert_eq!(catalogue(&s).quarantined()[&f], later);
    rebuilt(&r);
    assert_eq!(
        rebuilds(&r)[0].0,
        [Corruption::File {
            file: f,
            epoch: hot
        }]
    );
    sink.wait_held();
    let c = catalogue(&s);
    assert_eq!(c.hot_finding(f), None);
    assert_eq!(c.bucket_finding(f).map(|b| b.0), Some(later), "still open");
    sink.free();
    sent_again(&r, &s, &sink, &d);
    shut(s);
}

#[test]
fn a_restore_after_a_rebuild_gives_the_rebuilt_file_and_its_losses() {
    let (r, s, sink, d) = never_uploaded();
    rebuilt(&r);
    sent_again(&r, &s, &sink, &d);
    let ids =
        ["site/a/power", "site/b/power"].map(|n| block_on(s.define_series(gauge(n))).unwrap());
    let facts = ids.map(|id| history(&s, id));
    let lost = |s: &Store| {
        let of = data_lost(s).into_iter();
        of.map(|l| (l.identity, l.first, l.last, l.file_id, l.cause))
            .collect::<Vec<_>>()
    };
    let losses = lost(&s);
    assert_eq!(losses.len(), 1);
    let local = r.fs.read(&segment_path(&d)).unwrap();
    let epoch = records(&r).iter().find_map(|x| match &x.body {
        Body::Acknowledgement(a) if a.restated.is_some() => Some(x.epoch),
        _ => None,
    });
    let record = keys(&s).record(0, epoch.unwrap());
    until("the rebuild's record never went up", || {
        sink.mem.objects().contains_key(&record)
    });
    shut(s);
    let mem = Arc::new(MemSink::new());
    for (k, o) in sink.mem.objects() {
        mem.set(&k, &o);
    }
    r.restore("restored", mem).unwrap();
    let there = Path::new("restored").join(segment_path(&d).strip_prefix(SRC).unwrap());
    assert_eq!(r.fs.read(&there).unwrap(), local);
    let dst = r.open("restored").unwrap();
    assert_eq!(ids.map(|id| history(&dst, id)), facts);
    assert_eq!(lost(&dst), losses);
    shut(dst);
}

#[test]
fn a_rebuilt_segment_is_compacted_and_once_its_loss_is_closed_released_with_a_backup() {
    let (r, s, (), d) = whole(8, |r, s| ingest(r, s, 8, 4));
    damage(&r, &segment_path(&d));
    shut(s);
    crate::durable::LOG_ON_ENV_CLOCK.set(true);
    let s = open_with(&r, |c| {
        let mut c = compaction_on(c);
        c.log.release_after = Some(DAY);
        c
    });
    crate::durable::LOG_ON_ENV_CLOCK.set(false);
    let sink = Arc::new(Watch::default());
    attach(&s, sink.clone()).unwrap();
    rebuilt(&r);
    sent_again(&r, &s, &sink, &d);
    r.clock.advance(3 * DAY);
    let step = || {
        r.clock.advance(Duration::from_secs(600));
        s.tick().unwrap();
        crate::settle_retry::settle_retrying(|| s.settle());
    };
    let open = data_lost(&s)[0].identity;
    let held = format!("LossOpen({:?})", (open.generation, open.sequence));
    until("the segment was never held for its loss alone", || {
        step();
        s.stats().maintenance.awaiting_release.as_ref() == Some(&held)
    });
    block_on(s.acknowledge_losses(&[open])).unwrap();
    until("the segment was never released", || {
        step();
        catalogue(&s).released().contains_key(&d.file_ref())
    });
    shut(s);
}
