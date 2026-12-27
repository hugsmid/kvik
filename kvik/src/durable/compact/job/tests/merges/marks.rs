//! Damage marks on the files a publish retires (Q-13113), and on a store that seals nothing (Q-13112).

use super::*;
use crate::QueryError;
use crate::durable::read::source::{Pass, Read, Source};
use crate::durable::read::view::View;
use crate::durable::reader::DurableReader;
use crate::health::Alert;

/// A merge of three runs at its publish, the job on the writer's latch, and the inputs it retires.
fn merge_at_publish(name: &str) -> (Rig, Arc<Writer>, Compactor, Vec<FileDescription>) {
    let r = three_runs(name);
    r.clock.advance(Duration::from_secs(150 * 60));
    let w = r.open(Job::ListOnly);
    let (r, w, mut job) = job_on(r, w);
    job.latch = w.latch.clone();
    let slot = w.manifest.as_ref().and_then(|m| m.slot.clone()).unwrap();
    for _ in 0..1_000 {
        // The clock stands while the store's own thread holds the slot.
        drop(drive_slot(&slot));
        if let State::Publish(_, retired) = &job.state
            && !retired.is_empty()
        {
            let retired = retired.clone();
            return (r, w, job, retired);
        }
        r.clock.advance(Duration::from_secs(60));
        if job.next() != Next::Idle {
            job.step();
        }
    }
    panic!("no merge falls due");
}

fn key(d: &FileDescription) -> (u32, u64) {
    (d.generation, d.file_id)
}

fn overwrite(r: &Rig, key: (u32, u64)) {
    let p = crate::durable::compact::final_path(&r.dir, key.0, key.1);
    let len = r.fs.read(&p).unwrap().len();
    r.fs.poke(&p, 16, &vec![0xa5; len - 32]);
}

/// Reads every row the files of `v` hold.
fn rows(reader: &DurableReader, v: &View) -> Result<usize, QueryError> {
    let pass = Pass {
        series: &(0..64).collect::<Vec<u32>>(),
        from: i64::MIN,
        to: i64::MAX,
        above: None,
        upto: v.cut().durable,
        revisions: false,
    };
    match reader.chunk_source(v, false).read(&pass, u64::MAX / 4, 0)? {
        Read::Rows(rows) => Ok(rows.len()),
        Read::TooMany => panic!("within the budget"),
    }
}

/// Whether each corruption that alerts reads as repaired.
fn alerts(w: &Writer) -> Vec<bool> {
    let of = |a: &Alert| match a {
        Alert::Corruption(c) => c.repaired,
        a => panic!("{a:?}"),
    };
    w.attention().iter().map(of).collect()
}

#[test]
fn a_mark_made_before_a_publish_is_recorded_and_the_publish_that_retires_its_file_drops_it() {
    let (r, w, mut job, retired) = merge_at_publish("marks-publish");
    let id = w.store_id;
    let (marked, other) = (key(&retired[0]), key(&retired[1]));
    let reader = w.reader().unwrap();
    let old = reader.snapshot().unwrap();
    assert!(rows(&reader, &old).unwrap() > 0);
    job.latch.mark_damaged(marked, "found".into());
    job.step();
    assert_eq!(lock(&job.report()).merges, 1);
    assert_eq!(quarantines(&r, &id).len(), 1);
    assert_eq!(quarantines(&r, &id)[0].file, retired[0]);
    assert!(job.latch.damaged().is_empty() && !job.marked());
    assert_eq!(alerts(&w), [true]);
    // A reader on the cut before the publish still opens the retired files: neither gets a mark.
    assert!(!job.latch.serves(marked) && job.latch.serves(other));
    for d in &retired {
        overwrite(&r, key(d));
    }
    assert!(matches!(
        rows(&reader, &old),
        Err(QueryError::Corrupt { .. })
    ));
    assert!(job.latch.damaged().is_empty() && !job.marked());
    drop((old, reader));
    w.shutdown().unwrap();
    sound(&r, &id);
}

#[test]
fn a_reader_on_an_older_cut_makes_no_mark_on_a_file_a_publish_retired() {
    let (r, w, mut job, retired) = merge_at_publish("marks-older-cut");
    let reader = w.reader().unwrap();
    let old = reader.snapshot().unwrap();
    assert!(rows(&reader, &old).unwrap() > 0);
    job.step();
    assert_eq!(lock(&job.report()).merges, 1);
    for d in &retired {
        assert!(job.latch.serves(key(d)));
        overwrite(&r, key(d));
    }
    assert!(matches!(
        rows(&reader, &old),
        Err(QueryError::Corrupt { .. })
    ));
    assert!(job.latch.damaged().is_empty() && !job.marked());
    drop((old, reader));
    w.shutdown().unwrap();
}

#[test]
fn a_publish_that_fails_keeps_the_mark_and_its_record() {
    let (r, w, mut job, retired) = merge_at_publish("marks-refused");
    let id = w.store_id;
    let marked = key(&retired[0]);
    job.latch.mark_damaged(marked, "found".into());
    let State::Publish(outputs, _) = &job.state else {
        unreachable!()
    };
    r.fs.remove_file(&outputs[0].path).unwrap();
    job.step();
    let report = lock(&job.report()).clone();
    assert_eq!((report.merges, report.failed_runs), (0, 1));
    assert!(job.latch.damage(marked).is_some());
    assert_eq!(quarantines(&r, &id).len(), 1);
    assert_eq!(alerts(&w), [false]);
    assert_eq!(job.next(), Next::Idle, "the mark does not end the retry");
    w.shutdown().unwrap();
}

/// The store's own threads, with nothing sealed after the read that meets the damage.
#[test]
fn damage_a_read_meets_alerts_in_a_store_that_seals_nothing_and_after_a_restart() {
    let r = listed_store("marks-live");
    let w = r.open(Job::On);
    let id = w.store_id;
    r.until("caught up", || r.caught_up(&id));
    w.shutdown().unwrap();
    // A reader's view names the epoch of the start (Q-4254).
    let w = r.open(Job::On);
    let waits = || matches!(lock(w.job_task.as_ref().unwrap()).state, State::Wait { .. });
    r.until("the job waits", waits);
    let sealed = || w.log().as_ref().unwrap().stats().sealed_segments;
    let before = sealed();
    let c = r.catalogue(&id);
    let live = c.live().find(|e| e.description.kind == kind::COMPACTED);
    let reader = w.reader().unwrap();
    let v = reader.snapshot().unwrap();
    assert!(rows(&reader, &v).unwrap() > 0);
    overwrite(&r, key(&live.unwrap().description));
    assert!(matches!(rows(&reader, &v), Err(QueryError::Corrupt { .. })));
    r.until("the finding alerts", || !alerts(&w).is_empty());
    assert_eq!(sealed(), before);
    drop((v, reader));
    w.shutdown().unwrap();
    let w = r.open(Job::ListOnly);
    assert_eq!(alerts(&w).len(), 1);
    w.shutdown().unwrap();
}
