//! Differential oracle: each table and function equals the native call at one snapshot, row for row, over generated
//! selections, ranges, views and bucket and window edges.

mod common;

use std::sync::LazyLock;

use common::{BACKENDS, Fixture, at, fixture, lit, sql};
use kvik::{
    Aggregate, ChartData, Live, Query, ReadAnswer, Reader, Resolution, Select, Selection, SeriesId,
    Snapshot, TimeRange, Value, View, Window,
};
use kvik_sql::SqlError;
use kvik_sql::datafusion::arrow::array::{Array, AsArray, RecordBatch};
use kvik_sql::datafusion::arrow::datatypes::{
    Float64Type, Int64Type, TimestampNanosecondType, UInt8Type, UInt16Type, UInt32Type, UInt64Type,
};
use proptest::prelude::*;

struct World {
    f: Fixture,
    r: Reader,
}

static WORLDS: LazyLock<Vec<World>> = LazyLock::new(|| {
    BACKENDS
        .into_iter()
        .map(|b| {
            let f = fixture(b, "oracle");
            let r = f.store.reader();
            World { f, r }
        })
        .collect()
});

fn col<'a>(b: &'a RecordBatch, name: &str) -> &'a dyn Array {
    b.column_by_name(name)
        .unwrap_or_else(|| panic!("{name}"))
        .as_ref()
}

fn u32s(b: &RecordBatch, n: &str, i: usize) -> Option<u32> {
    let c = col(b, n).as_primitive::<UInt32Type>();
    c.is_valid(i).then(|| c.value(i))
}
fn u64s(b: &RecordBatch, n: &str, i: usize) -> Option<u64> {
    let c = col(b, n).as_primitive::<UInt64Type>();
    c.is_valid(i).then(|| c.value(i))
}
fn i64s(b: &RecordBatch, n: &str, i: usize) -> Option<i64> {
    let c = col(b, n).as_primitive::<Int64Type>();
    c.is_valid(i).then(|| c.value(i))
}
fn tss(b: &RecordBatch, n: &str, i: usize) -> Option<i64> {
    let c = col(b, n).as_primitive::<TimestampNanosecondType>();
    c.is_valid(i).then(|| c.value(i))
}
fn f64s(b: &RecordBatch, n: &str, i: usize) -> Option<u64> {
    let c = col(b, n).as_primitive::<Float64Type>();
    c.is_valid(i).then(|| c.value(i).to_bits())
}
fn bools(b: &RecordBatch, n: &str, i: usize) -> Option<bool> {
    let c = col(b, n).as_boolean();
    c.is_valid(i).then(|| c.value(i))
}
fn strs(b: &RecordBatch, n: &str, i: usize) -> Option<String> {
    let c = col(b, n).as_string::<i32>();
    c.is_valid(i).then(|| c.value(i).to_owned())
}
fn u8s(b: &RecordBatch, n: &str, i: usize) -> Option<u8> {
    let c = col(b, n).as_primitive::<UInt8Type>();
    c.is_valid(i).then(|| c.value(i))
}

fn u16s(b: &RecordBatch, n: &str, i: usize) -> Option<u16> {
    let c = col(b, n).as_primitive::<UInt16Type>();
    c.is_valid(i).then(|| c.value(i))
}

/// A fact's identity and payload: series, t, position, received, value per type, quality, flags.
type FactKey = (
    u32,
    i64,
    u32,
    u64,
    i64,
    Option<u64>,
    Option<(i64, Option<u8>)>,
    Option<bool>,
    Option<u16>,
    Option<String>,
    String,
    [bool; 7],
);

fn fact_rows(batches: &[RecordBatch]) -> Vec<FactKey> {
    let mut out = Vec::new();
    for b in batches {
        for i in 0..b.num_rows() {
            let fl = [
                "future",
                "late",
                "revise",
                "host_time",
                "unsynced_clock",
                "no_value",
                "rounded",
            ]
            .map(|n| bools(b, n, i).unwrap());
            out.push((
                u32s(b, "series_id", i).unwrap(),
                tss(b, "t", i).unwrap(),
                u32s(b, "generation", i).unwrap(),
                u64s(b, "sequence", i).unwrap(),
                tss(b, "received_at", i).unwrap(),
                f64s(b, "value", i),
                i64s(b, "decimal_units", i).map(|u| (u, u8s(b, "stored_scale", i))),
                bools(b, "value_bool", i),
                u16s(b, "value_state", i),
                strs(b, "value_text", i),
                strs(b, "quality", i).unwrap(),
                fl,
            ));
        }
    }
    out.sort_by_key(|a| (a.1, a.0, a.2, a.3));
    out
}

fn quality_name(q: kvik::Quality) -> String {
    format!("{q:?}").to_ascii_lowercase()
}

fn native_fact(f: &kvik::Fact) -> FactKey {
    let fl = f.flags;
    (
        f.series.0,
        f.t.0,
        f.position.generation,
        f.position.sequence,
        f.received_at.0,
        match f.value {
            Value::F64(_) | Value::Decimal { .. } => number(&f.value),
            _ => None,
        },
        match f.value {
            Value::Decimal { units, scale } => Some((units, Some(scale))),
            _ => None,
        },
        match f.value {
            Value::Bool(b) => Some(b),
            _ => None,
        },
        match f.value {
            Value::State(s) => Some(s),
            _ => None,
        },
        match &f.value {
            Value::Text(t) => Some(t.clone()),
            _ => None,
        },
        quality_name(f.quality),
        [
            fl.future,
            fl.late,
            fl.revise,
            fl.host_time,
            fl.unsynced_clock,
            fl.no_value,
            fl.rounded,
        ],
    )
}

fn view_sql(w: &World, v: u8) -> (String, View) {
    match v {
        0 => ("facts".into(), View::Current),
        1 => (
            format!(
                "facts_as_of({}, {})",
                w.f.first.generation, w.f.first.sequence
            ),
            View::AsOf(w.f.first),
        ),
        2 => (
            format!(
                "facts_as_of_time(TIMESTAMP '{}')",
                jiff::Timestamp::from_nanosecond(w.f.between.0.into()).unwrap()
            ),
            View::AsOfTime(w.f.between),
        ),
        _ => ("facts_history()".into(), View::History),
    }
}

fn ids_list(ids: &[u32]) -> String {
    ids.iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

fn check_facts(w: &World, ids: &[u32], from: i64, to: i64, v: u8) {
    let (table, view) = view_sql(w, v);
    let q = format!(
        "SELECT * FROM {table} WHERE series_id IN ({}) AND t >= {} AND t < {}",
        ids_list(ids),
        lit(from),
        lit(to)
    );
    let got = fact_rows(&sql().query(&w.r, &q).unwrap().batches);
    let snap = w.r.snapshot().unwrap();
    let sel = Selection::new([Select::Ids(ids.iter().copied().map(SeriesId).collect())]);
    let query = Query::Facts {
        sel,
        range: TimeRange::new(at(from), at(to)),
        view,
    };
    let ReadAnswer::Facts(facts) = snap.read(&query).unwrap() else {
        panic!("not facts")
    };
    let mut want: Vec<FactKey> = facts.map(|f| native_fact(&f.unwrap())).collect();
    want.sort_by_key(|a| (a.1, a.0, a.2, a.3));
    assert_eq!(got, want, "{q}");
}

/// An aggregate's arguments as written in `window(…)`, and the native aggregate.
fn aggregate(i: u8) -> (&'static str, Aggregate) {
    match i % 11 {
        0 => ("'avg'", Aggregate::Avg),
        1 => ("'sum'", Aggregate::Sum),
        2 => ("'integral'", Aggregate::Integral),
        3 => ("'min'", Aggregate::Min),
        4 => ("'max'", Aggregate::Max),
        5 => ("'count'", Aggregate::Count),
        6 => ("'increase'", Aggregate::Increase),
        7 => ("'rate'", Aggregate::Rate),
        8 => ("'last'", Aggregate::Last),
        9 => (
            "'time_in_state', true",
            Aggregate::TimeInState(Value::Bool(true)),
        ),
        _ => (
            "'time_in_state', 2",
            Aggregate::TimeInState(Value::State(2)),
        ),
    }
}

fn number(v: &Value) -> Option<u64> {
    match v {
        Value::F64(x) => Some(x.to_bits()),
        Value::Decimal { units, scale } => {
            Some((*units as f64 / 10f64.powi(i32::from(*scale))).to_bits())
        }
        Value::Bool(b) => Some(f64::from(u8::from(*b)).to_bits()),
        Value::State(s) => Some(f64::from(*s).to_bits()),
        _ => None,
    }
}

/// `Ok(rows)` or the native error's text.
type Outcome<T> = Result<T, String>;

fn sql_outcome<T>(r: &Reader, q: &str, rows: impl Fn(&[RecordBatch]) -> T) -> Outcome<T> {
    match sql().query(r, q) {
        Ok(a) => Ok(rows(&a.batches)),
        Err(SqlError::Query(e)) => Err(format!("{e:?}")),
        Err(e) => panic!("{q}: {e}"),
    }
}

type WindowKey = (
    Option<u64>,
    Option<String>,
    u64,
    u64,
    u64,
    i64,
    i64,
    [bool; 6],
);
const FLAGS: [&str; 6] = [
    "restoring",
    "approximate_edges",
    "apportioned",
    "displaced",
    "summary_stale",
    "rate_flagged",
];

fn check_window(w: &World, id: SeriesId, from: i64, to: i64, a: u8) {
    let (name, agg) = aggregate(a);
    let q = format!(
        "SELECT * FROM window({}, {}, {}, {name})",
        id.0,
        lit(from),
        lit(to)
    );
    let got = sql_outcome(&w.r, &q, |b| {
        assert_eq!(b.iter().map(RecordBatch::num_rows).sum::<usize>(), 1);
        let b = &b[0];
        (
            f64s(b, "value", 0),
            strs(b, "value_text", 0),
            u64s(b, "count", 0).unwrap(),
            f64s(b, "coverage_s", 0).unwrap(),
            f64s(b, "coverage_fraction", 0).unwrap(),
            tss(b, "from", 0).unwrap(),
            tss(b, "to", 0).unwrap(),
            FLAGS.map(|n| bools(b, n, 0).unwrap()),
        )
    });
    let snap: Snapshot = w.r.snapshot().unwrap();
    let want: Outcome<WindowKey> = snap
        .window(id, Window::absolute(at(from)..at(to)), agg)
        .map(|r| {
            let (value, text) = match &r.value {
                Some(kvik::Aggregated::Number(x)) => (Some(x.to_bits()), None),
                Some(kvik::Aggregated::Value(v)) => (
                    number(v),
                    match v {
                        Value::Text(t) => Some(t.clone()),
                        _ => None,
                    },
                ),
                _ => (None, None),
            };
            let f = r.flags;
            (
                value,
                text,
                r.count,
                r.coverage.as_secs_f64().to_bits(),
                r.coverage_fraction.to_bits(),
                r.from.0,
                r.to.0,
                [
                    f.restoring,
                    f.approximate_edges,
                    f.apportioned,
                    f.displaced,
                    f.summary_stale,
                    f.rate_flagged,
                ],
            )
        })
        .map_err(|e| format!("{e:?}"));
    assert_eq!(got, want, "{q}");
}

type BucketKey = (
    bool,
    i64,
    Option<i64>,
    Option<u64>,
    Option<u64>,
    Option<u64>,
    Option<u64>,
    Option<u64>,
    Option<u64>,
);

fn check_buckets(w: &World, id: SeriesId, from: i64, to: i64, points: usize) {
    let q = format!(
        "SELECT * FROM buckets({}, {}, {}, {points})",
        id.0,
        lit(from),
        lit(to)
    );
    let got = sql_outcome(&w.r, &q, |bs| {
        let mut out: Vec<BucketKey> = Vec::new();
        for b in bs {
            for i in 0..b.num_rows() {
                out.push((
                    bools(b, "raw", i).unwrap(),
                    tss(b, "from", i).unwrap(),
                    tss(b, "to", i),
                    u64s(b, "count", i),
                    f64s(b, "min", i),
                    f64s(b, "max", i),
                    f64s(b, "mean", i),
                    f64s(b, "sum", i),
                    f64s(b, "value", i),
                ));
            }
        }
        out
    });
    let snap = w.r.snapshot().unwrap();
    let want: Outcome<Vec<BucketKey>> = snap
        .buckets(
            id,
            at(from)..at(to),
            Resolution::Auto { max_points: points },
        )
        .map(|c| match c {
            ChartData::Facts(f) => f
                .iter()
                .map(|f| {
                    (
                        true,
                        f.t.0,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        number(&f.value),
                    )
                })
                .collect(),
            ChartData::Buckets { buckets, .. } => buckets
                .iter()
                .map(|b| {
                    (
                        false,
                        b.from.0,
                        Some(b.to.0),
                        Some(b.count),
                        b.min.as_ref().and_then(number),
                        b.max.as_ref().and_then(number),
                        b.mean.map(f64::to_bits),
                        b.sum.map(f64::to_bits),
                        None,
                    )
                })
                .collect(),
            _ => panic!("unknown chart data"),
        })
        .map_err(|e| format!("{e:?}"));
    assert_eq!(got, want, "{q}");
}

#[test]
fn latest_equals_the_native_latest_read_for_every_selection() {
    for w in WORLDS.iter() {
        for ids in [vec![1], vec![2, 4], vec![1, 2, 3, 4], vec![3, 9]] {
            let q = format!(
                "SELECT * FROM latest WHERE series_id IN ({}) ORDER BY series_id",
                ids_list(&ids)
            );
            let a = sql().query(&w.r, &q).unwrap();
            let mut got = Vec::new();
            for b in &a.batches {
                for i in 0..b.num_rows() {
                    got.push((
                        u32s(b, "series_id", i).unwrap(),
                        strs(b, "state", i).unwrap(),
                        bools(b, "stale", i),
                        tss(b, "t", i),
                        u64s(b, "sequence", i),
                    ));
                }
            }
            let sel = Selection::new([Select::Ids(ids.iter().copied().map(SeriesId).collect())]);
            let ReadAnswer::Latest(native) =
                w.r.snapshot().unwrap().read(&Query::Latest(sel)).unwrap()
            else {
                panic!("not latest")
            };
            let mut want: Vec<_> = native
                .iter()
                .map(|(id, l)| match l {
                    Live::Value(v) => (
                        id.0,
                        "value".to_owned(),
                        Some(v.stale),
                        Some(v.fact.t.0),
                        Some(v.fact.position.sequence),
                    ),
                    Live::None => (id.0, "none".to_owned(), None, None, None),
                    _ => (id.0, "unknown".to_owned(), None, None, None),
                })
                .collect();
            want.sort_by_key(|r| r.0);
            assert_eq!(got, want, "{q}");
        }
    }
}

#[test]
fn series_equals_the_native_registry_read() {
    for w in WORLDS.iter() {
        let a = sql()
            .query(&w.r, "SELECT * FROM series ORDER BY series_id")
            .unwrap();
        let snap = w.r.snapshot().unwrap();
        let ids = snap.select(&Selection::all()).unwrap();
        let mut got = Vec::new();
        for b in &a.batches {
            for i in 0..b.num_rows() {
                got.push((
                    u32s(b, "series_id", i).unwrap(),
                    strs(b, "series_name", i).unwrap(),
                    tss(b, "latest_t", i),
                    u64s(b, "facts", i).unwrap(),
                ));
            }
        }
        let want: Vec<_> = ids
            .iter()
            .map(|id| {
                let i = snap.series(*id).unwrap();
                (
                    id.0,
                    i.name,
                    i.latest_t.map(|t| t.0),
                    snap.fact_count(*id).unwrap(),
                )
            })
            .collect();
        assert_eq!(got, want);
    }
}

#[test]
fn a_retired_series_is_never_a_member_by_id_or_by_name() {
    for w in WORLDS.iter() {
        let old = w.f.old.0;
        for q in [
            format!("SELECT * FROM series WHERE series_id = {old}"),
            format!("SELECT * FROM latest WHERE series_id = {old}"),
            format!(
                "SELECT * FROM facts WHERE series_id = {old} AND t >= {} AND t < {}",
                lit(0),
                lit(60)
            ),
            "SELECT * FROM facts_history() WHERE series_name = 'site/c/old'".into(),
            "SELECT * FROM series WHERE series_name = 'site/c/old'".into(),
        ] {
            let a = sql().query(&w.r, &q).unwrap();
            assert_eq!(a.stats.rows, 0, "{q}");
        }
        let snap = w.r.snapshot().unwrap();
        assert!(!snap.select(&Selection::all()).unwrap().contains(&w.f.old));
        assert!(snap.series(w.f.old).unwrap().retired_at.is_some());
    }
}

#[test]
fn a_window_over_an_empty_or_reversed_span_answers_as_the_native_call() {
    for w in WORLDS.iter() {
        for (from, to) in [(10, 10), (30, 10), (-20, -10), (70, 90)] {
            check_window(w, w.f.power, from, to, 0);
            check_buckets(w, w.f.power, from, to, 3);
        }
        check_buckets(w, w.f.power, 0, 60, 0);
    }
}

fn numeric(w: &World) -> [SeriesId; 4] {
    [w.f.power, w.f.energy, w.f.door, w.f.mode]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(std::env::var("PROPTEST_CASES").ok().and_then(|c| c.parse().ok()).unwrap_or(64)))]

    #[test]
    fn facts_equal_the_native_read_for_generated_selections_ranges_and_views(
        backend in 0usize..2,
        ids in proptest::sample::subsequence(vec![1u32, 2, 3, 4, 5, 6, 9], 1..=7),
        from in -10i64..75,
        len in 1i64..80,
        view in 0u8..4,
    ) {
        check_facts(&WORLDS[backend], &ids, from, from + len, view);
    }

    #[test]
    fn windows_equal_the_native_call_at_generated_edges(
        backend in 0usize..2,
        series in 0usize..4,
        from in -10i64..80,
        to in -10i64..80,
        agg in 0u8..11,
    ) {
        let w = &WORLDS[backend];
        let id = numeric(w)[series];
        check_window(w, id, from, to, agg);
    }

    #[test]
    fn buckets_equal_the_native_call_at_generated_edges(
        backend in 0usize..2,
        series in 0usize..4,
        from in -10i64..80,
        to in -10i64..80,
        points in 0usize..30,
    ) {
        let w = &WORLDS[backend];
        let id = numeric(w)[series];
        check_buckets(w, id, from, to, points);
    }
}
