//! What a run knows of a lost file's rows once the file is back, when it was opened while the file was lost and
//! without a series directory (Q-13257).

use super::*;
use crate::durable::live;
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
    source: Arc<Fake>,
    w: Arc<Writer>,
    main: SeriesId,
    quiet: SeriesId,
}

fn opened_while_lost(name: &str, before: Option<i64>) -> Running {
    let (r, f, plain) = copy_of(quiet_store(name), true);
    let source = Fake::new(plain);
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

/// Q-13257: the listing tells the running duplicate check nothing. The second fact stays for good, and outranks its
/// equal.
#[test]
fn a_run_opened_while_a_file_was_lost_takes_its_key_again_until_the_next_open() {
    for resent in [true, false] {
        let l = opened_while_lost(&format!("back-running-{resent}"), None);
        l.swap();
        if resent {
            assert_eq!(put(&l.w, l.quiet, 5, "QUIET"), 1, "taken again");
            // Below the series' newest fact in the kept log, and within the window.
            assert_eq!(put(&l.w, l.main, 0, "SEG-0"), 1, "taken again");
            assert_eq!(l.slow_path(), 0, "neither key was looked up");
            assert_eq!(put(&l.w, l.quiet, 5, "QUIET"), 0, "only once");
        }
        l.w.shutdown().unwrap();
        let w = open_with(&l.r, &l.source);
        assert!(!w.stats().ingest.start_seeded, "Q-12881");
        assert_eq!(put(&w, l.quiet, 5, "QUIET"), 0, "resent: {resent}");
        assert_eq!(put(&w, l.main, 0, "SEG-0"), 0, "resent: {resent}");
        let reader = open_reader(&l.r);
        let kept = if resent { 2 } else { 1 };
        let quiet = |view| rows(&reader, l.quiet, view);
        assert_eq!(quiet(View::History), vec![row(5, "QUIET"); kept]);
        assert_eq!(quiet(View::Current), [row(5, "QUIET")]);
        w.shutdown().unwrap();
    }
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
