//! Only queries run (Q-11281), and a deep statement is an error, never an abort (Q-11282).

mod common;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use common::{BACKENDS, at, block_on, fixture, lit, render, sql, start};
use kvik::env::{Env, ManualClock, MemFs};
use kvik::{
    CompactionConfig, Kind, LogConfig, Reader, ReaderConfig, Reading, SeriesSpec, Store,
    StoreConfig, Value, ValueType,
};
use kvik_sql::SqlError;

#[test]
fn statements_that_are_not_queries_are_refused_before_anything_runs() {
    let path = std::env::temp_dir().join(format!("kvik-sql-copy-{}.csv", std::process::id()));
    let p = path.display();
    for b in BACKENDS {
        let f = fixture(b, "not-queries");
        let r = f.store.reader();
        for (q, kind) in [
            (
                format!("COPY (SELECT series_id FROM series) TO '{p}' STORED AS CSV"),
                "COPY",
            ),
            (
                format!("EXPLAIN COPY (SELECT 1) TO '{p}' STORED AS CSV"),
                "COPY",
            ),
            (
                "CREATE TABLE t AS SELECT 1 AS x".into(),
                "CreateMemoryTable",
            ),
            (
                "CREATE VIEW v AS SELECT series_id FROM series".into(),
                "CreateView",
            ),
            (
                format!("CREATE EXTERNAL TABLE e STORED AS CSV LOCATION '{p}'"),
                "CreateExternalTable",
            ),
            ("DROP TABLE facts".into(), "DropTable"),
            ("CREATE SCHEMA s".into(), "CreateCatalogSchema"),
            (
                "INSERT INTO facts (series_id) VALUES (1)".into(),
                "Insert Into",
            ),
            ("DELETE FROM facts WHERE series_id = 1".into(), "Delete"),
            (
                "UPDATE facts SET series_id = 2 WHERE series_id = 1".into(),
                "Update",
            ),
            (
                "SET datafusion.execution.batch_size = 1".into(),
                "SetVariable",
            ),
            ("PREPARE p AS SELECT 1".into(), "Prepare"),
        ] {
            match sql().query(&r, &q) {
                Err(SqlError::NotAQuery { statement }) => assert_eq!(statement, kind, "{q}"),
                other => panic!("{q}: {other:?}"),
            }
        }
        for q in ["BEGIN TRANSACTION", "COMMIT", "SHOW ALL"] {
            assert!(sql().query(&r, q).is_err(), "{q}");
        }
        assert!(!path.exists());
        assert!(sql().query(&r, "SELECT * FROM series").unwrap().stats.rows > 0);
    }
}

#[test]
fn queries_explain_and_ctes_run() {
    let f = fixture(kvik::Backend::Durable, "queries-run");
    let r = f.store.reader();
    let window = format!("t >= {} AND t < {}", lit(0), lit(60));
    for q in [
        "SELECT series_id FROM series".to_owned(),
        format!("WITH w AS (SELECT * FROM facts WHERE {window}) SELECT count(*) FROM w"),
        format!("EXPLAIN SELECT * FROM facts WHERE {window}"),
        format!("EXPLAIN ANALYZE SELECT * FROM facts WHERE {window}"),
        "SELECT series_id FROM series WHERE series_id IN (SELECT series_id FROM latest)".into(),
        "VALUES (1), (2)".into(),
    ] {
        assert!(sql().query(&r, &q).unwrap().stats.rows > 0, "{q}");
    }
}

#[test]
fn a_reference_to_a_file_is_not_a_table() {
    let f = fixture(kvik::Backend::Durable, "file-table");
    let r = f.store.reader();
    let path = std::env::temp_dir().join(format!("kvik-sql-read-{}.csv", std::process::id()));
    std::fs::write(&path, "a\n1\n").unwrap();
    let got = sql().query(&r, &format!("SELECT * FROM '{}'", path.display()));
    std::fs::remove_file(&path).unwrap();
    assert!(matches!(got, Err(SqlError::Engine(_))), "{got:?}");
}

#[test]
fn a_deep_expression_is_refused_before_it_is_parsed_never_an_abort() {
    let f = fixture(kvik::Backend::Durable, "deep");
    let r = f.store.reader();
    let sum = vec!["1"; 5_000].join(" + ");
    let ors = (0..6_000)
        .map(|n| format!("series_id = {n}"))
        .collect::<Vec<_>>()
        .join(" OR ");
    let casts = format!("SELECT 1{}", "::BIGINT".repeat(2_000));
    for q in [
        format!("SELECT {sum}"),
        format!("SELECT series_id FROM series WHERE {ors}"),
        casts,
    ] {
        match sql().query(&r, &q) {
            Err(SqlError::TooComplex { limit: 1_024, .. }) => {}
            other => panic!("{}: {other:?}", &q[..40]),
        }
    }
}

#[test]
fn a_statement_at_the_operator_limit_runs_and_one_above_is_refused() {
    let f = fixture(kvik::Backend::Durable, "at-limit");
    let r = f.store.reader();
    // SELECT and 1,023 plus signs.
    let at = format!("SELECT {}", vec!["1"; 1_024].join(" + "));
    assert_eq!(sql().query(&r, &at).unwrap().stats.rows, 1);
    match sql().query(&r, &format!("{at} + 1")) {
        Err(SqlError::TooComplex { operators, limit }) => {
            assert_eq!((operators, limit), (1_025, 1_024))
        }
        other => panic!("{other:?}"),
    }
    let casts = format!("SELECT 1{}", "::BIGINT".repeat(511));
    assert_eq!(sql().query(&r, &casts).unwrap().stats.rows, 1);
    let ids = (0..2_000)
        .map(|n| n.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let long_list = format!("SELECT series_id FROM series WHERE series_id IN ({ids})");
    assert!(sql().query(&r, &long_list).unwrap().stats.rows > 0);
}

fn tables(n: usize, join: &str) -> String {
    let from = (0..n)
        .map(|i| format!("series a{i}"))
        .collect::<Vec<_>>()
        .join(join);
    format!("EXPLAIN SELECT 1 FROM {from}")
}

#[test]
fn a_long_from_list_is_refused_before_it_is_planned_never_an_abort() {
    let f = fixture(kvik::Backend::Durable, "wide");
    let r = f.store.reader();
    let derived = (0..1_100)
        .map(|i| format!("(SELECT 1) s{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    for q in [
        tables(5_000, ", "),
        tables(1_024, " CROSS JOIN "),
        format!("SELECT 1 FROM {derived}"),
    ] {
        let started = std::time::Instant::now();
        match sql().query(&r, &q) {
            Err(SqlError::TooComplex { limit: 1_024, .. }) => {}
            other => panic!("{}: {other:?}", &q[..40]),
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }
}

#[test]
fn a_from_list_at_the_limit_plans_and_one_above_is_refused() {
    let f = fixture(kvik::Backend::Durable, "wide-at-limit");
    let r = f.store.reader();
    // 1,023 tables and the query itself.
    assert!(sql().query(&r, &tables(1_023, ", ")).is_ok());
    match sql().query(&r, &tables(1_024, ", ")) {
        Err(SqlError::TooComplex { operators, limit }) => {
            assert_eq!((operators, limit), (1_025, 1_024))
        }
        other => panic!("{other:?}"),
    }
}

/// A reader of a shut store whose tree holds a day of readings; `lost`: those of one batch, the greatest, are then
/// damaged. Without it the batch was never there.
fn a_day(lost: bool) -> Reader {
    let clock = ManualClock::new(start());
    let fs = MemFs::new();
    let mut env = Env::test(clock);
    env.fs = Arc::new(fs.clone());
    let mut log = LogConfig::default();
    log.segment_size = 16 << 20;
    let dir = format!("kvik-sql-test/durable/found-loss-{lost}");
    let config = StoreConfig::new(&dir, "Etc/UTC")
        .create_if_missing(true)
        .compaction(CompactionConfig::default().enabled(false))
        .log(log)
        .env(env.clone());
    let store = block_on(Store::open(config)).unwrap();
    let value = ValueType::F64;
    let spec = SeriesSpec::new("site/a/power", Kind::Gauge { value }, "W")
        .expected_interval(Duration::from_secs(30));
    let id = block_on(store.define_series(spec)).unwrap();
    let emit = |rs: Vec<Reading>| block_on(store.emit(&rs)).unwrap();
    let of = |v: f64, secs: i64| Reading::new(id, at(-secs), Value::F64(v));
    emit(
        (1..=100)
            .map(|k| of(k as f64, 4 * 3_600 + k * 60))
            .collect(),
    );
    let peak = 1_204.25f64;
    if lost {
        emit(vec![of(peak, 7 * 3_600), of(peak, 3 * 3_600)]);
    }
    emit(vec![of(5.0, 2 * 3_600)]);
    store.settle().unwrap();
    block_on(store.shutdown()).unwrap();
    assert!(
        !kvik::env::Fs::read_dir(&fs, &Path::new(&dir).join("tree"))
            .unwrap()
            .is_empty()
    );
    let mut damaged = 0;
    let bytes = peak.to_bits().to_le_bytes();
    for p in fs
        .paths()
        .iter()
        .filter(|p| p.starts_with(Path::new(&dir).join("log")))
    {
        let b = fs.read(p).unwrap_or_default();
        if let Some(at) = b.windows(8).position(|x| x == bytes) {
            fs.poke(p, at, &[b[at] ^ 0xFF]);
            damaged += 1;
        }
    }
    assert_eq!(damaged, usize::from(lost));
    Reader::open(ReaderConfig::new(&dir).env(env)).unwrap()
}

/// Spec §5.6: the reader finds the damage as it reads the log, so no stored node answers for it.
#[test]
fn a_window_and_buckets_over_found_damage_give_what_the_facts_give() {
    let (whole, damaged) = (a_day(false), a_day(true));
    // A window of less than a week is read from facts whatever the tree holds.
    let (from, to) = (lit(-8 * 86_400), lit(0));
    for (q, rows) in [
        (
            format!("SELECT * FROM window('site/a/power', {from}, {to}, 'max')"),
            "| 101 ",
        ),
        (
            format!("SELECT * FROM window('site/a/power', {from}, {to}, 'count')"),
            "| 101 ",
        ),
        (
            format!("SELECT * FROM buckets('site/a/power', {from}, {to}, 12)"),
            "| 100.0 ",
        ),
    ] {
        let got = render(&damaged, &q);
        assert!(got.contains(rows), "{q}: {got}");
        assert_eq!(got, render(&whole, &q), "{q}");
    }
    assert_eq!(damaged.losses().len(), 1);
}
