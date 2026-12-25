//! Where a `Lagged` sends its reader (`docs/api.md` Provisional streams): `after` is below every fact missed. The
//! reference model says no `Lagged`, so this is held by a property of its own (Q-13297).

use super::*;

/// A lag as a stream told it, with the durable position when the stream was opened.
#[derive(Debug)]
struct Lag {
    first: u64,
    last: u64,
    after: u64,
    opened: u64,
}

fn lags(events: &[ProvisionalEvent], opened: u64) -> impl Iterator<Item = Lag> {
    events.iter().filter_map(move |e| match e {
        ProvisionalEvent::Lagged { first, last, after } => Some(Lag {
            first: *first,
            last: *last,
            after: after.sequence,
            opened,
        }),
        _ => None,
    })
}

/// The first position of each call the lag names that was recorded. Every call of the ring is in `entries`.
fn missed(entries: &[Arc<Entry>], lag: &Lag) -> Vec<u64> {
    entries
        .iter()
        .filter(|e| (lag.first..=lag.last).contains(&e.seq))
        .filter_map(|e| e.result()?.ok())
        .map(|a| a.first.sequence)
        .collect()
}

fn below_what_it_missed(entries: &[Arc<Entry>], lag: &Lag) -> Result<(), TestCaseError> {
    for p in missed(entries, lag) {
        prop_assert!(lag.after < p, "{lag:?} missed {p}");
    }
    prop_assert!(lag.after >= lag.opened, "{lag:?}");
    Ok(())
}

/// Accepts a call of two facts, durable at once from `first` on.
fn durable_call(fast: &Fast, script: &Script, first: u64) -> Arc<Entry> {
    let e = accept(fast, &[(1, 1), (1, 2)], first - 1);
    let ack = LogAck {
        first: at(first),
        last: at(first + 1),
    };
    set(&e, Ok(ack));
    lock(&script.0).mark = first + 1;
    e
}

/// Lands one durable call as the stream's open reads the durable position, before the read or after it.
#[derive(Debug)]
struct Racing {
    script: Script,
    fast: Weak<Fast>,
    before: bool,
    landed: Arc<Mutex<Option<Arc<Entry>>>>,
}

impl Signals for Racing {
    fn ended(&self) -> bool {
        self.script.ended()
    }
    fn stopped(&self) -> bool {
        self.script.stopped()
    }
    fn durable(&self) -> LogPos {
        let read = self.script.durable();
        let mut landed = lock(&self.landed);
        if landed.is_none() {
            let fast = self.fast.upgrade().unwrap();
            *landed = Some(durable_call(&fast, &self.script, read.sequence + 1));
        }
        if self.before {
            self.script.durable()
        } else {
            read
        }
    }
}

#[test]
fn a_lag_names_a_position_below_every_call_it_missed_when_a_call_lands_as_the_stream_opens() {
    for before in [true, false] {
        let fast = Arc::new(Fast::default());
        let script = Script::default();
        lock(&script.0).mark = 10;
        let landed = Arc::new(Mutex::new(None));
        // Keeps the call that lands in the ring whichever way the open's cursor falls.
        let wide = fast.open(&behind(100), Box::new(script.clone()));
        let mut s = fast.open(
            &behind(2),
            Box::new(Racing {
                script: script.clone(),
                fast: Arc::downgrade(&fast),
                before,
                landed: landed.clone(),
            }),
        );
        let mut entries = vec![lock(&landed).clone().expect("no call landed in the open")];
        entries.extend((0..3).map(|k| durable_call(&fast, &script, 13 + 2 * k)));
        let lags: Vec<Lag> = lags(&drain(&mut s), 10).collect();
        assert_eq!(lags.len(), 1, "before {before}: {lags:?}");
        assert!(!missed(&entries, &lags[0]).is_empty(), "{lags:?}");
        below_what_it_missed(&entries, &lags[0]).unwrap_or_else(|e| panic!("before {before}: {e}"));
        drop(wide);
    }
}

/// Plays a script with every stream it opens allowed `max_behind` facts: the calls accepted and the lags told.
fn play_small(ops: &[Op], max_behind: usize) -> Result<(Vec<Arc<Entry>>, Vec<Lag>), TestCaseError> {
    let mut pair = Pair::new();
    let mut streams: Vec<(Stream, u64)> = Vec::new();
    let mut told = Vec::new();
    for op in ops {
        match op {
            Op::Open(select) => {
                let mut o = behind(max_behind);
                if *select {
                    o.series = vec![SeriesId(1)];
                }
                let opened = pair.script.durable().sequence;
                let s = pair.fast.open(&o, Box::new(pair.script.clone()));
                streams.push((s, opened));
            }
            Op::Poll(_) if streams.is_empty() => {}
            Op::Poll(n) => {
                let n = n % streams.len();
                let (s, opened) = &mut streams[n];
                told.extend(lags(&drain(s), *opened));
            }
            op => pair.apply(op)?,
        }
    }
    for (s, opened) in &mut streams {
        told.extend(lags(&drain(s), *opened));
    }
    Ok((pair.entries, told))
}

/// A script whose writer runs to its end: one that has ended accepts no call for a stream to miss.
fn arb_running() -> impl Strategy<Value = Vec<Op>> {
    arb_script().prop_map(|mut ops| {
        ops.retain(|op| !matches!(op, Op::End | Op::Close));
        ops
    })
}

proptest! {
    #[test]
    fn a_lag_never_points_past_a_fact_it_missed(ops in arb_running(), max_behind in 1..6usize) {
        let (entries, told) = play_small(&ops, max_behind)?;
        for lag in &told {
            below_what_it_missed(&entries, lag)?;
        }
    }
}

#[test]
fn the_lag_property_reaches_recorded_calls_missed_at_a_streams_first_take_and_later() {
    let mut runner = proptest::test_runner::TestRunner::deterministic();
    let (mut first, mut later) = (0, 0);
    for _ in 0..300 {
        let ops = arb_running().new_tree(&mut runner).unwrap().current();
        let (entries, told) = play_small(&ops, 2).unwrap();
        for lag in told.iter().filter(|l| !missed(&entries, l).is_empty()) {
            if lag.after > lag.opened {
                later += 1;
            } else {
                first += 1;
            }
        }
    }
    assert!(first > 0 && later > 0, "{first} {later}");
}
