use std::sync::Arc;
use std::time::Duration;

use kvik_log::entries::Entry;

use crate::config::{LogConfig, StoreConfig};
use crate::consume::{Condition, ConditionState, DeliveryKind, Funnel, Select, Start};
use crate::durable::deliver::before;
use crate::durable::{Emitted, Writer, tests::wait};
use crate::env::{Env, ManualClock};
use crate::series::{Kind, SeriesSpec, ValueType};
use crate::types::{Intent, Reading, Value};

#[test]
fn a_tick_syncs_runners_a_rewrite_left_stale() {
    let clock = ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap());
    let mut env = Env::test(clock.clone());
    env.fs = Arc::new(kvik_log::fs::MemFs::new());
    env.background_timers = false;
    let log = LogConfig {
        min_sync_interval: Duration::ZERO,
        ..LogConfig::default()
    };
    let config = StoreConfig::new("tick-stale-runners", "Etc/UTC")
        .create_if_missing(true)
        .env(env.clone())
        .log(log);
    let w = Writer::open(&config).unwrap();
    let kind = Kind::Gauge {
        value: ValueType::F64,
    };
    let g = w.define(&SeriesSpec::new("a/b/g", kind, "W")).unwrap();
    match w.emit(
        &[Reading::new(g, env.clock.wall(), Value::F64(1.0))],
        Intent::Normal,
        true,
    ) {
        Ok(Emitted::Queued(q)) => drop(wait(q).unwrap()),
        Ok(Emitted::Ready(_)) => {}
        Err(e) => panic!("{e:?}"),
    }
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    let silent = w
        .route(
            "c",
            &Funnel {
                series: Select::Ids(vec![g]),
                operator: None,
                condition: Some(Condition::stale_for(Duration::from_secs(60))),
            },
        )
        .unwrap();
    w.unroute("c", silent).unwrap();
    assert!(w.poll_delivery("c", None).unwrap().is_none());
    w.hub.clone().unwrap().run_quiet(|d, _| {
        let removal = *d
            .entries
            .iter()
            .rfind(|(_, e)| matches!(e, Entry::Routing(_)))
            .unwrap()
            .0;
        d.void(before(removal));
        let rt = &d.consumers["c"];
        assert!(rt.stale_runners && rt.runners.is_empty());
    });
    // No fact arrives from here on: only the timers can bring the condition back.
    assert!(w.poll_delivery("c", None).unwrap().is_none());
    // The default staleness limit, three minutes, and the condition's own.
    clock.advance(Duration::from_secs(180 + 60));
    let d = w.poll_delivery("c", None).unwrap().expect("the condition");
    match d.kind {
        DeliveryKind::Trigger(t) => assert_eq!((t.funnel, t.state), (silent, ConditionState::True)),
        k => panic!("{k:?}"),
    }
    w.shutdown().unwrap();
}
