//! With a backup attached, a damaged compacted file whose log was released comes back from the bucket.

use kvik_files::desc::FileDescription;

use super::*;
use crate::{CompactedFile, LostRefusal, RecordLost, RecordLostError};

fn compacted_path(d: &FileDescription) -> std::path::PathBuf {
    crate::durable::compact::publish::final_path(Path::new(SRC), d.generation, d.file_id)
}

/// A backed-up store whose first compacted file is damaged after every segment under it was released and unlinked,
/// with the file's good bytes.
fn damaged_after_release() -> (Rig, Store, Arc<MemSink>, FileDescription, Vec<u8>) {
    let r = Rig::new();
    // A definition's commit never comes under `LOG_ON_ENV_CLOCK`, so the facts go in first.
    let s = open(&r);
    let a = block_on(s.define_series(gauge("site/a/power"))).unwrap();
    for i in 0..8 {
        emit(&s, a, i, i as f64);
        if i % 4 == 3 {
            r.seal(&s, SRC);
        }
    }
    shut(s);
    crate::durable::LOG_ON_ENV_CLOCK.set(true);
    let s = open_with(&r, |c| {
        let mut c = compaction_on(c);
        c.log.release_after = Some(Duration::from_secs(60));
        c
    });
    crate::durable::LOG_ON_ENV_CLOCK.set(false);
    let sink = Arc::new(MemSink::new());
    attach(&s, sink.clone()).unwrap();
    let compacted = |c: &Catalogue| {
        c.live()
            .filter(|e| e.description.kind == kind::COMPACTED)
            .min_by_key(|e| e.description.range)
            .map(|e| e.description.clone())
    };
    let covers = |c: &Catalogue, d: &FileDescription| {
        segments(c)
            .iter()
            .filter(|e| {
                e.description
                    .range
                    .zip(d.range)
                    .is_some_and(|(a, b)| a.1 >= b.0 && a.0 <= b.1)
            })
            .map(|e| segment_path(&e.description))
            .collect::<Vec<_>>()
    };
    let gone = |p: &std::path::PathBuf| r.fs.read(p).is_none();
    // Facts after the compacted run, so that its last segment is not the log's newest.
    let t0 = Instant::now();
    let mut later = false;
    loop {
        if !later && compacted(&catalogue(&s)).is_some() {
            for i in 0..4 {
                emit(&s, a, 40 * 86_400 + i, i as f64);
            }
            r.seal(&s, SRC);
            later = true;
        }
        r.clock.advance(Duration::from_secs(600));
        s.tick().unwrap();
        crate::settle_retry::settle_retrying(|| s.settle());
        let c = catalogue(&s);
        if compacted(&c).is_some_and(|d| covers(&c, &d).iter().all(gone)) {
            break;
        }
        // The newest sealed segment is never released: once it alone is left under the file, it is taken away by hand.
        if t0.elapsed() > Duration::from_secs(6)
            && let Some(d) = compacted(&c)
        {
            let left: Vec<_> = covers(&c, &d).into_iter().filter(|p| !gone(p)).collect();
            println!("left under the file by the release: {left:?}");
            if left.len() == 1 && c.file(d.file_ref()).unwrap().deep.is_some() {
                use kvik_log::fs::Fs;
                r.fs.remove_file(&left[0]).unwrap();
                break;
            }
        }
        if t0.elapsed() > Duration::from_secs(15) {
            let m = s.stats().maintenance;
            let files: Vec<_> = c
                .live()
                .map(|e| {
                    (
                        e.description.kind,
                        e.description.file_id,
                        e.description.range,
                        e.deep.is_some(),
                        e.tier,
                    )
                })
                .collect();
            panic!(
                "not released: runs {} released {} awaiting {:?}\nreleased {:?}\nlive {files:#?}\nhealth {:?}",
                m.runs,
                m.released_segments,
                m.awaiting_release,
                c.released().keys().collect::<Vec<_>>(),
                s.health()
            );
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    wait_idle(&s);
    let c = catalogue(&s);
    let d = compacted(&c).unwrap();
    assert!(c.file(d.file_ref()).unwrap().deep.is_some(), "copied");
    println!(
        "before the damage: health {:?}, losses {:?}, file {:?}",
        s.health(),
        s.losses(),
        d.range
    );
    let good = r.fs.read(&compacted_path(&d)).unwrap();
    r.fs.poke(&compacted_path(&d), good.len() / 2, &[0xa5; 64]);
    w(&s)
        .latch
        .mark_damaged((d.generation, d.file_id), "a read met it".into());
    (r, s, sink, d, good)
}

fn hours(r: &Rig, s: &Store, n: u32) {
    for _ in 0..n * 60 {
        r.clock.advance(Duration::from_secs(60));
        s.tick().unwrap();
        crate::settle_retry::settle_retrying(|| s.settle());
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn a_damaged_file_whose_log_was_released_comes_back_from_the_bucket() {
    let (r, s, _sink, d, good) = damaged_after_release();
    hours(&r, &s, 3);
    println!("health {:?}", s.health());
    assert!(
        r.fs.read(&compacted_path(&d)).unwrap() == good,
        "still damaged after three hours beside a whole copy"
    );
    shut(s);
}

#[test]
fn a_file_the_bucket_holds_whole_is_not_recorded_lost() {
    let (r, s, sink, d, _good) = damaged_after_release();
    // The chunk job looks at the file first and has nothing to compact it from.
    let file = CompactedFile {
        generation: d.generation,
        file_id: d.file_id,
    };
    let (t0, mut last) = (Instant::now(), String::new());
    for k in 0..4_320 {
        let now = format!("{:?}", w(&s).lost_check(file, false));
        if now != last {
            println!(
                "lost_check after {} min: {now}; tried {:?}; health {:?}",
                k * 10,
                s.stats().maintenance.runs,
                s.health()
            );
            last = now;
        }
        if !last.contains("JobHolds") || t0.elapsed() > Duration::from_secs(40) {
            println!("stopped at {} min", k * 10);
            break;
        }
        r.clock.advance(Duration::from_secs(600));
        s.tick().unwrap();
        crate::settle_retry::settle_retrying(|| s.settle());
        std::thread::sleep(Duration::from_millis(1));
    }
    let key = Keys::new(w(&s).store_id).file(&d, 0);
    assert!(sink.objects().contains_key(&key), "the bucket holds it");
    let e = block_on(s.record_file_lost(RecordLost {
        file: CompactedFile {
            generation: d.generation,
            file_id: d.file_id,
        },
        accept_unreadable: false,
        abandon_sources: false,
    }));
    println!("record_file_lost: {e:?}\nlosses {:?}", s.losses());
    // `Backup` while the copy may come, or `ReadsClean` once the repair ran.
    assert!(
        matches!(
            e,
            Err(RecordLostError::Refused(
                LostRefusal::Backup | LostRefusal::ReadsClean { .. }
            ))
        ) && s.losses().is_empty(),
        "recorded lost while the bucket holds it"
    );
    shut(s);
}
