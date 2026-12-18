//! `kvik sql <statement>` (feature `sql`): one statement at one snapshot, admitted by one query slot.

use std::borrow::Cow;
use std::io::Write;

use kvik_sql::datafusion::arrow::datatypes::DataType;
use kvik_sql::datafusion::arrow::util::display::{ArrayFormatter, FormatOptions};
use kvik_sql::{Sql, SqlError, SqlOptions};

use crate::Error;
use crate::commands::Ctx;
use crate::out::{Cell, Table};

fn error(e: SqlError) -> Error {
    match e {
        SqlError::Query(q) => Error::Query(q),
        e => Error::Usage(e.to_string()),
    }
}

/// Runs the statement and writes its rows.
pub fn sql(c: &Ctx<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let runner = Sql::new(SqlOptions::default()).map_err(error)?;
    let answer = runner.query(c.reader, &c.args.patterns[0]).map_err(error)?;
    let Some(first) = answer.batches.first() else {
        return c.losses();
    };
    let schema = first.schema();
    let mut t = Table::named(
        schema
            .fields()
            .iter()
            .map(|f| Cow::Owned(f.name().clone()))
            .collect(),
    );
    let numeric: Vec<bool> = schema
        .fields()
        .iter()
        .map(|f| f.data_type().is_numeric() && *f.data_type() != DataType::Boolean)
        .collect();
    let options = FormatOptions::default();
    for b in &answer.batches {
        let cols = b
            .columns()
            .iter()
            .map(|a| ArrayFormatter::try_new(a.as_ref(), &options))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| Error::Usage(format!("sql: {e}")))?;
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
    }
    c.answer(&t, out)
}
