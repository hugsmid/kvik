//! Writes a store on disk for the SQL measurements (`docs/measurements/9.1a-sql.md`): `<dir> <series> <facts per series>`, one
//! `f64` gauge per series, a fact a second up to a minute ago.

use std::future::Future;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::Duration;

use kvik::{Kind, Reading, SeriesSpec, Store, StoreConfig, Timestamp, Value, ValueType};

fn block_on<F: Future>(f: F) -> F::Output {
    struct Unpark(Thread);
    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let mut f = std::pin::pin!(f);
    let waker = Waker::from(Arc::new(Unpark(thread::current())));
    let mut cx = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
        thread::park();
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let [dir, series, facts] = a.as_slice() else {
        return Err("usage: sql_store <dir> <series> <facts per series>".into());
    };
    let (series, facts): (u32, i64) = (series.parse()?, facts.parse()?);
    let store = block_on(Store::open(
        StoreConfig::new(dir, "Etc/UTC").create_if_missing(true),
    ))?;
    let mut ids = Vec::new();
    for s in 0..series {
        let spec = SeriesSpec::new(
            format!("bench/s{s}/value"),
            Kind::Gauge {
                value: ValueType::F64,
            },
            "W",
        )
        .expected_interval(Duration::from_secs(1));
        ids.push(block_on(store.define_series(spec))?);
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs() as i64;
    let t0 = Timestamp((now - facts - 60) * 1_000_000_000);
    for chunk in (0..facts).collect::<Vec<_>>().chunks(1_000) {
        let readings: Vec<Reading> = ids
            .iter()
            .flat_map(|id| {
                chunk.iter().map(move |i| {
                    Reading::new(
                        *id,
                        Timestamp(t0.0 + i * 1_000_000_000),
                        Value::F64(*i as f64),
                    )
                })
            })
            .collect();
        block_on(store.emit(&readings))?;
    }
    block_on(store.shutdown())?;
    Ok(())
}
