//! A measurement, not a test (Q-8153): a consumer down for 24 h with one `Each` window gate over 256 series at a
//! 1 s cadence, seconds from its take to its first delivery. Run with `--ignored --nocapture`.

mod common;

use std::time::{Duration, Instant};

use common::world::gauge;
use common::{block_on, store_on};
use kvik::{Backend, Gate, Input, Level, Reading, Select, Start, Value};

#[test]
#[ignore = "a measurement"]
fn a_consumer_down_24_h_with_256_window_instances_reaches_its_first_delivery() {
    let (s, clock) = store_on(Backend::Durable, "gate-window-measure");
    let ids: Vec<_> = (0..256)
        .map(|i| block_on(s.define_series(gauge(&format!("hall/s{i}/humidity")))).unwrap())
        .collect();
    let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    let g = Gate::levels(
        Input::window_each(Duration::from_secs(60), kvik::Aggregate::Avg),
        [Level::above(50.0).clear(40.0)],
    )
    .each("hall/*/humidity");
    block_on(c.watch("w", g)).unwrap();
    while let Some(d) = c.try_next().unwrap() {
        block_on(c.confirm(d.id)).unwrap();
    }
    drop(c);
    // One reading a minute for each series for 24 h.
    for m in 0..1_440u32 {
        clock.advance(Duration::from_secs(60));
        let v = f64::from(m % 100);
        let batch: Vec<Reading> = ids
            .iter()
            .map(|id| Reading::new(*id, clock.wall(), Value::F64(v)))
            .collect();
        block_on(s.emit(&batch)).unwrap();
    }
    let started = Instant::now();
    let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    let first = block_on(c.next());
    let secs = started.elapsed().as_secs_f64();
    println!(
        "attach to first delivery: {secs:.2} s ({:?})",
        first.map(|d| d.kind)
    );
    block_on(s.shutdown()).unwrap();
}
