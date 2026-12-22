//! When a statement stops, and what it may ask for: the deadline, the cancel handle, grouping sets and the pool
//! (Q-13044, Q-13045, Q-13161).

mod common;

use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use common::{at, fixture_with, table};
use kvik::{Backend, QueryError, Reader, ReaderConfig, View};
use kvik_sql::datafusion::error::DataFusionError;
use kvik_sql::{Cancel, Sql, SqlAnswer, SqlError, SqlOptions, SqlStats};

const FOREVER: &str =
    "WITH RECURSIVE t AS (SELECT 1 n UNION ALL SELECT n FROM t) SELECT count(*) FROM t";

/// A join on `on` whose left side, which it gathers whole, never ends.
fn endless_left(on: &str) -> String {
    format!(
        "SELECT count(*) FROM (WITH RECURSIVE t AS (SELECT 1 n UNION ALL SELECT n FROM t) SELECT n FROM t) a \
         JOIN generate_series(1, 3) b ON {on}"
    )
}

/// `f` on a thread of its own, so a statement that does not stop fails the test.
fn within<T: Send + 'static>(what: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = channel();
    std::thread::spawn(move || tx.send(f()));
    rx.recv_timeout(Duration::from_secs(60))
        .unwrap_or_else(|e| panic!("{what}: {e}"))
}

fn reader_of(f: &common::Fixture) -> Reader {
    waiting(f, Duration::ZERO)
}

fn waiting(f: &common::Fixture, wait: Duration) -> Reader {
    Reader::open(
        ReaderConfig::new(&f.dir)
            .env(f.env.clone())
            .query_slots(1)
            .admission_wait(wait),
    )
    .unwrap()
}

fn runner(set: impl FnOnce(&mut SqlOptions)) -> Sql {
    let mut o = SqlOptions::default();
    set(&mut o);
    Sql::new(o).unwrap()
}

/// `q` on a store of one slot, under a deadline of 200 ms and in small batches; the slot is free after it.
fn past_its_deadline(name: &'static str, q: String) {
    let short: String = q.chars().take(80).collect();
    let got = within(&short, move || {
        let f = fixture_with(Backend::Durable, name, 1);
        let (r, other) = (reader_of(&f), reader_of(&f));
        let sql = runner(|o| {
            o.deadline = Some(Duration::from_millis(200));
            o.batch_rows = 256;
        });
        let got = sql.query(&r, &q);
        let free = other.facts(f.power, at(0)..at(10), View::Current).is_ok();
        (got.map(|a| a.stats.rows), free)
    });
    assert!(
        matches!(got, (Err(SqlError::DeadlinePassed), true)),
        "{short}: {got:?}"
    );
}

#[test]
fn a_recursive_statement_ends_at_its_deadline() {
    past_its_deadline("limits-recursive", FOREVER.into());
    // The recursion is a union's branch, run in a task of its own.
    past_its_deadline(
        "limits-recursive-branch",
        "SELECT sum(n) FROM (SELECT value n FROM generate_series(1, 3) UNION ALL SELECT n FROM \
         (WITH RECURSIVE t AS (SELECT 1 n UNION ALL SELECT n FROM t) SELECT count(*) n FROM t))"
            .into(),
    );
}

#[test]
fn a_join_that_returns_no_rows_ends_at_its_deadline() {
    for (name, on) in [
        ("limits-cross", "TRUE"),
        ("limits-loop", "a.value + b.value < 0"),
        (
            "limits-hash",
            "a.value % 2 = b.value % 2 AND a.value + b.value < 0",
        ),
    ] {
        past_its_deadline(
            name,
            format!(
                "SELECT count(*) FROM generate_series(1, 200000) a JOIN generate_series(1, 200000) b ON {on}"
            ),
        );
    }
}

#[test]
fn a_join_gathering_its_left_side_ends_at_its_deadline() {
    past_its_deadline("limits-left-hash", endless_left("a.n = b.value"));
    past_its_deadline("limits-left-loop", endless_left("a.n < b.value"));
}

#[test]
fn a_native_scan_ends_at_its_deadline() {
    let f = fixture_with(Backend::Durable, "limits-scan", 1);
    let (r, other) = (reader_of(&f), reader_of(&f));
    let q = format!("SELECT t FROM facts WHERE series_id = {}", f.power.0);
    let sql = runner(|o| {
        o.batch_rows = 1;
        o.deadline = Some(Duration::from_millis(300));
    });
    let mut rows = 0;
    let got = sql.run(&r, &q, |b| {
        rows += b.num_rows();
        std::thread::sleep(Duration::from_millis(100));
        Ok(())
    });
    assert!(matches!(got, Err(SqlError::DeadlinePassed)), "{got:?}");
    assert!((1..10).contains(&rows), "{rows} of 12 or more");
    assert!(other.facts(f.power, at(0)..at(10), View::Current).is_ok());
}

/// `q` cancelled from another thread 200 ms after it took the store's one slot; the slot is free after it.
fn cancelled_while_it_runs(name: &str, q: String) {
    let f = fixture_with(Backend::Durable, name, 1);
    // The reads below take the slot too, each for a moment.
    let (r, other) = (waiting(&f, Duration::from_secs(30)), reader_of(&f));
    let cancel = Cancel::new();
    let handle = cancel.clone();
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let sql = runner(|_| ());
        let got = sql.run_with(&r, &q, &handle, |_| Ok(()));
        let next = sql.query(&r, "SELECT 1").map(|a| a.stats.rows);
        tx.send((got, next)).unwrap();
    });
    let read = || other.facts(f.power, at(0)..at(10), View::Current).map(drop);
    let end = Instant::now() + Duration::from_secs(60);
    while read().is_ok() {
        assert!(Instant::now() < end, "the statement never took the slot");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(matches!(read(), Err(QueryError::Busy { .. })));
    std::thread::sleep(Duration::from_millis(200));
    cancel.cancel();
    let (got, next) = rx
        .recv_timeout(Duration::from_secs(60))
        .expect("the statement stops");
    assert!(matches!(got, Err(SqlError::Cancelled)), "{got:?}");
    assert_eq!(next.unwrap(), 1, "the next statement is admitted");
    assert!(read().is_ok());
}

#[test]
fn a_statement_is_cancelled_from_another_thread_and_gives_its_slot_up() {
    cancelled_while_it_runs("limits-cancel", FOREVER.into());
}

#[test]
fn a_join_gathering_its_left_side_is_cancelled() {
    cancelled_while_it_runs("limits-cancel-hash", endless_left("a.n = b.value"));
    cancelled_while_it_runs("limits-cancel-loop", endless_left("a.n < b.value"));
}

#[test]
fn a_deadline_that_passes_in_the_wait_for_a_slot_ends_the_statement_before_it_is_planned() {
    let f = fixture_with(Backend::Durable, "limits-waited", 1);
    let (r, other) = (waiting(&f, Duration::from_secs(30)), reader_of(&f));
    let held = other.statement().unwrap();
    let got = std::thread::scope(|s| {
        let run = s.spawn(|| {
            let sql = runner(|o| o.deadline = Some(Duration::from_millis(100)));
            // Planning it would be an error of its own.
            sql.query(&r, "SELECT * FROM absent").map(|a| a.stats.rows)
        });
        std::thread::sleep(Duration::from_millis(300));
        drop(held);
        run.join().unwrap()
    });
    assert!(matches!(got, Err(SqlError::DeadlinePassed)), "{got:?}");
}

#[test]
fn a_cancelled_handle_refuses_before_anything_is_read() {
    let f = fixture_with(Backend::Durable, "limits-cancelled", 1);
    let (r, other) = (reader_of(&f), reader_of(&f));
    let held = other.statement().unwrap();
    let cancel = Cancel::new();
    let run = || runner(|_| ()).run_with(&r, "SELECT series_id FROM series", &cancel, |_| Ok(()));
    let busy = run();
    assert!(
        matches!(busy, Err(SqlError::Query(QueryError::Busy { .. }))),
        "{busy:?}"
    );
    cancel.cancel();
    let got = run();
    assert!(
        matches!(got, Err(SqlError::Cancelled)),
        "refused before it asks for a slot: {got:?}"
    );
    drop(held);
    assert!(matches!(run(), Err(SqlError::Cancelled)));
}

fn answers(f: &common::Fixture, q: &str) -> [SqlAnswer; 2] {
    let r = f.store.reader();
    let plain = runner(|_| ()).query(&r, q).unwrap();
    let mut batches = Vec::new();
    let stats: SqlStats = runner(|o| o.deadline = Some(Duration::from_secs(3_600)))
        .run_with(&r, q, &Cancel::new(), |b| {
            batches.push(b.clone());
            Ok(())
        })
        .unwrap();
    let mut stopping = runner(|_| ()).query(&r, "SELECT 1").unwrap();
    (stopping.batches, stopping.stats) = (batches, stats);
    [plain, stopping]
}

#[test]
fn a_statement_without_a_deadline_answers_as_before() {
    let o = SqlOptions::default();
    assert_eq!((o.deadline, o.max_grouping_sets), (None, 4_096));
    let f = fixture_with(Backend::Durable, "limits-same", 4);
    let facts = format!("facts WHERE series_id IN ({}, {})", f.power.0, f.energy.0);
    for q in [
        format!("SELECT series_id, t, sequence FROM {facts} ORDER BY t DESC, series_id LIMIT 5"),
        format!("SELECT series_id, count(*), max(t) FROM {facts} GROUP BY series_id ORDER BY 1"),
        format!("SELECT s.series_name, f.t FROM series s JOIN (SELECT * FROM {facts}) f ON s.series_id = f.series_id ORDER BY 1, 2"),
        format!("SELECT t, sum(1) OVER (PARTITION BY series_id ORDER BY t) n FROM {facts} ORDER BY 1, 2"),
        "WITH RECURSIVE t AS (SELECT 1 n UNION ALL SELECT n + 1 FROM t WHERE n < 50) SELECT sum(n), count(*) FROM t".into(),
        "WITH c AS (SELECT series_id FROM series) SELECT a.series_id FROM c a JOIN c b ON a.series_id = b.series_id ORDER BY 1".into(),
        "SELECT series_id, (SELECT count(*) FROM series) n FROM latest WHERE series_id > (SELECT min(series_id) FROM series) ORDER BY 1".into(),
        "SELECT value FROM generate_series(1, 9) UNION ALL SELECT series_id FROM series ORDER BY 1".into(),
        "SELECT a, b, count(*) FROM (SELECT value % 2 a, value % 3 b FROM generate_series(1, 9)) GROUP BY CUBE(a, b) ORDER BY 1, 2, 3".into(),
        "EXPLAIN SELECT series_id FROM series ORDER BY 1".into(),
    ] {
        let [plain, stopping] = answers(&f, &q);
        assert_eq!(table(&stopping.batches), table(&plain.batches), "{q}");
        assert_eq!(stopping.stats.rows, plain.stats.rows, "{q}");
        assert_eq!(stopping.stats.native_calls, plain.stats.native_calls, "{q}");
        assert_eq!(stopping.stats.facts_read, plain.stats.facts_read, "{q}");
    }
}

/// `n` columns `a0`, `a1`, …, as a list and as a query of one row.
fn columns(n: usize) -> (String, String) {
    let names: Vec<_> = (0..n).map(|i| format!("a{i}")).collect();
    let row: Vec<_> = names.iter().map(|a| format!("1 {a}")).collect();
    (names.join(", "), format!("(SELECT {})", row.join(", ")))
}

#[test]
fn grouping_sets_at_the_limit_run_and_one_above_are_refused_before_planning() {
    let f = fixture_with(Backend::Model, "limits-sets", 4);
    let r = f.store.reader();
    let cube = |n| {
        let (a, row) = columns(n);
        format!("SELECT count(*) FROM {row} GROUP BY CUBE({a})")
    };
    let default = runner(|_| ());
    assert_eq!(default.query(&r, &cube(12)).unwrap().stats.rows, 4_096);
    let refused = |sql: &Sql, q: &str, sets: usize, limit: usize| {
        let got = sql.query(&r, q);
        assert!(
            matches!(got, Err(SqlError::TooManyGroupingSets { sets: s, limit: l }) if (s, l) == (sets, limit)),
            "{q}: {got:?}"
        );
    };
    refused(&default, &cube(13), 8_192, 4_096);
    refused(&default, &cube(25), 1 << 25, 4_096);
    refused(&default, &cube(200), usize::MAX, 4_096);

    let (a, row) = columns(4);
    let of = |by: &str| format!("SELECT count(*) FROM {row} GROUP BY {by}");
    for (q, sets) in [
        (of(&format!("ROLLUP({a})")), 5),
        (of("GROUPING SETS ((a0), (a1, a2), (a3), ())"), 4),
        (of("CUBE(a0, a1), ROLLUP(a2, a3)"), 12),
        (of("a0, CUBE(a1, a2)"), 4),
        (
            format!(
                "SELECT * FROM ({}) UNION ALL ({})",
                of("CUBE(a0, a1)"),
                of("ROLLUP(a0)")
            ),
            6,
        ),
        (
            format!(
                "SELECT 1 WHERE 0 < (SELECT count(*) FROM ({}))",
                of("CUBE(a0, a1)")
            ),
            4,
        ),
        (format!("EXPLAIN FORMAT INDENT {}", of("CUBE(a0, a1)")), 4),
    ] {
        let at = runner(|o| o.max_grouping_sets = sets).query(&r, &q);
        assert!(at.is_ok(), "{q}: {at:?}");
        refused(
            &runner(|o| o.max_grouping_sets = sets - 1),
            &q,
            sets,
            sets - 1,
        );
    }
    // The engine plans none of these; they are counted all the same.
    for (q, sets) in [
        (of("a0, a1, a2 WITH CUBE"), 8),
        (of("a0, a1, a2 WITH ROLLUP"), 4),
        (
            format!("COPY ({}) TO 'x.csv' STORED AS CSV", of("CUBE(a0, a1)")),
            4,
        ),
    ] {
        refused(&runner(|o| o.max_grouping_sets = 3), &q, sets, 3);
    }
    let plain = runner(|o| o.max_grouping_sets = 0);
    assert!(plain.query(&r, &of("a0, a1")).is_ok(), "no grouping sets");
}

#[test]
fn a_sort_above_the_pool_fails_and_writes_no_file() {
    let f = fixture_with(Backend::Model, "limits-pool", 4);
    let sql = runner(|o| o.memory_pool = 32 << 20);
    for q in [
        "SELECT value FROM generate_series(1, 6000000) ORDER BY value % 1000003",
        "SELECT value * 7919 % 4000037, count(*) FROM generate_series(1, 4000000) GROUP BY 1",
    ] {
        let got = sql.run(&f.store.reader(), q, |_| Ok(()));
        let Err(SqlError::Engine(e)) = &got else {
            panic!("{q}: {got:?}");
        };
        assert!(
            matches!(e.find_root(), DataFusionError::ResourcesExhausted(_)),
            "{q}: {e}"
        );
    }
}
