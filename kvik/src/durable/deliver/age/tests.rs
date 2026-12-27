use kvik_log::content::BatchContent;
use kvik_log::reader::{ReadBatch, ReadEvent, VoidCause};
use kvik_log::writer::Position as LogPos;
use std::sync::Arc;
use std::time::Duration;

use crate::config::{LogConfig, StoreConfig};
use crate::consume::{Funnel, Select, Start};
use crate::durable::pause::{Gate, Point};
use crate::durable::{Emitted, Writer, tests::wait};
use crate::env::{Env, ManualClock};
use crate::series::{Kind, SeriesSpec, ValueType};
use crate::types::{Intent, Reading, Value};

#[test]
fn a_void_takes_back_the_batch_found_only_where_it_lies_above_the_void() {
    let p = |sequence| LogPos {
        generation: 0,
        sequence,
    };
    let batch = |first, last, commit_time| {
        ReadEvent::Batch(ReadBatch {
            file_id: 1,
            offset: 0,
            first: p(first),
            last: p(last),
            commit_time,
            content: BatchContent {
                first_sequence: first,
                received_at: commit_time,
                items: Vec::new(),
            },
        })
    };
    let void = |above| ReadEvent::Void {
        above: p(above),
        cause: VoidCause::Recovery {
            entry: p(above + 1),
        },
    };
    let found = |events: &[ReadEvent]| {
        let f = events
            .iter()
            .fold(None, |f, e| super::first_above(p(2), f, e));
        f.map(|(last, t)| (last.sequence, t))
    };
    let (below, voided, again) = (batch(1, 2, 10), batch(3, 4, 20), batch(3, 3, 30));
    let events = [below, voided, void(2), again];
    assert_eq!(found(&events[..3]), None);
    assert_eq!(found(&events), Some((3, Some(30))));
    let kept = [batch(3, 4, 20), batch(5, 6, 25), void(4), batch(5, 5, 30)];
    assert_eq!(found(&kept), Some((4, Some(20))));
}

#[test]
fn a_batch_acknowledged_and_not_yet_taken_counts_from_its_commit() {
    let clock = ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap());
    let mut env = Env::test(clock.clone());
    env.fs = Arc::new(kvik_log::fs::MemFs::new());
    let config = StoreConfig::new("durable-unit/cursor-age", "Etc/UTC")
        .create_if_missing(true)
        .env(env)
        .log(LogConfig {
            min_sync_interval: Duration::ZERO,
            ..LogConfig::default()
        });
    let w = Writer::open(&config).unwrap();
    let kind = Kind::Gauge {
        value: ValueType::F64,
    };
    let g = w
        .define(&SeriesSpec::new("a/b/c", kind.clone(), "W"))
        .unwrap();
    let other = w.define(&SeriesSpec::new("a/b/d", kind, "W")).unwrap();
    let emit_to = |id, v: f64| {
        let r = Reading::new(id, clock.wall(), Value::F64(v));
        if let Emitted::Queued(q) = w.emit(&[r], Intent::Normal, true).unwrap() {
            wait(q).unwrap();
        }
    };
    let emit = |v| emit_to(g, v);
    let drain = || {
        while let Some(d) = w.poll_delivery("c", None).unwrap() {
            w.confirm("c", d.id).unwrap();
        }
    };
    let age = || w.consumer_stats("c").unwrap().cursor_age;
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    w.route("c", &Funnel::facts(Select::Ids(vec![g]))).unwrap();
    emit(1.0);
    drain();
    // Nothing of a batch taken above the cursor is the consumer's.
    emit_to(other, 1.0);
    drain();
    let gate = Gate::new(w.dir(), Point::DeliverRead);
    clock.advance(Duration::from_secs(5));
    assert_eq!(age(), Some(Duration::ZERO));
    emit(2.0);
    assert_eq!(age(), Some(Duration::ZERO), "committed now");
    clock.advance(Duration::from_secs(3));
    emit(3.0);
    assert_eq!(age(), Some(Duration::from_secs(3)), "the first of the two");
    gate.release();
    drain();
    assert_eq!(age(), Some(Duration::ZERO));
    w.shutdown().unwrap();
}
