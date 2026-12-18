//! A statement's query slot is given up when the statement ends, on every exit path, while the runner lives
//! (Q-11161, Q-11280).

mod common;

use std::time::Duration;

use common::{at, fixture_with};
use kvik::{Backend, QueryError, Reader, ReaderConfig, View};
use kvik_sql::{Sql, SqlError, SqlOptions};

fn reader_of(f: &common::Fixture) -> Reader {
    Reader::open(
        ReaderConfig::new(&f.dir)
            .env(f.env.clone())
            .query_slots(1)
            .admission_wait(Duration::ZERO),
    )
    .unwrap()
}

fn runner() -> Sql {
    let mut o = SqlOptions::default();
    o.batch_rows = 1;
    Sql::new(o).unwrap()
}

fn slot_is_free(other: &Reader, f: &common::Fixture) -> bool {
    other.facts(f.power, at(0)..at(10), View::Current).is_ok()
}

/// `n` scans joined by `UNION ALL`: one partition each, more than a current-thread runtime polls between two polls
/// of the statement once `n` passes 61.
fn wide_union(f: &common::Fixture, n: usize) -> String {
    (0..n)
        .map(|_| format!("SELECT t FROM facts WHERE series_id = {}", f.power.0))
        .collect::<Vec<_>>()
        .join(" UNION ALL ")
}

#[test]
fn a_wide_union_ended_by_a_limit_gives_its_slot_up_while_the_runner_lives() {
    for n in [2usize, 62, 100] {
        let f = fixture_with(Backend::Durable, &format!("slots-limit-{n}"), 1);
        let (r, other) = (reader_of(&f), reader_of(&f));
        let sql = runner();
        let a = sql
            .query(
                &r,
                &format!("SELECT t FROM ({}) LIMIT 1", wide_union(&f, n)),
            )
            .unwrap();
        assert_eq!(a.stats.rows, 1);
        assert!(slot_is_free(&other, &f), "{n} branches: slot still held");
        assert!(sql.query(&r, "SELECT series_id FROM series").is_ok());
    }
}

#[test]
fn a_wide_union_stopped_by_the_callback_gives_its_slot_up_while_the_runner_lives() {
    for n in [2usize, 62, 100] {
        let f = fixture_with(Backend::Durable, &format!("slots-stopped-{n}"), 1);
        let (r, other) = (reader_of(&f), reader_of(&f));
        let sql = runner();
        let got = sql.run(&r, &wide_union(&f, n), |_| {
            Err(SqlError::Query(QueryError::UnknownSeries))
        });
        assert!(matches!(
            got,
            Err(SqlError::Query(QueryError::UnknownSeries))
        ));
        assert!(slot_is_free(&other, &f), "{n} branches: slot still held");
        assert!(sql.query(&r, "SELECT series_id FROM series").is_ok());
    }
}

#[test]
fn a_statement_that_fails_to_plan_or_read_gives_its_slot_up() {
    let f = fixture_with(Backend::Durable, "slots-errors", 1);
    let (r, other) = (reader_of(&f), reader_of(&f));
    let sql = runner();
    for q in [
        "SELECT nope FROM facts",
        "SELECT * FROM facts",
        "SELECT * FROM window(99, TIMESTAMP '2026-01-05T12:00:00Z', TIMESTAMP '2026-01-05T12:01:00Z', 'avg')",
    ] {
        assert!(sql.query(&r, q).is_err(), "{q}");
        assert!(slot_is_free(&other, &f), "{q}: slot still held");
    }
}
