//! The static reads `range`, `at` and `summary` (the query design's section 6; its A1.6 QE-2).

use std::io::Write;

use jiff::ToSpan;
use jiff::tz::TimeZone;
use kvik::{
    Aggregated, CalendarPeriod, ChartData, Fact, LocalDate, Resolution, ResultFlags, SeriesId,
    SeriesInfo, Snapshot, TimeRange, Timestamp, WindowResult, ZoneName,
};

use crate::Error;
use crate::args::{DEFAULT_POINTS, Format, Period, Shape};
use crate::commands::{Ctx, selected};
use crate::files;
use crate::out::{Cell, Table, json, num};
use crate::show;

const FACTS: &[&str] = &["position", "id", "name", "t", "value", "quality"];
const BUCKETS: &[&str] = &[
    "id",
    "name",
    "from",
    "to",
    "count",
    "min",
    "max",
    "mean",
    "sum",
    "increase",
    "resets",
    "coverage_s",
    "flags",
];
const WINDOWS: &[&str] = &[
    "id",
    "name",
    "from",
    "to",
    "value",
    "count",
    "coverage_s",
    "coverage_fraction",
    "flags",
];

/// How a streamed read ended without an error.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Ended {
    /// Every row was written.
    Whole(u64),
    /// `--limit` rows were written and at least one more was there.
    Truncated(u64),
}

/// Writes `rows` through `emit`, at most `limit` of them; an error ends it after the rows before it (I8).
pub(crate) fn stream<T, E>(
    rows: impl IntoIterator<Item = Result<T, E>>,
    limit: Option<u64>,
    mut emit: impl FnMut(&T) -> Result<(), Error>,
) -> Result<Ended, Error>
where
    Error: From<E>,
{
    let mut n = 0;
    for r in rows {
        let row = r?;
        if limit == Some(n) {
            return Ok(Ended::Truncated(n));
        }
        emit(&row)?;
        n += 1;
    }
    Ok(Ended::Whole(n))
}

/// A line after the rows: a comment in a table or CSV, an object with `note` in JSON lines.
fn note(format: Format, key: &str, text: &str, out: &mut dyn Write) -> Result<(), Error> {
    match format {
        Format::Table | Format::Csv => writeln!(out, "# {text}")?,
        Format::Jsonl => writeln!(out, "{{\"note\":{},\"text\":{}}}", json(key), json(text))?,
    }
    Ok(())
}

/// Whether the store has compacted files or every fact is read from the log (A1.4 item 3).
fn source(c: &Ctx<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let compacted = c
        .env
        .fs
        .read_dir(&c.args.store.join("data"))
        .map_or(0, |es| {
            es.iter()
                .filter(|e| !e.is_dir && e.name.ends_with(".kvc"))
                .count()
        });
    let text = if compacted == 0 {
        "source: the log alone; the store has no compacted files".to_owned()
    } else {
        format!("source: compacted files ({compacted}) and the log")
    };
    note(c.args.format, "source", &text, out)
}

/// The one series the first pattern selects.
fn one(c: &Ctx<'_>, snap: &Snapshot) -> Result<(SeriesId, SeriesInfo), Error> {
    let ids = selected(c, snap)?;
    match ids.as_slice() {
        [id] => Ok((*id, snap.series(*id)?)),
        [] => Err(Error::Usage(format!(
            "no series matches {:?}",
            c.args.patterns[0]
        ))),
        _ => Err(Error::Usage(format!(
            "{:?} matches {} series; give one",
            c.args.patterns[0],
            ids.len()
        ))),
    }
}

fn range_of(c: &Ctx<'_>) -> TimeRange {
    TimeRange::new(
        c.args.read.from.expect("checked when parsed"),
        c.args.read.to.expect("checked when parsed"),
    )
}

pub fn range(c: &Ctx<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let snap = c.reader.snapshot()?;
    let (id, info) = one(c, &snap)?;
    let facts = c.reader.facts(id, range_of(c), c.args.read.view)?;
    let source = |out: &mut dyn Write| source(c, out);
    write_range(
        c.args.format,
        c.args.read.limit,
        facts,
        |f: &Fact| show::fact(f, Some(&info), c.clock),
        source,
        out,
    )?;
    c.losses()
}

/// The rows, source line and truncation line of `range`; an error in `rows` ends it with neither line (I8).
fn write_range<T>(
    format: Format,
    limit: Option<u64>,
    rows: impl IntoIterator<Item = Result<T, kvik::QueryError>>,
    cells: impl Fn(&T) -> Vec<Cell>,
    source: impl FnOnce(&mut dyn Write) -> Result<(), Error>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    Table::new(FACTS).write(format, true, out)?;
    let ended = stream(rows, limit, |r: &T| {
        let mut t = Table::new(FACTS);
        t.row(cells(r));
        t.write(format, false, out)?;
        Ok(())
    })?;
    source(out)?;
    if let Ended::Truncated(n) = ended {
        let text =
            format!("truncated: the first {n} of the range's facts (--limit {n}); more follow");
        note(format, "truncated", &text, out)?;
    }
    Ok(())
}

pub fn at(c: &Ctx<'_>, t: Timestamp, out: &mut dyn Write) -> Result<(), Error> {
    let snap = c.reader.snapshot()?;
    let (id, info) = one(c, &snap)?;
    let mut table = Table::new(FACTS);
    if let Some(f) = c.reader.at(id, t, c.args.read.view)? {
        table.row(show::fact(&f, Some(&info), c.clock));
    }
    c.table(&table, out)?;
    source(c, out)?;
    c.losses()
}

/// A result variant this tool does not know: an error, never an empty cell read as a whole answer.
fn unknown(what: &str, v: &impl std::fmt::Debug) -> Error {
    Error::Usage(format!("this kvik does not show the {what} result {v:?}"))
}

fn flags(f: &ResultFlags) -> Cell {
    let named = [
        (f.restoring, "restoring"),
        (f.approximate_edges, "approximate_edges"),
        (f.apportioned, "apportioned"),
        (f.displaced, "displaced"),
        (f.summary_stale, "summary_stale"),
        (f.rate_flagged, "rate_flagged"),
    ];
    let set: Vec<&str> = named
        .iter()
        .filter(|(on, _)| *on)
        .map(|(_, n)| *n)
        .collect();
    Cell::Text(set.join(" "))
}

pub fn summary(c: &Ctx<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let snap = c.reader.snapshot()?;
    let ids = selected(c, &snap)?;
    let infos = ids
        .iter()
        .map(|id| snap.series(*id))
        .collect::<Result<Vec<_>, _>>()?;
    let range = range_of(c);
    let table = match c.args.read.shape.unwrap_or(Shape::Points(DEFAULT_POINTS)) {
        Shape::Points(n) => buckets(c, &ids, &infos, range, Resolution::Auto { max_points: n })?,
        Shape::Every(d) => buckets(c, &ids, &infos, range, Resolution::Step(d))?,
        Shape::Calendar(p) => calendar(c, &ids, &infos, range, p)?,
    };
    c.table(&table, out)?;
    source(c, out)?;
    c.losses()
}

fn buckets(
    c: &Ctx<'_>,
    ids: &[SeriesId],
    infos: &[SeriesInfo],
    range: TimeRange,
    resolution: Resolution,
) -> Result<Table, Error> {
    let charts = c.reader.buckets_of(ids, range, resolution)?;
    let mut t = Table::new(BUCKETS);
    for ((id, info), chart) in ids.iter().zip(infos).zip(charts) {
        let kind = Some(&info.spec.kind);
        let name = || Cell::Text(info.name.clone());
        match chart {
            ChartData::Facts(facts) => {
                for f in facts {
                    let v = show::value(&f.value, kind);
                    t.row(vec![
                        num(id.0),
                        name(),
                        Cell::Text(c.clock.time(f.t)),
                        Cell::Text(c.clock.time(f.t)),
                        num(1),
                        v.clone(),
                        v,
                        Cell::Null,
                        Cell::Null,
                        Cell::Null,
                        Cell::Null,
                        Cell::Null,
                        Cell::Text(String::new()),
                    ]);
                }
            }
            ChartData::Buckets { buckets, .. } => {
                for b in buckets {
                    let value =
                        |v: Option<kvik::Value>| v.map_or(Cell::Null, |v| show::value(&v, kind));
                    t.row(vec![
                        num(id.0),
                        name(),
                        Cell::Text(c.clock.time(b.from)),
                        Cell::Text(c.clock.time(b.to)),
                        num(b.count),
                        value(b.min),
                        value(b.max),
                        b.mean.map_or(Cell::Null, num),
                        b.sum.map_or(Cell::Null, num),
                        b.increase.map_or(Cell::Null, num),
                        b.resets.map_or(Cell::Null, num),
                        num(b.coverage.as_secs_f64()),
                        flags(&b.flags),
                    ]);
                }
            }
            other => return Err(unknown("chart", &other)),
        }
    }
    Ok(t)
}

/// The local days or months in `zone` whose start lies before `range.to`, from the one holding `range.from`.
fn periods(range: TimeRange, zone: &TimeZone, p: Period) -> Result<Vec<CalendarPeriod>, Error> {
    let bad = |e: jiff::Error| Error::Usage(format!("calendar: {e}"));
    let ts = |t: Timestamp| jiff::Timestamp::from_nanosecond(i128::from(t.0)).map_err(bad);
    let to = ts(range.to)?;
    let first = ts(range.from)?.to_zoned(zone.clone()).date();
    let (mut d, step) = match p {
        Period::Day => (first, 1.day()),
        Period::Month => (first.first_of_month(), 1.month()),
    };
    let mut out = Vec::new();
    while d.to_zoned(zone.clone()).map_err(bad)?.timestamp() < to {
        out.push(match p {
            // Months and days of a valid date are positive.
            Period::Day => CalendarPeriod::Day(LocalDate::new(
                d.year(),
                d.month().unsigned_abs(),
                d.day().unsigned_abs(),
            )),
            Period::Month => CalendarPeriod::Month {
                year: d.year(),
                month: d.month().unsigned_abs(),
            },
        });
        d = d.checked_add(step).map_err(bad)?;
    }
    Ok(out)
}

fn calendar(
    c: &Ctx<'_>,
    ids: &[SeriesId],
    infos: &[SeriesInfo],
    range: TimeRange,
    p: Period,
) -> Result<Table, Error> {
    let agg = crate::args::aggregate(c.args.read.agg.as_deref())?;
    let named = c.args.zone.as_deref().map(ZoneName::from);
    let zone_name = match &c.args.zone {
        Some(z) => z.clone(),
        None => files::descriptor(&*c.env.fs, &c.args.store)
            .map(|d| files::in_force(&*c.env.fs, &c.args.store, &d).0)
            .unwrap_or_else(|| "UTC".to_owned()),
    };
    let zone =
        TimeZone::get(&zone_name).map_err(|e| Error::Usage(format!("zone {zone_name:?}: {e}")))?;
    let mut t = Table::new(WINDOWS);
    for period in periods(range, &zone, p)? {
        for (id, info) in ids.iter().zip(infos) {
            let r: WindowResult = match &named {
                Some(z) => c.reader.calendar_in(*id, period, z, agg.clone())?,
                None => c.reader.calendar(*id, period, agg.clone())?,
            };
            let value = match &r.value {
                None => Cell::Null,
                Some(Aggregated::Number(x)) => num(x),
                Some(Aggregated::Value(v)) => show::value(v, Some(&info.spec.kind)),
                Some(other) => return Err(unknown("aggregate", other)),
            };
            t.row(vec![
                num(id.0),
                Cell::Text(info.name.clone()),
                Cell::Text(c.clock.time(r.from)),
                Cell::Text(c.clock.time(r.to)),
                value,
                num(r.count),
                num(r.coverage.as_secs_f64()),
                num(r.coverage_fraction),
                flags(&r.flags),
            ]);
        }
    }
    Ok(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(
        rows: Vec<Result<u32, kvik::QueryError>>,
        limit: Option<u64>,
    ) -> (Vec<u32>, Result<Ended, Error>) {
        let mut seen = Vec::new();
        let ended = stream(rows, limit, |r| {
            seen.push(*r);
            Ok(())
        });
        (seen, ended)
    }

    #[test]
    fn range_over_a_failing_stream_writes_the_rows_before_it_and_no_source_or_truncation_line() {
        let rows = vec![Ok(1u32), Ok(2), Err(kvik::QueryError::CutExpired), Ok(3)];
        let mut out = Vec::new();
        let source = |o: &mut dyn Write| Ok(writeln!(o, "# source")?);
        let e = write_range(
            Format::Csv,
            Some(10),
            rows,
            |r| vec![num(r); FACTS.len()],
            source,
            &mut out,
        )
        .unwrap_err();
        assert_eq!(e.exit_code(), 75);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.lines().count(), 3, "{text}");
        assert!(!text.contains('#'), "{text}");
    }

    #[test]
    fn a_cut_expired_mid_stream_ends_after_the_rows_before_it_and_exits_tempfail() {
        let (seen, ended) = run(
            vec![Ok(1), Ok(2), Err(kvik::QueryError::CutExpired), Ok(3)],
            None,
        );
        assert_eq!(seen, [1, 2]);
        let e = ended.unwrap_err();
        assert!(
            matches!(e, Error::Query(kvik::QueryError::CutExpired)),
            "{e:?}"
        );
        assert_eq!(e.exit_code(), crate::EXIT_TEMPFAIL);
    }

    #[test]
    fn a_limit_is_truncated_only_when_a_further_row_exists() {
        assert_eq!(
            run(vec![Ok(1), Ok(2), Ok(3)], Some(3)).1.unwrap(),
            Ended::Whole(3)
        );
        let (seen, ended) = run(vec![Ok(1), Ok(2), Ok(3)], Some(2));
        assert_eq!(seen, [1, 2]);
        assert_eq!(ended.unwrap(), Ended::Truncated(2));
        assert_eq!(run(vec![Ok(1)], Some(0)).1.unwrap(), Ended::Truncated(0));
    }

    #[test]
    fn an_error_just_past_the_limit_is_an_error_not_a_truncation() {
        let (seen, ended) = run(vec![Ok(1), Err(kvik::QueryError::CutExpired)], Some(1));
        assert_eq!(seen, [1]);
        assert!(ended.is_err());
    }

    #[test]
    fn calendar_periods_cover_the_range_in_the_zone() {
        let t = |s: &str| crate::args::time(s).unwrap();
        let utc = TimeZone::UTC;
        let r = TimeRange::new(t("2026-01-30T12:00:00Z"), t("2026-02-01T00:00:00Z"));
        assert_eq!(
            periods(r, &utc, Period::Day).unwrap(),
            [
                CalendarPeriod::Day(LocalDate::new(2026, 1, 30)),
                CalendarPeriod::Day(LocalDate::new(2026, 1, 31))
            ]
        );
        let r = TimeRange::new(t("2026-01-30T12:00:00Z"), t("2026-02-01T00:00:01Z"));
        assert_eq!(
            periods(r, &utc, Period::Month).unwrap(),
            [
                CalendarPeriod::Month {
                    year: 2026,
                    month: 1
                },
                CalendarPeriod::Month {
                    year: 2026,
                    month: 2
                }
            ]
        );
        let east = TimeZone::get("Etc/GMT-2").unwrap();
        let r = TimeRange::new(t("2026-01-30T23:00:00Z"), t("2026-01-31T00:00:00Z"));
        assert_eq!(
            periods(r, &east, Period::Day).unwrap(),
            [CalendarPeriod::Day(LocalDate::new(2026, 1, 31))]
        );
    }
}
