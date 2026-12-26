//! A withdrawn log segment (`format.md` A.14 `0x2B`) in the backup: its record goes up, its bytes do not, an object it
//! left in the bucket is superseded, and a restore neither asks for that object nor stops at the hole.

mod check_support;
mod support;
mod upload_support;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use check_support::{DAY, MIN, Run, every};
use kvik_backup::fake::{MemSink, TestEnvelope};
use kvik_backup::keys::Keys;
use kvik_backup::marker::Summary;
use kvik_backup::plan::{PlanMode, plan};
use kvik_backup::restore::Restorer;
use kvik_files::catalogue::Tier;
use kvik_files::desc::FileDescription;
use kvik_files::record::{Body, Record};
use kvik_files::tier::CopyVerified;
use kvik_files::withdrawn::SegmentWithdrawn;
use kvik_log::fs::{Fs, MemFs};
use kvik_log::manifest::{LossCause, LostRange};
use kvik_log::name::SegmentName;
use upload_support::{Harness, T0, lock, run_idle};

/// The loss of the whole of `d`, then its withdrawal.
fn lost_and_withdrawn(d: &FileDescription) -> [Body; 2] {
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
        boot_id: [2; 16],
        id_floor: 0,
        time_before: None,
        time_after: None,
        extends: false,
        stamp: None,
    };
    let withdrawal = SegmentWithdrawn {
        file: d.clone(),
        finding: None,
    };
    [Body::LostRange(loss), withdrawal.to_body()]
}

/// Records segment `i` lost and withdrawn, its file gone from the disk.
fn withdraw(h: &Harness, i: usize) {
    let d = &h.segments[i].0;
    let name = SegmentName {
        generation: d.generation,
        file_id: d.file_id,
        sealed: true,
    };
    let path = h.dir.join("log").join(name.to_string());
    h.fs.remove_file(&path).unwrap();
    for b in lost_and_withdrawn(d) {
        lock(&h.app()).append(b, T0).unwrap();
    }
}

#[test]
fn the_withdrawal_is_uploaded_and_the_segment_is_not_queued() {
    let mut h = Harness::new();
    for len in [300, 200, 250] {
        h.seal(len);
    }
    withdraw(&h, 1);
    run_idle(&mut h.driver(), &mut Duration::default());
    let keys = Keys::new(upload_support::ID);
    let puts = [0, 1, 2].map(|i| h.puts_of(&keys.file(&h.segments[i].0, 0)));
    assert_eq!(puts, [1, 0, 1]);
    let records = h.records();
    let of = |r: &&Record| SegmentWithdrawn::from_body(&r.body).is_some();
    let r = records.iter().find(of).expect("the withdrawal");
    assert_eq!(h.puts_of(&keys.record(r.generation, r.epoch)), 1);
    // Every record of the run, the withdrawal's among them, is in the bucket as the manifest holds it.
    h.check_done();
}

#[test]
fn an_object_of_a_withdrawn_segment_is_superseded_never_missing() {
    let mut r = Run::new(3, every(5 * MIN));
    r.pass();
    let key = r.key(1);
    withdraw(&r.h, 1);
    r.upload();
    r.restart();
    let before = r.stats(&key).len();
    for present in [true, false] {
        if !present {
            r.h.sink.mem.remove(&key);
        }
        r.now += 30 * DAY;
        r.pass();
        let l = r.check.as_ref().unwrap().listing();
        assert_eq!(
            (l.current, l.superseded, l.pending, l.unknown),
            (2, u64::from(present), 0, 0)
        );
    }
    assert_eq!(r.stats(&key).len(), before, "never looked up");
    assert_eq!(r.findings(), []);
    assert_eq!(r.losses().len(), 1, "the loss recorded before");
}

/// Three segments sealed and copied; the records tell the middle one lost and withdrawn, and its object stays.
#[test]
fn a_restore_past_a_withdrawn_segment_never_asks_for_its_object() {
    let mut src = support::source(support::ID, 3, false);
    let m = MemSink::new();
    support::upload_files(&m, &mut src);
    let gone = src.segments[1].0.clone();
    let sealed = src.segments.iter().map(|(d, _)| d.clone()).collect();
    let mut bodies = vec![Body::Empty, Body::Sealed(sealed)];
    for (d, _) in &src.segments {
        let copy = CopyVerified {
            file: d.clone(),
            tier: Tier::Deep,
            copy: src.copies[&d.file_ref()].clone(),
        };
        bodies.push(copy.to_body());
    }
    bodies.extend(lost_and_withdrawn(&gone));
    let records: Vec<Record> = (1..)
        .zip(bodies)
        .map(|(e, b)| Record::new(e, 0, 11, b))
        .collect();
    let mut previous = 0;
    for (i, r) in records.iter().enumerate() {
        support::put_record(&m, support::ID, previous, r);
        let n = i as u64 + 1;
        support::put_marker(&m, support::ID, 0, n, Summary::of(&records[..=i]));
        previous = r.epoch;
    }
    let key = Keys::new(support::ID).file(&gone, 0);
    assert!(m.objects().contains_key(&key), "the old object stays");

    let sink = Arc::new(support::FaultSink::new(m));
    let fs = MemFs::new();
    let mut r = Restorer::new(
        sink.clone(),
        Box::new(|_| TestEnvelope::new(support::KEY)),
        support::local(&fs),
        plan,
        Box::new(|| support::NONCE.fetch_add(1, Ordering::Relaxed)),
        support::cfg(PlanMode::Full),
    );
    let (p, o) = support::restore(&mut r).unwrap();
    assert_eq!(p.record.restored_end, (0, 30), "past the hole");
    assert!(o.lost.is_empty());
    assert_eq!(sink.count("get", &key), 0);
    for (i, (d, _)) in src.segments.iter().enumerate() {
        let gets = sink.count("get", &Keys::new(support::ID).file(d, 0));
        assert_eq!(gets > 0, i != 1, "segment {i}");
    }
    support::assert_installed(&fs, &src, &[gone.file_ref()]);
}
