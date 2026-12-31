//! A segment damaged or gone here before its upload (`spec.md` §8 Continuous backup; Q-13889): the bucket gets what is
//! above it, health names it until its facts are safe, and a restore says what it lost.

use kvik_files::desc::FileDescription;
use kvik_files::record::Body;
use kvik_log::manifest::{LossCause, LostRange};

use super::*;
use crate::{Fact, Position, View};

const NEW: &str = "restored";
const MIN: Duration = Duration::from_secs(60);

fn position((generation, sequence): (u32, u64)) -> Position {
    Position {
        generation,
        sequence,
    }
}

fn spoil(r: &Rig, d: &FileDescription, removed: bool) {
    let p = segment_path(d);
    if removed {
        r.fs.remove_file(&p).unwrap();
    } else {
        let len = r.fs.read(&p).unwrap().len();
        r.fs.poke(&p, len / 2, &[0xa5; 64]);
    }
}

fn record_loss(s: &Store, d: &FileDescription) {
    let (first, last) = d.range.unwrap();
    let loss = LostRange {
        positions: None,
        identity: first,
        first,
        last,
        file_id: d.file_id,
        offset: 0,
        length: 0,
        cause: LossCause::Corruption,
        boot_id: [0; 16],
        id_floor: 0,
        time_before: None,
        time_after: None,
        extends: false,
        stamp: None,
    };
    let slot = w(s).manifest.as_ref().unwrap().slot.clone().unwrap();
    slot.wait()
        .unwrap()
        .append(Body::LostRange(loss), 0)
        .unwrap();
}

/// Whether health names the segment by its own reason.
fn named(s: &Store, d: &FileDescription, removed: bool) -> bool {
    let file_id = d.file_id;
    let reason = if removed {
        Reason::SegmentUnreadable { file_id }
    } else {
        Reason::SegmentDamaged { file_id }
    };
    matches!(s.health(), crate::Health::Degraded { reasons } if reasons.contains(&reason))
}

fn facts(s: &Store) -> Vec<Fact> {
    let id = s.series("site/a/power").unwrap().id;
    let all = Timestamp(0)..Timestamp(i64::MAX);
    let of = s.reader().facts(id, all, View::History).unwrap();
    of.map(Result::unwrap).collect()
}

fn until_compacted(r: &Rig, s: &Store) {
    until("not all compacted", || {
        r.clock.advance(Duration::from_secs(30));
        s.tick().unwrap();
        let c = catalogue(s);
        let whole = |f| kvik_files::bucket_loss::held_elsewhere(&c, f);
        segments(&c).iter().all(|e| whole(e.description.file_ref()))
    });
}

fn uploads_above(removed: bool, compacted: bool) {
    let r = Rig::new();
    let s = if compacted {
        open_with(&r, compaction_on)
    } else {
        open(&r)
    };
    ingest(&r, &s, 6, 2);
    if compacted {
        until_compacted(&r, &s);
    }
    let before = facts(&s);
    let live: Vec<FileDescription> = {
        let c = catalogue(&s);
        let of = segments(&c);
        of.iter().map(|e| e.description.clone()).collect()
    };
    // The first above another that holds a fact of the series read below.
    let holds = |d: &FileDescription| {
        let (first, last) = d.range.unwrap();
        let mut at = before.iter().map(|f| f.position);
        at.any(|p| position(first) <= p && p <= position(last))
    };
    let at = 1 + live[1..].iter().position(holds).unwrap();
    let (d, above) = (live[at].clone(), live[at + 1..].to_vec());
    assert!(above.iter().any(holds));
    spoil(&r, &d, removed);
    let sink = Arc::new(MemSink::new());
    attach(&s, sink.clone()).unwrap();
    let keys = Keys::new(w(&s).store_id);
    let idle = || w(&s).backup.shared().is_some_and(|sh| lock(&sh).idle);
    if !compacted {
        until("never stalled", || {
            r.clock.advance(MIN);
            backup_reason(&s).is_some()
        });
        let Some(Reason::BackupStalled { error, .. }) = backup_reason(&s) else {
            panic!("{:?}", backup_reason(&s));
        };
        let id = format!("file_id: {}", d.file_id);
        assert!(error.contains(&id), "{error}");
        until("a later segment never went up", || {
            let up = sink.objects();
            above.iter().all(|d| up.contains_key(&keys.file(d, 0)))
        });
        assert!(!idle());
        record_loss(&s, &d);
    }
    until("the uploads never came to rest", || {
        r.clock.advance(Duration::from_secs(1));
        s.tick().unwrap();
        idle()
    });
    assert_eq!(backup_reason(&s), None);
    assert!(named(&s, &d, removed), "{:?}", s.health());
    assert!(!sink.objects().contains_key(&keys.file(&d, 0)));
    // The last record goes up once a later one is written.
    let through = above.last().unwrap().range.unwrap().1;
    until("the figure never passed the segment", || {
        s.stats().backup.backed_up_through >= Some(position(through))
    });
    assert!(named(&s, &d, removed), "{:?}", s.health());
    shut(s);

    let got = r
        .restore_report(NEW, sink, crate::RestoreMode::Full)
        .unwrap();
    let (first, last) = d.range.unwrap();
    let range = (position(first), position(last));
    assert!(got.restored_end >= position(through));
    let named: Vec<_> = got.lost.iter().map(|l| (l.first, l.last)).collect();
    // A loss the source had recorded is not the restore's own (Q-13549).
    assert_eq!(named, if compacted { vec![range] } else { vec![] });
    let s = r.open(NEW).unwrap();
    let losses = s.losses();
    assert_eq!(losses.len(), 1, "{losses:?}");
    assert_eq!(
        (losses[0].first, losses[0].last),
        (Some(range.0), Some(range.1))
    );
    let kept: Vec<_> = before
        .iter()
        .filter(|f| f.position < range.0 || f.position > range.1)
        .cloned()
        .collect();
    assert!(kept.iter().any(|f| f.position > range.1));
    assert!(kept.len() < before.len());
    assert_eq!(facts(&s), kept);
    shut(s);
}

#[test]
fn uploads_above_a_damaged_segment_reach_the_bucket_and_a_restore_from_it_says_the_loss() {
    for removed in [false, true] {
        for compacted in [false, true] {
            uploads_above(removed, compacted);
        }
    }
}

/// Only the check records what is wrong with a listed segment, so without it the uploads wait there.
#[test]
fn without_the_check_uploads_stalled_at_a_damaged_segment_held_elsewhere_show_in_health() {
    let r = Rig::new();
    let s = open_with(&r, |mut c| {
        c.scrub.period = None;
        compaction_on(c)
    });
    ingest(&r, &s, 6, 2);
    until_compacted(&r, &s);
    let d = segments(&catalogue(&s))[1].description.clone();
    spoil(&r, &d, false);
    attach(&s, Arc::new(MemSink::new())).unwrap();
    let stalled = || {
        let crate::Health::Degraded { reasons } = s.health() else {
            return false;
        };
        let id = format!("file_id: {}", d.file_id);
        let at =
            |x: &Reason| matches!(x, Reason::BackupStalled { error, .. } if error.contains(&id));
        reasons.iter().any(at)
    };
    until("health never named the stall", || {
        r.clock.advance(MIN);
        stalled()
    });
    for _ in 0..200 {
        r.clock.advance(MIN);
        s.tick().unwrap();
    }
    assert!(stalled(), "{:?}", s.health());
    shut(s);
}
