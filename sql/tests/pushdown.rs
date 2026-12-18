//! Push-down shown by counters, the full-scan refusal, and one snapshot and one slot per statement.

mod common;

use std::time::Duration;

use common::{BACKENDS, at, block_on, fixture, fixture_with, lit, sql, table};
use kvik::{Backend, QueryError, Reader, ReaderConfig, Reading, TimeRange, Value, View};
use kvik_sql::{SqlError, SqlStats};

fn stats(r: &Reader, q: &str) -> SqlStats {
    sql()
        .query(r, q)
        .unwrap_or_else(|e| panic!("{q}: {e}"))
        .stats
}

#[test]
fn a_series_and_time_predicate_reads_only_the_matching_facts() {
    for backend in BACKENDS {
        let f = fixture(backend, "push-series-time");
        let r = f.store.reader();
        let s = stats(
            &r,
            &format!(
                "SELECT * FROM facts WHERE series_id = {} AND t >= {} AND t < {}",
                f.power.0,
                lit(10),
                lit(30)
            ),
        );
        assert_eq!(s.rows, 4, "{backend:?}");
        assert_eq!(s.facts_read, 4, "{backend:?}");
        assert_eq!(s.scans.len(), 1);
        assert_eq!(s.scans[0].series, Some(vec![f.power]));
        assert_eq!(s.scans[0].range, Some(TimeRange::new(at(10), at(30))));
    }
}

#[test]
fn bounds_of_every_comparison_form_push_the_same_half_open_range() {
    let f = fixture(Backend::Durable, "push-bounds");
    let r = f.store.reader();
    let p = f.power.0;
    for (pred, range) in [
        (
            format!("t > {} AND t <= {}", lit(10), lit(30)),
            (at(10).0 + 1, at(30).0 + 1),
        ),
        (
            format!("{} < t AND {} >= t", lit(10), lit(30)),
            (at(10).0 + 1, at(30).0 + 1),
        ),
        (
            format!("t BETWEEN {} AND {}", lit(10), lit(30)),
            (at(10).0, at(30).0 + 1),
        ),
        (format!("t = {}", lit(10)), (at(10).0, at(10).0 + 1)),
    ] {
        let s = stats(
            &r,
            &format!("SELECT * FROM facts WHERE series_id = {p} AND {pred}"),
        );
        let want = TimeRange::new(kvik::Timestamp(range.0), kvik::Timestamp(range.1));
        assert_eq!(s.scans[0].range, Some(want), "{pred}");
        assert_eq!(s.facts_read, s.rows, "{pred}");
    }
}

#[test]
fn a_list_of_series_reads_those_series_only() {
    let f = fixture(Backend::Durable, "push-list");
    let r = f.store.reader();
    let s = stats(
        &r,
        &format!(
            "SELECT * FROM facts WHERE series_id IN ({}, {}, 99)",
            f.door.0, f.note.0
        ),
    );
    assert_eq!(s.scans[0].series, Some(vec![f.door, f.note]));
    assert_eq!((s.rows, s.facts_read), (5, 5));
}

#[test]
fn a_limit_is_pushed_when_every_predicate_is() {
    let f = fixture(Backend::Durable, "push-limit");
    let r = f.store.reader();
    let s = stats(
        &r,
        &format!(
            "SELECT * FROM facts WHERE series_id = {} LIMIT 3",
            f.power.0
        ),
    );
    assert_eq!(s.rows, 3);
    assert_eq!(s.scans[0].limit, Some(3));
    assert_eq!(s.facts_read, 3);
}

#[test]
fn a_value_predicate_is_not_pushed_and_reads_the_whole_selection() {
    let f = fixture(Backend::Durable, "push-value");
    let r = f.store.reader();
    let s = stats(
        &r,
        &format!(
            "SELECT * FROM facts WHERE series_id = {} AND value > 120 LIMIT 100",
            f.power.0
        ),
    );
    assert_eq!(s.rows, 4);
    assert_eq!(s.scans[0].limit, None);
    assert_eq!(s.facts_read, 13);
}

#[test]
fn a_series_name_narrows_the_read_and_the_engine_still_filters() {
    let f = fixture(Backend::Durable, "push-name");
    let r = f.store.reader();
    let s = stats(&r, "SELECT * FROM facts WHERE series_name = 'site/b/door'");
    assert_eq!(s.scans[0].series, Some(vec![f.door]));
    assert_eq!((s.rows, s.facts_read), (3, 3));
    let s = stats(
        &r,
        "SELECT * FROM facts WHERE series_name = 'no/such/series'",
    );
    assert_eq!((s.rows, s.facts_read), (0, 0));
}

#[test]
fn latest_and_series_read_only_the_series_asked_for() {
    let f = fixture(Backend::Durable, "push-latest");
    let r = f.store.reader();
    let all = stats(&r, "SELECT * FROM latest");
    let one = stats(
        &r,
        &format!("SELECT * FROM latest WHERE series_id = {}", f.door.0),
    );
    assert_eq!((all.rows, one.rows), (5, 1));
    assert_eq!(one.scans[0].series, Some(vec![f.door]));
    assert!(one.native_calls < all.native_calls, "{one:?} {all:?}");
    let s = stats(
        &r,
        &format!(
            "SELECT * FROM series WHERE series_id IN ({}, {})",
            f.power.0, f.note.0
        ),
    );
    assert_eq!(s.rows, 2);
    assert_eq!(s.scans[0].series, Some(vec![f.power, f.note]));
}

#[test]
fn facts_with_no_series_predicate_and_no_time_range_are_refused() {
    for backend in BACKENDS {
        let f = fixture(backend, "full-scan");
        let r = f.store.reader();
        for q in [
            "SELECT * FROM facts",
            "SELECT count(*) FROM facts_history()",
            "SELECT * FROM facts WHERE value > 1",
            "SELECT * FROM facts WHERE series_id = 1 OR value > 1",
        ] {
            match sql().query(&r, q) {
                Err(SqlError::FullScan { .. }) => {}
                other => panic!("{backend:?} {q}: {other:?}"),
            }
        }
        assert!(
            sql()
                .query(&r, &format!("SELECT * FROM facts WHERE t < {}", lit(5)))
                .is_ok()
        );
    }
}

#[test]
fn a_contradictory_range_reads_nothing() {
    let f = fixture(Backend::Durable, "empty-range");
    let r = f.store.reader();
    let s = stats(
        &r,
        &format!(
            "SELECT * FROM facts WHERE series_id = 1 AND t >= {} AND t < {}",
            lit(30),
            lit(10)
        ),
    );
    assert_eq!((s.rows, s.facts_read), (0, 0));
    assert!(s.scans.iter().all(|s| s.range.is_none()), "{s:?}");
}

#[test]
fn every_table_of_a_statement_reads_one_cut_taken_when_it_began() {
    for backend in BACKENDS {
        let f = fixture(backend, "one-cut");
        let r = f.store.reader();
        let power = f.power.0;
        let q = format!(
            "SELECT 'a' AS k, count(*) AS n FROM facts WHERE series_id = {power} \
             UNION ALL SELECT 'b', count(*) FROM facts_history() WHERE series_id = {power} \
             UNION ALL SELECT 'c', count(*) FROM latest WHERE t > {}",
            lit(65)
        );
        let statement = r.statement().unwrap();
        let ctx = kvik_sql::datafusion::prelude::SessionContext::new();
        kvik_sql::register(&ctx, statement.snapshot().clone()).unwrap();
        let more: Vec<_> = (0..5)
            .map(|i| Reading::new(f.power, at(70 + i), Value::F64(1.0)))
            .collect();
        block_on(f.store.emit(&more)).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let old = rt.block_on(async { ctx.sql(&q).await.unwrap().collect().await.unwrap() });
        let new = sql().query(&r, &q).unwrap().batches;
        let n = |b: &[kvik_sql::datafusion::arrow::record_batch::RecordBatch]| {
            let t = table(b);
            [
                "| a | 13 |",
                "| b | 14 |",
                "| c | 0  |",
                "| a | 18 |",
                "| b | 19 |",
                "| c | 1  |",
            ]
            .iter()
            .filter(|l| t.contains(*l))
            .count()
        };
        assert_eq!(n(&old), 3, "{backend:?}\n{}", table(&old));
        assert_eq!(n(&new), 3, "{backend:?}\n{}", table(&new));
        assert!(table(&old).contains("| a | 13 |") && table(&new).contains("| a | 18 |"));
    }
}

fn reader_of(f: &common::Fixture, slots: u32) -> Reader {
    Reader::open(
        ReaderConfig::new(&f.dir)
            .env(f.env.clone())
            .query_slots(slots)
            .admission_wait(Duration::ZERO),
    )
    .unwrap()
}

#[test]
fn a_statement_holds_one_slot_for_all_its_tables_and_gives_it_up_at_its_end() {
    let f = fixture_with(Backend::Durable, "one-slot", 1);
    let r = reader_of(&f, 1);
    let other = reader_of(&f, 1);
    let q = format!(
        "SELECT count(*) FROM facts a JOIN facts_history() b ON a.t = b.t \
         WHERE a.series_id = {0} AND b.series_id = {0}",
        f.power.0
    );
    let mut inside = Vec::new();
    let s = sql()
        .run(&r, &q, |_| {
            inside.push(
                other
                    .facts(f.power, at(0)..at(10), View::Current)
                    .map(|_| ()),
            );
            inside.push(r.facts(f.power, at(0)..at(10), View::Current).map(|_| ()));
            Ok(())
        })
        .unwrap();
    assert_eq!(s.rows, 1);
    assert!(s.admission.is_some());
    assert_eq!(inside.len(), 2);
    for got in inside {
        assert!(matches!(got, Err(QueryError::Busy { .. })), "{got:?}");
    }
    assert!(other.facts(f.power, at(0)..at(10), View::Current).is_ok());
    assert!(sql().query(&r, &q).is_ok());
}

#[test]
fn a_statement_waiting_for_a_slot_is_busy_and_reads_nothing() {
    let f = fixture_with(Backend::Durable, "busy", 1);
    let r = reader_of(&f, 1);
    let other = reader_of(&f, 1);
    let held = other.facts(f.power, at(0)..at(60), View::Current).unwrap();
    match sql().query(
        &r,
        &format!("SELECT * FROM facts WHERE series_id = {}", f.power.0),
    ) {
        Err(SqlError::Query(QueryError::Busy { .. })) => {}
        got => panic!("{got:?}"),
    }
    drop(held);
    assert!(
        sql()
            .query(
                &r,
                &format!("SELECT * FROM facts WHERE series_id = {}", f.power.0)
            )
            .is_ok()
    );
}

#[test]
fn a_list_of_series_names_narrows_the_read_to_those_series() {
    for backend in BACKENDS {
        let f = fixture(backend, "push-names");
        let r = f.store.reader();
        let s = stats(
            &r,
            "SELECT * FROM facts WHERE series_name IN ('site/a/power', 'site/b/door', 'no/such/one')",
        );
        assert_eq!(
            s.scans[0].series,
            Some(vec![f.power, f.door]),
            "{backend:?}"
        );
        assert_eq!((s.rows, s.facts_read), (16, 16), "{backend:?}");
    }
}

#[test]
fn a_negated_list_long_enough_to_stay_a_list_is_left_to_the_engine() {
    let f = fixture(Backend::Durable, "push-not-in");
    let r = f.store.reader();
    let s = stats(
        &r,
        &format!(
            "SELECT * FROM facts WHERE series_id NOT IN ({}, {}, 97, 98, 99, 100) AND t < {}",
            f.power.0,
            f.energy.0,
            lit(25)
        ),
    );
    assert_eq!(s.scans[0].series, None);
    assert_eq!(s.rows, 5, "door at 0 and 20, note at 0, mode at 0 and 15");
}

#[test]
fn an_earlier_name_finds_the_series_but_no_row_of_its_display_name() {
    let f = fixture(Backend::Durable, "push-alias");
    block_on(f.store.alias(f.power, "site/a/watts")).unwrap();
    let r = f.store.reader();
    let old = stats(&r, "SELECT * FROM facts WHERE series_name = 'site/a/power'");
    assert_eq!(old.scans[0].series, Some(vec![f.power]));
    assert_eq!((old.rows, old.facts_read), (0, 13));
    let new = stats(&r, "SELECT * FROM facts WHERE series_name = 'site/a/watts'");
    assert_eq!(new.rows, 13);
}

#[test]
fn a_series_id_and_a_series_name_together_read_their_intersection() {
    let f = fixture(Backend::Durable, "push-both");
    let r = f.store.reader();
    let none = stats(
        &r,
        &format!(
            "SELECT * FROM facts WHERE series_id = {} AND series_name = 'site/b/door'",
            f.power.0
        ),
    );
    assert_eq!((none.rows, none.facts_read), (0, 0));
    let door = stats(
        &r,
        &format!(
            "SELECT * FROM facts WHERE series_id IN ({}, {}) AND series_name = 'site/b/door'",
            f.power.0, f.door.0
        ),
    );
    assert_eq!(door.scans[0].series, Some(vec![f.door]));
    assert_eq!((door.rows, door.facts_read), (3, 3));
}

#[test]
fn a_cast_of_series_id_is_pushed_only_to_a_type_that_holds_every_id() {
    let f = fixture(Backend::Durable, "push-cast");
    let r = f.store.reader();
    let window = format!("t >= {} AND t < {}", lit(0), lit(60));
    for (ty, pushed) in [
        ("BIGINT", true),
        ("INT UNSIGNED", true),
        ("TINYINT", false),
        ("SMALLINT", false),
        ("INT", false),
    ] {
        let s = stats(
            &r,
            &format!(
                "SELECT * FROM facts WHERE CAST(series_id AS {ty}) = {} AND {window}",
                f.door.0
            ),
        );
        assert_eq!(s.scans[0].series.is_some(), pushed, "{ty}");
        assert_eq!(s.rows, 3, "{ty}: the door at 0, 20 and 40");
    }
}
