//! What a gate's start reads of the log (Q-13449): each fact a bounded number of times, whatever the window, the hold
//! and the facts inside the look-back.

use super::*;
use crate::read::Aggregate;

const MINUTE: Duration = Duration::from_secs(60);

/// A reading a minute for `minutes`, an hour to a batch but for the last three hours.
fn history(w: &Arc<Writer>, clock: &ManualClock, s: SeriesId, minutes: u64) {
    let mut m = 0;
    while m < minutes {
        let step = if minutes - m > 180 { 60 } else { 1 };
        clock.advance(MINUTE * step);
        let now = clock.wall().0;
        let batch: Vec<_> = (0..i64::from(step))
            .map(|k| {
                let t = now - (i64::from(step) - 1 - k) * 60_000_000_000;
                let v = Value::F64((t / 60_000_000_000 % 100) as f64);
                crate::types::Reading::new(s, crate::time::Timestamp(t), v)
            })
            .collect();
        emit_all(w, &batch);
        m += u64::from(step);
    }
}

fn window(s: SeriesId, width: Duration, hold: Duration) -> Gate {
    let input = Input::window(s, width, Aggregate::Avg).cadence(MINUTE);
    Gate::levels(input, [Level::above(50.0).clear(40.0).hold_up(hold)])
}

/// Reads of the log and facts read by `f`.
fn counted(w: &Writer, f: impl FnOnce()) -> (u64, u64) {
    let at = || {
        let hub = w.hub().unwrap();
        hub.run(|d, _| (d.gate_reads(), d.gate_facts_read()))
    };
    let before = at();
    f();
    let after = at();
    (after.0 - before.0, after.1 - before.1)
}

#[test]
fn a_watch_over_a_full_month_reads_each_fact_a_bounded_number_of_times() {
    let (w, _config, clock) = open_clocked("gates-seed-month");
    let s = gauge(&w, "hall/air/humidity");
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    let month = 30 * 1_440;
    history(&w, &clock, s, month);
    for (hold, name) in [(0, "a"), (3_600, "b")] {
        let g = window(s, MINUTE * month as u32, Duration::from_secs(hold));
        let (reads, facts) = counted(&w, || {
            w.watch("c", name, &g).unwrap();
        });
        // The window once; the days of the series' state, of the look-back's and of the head's path beside it.
        assert!(facts <= month + 10 * 1_440, "{name}: {facts}");
        assert!(reads <= 31 + 12, "{name}: {reads}");
    }
}

#[test]
fn a_watch_with_an_hours_hold_reads_the_log_a_bounded_number_of_times() {
    let (w, _config, clock) = open_clocked("gates-seed-hour");
    let s = gauge(&w, "hall/air/humidity");
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    history(&w, &clock, s, 3 * 1_440);
    let hour = Duration::from_secs(3_600);
    let (reads, facts) = counted(&w, || {
        w.watch("c", "a", &window(s, hour, hour)).unwrap();
    });
    assert!(reads <= 10, "{reads}");
    assert!(facts <= 10 * 1_440, "{facts}");
}
