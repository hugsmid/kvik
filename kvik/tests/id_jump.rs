//! A store whose segment ids jump by 2^32 answers as one without the jump (Q-13159).

mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use common::durable::{World, gauge, history, num};
use common::{at, block_on};
use kvik::{Aggregate, Fact, Reader, SeriesId, Span, Store, Window};
use kvik_log::fs::{Fs, OpenMode};
use kvik_log::name::SegmentName;
use kvik_log::store::LOG_DIR;

const JUMP: u64 = 1 << 32;

fn names(w: &World) -> Vec<SegmentName> {
    let of = |p: &Path| SegmentName::parse(p.file_name()?.to_str()?);
    let mut v: Vec<_> = w.segments().iter().filter_map(|(p, _)| of(p)).collect();
    v.sort_by_key(|n| n.file_id);
    v
}

fn open(w: &World) -> Store {
    let mut config = w.config();
    config.log.seal_interval = Duration::from_millis(50);
    block_on(Store::open(config)).unwrap()
}

/// Facts of `id` from `from` seconds on, one every ten, over three segments sealed meanwhile.
fn fill(w: &World, s: &Store, id: SeriesId, from: i64) {
    for part in 0..3 {
        for k in 0..20 {
            let t = from + (part * 20 + k) * 10;
            block_on(s.emit(&[num(id, t, (t % 170) as f64)])).unwrap();
        }
        let held = names(w).iter().filter(|n| n.sealed).count();
        let deadline = Instant::now() + Duration::from_secs(60);
        while names(w).iter().filter(|n| n.sealed).count() == held {
            assert!(Instant::now() < deadline, "nothing sealed");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// A shut store of two stretches of facts, its ids `jump` apart between them.
fn store(name: &str, jump: Option<u64>) -> (World, SeriesId) {
    let w = World::new(name);
    let s = open(&w);
    let id = block_on(s.define_series(gauge("a/b/power"))).unwrap();
    fill(&w, &s, id, -1_200);
    block_on(s.shutdown()).unwrap();
    drop(s);
    if let Some(jump) = jump {
        // What a creation cut short leaves: the next start removes it, and its id is spent.
        let last = *names(&w).last().unwrap();
        let burnt = SegmentName {
            file_id: last.file_id + jump,
            sealed: false,
            ..last
        };
        let p = Path::new(&w.dir).join(LOG_DIR).join(burnt.to_string());
        w.fs.open(&p, OpenMode::CreateNew).unwrap();
    }
    let s = open(&w);
    fill(&w, &s, id, -600);
    block_on(s.shutdown()).unwrap();
    (w, id)
}

fn answers(r: &Reader, id: SeriesId) -> Vec<String> {
    let windows = [
        Window::rolling(Duration::from_secs(300)),
        Window::rolling(Duration::from_secs(3_600)),
        Window::between(Span::from_secs(-1_100), Span::from_secs(-650)),
        Window::absolute(at(-700)..at(-500)),
    ];
    let mut out = Vec::new();
    for w in windows {
        for a in [Aggregate::Avg, Aggregate::Max, Aggregate::Count] {
            let got = r.window(id, w.clone(), a).unwrap();
            out.push(format!("{:?} {:?}", got.value, got.coverage));
        }
    }
    let fact = |f: &Fact| format!("{:?} {:?}", f.t, f.number());
    out.extend(history(r, id).iter().map(fact));
    out
}

#[test]
fn windows_and_facts_over_an_id_jump_are_those_of_a_store_without_it() {
    let (plain, id) = store("id-jump-plain", None);
    let (far, far_id) = store("id-jump-far", Some(JUMP));
    let ids = names(&far);
    assert!(
        ids.windows(2)
            .any(|n| n[1].file_id > n[0].file_id + JUMP - 1),
        "{ids:?}"
    );
    let want = answers(&plain.reader(), id);
    assert!(want.len() > 120, "{}", want.len());
    let mut best = Duration::MAX;
    for _ in 0..5 {
        let from = Instant::now();
        let r = far.reader();
        r.window(
            far_id,
            Window::rolling(Duration::from_secs(3_600)),
            Aggregate::Avg,
        )
        .unwrap();
        best = best.min(from.elapsed());
        assert_eq!(answers(&r, far_id), want);
    }
    assert!(best < Duration::from_millis(100), "{best:?}");
}
