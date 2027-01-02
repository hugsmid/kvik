//! Sessions of another process at a segment that is gone: one the compacted files serve is passed as a released prefix
//! is, and any other ends the round until its loss is recorded (`docs/spec.md` §4 Overflow; Q-13016, Q-13253).

use std::collections::BTreeMap;
use std::time::Duration;

use super::catches::from0;
use super::tests::{Held, TICK, World, apply, note, tail_is_owed, watched};
use crate::durable::read::chunks::Chunks;
use crate::durable::tests::block_on;
use crate::env::Fs;
use crate::read::{LiveId, LiveOptions};
use crate::series::{Kind, SeriesSpec};
use crate::types::{Position, SeriesId};
use crate::{LiveSession, Store};

/// Records `text` in a segment that seals before the next does.
fn sealed(w: &World, s: &Store, id: SeriesId, secs: i64, text: &str) -> Position {
    let p = note(w, s, id, secs, text);
    until(w, "sealed", || {
        let holds = |b: &[u8]| b.windows(text.len()).any(|x| x == text.as_bytes());
        let mut all = w.segments().into_iter();
        all.any(|(p, b)| p.extension().is_some_and(|e| e == "kvl") && holds(&b))
    });
    p
}

fn remove(w: &World, text: &str) {
    let holds = |b: &[u8]| b.windows(text.len()).any(|x| x == text.as_bytes());
    let path = w.segments().into_iter().find(|(_, b)| holds(b)).unwrap().0;
    w.fs.remove_file(&path).unwrap();
}

fn until(w: &World, what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..4_000 {
        if f() {
            return;
        }
        w.clock.advance(TICK);
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("{what}");
}

fn world(name: &str) -> World {
    let mut w = World::new(name);
    w.log.seal_interval = Duration::from_millis(20);
    w
}

fn lost(s: &Store) -> bool {
    let is = |l: &crate::health::LossReport| l.recorded;
    s.losses().iter().any(is)
}

/// Whether the compacted files hold every position up to `p`.
fn compacted(w: &World, p: Position) -> bool {
    let id = kvik_log::store::read_descriptor(&w.fs, &w.dir).unwrap();
    let c = Chunks::try_read(&w.fs, &w.dir, &id.store_id, u64::MAX);
    c.unwrap().compacted(crate::durable::index::log_pos(p))
}

fn told(spans: &[(Position, Position)], p: Position) -> bool {
    spans.iter().any(|(a, z)| *a <= p && p <= *z)
}

/// Whether the fact at `p` was delivered, or named as passed over.
fn passed(h: &Held, p: Position) -> bool {
    told(&h.lagged, p) || h.tail.iter().any(|f| f.position == p)
}

type Sessions = Vec<(LiveSession, LiveId, BTreeMap<LiveId, Held>)>;

/// One at the shared tail since before the facts, and one that reads them from the log for itself.
fn sessions(w: &World, r: &crate::Reader) -> Sessions {
    let (live, _, t, held) = watched(r, LiveOptions::default());
    let mut from = w.reader().session();
    let f = from.open(from0(), LiveOptions::default()).unwrap();
    vec![(live, t, held), (from, f, BTreeMap::new())]
}

#[test]
fn a_session_waits_at_an_owed_hole_until_its_loss_is_recorded_and_is_told_of_it() {
    let w = world("hole-owed");
    let s = w.open();
    let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    let r = w.reader();
    let mut all = sessions(&w, &r);
    let open = r.snapshot().unwrap().state().durable;
    sealed(&w, &s, id, -9, "HO-ONE");
    let gone = sealed(&w, &s, id, -8, "HO-TWO");
    let above = sealed(&w, &s, id, -7, "HO-THREE");
    remove(&w, "HO-TWO");
    for (session, t, held) in &mut all {
        for _ in 0..3 {
            if let Ok(Some(b)) = session.next(Duration::ZERO) {
                apply(held, &b);
            }
            // The shared tail goes on above the hole and says so; a read of the log waits.
            let silent = |h: &Held| passed(h, above) && !told(&h.lagged, gone);
            assert!(!held.get(t).is_some_and(silent));
            assert!(!lost(&s));
        }
    }
    until(&w, "recorded", || {
        // The writer meets the hole by a read of its own.
        let span = crate::time::Timestamp(0)..w.clock.wall();
        let read = s.reader().facts(id, span, crate::read::View::History);
        read.into_iter().flatten().for_each(drop);
        lost(&s)
    });
    for (session, t, held) in &mut all {
        let mut cut = open;
        until(&w, "past the loss", || {
            if let Ok(Some(b)) = session.next(Duration::ZERO) {
                apply(held, &b);
                cut = b.durable;
            }
            held.get(t)
                .is_some_and(|h| told(&h.gaps, gone) && passed(h, above))
        });
        let h = &held[t];
        tail_is_owed(&w, &s, open, cut, h);
    }
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_session_lags_over_a_served_hole_and_goes_on_live() {
    let w = world("hole-served");
    let mut c = crate::StoreConfig::new(&w.dir, "Etc/UTC")
        .create_if_missing(true)
        .env(w.env.clone())
        .log(w.log.clone());
    c.compaction.enabled = true;
    let s = block_on(Store::open(c)).unwrap();
    let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    let r = w.reader();
    let mut all = sessions(&w, &r);
    let open = r.snapshot().unwrap().state().durable;
    sealed(&w, &s, id, -9, "HS-ONE");
    let gone = sealed(&w, &s, id, -8, "HS-TWO");
    sealed(&w, &s, id, -7, "HS-THREE");
    crate::settle_retry::settle_retrying(|| s.settle());
    assert!(compacted(&w, gone));
    remove(&w, "HS-TWO");
    let live = sealed(&w, &s, id, 0, "HS-LIVE");
    for (session, t, held) in &mut all {
        let mut cut = open;
        until(&w, "live", || {
            match session.next(Duration::ZERO) {
                Ok(b) => b.into_iter().for_each(|b| {
                    apply(held, &b);
                    cut = b.durable;
                }),
                // The segment that is gone was one of the cut's: the call is made again.
                Err(e) => assert!(matches!(e, crate::QueryError::CutExpired), "{e}"),
            }
            cut >= live
        });
        let h = &held[t];
        assert!(told(&h.lagged, gone));
        assert_eq!(h.gaps, []);
        tail_is_owed(&w, &s, open, cut, h);
        let next = note(&w, &s, id, 1, "HS-NEXT");
        until(&w, "the next", || {
            if let Some(b) = session.next(Duration::ZERO).unwrap() {
                apply(held, &b);
            }
            held[t].tail.iter().any(|f| f.position == next)
        });
    }
    assert!(!lost(&s));
    block_on(s.shutdown()).unwrap();
}
