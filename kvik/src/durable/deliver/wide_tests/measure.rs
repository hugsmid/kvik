//! What a funnel's wide window costs on a store on disk, beside a window of 24 hours
//! (`docs/measurements/wide-operators.md`). One evaluation is [`Deliverer::window_value`], which a tick makes for each
//! funnel with an operator.

use std::time::Instant;

use kvik_log::entries::RouteOperator;

use super::*;

/// A width in days over the series at this index.
const SHAPES: [(usize, i64); 4] = [(0, 1), (0, 30), (1, 30), (1, 400)];
/// Expected interval, readings every so many seconds, days of them.
const SERIES: [(&str, i64, i64); 2] = [("a/b/five", 5, 31), ("a/b/minute", 60, 401)];
/// Evaluations a second apart.
const TICKS: i64 = 1_200;

fn on_disk(dir: &std::path::Path) -> Side {
    let clock = ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap());
    let mut env = Env::test(clock.clone());
    env.fs = Arc::new(crate::env::StdFs);
    env.background_timers = false;
    let config = StoreConfig::new(dir, "Etc/UTC")
        .create_if_missing(true)
        .env(env);
    let mut side = Side {
        config,
        fs: MemFs::new(),
        clock,
        bounds: WIDE,
        s: None,
        c: None,
        ids: Vec::new(),
    };
    side.open_store();
    side.scan();
    side
}

fn value(t: i64) -> Value {
    Value::F64((t.div_euclid(S) * 7919 % 1000) as f64 / 10.0)
}

fn quantile(v: &mut [Duration], q: usize) -> Duration {
    v.sort_unstable();
    v[(v.len() - 1) * q / 100]
}

fn median(mut v: Vec<Duration>) -> Duration {
    quantile(&mut v, 50)
}

/// One evaluation of the average, whether it was deferred, and the calls for nodes and for readings it made.
fn evaluate(r: &Side, k: usize, days: i64) -> (Duration, bool) {
    let (id, now) = (r.ids[k].0, r.now());
    let op = RouteOperator {
        aggregate: 1,
        width: days * DAY,
        state: None,
    };
    r.on(|d| {
        d.take_doubt();
        let t = Instant::now();
        let v = d.window_value(id, &op, now);
        let took = t.elapsed();
        let doubt = d.take_doubt();
        assert!(!doubt.incomplete && v.value.is_none() == doubt.deferred);
        (took, doubt.deferred)
    })
}

fn served(r: &Side, k: usize, days: i64) -> Duration {
    let (took, deferred) = evaluate(r, k, days);
    assert!(!deferred, "{days} days");
    took
}

fn fresh(r: &Side, k: usize, days: i64) -> Duration {
    r.on(|d| d.drop_folds());
    served(r, k, days)
}

/// Has the system forget what it cached of the store's files.
fn forget_pages(dir: &std::path::Path) {
    use kvik_log::fs::{Fs, OpenMode};
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(at) = dirs.pop() {
        for e in std::fs::read_dir(at).unwrap() {
            let path = e.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                let f = kvik_log::fs::StdFs.open(&path, OpenMode::Read).unwrap();
                assert!(f.drop_cache().unwrap(), "{path:?}");
            }
        }
    }
}

#[test]
#[ignore = "measures; run it in release mode, by itself"]
fn a_wide_window_beside_one_of_24_hours() {
    let dir = std::env::temp_dir().join(format!("kvik-wide-operators-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut r = on_disk(&dir);
    for (name, every, _) in SERIES {
        let value = ValueType::F64;
        let spec = SeriesSpec::new(name, Kind::Gauge { value }, "")
            .expected_interval(secs(every * S))
            .staleness(Duration::from_secs(600));
        r.ids.push(block_on(r.store().define_series(spec)).unwrap());
    }
    let base = r.now();
    for (k, (_, every, days)) in SERIES.into_iter().enumerate() {
        let all: Vec<i64> = (1..=days * 86_400 / every).rev().collect();
        for part in all.chunks(10_000) {
            let rs: Vec<Reading> = part
                .iter()
                .map(|i| base - i * every * S)
                .map(|t| Reading::new(r.ids[k], Timestamp(t), value(t)))
                .collect();
            block_on(r.store().emit(&rs)).unwrap();
        }
        println!("{} readings, one every {every} s", all.len());
    }
    r.synced();
    r.on(|_| ());
    r.store().writer().unwrap().reader().unwrap();
    r.store().settle().unwrap();

    println!("\nwidth, every | seed: first, median of 9 | shed or fresh: calls for nodes, reads");
    for (k, days) in SHAPES {
        let first = fresh(&r, k, days);
        let before = (r.asked(), r.stats().window_reopens);
        let again = median((0..9).map(|_| fresh(&r, k, days)).collect());
        let calls = (r.asked() - before.0) / 9;
        let reads = (r.stats().window_reopens - before.1) / 9;
        println!(
            "{days} d, {} s | {first:?}, {again:?} | {calls}, {reads}",
            SERIES[k].1
        );
    }

    println!(
        "\nwidth, every | tick: median, p99, longest | a minute's crossing: median | bytes, units"
    );
    for (k, days) in SHAPES {
        r.on(|d| d.drop_folds());
        served(&r, k, days);
        let (mut all, mut crossing) = (Vec::new(), Vec::new());
        for i in 0..TICKS {
            r.advance(S);
            let now = r.now();
            if (now - base) / S % SERIES[k].1 == 0 {
                let one = Reading::new(r.ids[k], Timestamp(now), value(now));
                block_on(r.store().emit(&[one])).unwrap();
            }
            let took = served(&r, k, days);
            all.push(took);
            if i > 0 && now.rem_euclid(60 * S) == 0 {
                crossing.push(took);
            }
        }
        let s = r.stats();
        println!(
            "{days} d, {} s | {:?}, {:?}, {:?} | {:?} | {}, {}",
            SERIES[k].1,
            quantile(&mut all, 50),
            quantile(&mut all, 99),
            quantile(&mut all, 100),
            median(crossing),
            s.window_bytes,
            s.window_units,
        );
    }

    println!("\nwidth, every | after a late fact, its quarter-hour declined: median of 15");
    for (n, (k, days)) in (12..).zip(SHAPES) {
        r.on(|d| d.drop_folds());
        served(&r, k, days);
        let took = (1..=15)
            .map(|i| {
                let t = r.now() - n * HOUR + i * S + 1;
                block_on(
                    r.store()
                        .emit(&[Reading::new(r.ids[k], Timestamp(t), value(t))]),
                )
                .unwrap();
                served(&r, k, days)
            })
            .collect();
        println!("{days} d, {} s | {:?}", SERIES[k].1, median(took));
    }

    println!(
        "\nwidth, every | deferred, the newest three days marked | deferred, the series marked"
    );
    r.store().settle().unwrap();
    let put_off = |k: usize, days: i64| {
        let one = |_| {
            r.on(|d| d.drop_folds());
            let (took, deferred) = evaluate(&r, k, days);
            assert!(deferred);
            took
        };
        median((0..9).map(one).collect())
    };
    let wide = [(0, 30), (1, 30), (1, 400)];
    let storm = |k: usize| {
        let ts = (0..3 * 96).map(|q| r.now() - q * QUARTER - 1);
        let rs: Vec<Reading> = ts
            .map(|t| Reading::new(r.ids[k], Timestamp(t), value(t)))
            .collect();
        block_on(r.store().emit(&rs)).unwrap();
        r.on(|_| ());
    };
    storm(0);
    storm(1);
    let days_marked = wide.map(|(k, days)| put_off(k, days));
    let dirty = r.store().writer().unwrap().dirty.clone();
    for id in &r.ids {
        dirty.rebuild(id.0);
        dirty.settle_rebuild(id.0, Ok(Some(r.synced())));
    }
    for (i, (k, days)) in wide.into_iter().enumerate() {
        let whole = put_off(k, days);
        println!(
            "{days} d, {} s | {:?} | {whole:?}",
            SERIES[k].1, days_marked[i]
        );
    }
    r.store().settle().unwrap();

    println!("\nwidth, every | first evaluation after a restart, files not cached; next fresh one");
    for (k, days) in SHAPES {
        r.close();
        forget_pages(&dir);
        r.open_store();
        r.scan();
        r.on(|_| ());
        let first = served(&r, k, days);
        println!(
            "{days} d, {} s | {first:?}, {:?}",
            SERIES[k].1,
            fresh(&r, k, days)
        );
    }

    // The set full of other series' quarter-hours and days: what the reader holds its lock for.
    println!("\nwidth | keys, days marked | the marks and the root taken: median, longest of 99");
    let dirty = r.store().writer().unwrap().dirty.clone();
    let quarter = |i: usize| base - base.rem_euclid(QUARTER) - i as i64 * QUARTER;
    for keys in [30_000, KEYS_MAX - 1] {
        let marks: Vec<(u32, i64)> = (0..keys)
            .map(|i| (1_000 + (i % 7) as u32, quarter(i)))
            .collect();
        dirty.begin(&marks);
        for days in [1, 30, 400] {
            let mut took: Vec<Duration> = (0..99)
                .map(|_| {
                    let t = Instant::now();
                    dirty.dirty_in(1_000, base - days * DAY, base).unwrap();
                    t.elapsed()
                })
                .collect();
            println!(
                "{days} d | {:?} | {:?}, {:?}",
                dirty.sizes().0,
                quantile(&mut took, 50),
                quantile(&mut took, 100)
            );
        }
        dirty.settle(&marks, Err(()));
    }
    drop(r);
    let _ = std::fs::remove_dir_all(&dir);
}
