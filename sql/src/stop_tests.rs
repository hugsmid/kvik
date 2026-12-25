//! A deadline the test raises at the state it is about, however slowly the statement gets there.

use std::time::Duration;

use kvik::{Backend, Reader, ReaderConfig, View};

use super::Raised;
use crate::{Sql, SqlError, SqlOptions};

// Outside this crate the non-exhaustive options cannot be built in one expression.
#[allow(clippy::field_reassign_with_default)]
#[path = "../tests/common/mod.rs"]
mod common;

use common::{Fixture, at, fixture_with};

fn reader(f: &Fixture, wait: Duration) -> Reader {
    Reader::open(
        ReaderConfig::new(&f.dir)
            .env(f.env.clone())
            .query_slots(1)
            .admission_wait(wait),
    )
    .unwrap()
}

#[test]
fn a_native_scan_ends_at_its_deadline() {
    let f = fixture_with(Backend::Durable, "limits-scan", 1);
    let (r, other) = (reader(&f, Duration::ZERO), reader(&f, Duration::ZERO));
    let q = format!("SELECT t FROM facts WHERE series_id = {}", f.power.0);
    let o = SqlOptions {
        batch_rows: 1,
        ..SqlOptions::default()
    };
    let deadline = Raised::default();
    let mut rows = 0;
    let got = Sql::new(o)
        .unwrap()
        .run_until(&r, &q, &deadline.stop(), |b| {
            rows += b.num_rows();
            deadline.raise();
            Ok(())
        });
    assert!(matches!(got, Err(SqlError::DeadlinePassed)), "{got:?}");
    assert!((1..10).contains(&rows), "{rows} of 12 or more");
    assert!(other.facts(f.power, at(0)..at(10), View::Current).is_ok());
}

#[test]
fn a_deadline_that_passes_in_the_wait_for_a_slot_ends_the_statement_before_it_is_planned() {
    let f = fixture_with(Backend::Durable, "limits-waited", 1);
    let r = reader(&f, Duration::from_secs(30));
    let other = reader(&f, Duration::ZERO);
    let held = other.statement().unwrap();
    let deadline = Raised::default();
    let got = std::thread::scope(|s| {
        let run = s.spawn(|| {
            let sql = Sql::new(SqlOptions::default()).unwrap();
            // Planning it would be an error of its own.
            sql.run_until(&r, "SELECT * FROM absent", &deadline.stop(), |_| Ok(()))
        });
        while deadline.asked() == 0 && !run.is_finished() {
            std::thread::sleep(Duration::from_millis(1));
        }
        deadline.raise();
        drop(held);
        run.join().unwrap()
    });
    assert!(matches!(got, Err(SqlError::DeadlinePassed)), "{got:?}");
}
