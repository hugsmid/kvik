//! Generated histories: `live` at any time over any released prefix is what the log gave before the release.

use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;
use proptest::test_runner::{TestCaseError, TestRunner};

use super::*;
use crate::durable::read::latest;

/// Series, hours from the start, value, quality and `changed_at` of a reading, and whether it revises.
type Row = (usize, i64, u8, u8, u64, bool);

const SERIES: usize = 5;
/// Hours from the start at which every answer is asked: before facts ahead are due, between them and after.
const ASKED: [i64; 7] = [-9, -1, 0, 2, 5, 9, 30];

fn specs() -> Vec<SeriesSpec> {
    let text = |name: &str| SeriesSpec::new(name, Kind::Text, "");
    let length = IntervalLength::Fixed {
        d: Duration::from_nanos(HOUR as u64),
        phase: Duration::ZERO,
    };
    let value = ValueType::F64;
    vec![
        text("g/t/a"),
        text("g/t/b").staleness(Duration::from_nanos(2 * HOUR as u64)),
        text("g/v/a").versioned(ChangedAtKind::Version),
        text("g/v/b").versioned(ChangedAtKind::Version),
        SeriesSpec::new("g/i/energy", Kind::Interval { value, length }, "kWh"),
    ]
}

fn reading(ids: &[SeriesId], start: i64, &(s, h, v, q, c, _): &Row) -> Reading {
    let value = match (v % 4, s) {
        (3, _) => Value::Absent,
        (v, 4) => Value::F64(f64::from(v)),
        (v, _) => Value::Text(["one", "two", "three"][usize::from(v)].into()),
    };
    let quality =
        [Quality::Good, Quality::Good, Quality::Suspect, Quality::Bad][usize::from(q % 4)];
    let mut r = Reading::new(ids[s], Timestamp(start + h * HOUR), value).with_quality(quality);
    r.changed_at = (s == 2 || s == 3).then_some(c);
    r
}

/// Every series at every time asked, by one view; from the last time to the first when `back`.
fn all(reader: &Reader, ids: &[SeriesId], start: i64, back: bool) -> Vec<Live> {
    reader.refresh().unwrap();
    let r = durable(reader);
    let v = r.snapshot().unwrap();
    let mut asked = ASKED;
    if back {
        asked.reverse();
    }
    let mut out: Vec<(i64, Vec<Live>)> = asked
        .iter()
        .map(|h| {
            let of = |id: &SeriesId| latest::live(&r, &v, *id, start + h * HOUR).unwrap();
            (*h, ids.iter().map(of).collect())
        })
        .collect();
    out.sort_by_key(|(h, _)| *h);
    out.into_iter().flat_map(|(_, x)| x).collect()
}

fn put(r: &Rig, w: &Arc<Writer>, ids: &[SeriesId], start: i64, row: &Row) {
    let intent = match row {
        (0 | 1 | 4, .., true) => Intent::Revise,
        _ => Intent::Normal,
    };
    let one = [reading(ids, start, row)];
    ticking(r, || wait(w.emit(&one, intent, true).unwrap()));
}

/// `tail` emitted by `w`, which started from the log over the release: the directory it writes gives the store that
/// starts from it, and a reader, what `held`, open since before the release, gives.
fn from_its_directory(
    (r, held): (&Rig, &Reader),
    w: Arc<Writer>,
    (main, ids): (SeriesId, &[SeriesId]),
    start: i64,
    tail: &[Row],
) -> Result<Arc<Writer>, TestCaseError> {
    for row in tail {
        put(r, &w, ids, start, row);
    }
    let want = all(held, ids, start, false);
    let latest = |of: &dyn Fn(crate::SeriesKey) -> Option<Timestamp>| -> Vec<_> {
        ids.iter().map(|i| of(crate::SeriesKey::Id(*i))).collect()
    };
    let read = |x: &Reader| latest(&|k| x.series(k).unwrap().latest_t);
    let own = |w: &Writer| latest(&|k| w.series(&k).unwrap().latest_t);
    let want_t = read(held);
    prop_assert_eq!(&own(&w), &want_t, "latest_t, from the log");
    ticking(r, || emit(&w, main, 1_001, "RUN"));
    let durable_at = w.log().as_ref().unwrap().stats().durable;
    replay::await_series_directory(r, &w, durable_at);
    let w = restart(r, w, true);
    let new = open_reader(r);
    for back in [false, true] {
        let got = all(&new, ids, start, back);
        prop_assert_eq!(&got, &want, "from its directory, back {}", back);
    }
    prop_assert!(durable(&new).seeded());
    prop_assert_eq!(&read(&new), &want_t, "latest_t, a reader");
    prop_assert_eq!(&own(&w), &want_t, "latest_t, from its directory");
    Ok(w)
}

/// The history's segments, `released` of them released; returns how many series have a live fact and none in the kept
/// log.
fn run(
    segments: &[Vec<Row>],
    released: usize,
    seeded: bool,
    tail: &[Row],
) -> Result<u64, TestCaseError> {
    static N: AtomicU64 = AtomicU64::new(0);
    let name = format!("live-released-any-{}", N.fetch_add(1, Ordering::Relaxed));
    let (r, w, main) = sealed_store(&name, 0);
    let (w, ids) = define_many(&r, w, &specs());
    let start = r.clock.wall().0;
    let start = start - start.rem_euclid(HOUR);
    for (k, rows) in segments.iter().enumerate() {
        for row in rows {
            put(&r, &w, &ids, start, row);
        }
        seal_one(&r, &w, main, k);
    }
    let (held, opened) = (open_reader(&r), open_reader(&r));
    let want = all(&held, &ids, start, false);
    prop_assert_eq!(
        &all(&held, &ids, start, true),
        &want,
        "the log alone, asked back"
    );

    delivered(&w);
    let gone = compact_and_release(&r, &w, released, true);
    emit(&w, main, 1_000, "ABOVE");
    unlink(&r, &gone);
    if !seeded {
        void(&r);
    }
    let same = |of: &str, reader: &Reader| {
        for back in [false, true] {
            prop_assert_eq!(
                &all(reader, &ids, start, back),
                &want,
                "{}, back {}",
                of,
                back
            );
        }
        Ok(())
    };
    same("held", &held)?;
    same("opened before", &opened)?;
    same("new", &open_reader(&r))?;
    let w = restart(&r, w, seeded);
    same("held, after a restart", &held)?;
    same("new, after a restart", &open_reader(&r))?;
    let w = if seeded {
        w
    } else {
        from_its_directory((&r, &held), w, (main, &ids), start, tail)?
    };
    w.shutdown().unwrap();

    let last = &want[want.len() - SERIES..];
    let kept = |s: usize| segments[released..].iter().flatten().any(|row| row.0 == s);
    let quiet = (0..SERIES).filter(|s| matches!(last[*s], Live::Value(_)) && !kept(*s));
    Ok(quiet.count() as u64)
}

#[test]
fn live_over_any_release_equals_live_before_it() {
    // Each case opens two stores and several readers: a quarter of the configured cases.
    let cases = (ProptestConfig::default().cases / 4).max(16);
    let mut runner = TestRunner::new(ProptestConfig {
        cases,
        failure_persistence: None,
        ..ProptestConfig::default()
    });
    let row = (
        0..SERIES,
        -8i64..12,
        any::<u8>(),
        any::<u8>(),
        0u64..4,
        any::<bool>(),
    );
    let tail = prop::collection::vec(row.clone(), 0..5);
    let segment = prop::collection::vec(row, 0..7);
    let history = prop::collection::vec(segment, 4).prop_flat_map(move |s| {
        let released = 1..s.len();
        (Just(s), released, any::<bool>(), tail.clone())
    });
    let quiet = AtomicU64::new(0);
    let ran = runner.run(&history, |(segments, released, seeded, tail)| {
        let n = run(&segments, released, seeded, &tail)?;
        quiet.fetch_add(n, Ordering::Relaxed);
        Ok(())
    });
    if let Err(e) = ran {
        panic!("{e}");
    }
    let quiet = quiet.into_inner();
    // Below 64 cases the share alone is missed by about one random run in twenty.
    let least = if cases < 64 { 1 } else { cases / 2 };
    assert!(
        quiet >= u64::from(least),
        "{quiet} quiet series in {cases} cases"
    );
}
