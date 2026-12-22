//! Q-12517: a catch-up from before a restore into the generation it started is bounded as one within a generation, and
//! hands out what an unbounded one does.

use std::sync::Arc;
use std::time::Duration;

use kvik_backup::fake::MemSink;

use super::*;
use crate::consume::{DeliveryFlags, ResyncCause};
use crate::durable::restore::open_tests::{Rig, gauge, shut};

const SRC: &str = "source";
const DST: &str = "restored";
const AGAIN: &str = "restored-again";
const CAP: usize = 64;
const QUEUE: usize = 16;
/// Facts of each series before the restore, and after it.
const OLD: i64 = 1_500;

/// What was handed out, comparable between runs.
type Handed = (String, crate::types::Position, DeliveryFlags);

struct Run {
    handed: Vec<Handed>,
    facts: Vec<(u32, u64, SeriesId, i64)>,
    causes: Vec<ResyncCause>,
    peak: usize,
    /// The first position past the bound in the new generation, and the generation.
    from: LogPos,
}

fn emit_both(s: &Store, ids: [SeriesId; 2], from: i64, to: i64) {
    for chunk in (from..to).collect::<Vec<_>>().chunks(100) {
        let rs: Vec<Reading> = chunk
            .iter()
            .flat_map(|&k| ids.map(|id| Reading::new(id, Timestamp(T0 + k * S), Value::F64(0.0))))
            .collect();
        block_on(s.emit(&rs)).unwrap();
    }
}

/// A consumer routed to `a`, and to `b` from the middle of the old generation, catches up from the log's start into the
/// generation a restore started with `new` facts of each series, past a reset point after the old generation's last
/// batch and one in the new. It is taken again after `retake` deliveries. With `unlogged`,
/// the route to `b` is known past the old generation's last batch, in no kept segment. With `twice`, the store is
/// restored again before any fact, so the generation between holds none.
fn catch_up(records: usize, new: i64, retake: usize, unlogged: bool, twice: bool) -> Run {
    let r = Rig::new();
    let open = |dir: &str| {
        let mut c = r.config(dir);
        c.log.min_sync_interval = Duration::ZERO;
        c.limits.consumer_queue = QUEUE;
        c.env.delivery_records = Some(records);
        block_on(Store::open(c)).unwrap()
    };
    let s = open(SRC);
    let a = block_on(s.define_series(gauge("a/b/one"))).unwrap();
    let b = block_on(s.define_series(gauge("a/b/two"))).unwrap();
    let c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    block_on(c.route(Funnel::facts(Select::Ids(vec![a])))).unwrap();
    emit_both(&s, [a, b], 0, OLD / 2);
    block_on(c.route(Funnel::facts(Select::Ids(vec![b])))).unwrap();
    emit_both(&s, [a, b], OLD / 2, OLD);
    drop(c);
    r.seal(&s, SRC);
    shut(s);
    let sink = Arc::new(MemSink::new());
    r.upload(SRC, &sink);
    let end = r.restore(DST, sink.clone()).unwrap();
    let s = if twice {
        shut(open(DST));
        r.upload(DST, &sink);
        r.restore(AGAIN, sink).unwrap();
        open(AGAIN)
    } else {
        open(DST)
    };
    emit_both(&s, [a, b], OLD, OLD + new / 2);
    block_on(s.define_series(gauge("a/b/three"))).unwrap();
    emit_both(&s, [a, b], OLD + new / 2, OLD + new);
    let hub = s.writer().unwrap().hub.clone().unwrap();
    let from = hub.run_quiet(|d, c| {
        d.pump(c);
        let old = LogPos {
            generation: end.generation,
            sequence: end.sequence + 5,
        };
        d.resets.insert(old, before(old));
        // A reset point is never at a fact: here at the definition between the new facts.
        let new = *d.entries.keys().next_back().unwrap();
        d.resets.insert(new, before(new));
        if unlogged {
            let mut routes = d
                .entries
                .iter()
                .filter(|(_, e)| matches!(e, Entry::Routing(_)));
            let at = *routes.next_back().unwrap().0;
            let e = d.entries.remove(&at).unwrap();
            let sequence = end.sequence + 10 * CAP as u64;
            d.entries.insert(LogPos { sequence, ..at }, e);
        }
        d.held_peak = 0;
        d.items_from
    });
    let take = || block_on(s.consumer("c", Start::Time(Timestamp(0)), Select::None)).unwrap();
    let mut c = take();
    let mut run = Run {
        handed: Vec::new(),
        facts: Vec::new(),
        causes: Vec::new(),
        peak: 0,
        from,
    };
    loop {
        if run.handed.len() == retake {
            drop(c);
            c = take();
        }
        let Some(d) = c.try_next().unwrap() else {
            break;
        };
        let kind = match &d.kind {
            DeliveryKind::Fact(f) => {
                let p = f.position;
                run.facts
                    .push((p.generation, p.sequence, f.series, (f.t.0 - T0) / S));
                format!("fact {} {}", f.series.0, f.t.0)
            }
            DeliveryKind::Resync(p) => {
                run.causes.push(p.cause);
                format!("resync {:?} {:?} {}", p.cause, p.forget_above, p.last)
            }
            k => format!("{k:?}"),
        };
        run.handed.push((kind, d.position, d.flags));
        assert!(run.handed.len() < 9_000, "deliveries never end");
        block_on(c.confirm(d.id)).unwrap();
    }
    run.peak = hub.run_quiet(|d, _| d.held_peak);
    shut(s);
    run
}

fn bounded_as_unbounded(new: i64, retake: usize, twice: bool, causes: &[ResyncCause]) -> Run {
    let (bounded, whole) = std::thread::scope(|t| {
        let b = t.spawn(|| catch_up(CAP, new, retake, false, twice));
        let w = t.spawn(|| catch_up(1 << 20, new, retake, false, twice));
        (b.join().unwrap(), w.join().unwrap())
    });
    let mut at = bounded.facts.iter().map(|f| (f.0, f.1)).collect::<Vec<_>>();
    let taken = at.len();
    at.dedup();
    assert!(at.is_sorted() && at.len() == taken, "in order, each once");
    let got: Vec<(SeriesId, i64)> = bounded.facts.iter().map(|f| (f.2, f.3)).collect();
    let want: Vec<(SeriesId, i64)> = (0..OLD + new)
        .flat_map(|k| {
            let b = (k >= OLD / 2).then_some((SeriesId(2), k));
            std::iter::once((SeriesId(1), k)).chain(b)
        })
        .collect();
    assert_eq!(got, want);
    assert_eq!(bounded.causes, causes);
    assert_eq!(bounded.handed, whole.handed);
    assert!(
        bounded.peak <= CAP,
        "{} records held of {CAP}",
        bounded.peak
    );
    bounded
}

const RESETS: [ResyncCause; 3] = [
    ResyncCause::GenerationChanged,
    ResyncCause::ResetPoint,
    ResyncCause::ResetPoint,
];

/// The new generation's records are let go too, so its log is read in chunks after the boundary.
#[test]
fn a_catch_up_from_before_a_restore_holds_within_the_bound_and_delivers_as_an_unbounded_one() {
    let run = bounded_as_unbounded(OLD, usize::MAX, false, &RESETS);
    assert!(run.from.generation > 0 && run.from.sequence > OLD as u64);
}

/// The first position held is a few above the consumer's by sequence alone, in another generation.
#[test]
fn a_first_held_position_close_by_sequence_in_another_generation_is_still_caught_up_to_in_chunks() {
    let run = bounded_as_unbounded(10, usize::MAX, false, &RESETS);
    assert!(run.from.generation > 0 && run.from.sequence < CAP as u64 / 2);
}

/// Taken again before the boundary, it replays across it and ends with the resync of a resume.
#[test]
fn a_resume_across_a_restore_replays_within_the_bound_as_an_unbounded_one() {
    let causes = [&RESETS[..], &[ResyncCause::Resume]].concat();
    bounded_as_unbounded(OLD, 700, false, &causes);
}

/// The first restore's generation holds no fact: the catch-up goes from the old generation to the one after it.
#[test]
fn a_catch_up_across_two_restores_with_no_fact_between_holds_and_delivers_as_an_unbounded_one() {
    let run = bounded_as_unbounded(OLD, usize::MAX, true, &RESETS);
    let mut generations: Vec<u32> = run.facts.iter().map(|f| f.0).collect();
    generations.dedup();
    assert!(generations.len() == 2 && generations[1] > generations[0] + 1);
}

/// A released segment's entries are known from its compacted copy: one past the last batch kept of its generation still
/// applies before the next generation.
#[test]
fn a_route_known_past_the_last_batch_kept_of_a_generation_applies_in_the_next() {
    let bounded = catch_up(CAP, 100, usize::MAX, true, false);
    let whole = catch_up(1 << 20, 100, usize::MAX, true, false);
    let b = bounded.facts.iter().filter(|f| f.2 == SeriesId(2));
    assert_eq!(
        b.map(|f| f.3).collect::<Vec<_>>(),
        (OLD..OLD + 100).collect::<Vec<_>>()
    );
    assert_eq!(bounded.handed, whole.handed);
    assert!(bounded.peak <= CAP);
}
