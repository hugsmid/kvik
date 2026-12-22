//! `kvik sql <statement>` (feature `sql`): one query at one snapshot, admitted by one query slot, written batch by
//! batch as it arrives (Q-11283).

use std::borrow::Cow;
use std::io::Write;

use kvik_sql::datafusion::arrow::datatypes::DataType;
use kvik_sql::datafusion::arrow::record_batch::RecordBatch;
use kvik_sql::datafusion::arrow::util::display::{ArrayFormatter, FormatOptions};
use kvik_sql::datafusion::error::DataFusionError;
use kvik_sql::{Sql, SqlError, SqlOptions, SqlStats};

use crate::Error;
use crate::commands::Ctx;
use crate::out::{Cell, Table};

fn error(e: SqlError) -> Error {
    match e {
        SqlError::Query(q) => Error::Query(q),
        SqlError::DeadlinePassed | SqlError::Cancelled => Error::Sql(e.to_string()),
        SqlError::Engine(ref d)
            if !matches!(
                d.find_root(),
                DataFusionError::SQL(..)
                    | DataFusionError::Plan(_)
                    | DataFusionError::SchemaError(..)
                    | DataFusionError::NotImplemented(_)
            ) =>
        {
            Error::Sql(e.to_string())
        }
        e => Error::Usage(e.to_string()),
    }
}

/// What a heavy command reports beside its answer (the query design's section 6).
fn read_line(s: &SqlStats) -> String {
    let waited = s.admission.map_or(0, |a| a.waited.as_millis());
    format!(
        "sql: {} rows; read {} facts in {} calls; waited {waited} ms for a slot",
        s.rows, s.facts_read, s.native_calls
    )
}

fn head(b: &RecordBatch) -> Table {
    Table::named(
        b.schema()
            .fields()
            .iter()
            .map(|f| Cow::Owned(f.name().clone()))
            .collect(),
    )
}

/// One batch's rows as a table; a table's columns are sized per batch.
fn rows(b: &RecordBatch) -> Result<Table, Error> {
    let options = FormatOptions::default();
    let numeric: Vec<bool> = b
        .schema()
        .fields()
        .iter()
        .map(|f| f.data_type().is_numeric() && *f.data_type() != DataType::Boolean)
        .collect();
    let cols = b
        .columns()
        .iter()
        .map(|a| ArrayFormatter::try_new(a.as_ref(), &options))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| Error::Usage(format!("sql: {e}")))?;
    let mut t = head(b);
    for i in 0..b.num_rows() {
        t.row(
            cols.iter()
                .zip(b.columns())
                .zip(&numeric)
                .map(|((f, a), num)| match (a.is_null(i), num) {
                    (true, _) => Cell::Null,
                    (false, true) => Cell::Num(f.value(i).to_string()),
                    (false, false) => Cell::Text(f.value(i).to_string()),
                })
                .collect(),
        );
    }
    Ok(t)
}

/// Runs the statement and writes its rows as each batch arrives.
pub fn sql(c: &Ctx<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let runner = Sql::new(SqlOptions::default()).map_err(error)?;
    let mut failed = None;
    let mut first = true;
    let ran = runner.run(c.reader, &c.args.patterns[0], |b| {
        let wrote = rows(b).and_then(|t| Ok(t.write(c.args.format, first, out)?));
        first = false;
        wrote.map_err(|e| {
            failed = Some(e);
            SqlError::Engine(DataFusionError::External("the output failed".into()))
        })
    });
    if let Some(e) = failed {
        return Err(e);
    }
    eprintln!("{}", read_line(&ran.map_err(error)?));
    c.losses()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_statement_stopped_is_a_failure_and_one_refused_is_a_usage_error() {
        for e in [SqlError::DeadlinePassed, SqlError::Cancelled] {
            assert!(matches!(error(e), Error::Sql(_)));
        }
        let refused = SqlError::TooManyGroupingSets { sets: 9, limit: 8 };
        assert!(matches!(error(refused), Error::Usage(_)));
    }

    #[test]
    fn the_read_line_names_rows_facts_calls_and_the_wait() {
        let mut s = SqlStats::default();
        (s.rows, s.facts_read, s.native_calls) = (3, 40, 2);
        assert_eq!(
            read_line(&s),
            "sql: 3 rows; read 40 facts in 2 calls; waited 0 ms for a slot"
        );
    }
}
