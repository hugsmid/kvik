//! What a run knows of a lost file's rows once the file is back, when it was opened while the file was lost and
//! without a series directory (Q-13257).

use std::sync::atomic::AtomicBool;

use kvik_log::fs::FaultOp;

use super::super::start::link_and_replace;
use super::*;
use crate::durable::live;
use crate::durable::pause::{Hooked, Point};
use crate::error::EmitError;
use crate::read::Live;

/// Past the window of facts kept in memory for the duplicate check.
const FAR: i64 = 3_600_000_000_000;

fn quiet(w: &Writer) -> SeriesId {
    w.define(&SeriesSpec::new("a/b/quiet", Kind::Text, ""))
        .unwrap()
}

/// A [`released_store`] with a second series, whose one fact is only in the compacted file.
fn quiet_store(name: &str) -> Rig {
    let (r, w, id) = sealed_store(name, 0);
    emit(&w, quiet(&w), 5, "QUIET");
    for k in 0..3u64 {
        emit(&w, id, 10 * k as i64, &format!("SEG-{k}"));
        r.clock.advance(SEAL + Duration::from_secs(1));
        emit(&w, id, 10 * k as i64 + 1, &format!("NEXT-{k}"));
        until("a segment sealed", || {
            r.clock.advance(Duration::from_millis(100));
            w.log().as_ref().unwrap().stats().sealed_segments > k
        });
    }
    let gone = compact_and_release(&r, &w, 2, true);
    emit(&w, id, 1_000, "ABOVE");
    w.shutdown().unwrap();
    drop(w);
    unlink(&r, &gone);
    r
}

/// The facts one call of one reading records.
fn put(w: &Arc<Writer>, id: SeriesId, t: i64, text: &str) -> usize {
    let r = Reading::new(id, Timestamp(t), Value::Text(text.into()));
    let ack = match w.emit(&[r], Intent::Normal, true).unwrap() {
        Emitted::Ready(a) => a,
        Emitted::Queued(mut q) => {
            let mut cx = Context::from_waker(Waker::noop());
            loop {
                if let Poll::Ready(x) = q.poll(&mut cx) {
                    break q.finish(x).unwrap();
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    };
    ack.recorded()
}

/// Opens the store without a series directory.
fn unseeded(r: &Rig, source: &Arc<Fake>) -> Arc<Writer> {
    kvik_log::directory::void_series(&r.fs, &r.dir).unwrap();
    let w = open_with(r, source);
    assert!(!w.stats().ingest.start_seeded);
    w
}

/// A run opened while the compacted file of a [`quiet_store`] was lost, with `before` emitted by the run before it.
struct Running {
    r: Rig,
    f: FileDescription,
    plain: Vec<u8>,
    source: Arc<Fake>,
    w: Arc<Writer>,
    main: SeriesId,
    quiet: SeriesId,
}

fn opened_while_lost(name: &str, before: Option<i64>) -> Running {
    let (r, f, plain) = copy_of(quiet_store(name), true);
    let source = Fake::new(plain.clone());
    source.set(Answer::Unreachable);
    let w = open_with(&r, &source);
    if let Some(t) = before {
        emit(&w, define(&w), t, "BEFORE");
    }
    give_up(&r, &w, &f);
    w.shutdown().unwrap();
    drop(w);
    let w = unseeded(&r, &source);
    assert!(records(&r).is_lost_file(f.file_ref()));
    let (main, quiet) = (define(&w), quiet(&w));
    Running {
        r,
        f,
        plain,
        source,
        w,
        main,
        quiet,
    }
}

impl Running {
    fn swap(&self) {
        self.source.set(Answer::Copy);
        assert!(matches!(swap(&self.w), CopyStep::Swapped { .. }));
        assert!(!records(&self.r).is_lost_file(self.f.file_ref()));
    }

    fn slow_path(&self) -> u64 {
        self.w.stats().ingest.slow_path
    }
}

/// `(t, text)` of the series' facts in `view`.
fn rows(reader: &Reader, id: SeriesId, view: View) -> Vec<(i64, String)> {
    let all = TimeRange {
        from: Timestamp(i64::MIN),
        to: Timestamp(i64::MAX),
    };
    let row = |f: crate::types::Fact| (f.t.0, text(&f.value));
    let facts = reader.facts(id, all, view).unwrap();
    facts.map(|f| row(f.unwrap())).collect()
}

fn text(v: &Value) -> String {
    match v {
        Value::Text(t) => t.to_string(),
        v => panic!("{v:?}"),
    }
}

fn newest(l: Live) -> Option<(i64, String)> {
    match l {
        Live::Value(v) => Some((v.fact.t.0, text(&v.fact.value))),
        Live::None => None,
        Live::Unknown => panic!("no restore runs"),
    }
}

fn row(t: i64, text: &str) -> (i64, String) {
    (t, text.into())
}

fn texts(r: &Rig, id: SeriesId, view: View) -> Vec<(i64, String)> {
    rows(&open_reader(r), id, view)
}

/// Q-13257.
#[test]
fn a_run_opened_while_a_file_was_lost_drops_a_resend_once_the_file_is_listed() {
    let l = opened_while_lost("back-running-resend", None);
    l.swap();
    // The second below the series' newest fact in the kept log, and within the window.
    assert_eq!(put(&l.w, l.quiet, 5, "QUIET"), 0);
    assert_eq!(put(&l.w, l.main, 0, "SEG-0"), 0);
    assert_eq!(l.slow_path(), 2, "both were looked up");
    l.w.shutdown().unwrap();
    let w = open_with(&l.r, &l.source);
    assert!(!w.stats().ingest.start_seeded, "Q-12881");
    assert_eq!(put(&w, l.quiet, 5, "QUIET"), 0);
    assert_eq!(put(&w, l.main, 0, "SEG-0"), 0);
    assert_eq!(texts(&l.r, l.quiet, View::History), [row(5, "QUIET")]);
    w.shutdown().unwrap();
}

/// Q-13611: the later of the two equal facts is the current one.
#[test]
fn a_fact_resent_while_its_file_was_lost_stays_recorded_twice() {
    let l = opened_while_lost("back-running-twice", None);
    assert_eq!(put(&l.w, l.quiet, 5, "QUIET"), 1);
    l.swap();
    assert_eq!(put(&l.w, l.quiet, 5, "QUIET"), 0, "only once");
    l.w.shutdown().unwrap();
    let twice = [row(5, "QUIET"), row(5, "QUIET")];
    assert_eq!(texts(&l.r, l.quiet, View::History), twice);
    assert_eq!(texts(&l.r, l.quiet, View::Current), [row(5, "QUIET")]);
}

/// The swap stopped before its records, so the start lists the file, after it read what the kept log holds.
#[test]
fn a_start_that_lists_the_file_again_drops_a_resend_too() {
    let l = opened_while_lost("back-running-start", None);
    let epoch = quarantine_epoch(&l.w, &l.f).unwrap();
    l.w.shutdown().unwrap();
    link_and_replace(&l.r, &l.f, epoch, Some(&l.plain));
    let w = unseeded(&l.r, &l.source);
    assert!(!records(&l.r).is_lost_file(l.f.file_ref()));
    assert_eq!(put(&w, l.quiet, 5, "QUIET"), 0);
    assert_eq!(put(&w, l.main, 0, "SEG-0"), 0);
    assert_eq!(w.stats().ingest.slow_path, 2);
    w.shutdown().unwrap();
}

/// Swaps the copy in and runs `f` once, on the listing thread, at `point`.
fn swap_with(l: &Running, point: Point, f: impl Fn(&Arc<Writer>) + Send + Sync + 'static) {
    let w = Arc::downgrade(&l.w);
    let ran = Arc::new(AtomicBool::new(false));
    let once = ran.clone();
    let hooked = Hooked::new(&l.r.dir, point, move || {
        if !once.swap(true, AtomicOrdering::SeqCst) {
            f(&w.upgrade().unwrap());
        }
    });
    l.swap();
    drop(hooked);
    assert!(ran.load(AtomicOrdering::SeqCst));
}

/// The key has two facts in the log when it is looked up without the file, so the decisions keep its history.
#[test]
fn a_key_decided_slowly_while_the_file_is_listed_is_a_duplicate_afterwards() {
    let l = opened_while_lost("back-running-slow", None);
    assert_eq!(put(&l.w, l.quiet, 5, "OTHER"), 1);
    let (quiet, looked) = (l.quiet, l.slow_path());
    swap_with(&l, Point::Relisting, move |w| {
        assert_eq!(put(w, quiet, 5, "ANOTHER"), 1);
        assert_eq!(w.stats().ingest.slow_path, looked + 1);
    });
    for text in ["QUIET", "OTHER", "ANOTHER"] {
        assert_eq!(put(&l.w, l.quiet, 5, text), 0, "{text}");
    }
    l.w.shutdown().unwrap();
}

#[test]
fn a_resend_right_after_the_record_that_lists_the_file_is_a_duplicate() {
    let l = opened_while_lost("back-running-record", None);
    let quiet = l.quiet;
    swap_with(&l, Point::Relisted, move |w| {
        assert_eq!(put(w, quiet, 5, "QUIET"), 0);
    });
    l.w.shutdown().unwrap();
}

/// The first decision caches the key without the file, after the claim was made (Q-13257).
#[test]
fn a_resend_after_a_slow_decision_is_a_duplicate_from_the_record_on() {
    let l = opened_while_lost("back-running-window", None);
    assert_eq!(put(&l.w, l.quiet, 5, "OTHER"), 1);
    let (quiet, w) = (l.quiet, Arc::downgrade(&l.w));
    let decided = Hooked::new(&l.r.dir, Point::Relisting, move || {
        assert_eq!(put(&w.upgrade().unwrap(), quiet, 5, "ANOTHER"), 1);
    });
    swap_with(&l, Point::Relisted, move |w| {
        assert_eq!(put(w, quiet, 5, "QUIET"), 0);
    });
    drop(decided);
    let history = ["QUIET", "OTHER", "ANOTHER"].map(|x| row(5, x));
    assert_eq!(texts(&l.r, l.quiet, View::History), history);
    l.w.shutdown().unwrap();
}

/// A read of the copy in place fails once while the start lists the file: it is listed with its series or not at all.
#[test]
fn a_start_that_cannot_read_the_copys_index_leaves_the_file_lost() {
    let mut clean_but_lost = 0;
    for skip in 0..12 {
        let l = opened_while_lost(&format!("back-running-index-{skip}"), None);
        let epoch = quarantine_epoch(&l.w, &l.f).unwrap();
        l.w.shutdown().unwrap();
        link_and_replace(&l.r, &l.f, epoch, Some(&l.plain));
        let name = n_path(&l.r, &l.f);
        let name = name.file_name().unwrap().to_str().unwrap();
        l.r.fs
            .fail_nth(FaultOp::Read, name, skip, std::io::ErrorKind::Other);
        let w = unseeded(&l.r, &l.source);
        if records(&l.r).is_lost_file(l.f.file_ref()) {
            clean_but_lost += 1;
            l.source.set(Answer::Copy);
            assert!(matches!(swap(&w), CopyStep::Swapped { .. }), "skip {skip}");
        }
        assert_eq!(put(&w, l.quiet, 5, "QUIET"), 0, "skip {skip}");
        w.shutdown().unwrap();
    }
    assert!(clean_but_lost > 1, "the hash and the index are both read");
}

/// Stopped before its record, the listing leaves the decisions to memory; a record that fails ends them, as any write
/// failure does.
#[test]
fn a_listing_that_fails_changes_no_decision() {
    let other = std::io::ErrorKind::Other;
    let l = opened_while_lost("back-running-fails", None);
    l.source.set(Answer::Copy);
    assert!(matches!(step(&l.w), CopyStep::Fetched { .. }));
    l.r.fs.fail_nth(FaultOp::Sync, "series.void", 0, other);
    assert!(matches!(step(&l.w), CopyStep::Waiting { .. }));
    assert!(records(&l.r).is_lost_file(l.f.file_ref()));
    assert_eq!(put(&l.w, l.main, 0, "SEG-0"), 1, "as while it is lost");
    assert_eq!(l.slow_path(), 0);

    l.r.clock.advance(COPY_WAIT);
    l.r.fs.fail_nth(FaultOp::Write, MANIFEST, 0, other);
    let s = step(&l.w);
    assert!(matches!(s, CopyStep::Refused { .. }), "{s:?}");
    assert!(records(&l.r).is_lost_file(l.f.file_ref()));
    let resent = Reading::new(l.quiet, Timestamp(5), Value::Text("QUIET".into()));
    let refused = l.w.emit(&[resent], Intent::Normal, true);
    assert!(matches!(refused, Err(EmitError::ReadOnly(_))));
}

#[test]
fn a_fact_newer_than_the_file_still_takes_the_fast_path_after_the_listing() {
    let l = opened_while_lost("back-running-newer", None);
    l.swap();
    assert_eq!(put(&l.w, l.main, 1_000, "ABOVE"), 0, "in the window");
    assert_eq!(put(&l.w, l.main, 1_001, "NEW"), 1);
    assert_eq!(put(&l.w, l.quiet, 6, "NEW"), 1);
    assert_eq!(put(&l.w, l.quiet, 6, "NEW"), 0);
    assert_eq!(l.slow_path(), 0);
    l.w.shutdown().unwrap();
}

/// Such a key is looked up in the files listed at the call.
#[test]
fn a_key_below_the_window_is_a_duplicate_as_soon_as_its_file_is_back() {
    let l = opened_while_lost("back-running-below", Some(FAR));
    assert_eq!(put(&l.w, l.main, 10, "SEG-1"), 1, "resent while lost");
    let looked = l.slow_path();
    l.swap();
    assert_eq!(put(&l.w, l.main, 0, "SEG-0"), 0);
    assert_eq!(l.slow_path(), looked + 1);
    l.w.shutdown().unwrap();
}

#[test]
fn a_run_opened_before_the_loss_drops_a_replay_once_the_file_is_back() {
    for seeded in [true, false] {
        let (r, f, plain) = copy_of(
            quiet_store(&format!("back-running-control-{seeded}")),
            false,
        );
        r.fs.poke(&n_path(&r, &f), 0, &plain);
        let source = Fake::new(plain);
        source.set(Answer::Unreachable);
        let w = if seeded {
            open_with(&r, &source)
        } else {
            unseeded(&r, &source)
        };
        assert_eq!(w.stats().ingest.start_seeded, seeded);
        damage(&r, &f);
        w.latch
            .mark_damaged((f.generation, f.file_id), "a read failed".into());
        give_up(&r, &w, &f);
        source.set(Answer::Copy);
        assert!(matches!(swap(&w), CopyStep::Swapped { .. }));
        assert_eq!(put(&w, quiet(&w), 5, "QUIET"), 0);
        assert_eq!(put(&w, define(&w), 0, "SEG-0"), 0);
        w.shutdown().unwrap();
    }
}

/// Q-13257: while the file is recorded lost the value is missing with its facts; once it is listed again both are served,
/// in a reader opened before, in one opened after, in the store's own and after the next open.
#[test]
fn the_latest_value_of_a_series_only_the_file_holds_is_served_once_the_file_is_listed() {
    let quiet = Some(row(5, "QUIET"));
    let never_lost = {
        let r = quiet_store("back-running-never-lost");
        kvik_log::directory::void_series(&r.fs, &r.dir).unwrap();
        let reader = open_reader(&r);
        newest(reader.live(SeriesId(2)).unwrap())
    };
    assert_eq!(never_lost, quiet);

    let l = opened_while_lost("back-running-latest", None);
    assert_eq!(l.quiet, SeriesId(2));
    let before = open_reader(&l.r);
    let own = || newest(live(&l.w.reader().unwrap(), l.quiet).unwrap());
    let of = |reader: &Reader, id| newest(reader.live(id).unwrap());
    assert_eq!((of(&before, l.quiet), own()), (None, None));
    assert_eq!(rows(&before, l.quiet, View::Current), []);
    l.swap();
    before.refresh().unwrap();
    let after = open_reader(&l.r);
    for (reader, what) in [(&before, "opened before"), (&after, "opened after")] {
        assert_eq!(of(reader, l.quiet), quiet, "{what}");
        let served = rows(reader, l.quiet, View::Current);
        assert_eq!(served, [row(5, "QUIET")], "{what}");
        assert_eq!(of(reader, l.main), Some(row(1_000, "ABOVE")), "{what}");
    }
    assert_eq!(own(), quiet, "the store's own");
    // An older fact in the log is never given as the latest.
    assert_eq!(put(&l.w, l.quiet, 3, "OLDER"), 1);
    for (reader, what) in [(&before, "opened before"), (&after, "opened after")] {
        reader.refresh().unwrap();
        assert_eq!(of(reader, l.quiet), quiet, "{what}, with an older fact");
    }
    assert_eq!(own(), quiet, "the store's own, with an older fact");
    l.w.shutdown().unwrap();
    let w = open_with(&l.r, &l.source);
    assert_eq!(of(&open_reader(&l.r), l.quiet), quiet, "after an open");
    w.shutdown().unwrap();
}
