//! A segment of the log zeroed or gone, with and without compacted files that hold its facts: what history, the losses
//! and a consumer that was below it get (`docs/spec.md` §4 Resync, Overflow, §8 Corrupt block; Q-13016, Q-13018).

mod common;

use std::path::PathBuf;
use std::time::Duration;

use common::block_on;
use common::durable::note;
use common::world::World;
use kvik::env::Fs;
use kvik::{
    Consumer, DeliveryKind, Funnel, Kind, LossKind, Position, ResyncCause, Select, SeriesId,
    SeriesSpec, Start, Store, Value, View,
};

#[derive(Clone, Copy, Debug)]
enum Harm {
    Zero,
    Gone,
}

fn sealed_with(w: &World, text: &[u8]) -> PathBuf {
    for _ in 0..4_000 {
        let held = w.fs.paths().into_iter().find(|p| {
            p.extension().is_some_and(|e| e == "kvl")
                && w.fs
                    .read(p)
                    .is_some_and(|b| b.windows(text.len()).any(|x| x == text))
        });
        if let Some(p) = held {
            return p;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("not sealed");
}

fn open(w: &World, compact: bool, scrub: bool) -> Store {
    let mut c = w.config();
    c.log.seal_interval = Duration::from_millis(20);
    c.compaction.enabled = compact;
    if !scrub {
        c.scrub.period = None;
    }
    block_on(Store::open(c)).unwrap()
}

/// The texts of history, or `None` when it cannot be read.
fn history(s: &Store, id: SeriesId) -> Option<Vec<String>> {
    let span = kvik::Timestamp(0)..kvik::Timestamp(i64::MAX / 2);
    let facts = s.reader().facts(id, span, View::History).ok()?;
    facts
        .map(|f| Some(text(&f.ok()?.value)))
        .collect::<Option<Vec<_>>>()
}

fn text(v: &Value) -> String {
    match v {
        Value::Text(t) => t.to_string(),
        v => panic!("{v:?}"),
    }
}

#[derive(Debug, PartialEq)]
enum Got {
    Fact(String),
    Resync(ResyncCause, Option<Position>),
}

fn drain(c: &mut Consumer, got: &mut Vec<Got>) {
    while let Some(d) = c.try_next().unwrap() {
        got.push(match &d.kind {
            DeliveryKind::Fact(f) => Got::Fact(text(&f.value)),
            DeliveryKind::Resync(r) => Got::Resync(r.cause, r.forget_above),
            k => panic!("{k:?}"),
        });
        block_on(c.confirm(d.id)).unwrap();
    }
}

fn until(w: &World, what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..4_000 {
        if f() {
            return;
        }
        w.clock.advance(Duration::from_millis(200));
        std::thread::sleep(Duration::from_millis(3));
    }
    panic!("{what}");
}

/// Four facts in a segment each, a consumer that confirmed the first; the second one's segment is harmed while the
/// store is shut.
fn row(name: &str, compact: bool, harm: Harm, scrub: bool) {
    let w = World::new(&format!("{name}-{scrub}"));
    let s = open(&w, compact, scrub);
    let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    block_on(c.route(Funnel::facts(Select::All))).unwrap();
    block_on(s.emit(&[note(id, 0, "SEG-ONE")])).unwrap();
    drain(&mut c, &mut Vec::new());
    sealed_with(&w, b"SEG-ONE");
    let mut at = Vec::new();
    let mut paths = Vec::new();
    for (i, t) in ["SEG-TWO", "SEG-THREE", "SEG-FOUR"].iter().enumerate() {
        let e = block_on(s.emit(&[note(id, 1 + i as i64, t)])).unwrap();
        at.push(e.first().unwrap());
        paths.push(sealed_with(&w, t.as_bytes()));
    }
    drop(c);
    until(&w, "compacted", || {
        !compact || s.stats().maintenance.rows_compacted >= 4
    });
    block_on(s.shutdown()).unwrap();
    drop(s);
    let two = &paths[0];
    match harm {
        Harm::Zero => {
            let len = w.fs.read(two).unwrap().len();
            let h = kvik_log::header::HEADER_LEN;
            w.fs.poke(two, h, &vec![0u8; len - h]);
        }
        Harm::Gone => Fs::remove_file(&*w.fs, two).unwrap(),
    }

    let s = open(&w, compact, scrub);
    let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    let mut got = Vec::new();
    block_on(s.emit(&[note(id, 9, "LIVE-NEW")])).unwrap();
    let live = Got::Fact("LIVE-NEW".into());
    // The resync is at the head, so the live fact may lie below it.
    let behind = Got::Resync(ResyncCause::CursorBehindLog, None);
    until(&w, "the consumer passes the hole", || {
        drain(&mut c, &mut got);
        got.contains(&live) || got.first() == Some(&behind)
    });
    let lost = || {
        let l = s.losses().into_iter();
        l.filter(|l| l.kind == LossKind::DataLost)
            .collect::<Vec<_>>()
    };
    let all = ["SEG-ONE", "SEG-TWO", "SEG-THREE", "SEG-FOUR", "LIVE-NEW"];
    if compact {
        until(&w, "history", || history(&s, id).is_some());
        assert_eq!(history(&s, id).unwrap(), all);
        assert_eq!(lost(), []);
        assert_eq!(got[0], behind);
        assert!(
            got[1..].iter().all(|g| matches!(g, Got::Fact(_))),
            "{got:?}"
        );
    } else {
        until(&w, "history", || history(&s, id).is_some());
        assert_eq!(history(&s, id).unwrap(), [&all[..1], &all[2..]].concat());
        let l = lost();
        assert_eq!(l.len(), 1, "{l:?}");
        assert!(l[0].recorded);
        assert!(l[0].first.unwrap() <= at[0] && at[0] <= l[0].last.unwrap());
        assert!(l[0].last.unwrap() < at[1]);
        let before = Position {
            sequence: l[0].first.unwrap().sequence - 1,
            ..l[0].first.unwrap()
        };
        let fact = |t: &str| Got::Fact(t.into());
        let mut want = vec![Got::Resync(ResyncCause::ResetPoint, Some(before))];
        want.extend([fact("SEG-THREE"), fact("SEG-FOUR")]);
        assert_eq!(got[..3], want);
        assert!(
            !got.contains(&Got::Fact("SEG-TWO".into())) && got.contains(&live),
            "{got:?}"
        );
    }
    // Whatever came before it, facts are live from now on.
    block_on(s.emit(&[note(id, 10, "LIVE-LATER")])).unwrap();
    let from = got.len();
    until(&w, "live facts", || {
        drain(&mut c, &mut got);
        got.last() == Some(&Got::Fact("LIVE-LATER".into()))
    });
    assert!(
        got[from..].iter().all(|g| matches!(g, Got::Fact(_))),
        "{got:?}"
    );
    drop(c);
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_zeroed_segment_nothing_serves_is_a_recorded_loss_and_a_reset_point() {
    row("zero-off", false, Harm::Zero, true);
    row("zero-off", false, Harm::Zero, false);
}

#[test]
fn a_zeroed_segment_the_compacted_files_serve_is_no_loss_and_one_resync() {
    row("zero-on", true, Harm::Zero, true);
    row("zero-on", true, Harm::Zero, false);
}

#[test]
fn a_gone_segment_nothing_serves_is_a_recorded_loss_and_a_reset_point() {
    row("gone-off", false, Harm::Gone, true);
    row("gone-off", false, Harm::Gone, false);
}

#[test]
fn a_gone_segment_the_compacted_files_serve_is_no_loss_and_one_resync() {
    row("gone-on", true, Harm::Gone, true);
    row("gone-on", true, Harm::Gone, false);
}
