//! Gates judged on a running store: the cursor, the commit floor, and what a reseed reads.

use super::*;

#[test]
fn a_confirmed_transition_or_resync_moves_the_gate_cursor_in_memory_and_drops_the_held_snapshot() {
    let (w, _, clock) = open_clocked("gates-confirm");
    let s = gauge(&w, "hall/air/humidity");
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    emit(&w, &clock, s, 50.0);
    w.watch(
        "c",
        "humidity",
        &Gate::change(Input::value(s)).deadband(5.0),
    )
    .unwrap();
    clock.advance(Duration::from_secs(1));
    emit(&w, &clock, s, 60.0);
    let ts = transitions(&w, false);
    assert_eq!(ts.len(), 2);
    let (confirmed, held, outstanding) = cursor(&w);
    assert_eq!((confirmed, outstanding), (None, 2));
    // G5: held before the oldest outstanding transition was judged.
    let held = held.expect("a held snapshot while transitions are outstanding");
    assert!(held.at.sequence < ts[0].id.at.sequence);
    w.confirm("c", crate::consume::DeliveryId::Transition(ts[0].id))
        .unwrap();
    let (confirmed, held, outstanding) = cursor(&w);
    assert_eq!(outstanding, 1);
    assert!(held.is_some());
    assert!(matches!(
        confirmed,
        Some(crate::durable::deliver::GatePoint::Transition(id)) if id.at.sequence == ts[0].id.at.sequence
    ));
    w.confirm("c", crate::consume::DeliveryId::Transition(ts[1].id))
        .unwrap();
    let (_, held, outstanding) = cursor(&w);
    assert_eq!((held, outstanding), (None, 0));
    w.release("c");
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    let at = head(&w);
    let mut resyncs = 0;
    while let Some(d) = w.poll_delivery("c", None).unwrap() {
        resyncs += usize::from(matches!(d.kind, crate::consume::DeliveryKind::Resync(_)));
        w.confirm("c", d.id).unwrap();
    }
    assert_eq!(resyncs, 1);
    assert!(matches!(
        cursor(&w).0,
        Some(crate::durable::deliver::GatePoint::Frontier(f)) if f.at.sequence == at.sequence
    ));
}

#[test]
fn no_timer_fires_while_a_batch_assigned_below_the_floor_is_not_yet_judged() {
    let (w, _, clock) = open_clocked("gates-race");
    let s = gauge(&w, "hall/air/humidity");
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    w.watch("c", "humidity", &humidity(s)).unwrap();
    emit(&w, &clock, s, 75.0);
    assert_eq!(
        states(&transitions(&w, true)),
        [Some(GateState::Unknown), Some(GateState::Level(0))]
    );
    // A batch is in flight at the floor's position, past the head: the hold due at +120 s must wait for it.
    let hub = w.hub().unwrap().clone();
    let in_flight = hub.run(|d, _| {
        let h = d.head();
        kvik_log::writer::Position {
            generation: h.generation,
            sequence: h.sequence + 1,
        }
    });
    let due = clock.wall().0 + 200 * 1_000_000_000;
    hub.run(|d, _| d.hold_floor(Some((due, in_flight))));
    assert!(
        transitions(&w, true).is_empty(),
        "nothing before the batch in flight is judged"
    );
    // It commits below the hold's due instant and breaks the hold.
    clock.advance(Duration::from_secs(100));
    emit(&w, &clock, s, 50.0);
    hub.run(|d, _| d.hold_floor(None));
    clock.advance(Duration::from_secs(100));
    assert!(transitions(&w, true).is_empty(), "the hold never completed");
}

#[test]
fn a_pump_on_a_store_without_gates_leaves_the_commit_clock_at_the_last_batch() {
    let (w, _, clock) = open_clocked("gates-none-clock");
    let s = gauge(&w, "hall/air/humidity");
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    emit(&w, &clock, s, 50.0);
    let committed = |w: &Writer| {
        w.hub()
            .unwrap()
            .run(|_, c| c.watch.map(|x| x.commit_clock().floor(i64::MIN).0))
    };
    let before = committed(&w);
    clock.advance(Duration::from_secs(100));
    assert!(transitions(&w, true).is_empty());
    assert_eq!(committed(&w), before);
}

#[test]
fn a_gate_call_failing_mid_batch_reseeds_at_its_item_and_repeats_no_fact() {
    let (w, _, clock) = open_clocked("gates-fail-mid-batch");
    let a = gauge(&w, "hall/air/humidity");
    let b = gauge(&w, "hall/air/temperature");
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    w.route("c", &crate::consume::Funnel::facts(Select::All))
        .unwrap();
    w.watch("c", "a", &Gate::change(Input::value(a)).deadband(5.0))
        .unwrap();
    w.watch("c", "b", &Gate::change(Input::value(b)).deadband(5.0))
        .unwrap();
    emit(&w, &clock, a, 50.0);
    emit(&w, &clock, b, 1.0);
    transitions(&w, true);
    let h = head(&w);
    let second = kvik_log::writer::Position {
        generation: h.generation,
        sequence: h.sequence + 2,
    };
    let hub = w.hub().unwrap().clone();
    hub.run(|d, _| d.fail_gate_at(Some(second)));
    clock.advance(Duration::from_secs(1));
    let rs = [
        crate::types::Reading::new(a, clock.wall(), Value::F64(60.0)),
        crate::types::Reading::new(b, clock.wall(), Value::F64(20.0)),
    ];
    emit_all(&w, &rs);
    let mut facts = Vec::new();
    let mut gates = Vec::new();
    while let Some(d) = w.poll_delivery("c", None).unwrap() {
        match &d.kind {
            crate::consume::DeliveryKind::Fact(f) => facts.push(f.position),
            crate::consume::DeliveryKind::Resync(r) => gates.extend(r.gates.clone()),
            _ => {}
        }
        w.confirm("c", d.id).unwrap();
    }
    hub.run(|d, _| d.fail_gate_at(None));
    assert_eq!(facts.len(), 2, "{facts:?}");
    assert_eq!(
        gates.iter().map(|g| g.state.clone()).collect::<Vec<_>>(),
        [
            GateState::Value(Value::F64(60.0)),
            GateState::Value(Value::F64(20.0))
        ]
    );
}

#[test]
fn the_snapshot_held_for_a_transition_is_from_no_earlier_than_the_batch_before_its_judgement() {
    let (w, _, clock) = open_clocked("gates-held-fresh");
    let s = gauge(&w, "hall/air/humidity");
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    w.watch(
        "c",
        "humidity",
        &Gate::change(Input::value(s)).deadband(5.0),
    )
    .unwrap();
    emit(&w, &clock, s, 50.0);
    assert_eq!(transitions(&w, true).len(), 2);
    for v in [51.0, 52.0, 53.0] {
        clock.advance(Duration::from_secs(1));
        emit(&w, &clock, s, v);
        assert!(transitions(&w, true).is_empty());
    }
    let quiet = head(&w);
    clock.advance(Duration::from_secs(1));
    emit(&w, &clock, s, 70.0);
    let ts = transitions(&w, false);
    assert_eq!(ts.len(), 1);
    let held = cursor(&w).1.expect("held while outstanding");
    assert_eq!(held.at.sequence, quiet.sequence);
}

#[test]
fn a_reseed_reads_only_the_facts_of_the_look_back_window_not_the_series_history() {
    let (w, config, clock) = open_clocked("gates-reseed-bounded");
    let s = gauge(&w, "hall/air/humidity");
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    for v in [40.0, 41.0, 42.0, 43.0, 44.0] {
        clock.advance(Duration::from_secs(60));
        emit(&w, &clock, s, v);
    }
    clock.advance(Duration::from_secs(40 * 86_400));
    emit(&w, &clock, s, 60.0);
    clock.advance(Duration::from_secs(3 * 86_400));
    emit(&w, &clock, s, 72.0);
    clock.advance(Duration::from_secs(1));
    emit(&w, &clock, s, 73.0);
    w.watch("c", "s", &humidity(s)).unwrap();
    drop(w);
    config
        .env
        .fs
        .remove_file(&PathBuf::from(
            "durable-unit/gates-reseed-bounded/cursors/c.cur",
        ))
        .unwrap();
    let w = Writer::open(&config).unwrap();
    let facts = |w: &Writer| w.hub().unwrap().run(|d, _| d.gate_facts_read());
    let before = facts(&w);
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    // The day before the take (2 facts), then 16 days for the live fact at the look-back's start (3); not the 5
    // older ones.
    assert_eq!(facts(&w) - before, 5);
    let mut states = Vec::new();
    while let Some(d) = w.poll_delivery("c", None).unwrap() {
        if let crate::consume::DeliveryKind::Resync(r) = &d.kind {
            states.extend(r.gates.iter().map(|g| g.state.clone()));
        }
        w.confirm("c", d.id).unwrap();
    }
    assert_eq!(states.len(), 1);
}

#[test]
fn a_reseed_reads_a_series_from_the_log_once_for_all_its_gates() {
    let (w, config, clock) = open_clocked("gates-reseed-reads");
    let s = gauge(&w, "hall/air/humidity");
    let t = gauge(&w, "hall/air/temperature");
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    for (k, v) in [50.0, 60.0, 72.0].into_iter().enumerate() {
        clock.advance(Duration::from_secs(1));
        emit(&w, &clock, s, v);
        emit(&w, &clock, t, v + 1.0);
        w.watch("c", &format!("s{k}"), &humidity(s)).unwrap();
    }
    w.watch("c", "t", &humidity(t)).unwrap();
    drop(w);
    // Without its cursor file the take reseeds rather than replays (Q-2080).
    config
        .env
        .fs
        .remove_file(&PathBuf::from(
            "durable-unit/gates-reseed-reads/cursors/c.cur",
        ))
        .unwrap();
    let w = Writer::open(&config).unwrap();
    let reads = |w: &Writer| w.hub().unwrap().run(|d, _| d.gate_reads());
    let before = reads(&w);
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    assert_eq!(reads(&w) - before, 2);
    let mut gates = 0;
    while let Some(d) = w.poll_delivery("c", None).unwrap() {
        if let crate::consume::DeliveryKind::Resync(r) = &d.kind {
            gates += r.gates.len();
        }
        w.confirm("c", d.id).unwrap();
    }
    assert_eq!(gates, 4);
}

/// Q-2001: a history of facts every 20 days, 320 days in all, reaches the 256-day window and its whole-history
/// fall-back; the bounded reads answer as the whole series does at each look-back.
#[test]
fn bounded_history_reads_over_a_history_past_the_256_day_window_answer_as_the_whole_series_does() {
    let (w, _config, clock) = open_clocked("gates-bounded-history-long");
    let s = gauge(&w, "hall/air/humidity");
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    for v in 0..16u8 {
        clock.advance(Duration::from_secs(20 * DAY_SECS as u64));
        emit(&w, &clock, s, f64::from(v % 3));
    }
    let now = clock.wall().0;
    for days in [1, 30, 255, 256, 257, 300] {
        let from = now - days * DAY_SECS * 1_000_000_000;
        let differs = w
            .hub()
            .unwrap()
            .run(move |d, _| d.gate_history_differs(kvik_model::types::SeriesId(s.0), now, from));
        assert!(
            differs.is_none(),
            "{days} days: {}",
            differs.unwrap_or_default()
        );
    }
}

const DAY_SECS: i64 = 86_400;

proptest::proptest! {

    /// Q-2001: over histories spanning months, with backfills, future facts, bad facts and revisions, the bounded reads
    /// answer as the whole series does.
    #[test]
    fn bounded_history_reads_answer_as_the_whole_series_does(
        facts in proptest::collection::vec(
            (0i64..4, -40i64..2, 0u8..4, 0u8..3, 0u64..4),
            1..24,
        ),
        look_back in 0i64..2,
        versioned in proptest::bool::ANY,
    ) {
        let (w, _config, clock) = open_clocked("gates-bounded-history");
        let s = if versioned {
            let kind = Kind::Gauge { value: ValueType::F64 };
            let spec = SeriesSpec::new("hall/air/humidity", kind, "%")
                .versioned(crate::series::ChangedAtKind::Version);
            w.define(&spec).unwrap()
        } else {
            gauge(&w, "hall/air/humidity")
        };
        w.take_consumer("c", Start::Now, &Select::None).unwrap();
        let mut last_t = clock.wall().0;
        for (advance, t_days, v, q, version) in facts {
            clock.advance(Duration::from_secs((advance * 7 * DAY_SECS) as u64 + 1));
            // Mostly now; else a replacement at the last fact's `t`, backfilled up to 40 days, or a day ahead.
            let t = match t_days {
                -1 => last_t,
                d if d >= 0 => clock.wall().0 + d * DAY_SECS * 1_000_000_000 / 2,
                d if d > -10 => clock.wall().0,
                d => clock.wall().0 + d * DAY_SECS * 1_000_000_000,
            };
            last_t = t;
            let quality = if q == 0 { crate::types::Quality::Bad } else { crate::types::Quality::Good };
            let mut r = crate::types::Reading::new(s, crate::time::Timestamp(t), Value::F64(f64::from(v)))
                .with_quality(quality);
            if versioned {
                r = r.changed_at(version);
            }
            emit_all(&w, &[r]);
        }
        let now = clock.wall().0;
        let from = now - [240, DAY_SECS + 5][look_back as usize] * 1_000_000_000;
        let differs = w.hub().unwrap().run(move |d, _| d.gate_history_differs(kvik_model::types::SeriesId(s.0), now, from));
        proptest::prop_assert!(differs.is_none(), "{}", differs.unwrap_or_default());
    }
}
