//! The series directory a run writes that started from the log over a released prefix (Q-13609).

use kvik_chunk::file::{CompactedFile, Identity};

use super::super::replay::await_series_directory;
use super::*;
use crate::durable::pause::{Gate, Point};
use kvik_log::fs::FaultOp;

/// A [`quiet_store`] opened without a series directory after the release, with `older` a kept fact older than each
/// released one, that wrote a directory, and opened again on that directory.
fn on_its_directory(name: &str, n: usize, older: bool) -> (Rig, Arc<Writer>, Vec<SeriesId>) {
    let (r, w, main, ids) = quiet_store(name, n);
    release(&r, &w, main);
    if older {
        ticking(&r, || {
            for id in &ids {
                emit(&w, *id, -1, "OLDER");
            }
        });
    }
    let w = restart(&r, w, false);
    ticking(&r, || emit(&w, main, 1_001, "RUN"));
    let durable = w.log().as_ref().unwrap().stats().durable;
    await_series_directory(&r, &w, durable);
    let w = restart(&r, w, true);
    (r, w, ids)
}

/// The `kvik-deliver` thread stops at its first seal until after the release.
#[test]
fn a_start_over_a_release_made_before_the_delivery_thread_read_the_log_is_seeded() {
    let (r, w, main) = sealed_store("live-directory-late", 0);
    // Opened again, so that the registry file covers the first directory and writing that reads nothing for it.
    let (w, _) = define_many(&r, w, &[SeriesSpec::new("q/s/0", Kind::Text, "")]);
    let late = Gate::new(&r.dir, Point::DeliverRead);
    for k in 0..3 {
        seal_one(&r, &w, main, k);
    }
    late.reached();
    release(&r, &w, main);
    late.release();
    restart(&r, w, true).shutdown().unwrap();
}

/// The start's work fails until the store is to be stopped.
#[test]
fn a_seeded_restart_waits_for_the_directory_of_a_run_whose_start_work_is_not_done() {
    let (r, w, main) = sealed_store("live-directory-start-work", 0);
    let (w, _) = define_many(&r, w, &[SeriesSpec::new("q/s/0", Kind::Text, "")]);
    w.shutdown().unwrap();
    drop(w);
    for _ in 0..1_000 {
        r.fs.fail_nth(FaultOp::ReadDir, "derived", 0, io::ErrorKind::Other);
    }
    let w = Writer::open(&r.config).unwrap();
    for k in 0..3 {
        seal_one(&r, &w, main, k);
    }
    release(&r, &w, main);
    // Clears the faults.
    r.fs.restart();
    restart(&r, w, true).shutdown().unwrap();
}

/// The bad fact of the highest version lies below the directory; a bad and a good one of a lower version above it.
#[test]
fn a_reader_on_a_directory_takes_no_version_that_a_bad_one_below_it_outranks() {
    let (r, w, _) = sealed_store("live-directory-outranked", 0);
    let spec = SeriesSpec::new("q/v/0", Kind::Text, "").versioned(ChangedAtKind::Version);
    let (w, ids) = define_many(&r, w, &[spec]);
    let start = r.clock.wall().0;
    let put = |h: i64, value: Option<&str>, quality, version| {
        let value = value.map_or(Value::Absent, |v| Value::Text(v.into()));
        let mut x = Reading::new(ids[0], Timestamp(start + h * HOUR), value).with_quality(quality);
        x.changed_at = Some(version);
        ticking(&r, || {
            wait(w.emit(&[x], Intent::Normal, true).unwrap());
        });
    };
    put(-5, Some("IN FORCE"), Quality::Good, 3);
    put(8, Some("WRONG"), Quality::Bad, 2);
    let durable_at = w.log().as_ref().unwrap().stats().durable;
    await_series_directory(&r, &w, durable_at);
    put(8, None, Quality::Good, 0);
    put(8, Some("OUTRANKED"), Quality::Good, 0);
    for seeded in [true, false] {
        if !seeded {
            void(&r);
        }
        let reader = open_reader(&r);
        reader.refresh().unwrap();
        let d = durable(&reader);
        assert_eq!(d.seeded(), seeded);
        let v = d.snapshot().unwrap();
        let live = crate::durable::read::latest::live(&d, &v, ids[0], start + 9 * HOUR);
        assert_eq!(
            value(&live),
            note(start - 5 * HOUR, "IN FORCE"),
            "seeded {seeded}"
        );
    }
    w.shutdown().unwrap();
}

#[test]
fn the_directory_of_an_unseeded_start_over_a_released_prefix_never_hides_a_released_fact() {
    for (n, older) in [(1, false), (1, true), (100, false), (100, true)] {
        let what = format!("n {n}, older {older}");
        let (r, w, ids) = on_its_directory(&format!("live-directory-{n}-{older}"), n, older);
        let want: Vec<_> = (0..n as i64)
            .map(|k| note(k, &format!("QUIET-{k}")))
            .collect();
        let got = |a: Answers| a.iter().map(value).collect::<Vec<_>>();
        let new = open_reader(&r);
        for _ in 0..2 {
            assert_eq!(got(own(&w, &ids)), want, "{what}, own");
            assert_eq!(got(answers(&new, &ids)), want, "{what}, new");
        }
        assert!(durable(&new).seeded(), "{what}");
        w.shutdown().unwrap();
    }
}

#[test]
fn a_resend_after_a_seeded_start_on_that_directory_is_a_duplicate() {
    let (_, w, ids) = on_its_directory("live-directory-resend", 3, false);
    for (t, id) in ids.iter().enumerate() {
        let text = Value::Text(format!("QUIET-{t}"));
        let resent = Reading::new(*id, Timestamp(t as i64), text);
        let Emitted::Ready(ack) = w.emit(&[resent], Intent::Normal, true).unwrap() else {
            panic!("series {t} recorded again");
        };
        assert_eq!(ack.recorded(), 0);
    }
    w.shutdown().unwrap();
}

#[test]
fn a_series_with_released_facts_alone_has_their_last_arrival_at_the_next_seeded_start() {
    let (r, w, ids) = on_its_directory("live-directory-arrival", 2, false);
    let hub = w.hub().unwrap();
    let arrival = |id: SeriesId| hub.run(move |d, _| d.arrival_taken(id.0));
    for id in &ids {
        let last = history(&r, *id).last().unwrap().received_at;
        assert_eq!(arrival(*id), Some(last.0));
    }
    assert!(arrival(kept(&ids)).is_some_and(|t| t > 0));
    w.shutdown().unwrap();
}

/// Damages one byte of `f` that only a read of its series index meets; whether it has one, as a file without facts has
/// none.
fn damage_index(r: &Rig, store_id: [u8; 16], f: &FileDescription) -> bool {
    let path = final_path(&r.dir, f.generation, f.file_id);
    let id = Identity {
        store_id,
        generation: f.generation,
        file_id: f.file_id,
    };
    let mut bytes = r.fs.read(&path).unwrap();
    let at = (0..bytes.len()).rev().find(|&at| {
        bytes[at] ^= 1;
        let index_alone = CompactedFile::open(&bytes[..], &id, None)
            .is_ok_and(|cf| cf.entries().is_ok() && cf.batches().is_ok() && cf.index().is_err());
        bytes[at] ^= 1;
        index_alone
    });
    if let Some(at) = at {
        r.fs.poke(&path, at, &[bytes[at] ^ 1]);
    }
    at.is_some()
}

#[test]
fn a_damaged_file_below_the_kept_log_leaves_the_run_without_a_series_directory() {
    let (r, w, main, ids) = quiet_store("live-directory-damaged", 2);
    release(&r, &w, main);
    let files = live_compacted(&w);
    let damaged = files.iter().filter(|f| damage_index(&r, w.store_id, f));
    assert!(damaged.count() > 0);
    let w = restart(&r, w, false);
    assert!(w.made.fold.broken());
    ticking(&r, || emit(&w, main, 1_001, "RUN"));
    for got in answers(&open_reader(&r), &ids) {
        assert!(matches!(got, Err(QueryError::Corrupt { .. })), "{got:?}");
    }
    w.shutdown().unwrap();
    let w = Writer::open(&r.config).unwrap();
    assert!(!w.stats().ingest.start_seeded);
    w.shutdown().unwrap();
}
