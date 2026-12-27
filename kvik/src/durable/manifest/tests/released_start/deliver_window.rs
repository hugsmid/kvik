//! The deliverer's window at an unseeded start after a release claims the keys the compacted copy holds (Q-11640,
//! Q-11702).

use super::*;
use crate::consume::{DeliveryKind, Funnel, Select, Start};
use crate::durable::completion::Emitted;
use crate::durable::deliver::Deliverer;
use crate::store::Store;

fn acked(e: Emitted) {
    if let Emitted::Queued(mut q) = e {
        let mut cx = Context::from_waker(Waker::noop());
        loop {
            if let Poll::Ready(r) = q.poll(&mut cx) {
                q.finish(r).unwrap();
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

/// Emits and waits, moving the test clock on so that a commit paced by it is made.
fn ticking(r: &Rig, w: &Arc<Writer>, row: Reading) {
    if let Emitted::Queued(mut q) = w.emit(&[row], Intent::Normal, true).unwrap() {
        let mut cx = Context::from_waker(Waker::noop());
        loop {
            if let Poll::Ready(x) = q.poll(&mut cx) {
                q.finish(x).unwrap();
                return;
            }
            r.clock.advance(Duration::from_millis(10));
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

fn block_on<F: std::future::Future>(f: F) -> F::Output {
    let mut f = std::pin::pin!(f);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
    }
}

fn versioned_series(w: &Writer) -> SeriesId {
    w.define(
        &SeriesSpec::new("a/b/v", Kind::Text, "").versioned(crate::series::ChangedAtKind::Version),
    )
    .unwrap()
}

fn fact(v: SeriesId, text: &str, c: u64) -> Reading {
    Reading::new(v, Timestamp(5), Value::Text(text.into())).changed_at(c)
}

/// Key `(v, 5)` holds `HIGH` (`changed_at` 9) in the released segments; with `mid`, `MID` (7) after them in the
/// kept log.
fn split(name: &str, mid: bool) -> (Rig, [u8; 16], SeriesId) {
    super::super::super::super::LOG_ON_ENV_CLOCK.set(true);
    listing::LISTS.set(false);
    let r = rig(name, true);
    let w = Writer::open(&r.config).unwrap();
    let id = define(&w);
    let v = versioned_series(&w);
    acked(w.emit(&[fact(v, "HIGH", 9)], Intent::Normal, true).unwrap());
    seal_three(&r, &w, id);
    let gone = compact_and_release(&r, &w, 2, true);
    if mid {
        acked(w.emit(&[fact(v, "MID", 7)], Intent::Normal, true).unwrap());
    }
    let store_id = w.store_id;
    w.shutdown().unwrap();
    drop(w);
    unlink(&r, &gone);
    (r, store_id, v)
}

fn seal_three(r: &Rig, w: &Arc<Writer>, id: SeriesId) {
    for k in 0..3 {
        emit(w, id, 10 * k as i64, &format!("SEG-{k}"));
        r.clock.advance(SEAL + Duration::from_secs(1));
        emit(w, id, 10 * k as i64 + 1, &format!("NEXT-{k}"));
        until("a segment sealed", || {
            r.clock.advance(Duration::from_millis(100));
            w.log().as_ref().unwrap().stats().sealed_segments > k as u64
        });
    }
}

fn opened(r: &Rig, store_id: [u8; 16]) -> Deliverer {
    let clocks = crate::durable::clock::Clocks::new(r.config.env.clock.clone());
    let fs = &*r.config.env.fs;
    let below = crate::durable::deliver::Below {
        rows: crate::durable::open::released::compacted_entries(fs, &r.dir, store_id)
            .unwrap()
            .0,
        compacted: Some(
            crate::durable::open::released::compacted_latest(
                fs,
                &r.dir,
                store_id,
                Default::default(),
            )
            .unwrap(),
        ),
        arrivals: Default::default(),
    };
    Deliverer::open(
        &r.dir,
        &r.config.env,
        &clocks,
        store_id,
        4_096,
        64,
        usize::MAX,
        Arc::default(),
        None,
        0,
        None,
        below,
    )
    .unwrap()
}

fn current(r: &Rig, store_id: [u8; 16], v: SeriesId) -> Vec<(i64, String)> {
    let d = opened(r, store_id);
    let (found, incomplete) = d.back_all(v.0, i64::MAX);
    assert!(!incomplete);
    found
        .iter()
        .map(|f| (f.row.t, format!("{:?}", f.row.value)))
        .collect()
}

#[test]
fn the_deliverers_current_fact_of_a_key_split_by_the_release_is_the_released_higher_ranked_one() {
    let (r, store_id, v) = split("window-split", true);
    assert_eq!(
        current(&r, store_id, v),
        vec![(5, "Text(\"HIGH\")".to_string())]
    );
}

#[test]
fn the_deliverer_has_a_current_fact_of_a_series_only_the_compacted_copy_holds() {
    let (r, store_id, v) = split("window-only-compacted", false);
    assert_eq!(
        current(&r, store_id, v),
        vec![(5, "Text(\"HIGH\")".to_string())]
    );
}

/// Routes a consumer over the series `a/b/only` by `select`, releases the segments holding its one fact, and
/// returns that series' live state in the consumer's resume resync after an unseeded start.
fn resumed_live(name: &str, select: impl Fn(SeriesId, SeriesId) -> Select) -> String {
    super::super::super::super::LOG_ON_ENV_CLOCK.set(true);
    listing::LISTS.set(false);
    let r = rig(name, true);
    let s = block_on(Store::open(r.config.clone())).unwrap();
    let w = s.writer().unwrap().clone();
    let id = define(&w);
    let v = w
        .define(&SeriesSpec::new("a/b/only", Kind::Text, ""))
        .unwrap();
    let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    while c.try_next().unwrap().is_some() {}
    block_on(c.route(Funnel::facts(select(id, v)))).unwrap();
    ticking(
        &r,
        &w,
        Reading::new(v, Timestamp(5), Value::Text("HIGH".into())),
    );
    let drain = |c: &mut crate::store::Consumer| {
        while let Some(d) = c.try_next().unwrap() {
            block_on(c.confirm(d.id)).unwrap();
        }
    };
    drain(&mut c);
    drop(c);
    super::resync::seal_more(&r, &w, id, 3);
    let gone = compact_and_release(&r, &w, 2, true);
    ticking(
        &r,
        &w,
        Reading::new(id, Timestamp(1_000), Value::Text("ABOVE".into())),
    );
    let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    drain(&mut c);
    drop(c);
    block_on(s.shutdown()).unwrap();
    drop((w, s));
    unlink(&r, &gone);
    kvik_log::directory::void_series(&*r.config.env.fs, &r.dir).unwrap();
    let s = block_on(Store::open(r.config.clone())).unwrap();
    assert!(!s.writer().unwrap().stats().ingest.start_seeded, "seeded");
    let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    let mut live = None;
    let mut kinds = Vec::new();
    while let Some(d) = c.try_next().unwrap() {
        kinds.push(format!("{:?}", d.kind));
        if let DeliveryKind::Resync(rp) = &d.kind {
            live = live.or_else(|| {
                rp.funnels
                    .iter()
                    .find(|f| f.series == v)
                    .map(|f| format!("{:?}", f.live))
            });
        }
        block_on(c.confirm(d.id)).unwrap();
    }
    block_on(s.shutdown()).unwrap();
    live.unwrap_or_else(|| panic!("no state of the series in {kinds:?}"))
}

#[test]
fn an_unseeded_resume_after_a_release_carries_the_live_state_of_a_series_only_the_compacted_copy_holds()
 {
    let live = resumed_live("window-resume", |id, v| Select::Ids(vec![id, v]));
    assert!(live.contains("HIGH"), "{live}");
}

#[test]
fn an_unseeded_resume_after_a_release_resolves_a_pattern_over_a_series_only_the_compacted_copy_defines()
 {
    let live = resumed_live("window-pattern", |_, _| Select::Names("a/b/only".into()));
    assert!(live.contains("HIGH"), "{live}");
}

#[test]
fn a_kept_log_fact_outranked_by_a_released_one_is_not_an_arrival_at_an_unseeded_start() {
    let (r, store_id, v) = split("window-load-outranked", true);
    assert_eq!(opened(&r, store_id).arrival_taken(v.0), None);
}

#[test]
fn with_no_kept_log_fact_there_is_no_arrival_at_an_unseeded_start() {
    let (r, store_id, v) = split("window-load-control", false);
    assert_eq!(opened(&r, store_id).arrival_taken(v.0), None);
}

/// Q-11641: an observed gauge (staleness 10 s, lateness a day) whose one fact at `reference` lies in the released
/// segments; after an unseeded start, whether a fact `behind` that reference is flagged late.
fn late_behind_released_reference(name: &str, behind: Duration) -> bool {
    super::super::super::super::LOG_ON_ENV_CLOCK.set(true);
    listing::LISTS.set(false);
    let r = rig(name, true);
    r.clock.set_synchronised(true);
    let spec = SeriesSpec::new(
        "a/b/power",
        Kind::Gauge {
            value: crate::series::ValueType::F64,
        },
        "W",
    )
    .staleness(Duration::from_secs(10))
    .lateness_bound(Duration::from_secs(86_400));
    let w = Writer::open(&r.config).unwrap();
    let id = define(&w);
    let g = w.define(&spec).unwrap();
    let reference = r.clock.wall();
    ticking(&r, &w, Reading::new(g, reference, Value::F64(1.0)));
    seal_three(&r, &w, id);
    let gone = compact_and_release(&r, &w, 2, true);
    w.shutdown().unwrap();
    drop(w);
    unlink(&r, &gone);
    kvik_log::directory::void_series(&*r.config.env.fs, &r.dir).unwrap();
    let w = Writer::open(&r.config).unwrap();
    assert!(!w.stats().ingest.start_seeded, "seeded");
    let g = w.define(&spec).unwrap();
    let t = Timestamp(reference.0 - i64::try_from(behind.as_nanos()).unwrap());
    let late = |w: &Writer| w.series_stats(g).unwrap().late;
    let before = late(&w);
    let ack = match w
        .emit(&[Reading::new(g, t, Value::F64(2.0))], Intent::Normal, true)
        .unwrap()
    {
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
    assert!(
        matches!(ack.outcomes[..], [crate::types::Outcome::Recorded { .. }]),
        "{:?}",
        ack.outcomes
    );
    let after = late(&w);
    w.shutdown().unwrap();
    after > before
}

#[test]
fn after_a_release_a_fact_more_than_twice_the_staleness_behind_the_released_reference_is_late() {
    assert!(late_behind_released_reference(
        "window-late-far",
        Duration::from_secs(60)
    ));
}

#[test]
fn after_a_release_a_fact_within_twice_the_staleness_of_the_released_reference_is_not_late() {
    assert!(!late_behind_released_reference(
        "window-late-near",
        Duration::from_secs(5)
    ));
}
