//! The live commands: `latest --live` and `tail`, one live read in a session (Q-1010, Q-1050).

use std::collections::BTreeMap;
use std::io::Write;
use std::time::{Duration, Instant};

use kvik::{
    Answer, Appended, LiveEvent, LiveOptions, Part, Position, Query, SeriesId, SeriesInfo,
    SessionOptions, Timestamp, UpdateBatch, Updated,
};

use crate::Error;
use crate::args::{Format, Since};
use crate::commands::{Ctx, selected};
use crate::out::{Cell, Table, num};
use crate::show::{self, position};

const LATEST: &[&str] = &[
    "cut", "event", "id", "name", "state", "t", "value", "quality", "stale", "position",
];
const TAIL: &[&str] = &[
    "cut", "event", "position", "id", "name", "t", "value", "quality",
];

/// What a live command knows of the series it shows.
struct Names(BTreeMap<SeriesId, SeriesInfo>);

impl Names {
    fn of(c: &Ctx<'_>) -> Result<Names, Error> {
        let snap = c.reader.snapshot()?;
        let mut m = BTreeMap::new();
        for id in selected(c, &snap)? {
            m.insert(id, snap.series(id)?);
        }
        Ok(Names(m))
    }
}

/// A row that names no fact: `event` with `what` in the position column, the rest empty.
fn marker(head: &[&str], cut: &str, event: &str, what: String) -> Vec<Cell> {
    head.iter()
        .map(|h| match *h {
            "cut" => cut.into(),
            "event" => event.into(),
            "position" => Cell::Text(what.clone()),
            _ => Cell::Null,
        })
        .collect()
}

/// The rows a lifecycle event gives, the same for both commands.
fn common(head: &[&str], cut: &str, e: &LiveEvent, names: &mut Names) -> Option<Vec<Vec<Cell>>> {
    let one = |event: &str, what: String| Some(vec![marker(head, cut, event, what)]);
    match e {
        LiveEvent::Reset { above } => one("reset", format!("above {}", position(*above))),
        LiveEvent::Gap { first, last } => {
            one("gap", format!("{}..{}", position(*first), position(*last)))
        }
        LiveEvent::Lagged { from, to } => {
            one("lagged", format!("{}..{}", position(*from), position(*to)))
        }
        LiveEvent::Left { series } => {
            let name = names.0.remove(series).map(|i| i.name);
            let mut row = marker(head, cut, "left", format!("series {}", series.0));
            for (h, c) in head.iter().zip(&mut row) {
                match *h {
                    "id" => *c = num(series.0),
                    "name" => *c = name.clone().into(),
                    _ => {}
                }
            }
            Some(vec![row])
        }
        LiveEvent::Closed(r) => one("closed", show::lower(r)),
        _ => None,
    }
}

/// Runs a session of one live read, writing each batch's rows; `rows` turns an event into rows. With `until_at`, it
/// stops after the first batch whose cut reaches that position.
fn run(
    c: &Ctx<'_>,
    query: Query,
    until_at: Option<Position>,
    head: &'static [&'static str],
    out: &mut dyn Write,
    mut rows: impl FnMut(&str, &LiveEvent, &mut Names) -> Vec<Vec<Cell>>,
) -> Result<(), Error> {
    let mut names = Names::of(c)?;
    let interval = c.args.interval;
    let options = SessionOptions::new(interval, (interval / 2).max(Duration::from_millis(10)));
    let mut session = c.reader.session_with(options)?;
    session.open(query, LiveOptions::default())?;
    let until = c.args.run_for.map(|d| Instant::now() + d);
    let mut headed = false;
    loop {
        let left = until.map(|u| u.saturating_duration_since(Instant::now()));
        let wait = left
            .unwrap_or(Duration::from_secs(1))
            .min(Duration::from_secs(1));
        if let Some(b) = session.next(wait)? {
            let t = batch(&b, head, &mut names, &mut rows);
            let head_now = match c.args.format {
                Format::Table => true,
                Format::Csv => !headed,
                Format::Jsonl => false,
            };
            t.write(c.args.format, head_now, out)?;
            if c.args.format == Format::Table {
                writeln!(out)?;
            }
            out.flush()?;
            headed = true;
            if let Some(r) = closed(&b) {
                return Err(Error::Closed(r));
            }
            if reached(until_at, b.durable) {
                return Ok(());
            }
        }
        if left.is_some_and(|l| l.is_zero()) {
            return Ok(());
        }
    }
}

/// Whether a batch cut at `cut` ends a run that stops at `until`.
fn reached(until: Option<Position>, cut: Position) -> bool {
    until.is_some_and(|p| cut >= p)
}

/// Why a batch closed the live read, if it did.
fn closed(b: &UpdateBatch) -> Option<String> {
    b.events.iter().find_map(|(_, e)| match e {
        LiveEvent::Closed(r) => Some(show::lower(r)),
        _ => None,
    })
}

fn batch(
    b: &UpdateBatch,
    head: &'static [&'static str],
    names: &mut Names,
    rows: &mut impl FnMut(&str, &LiveEvent, &mut Names) -> Vec<Vec<Cell>>,
) -> Table {
    let cut = position(b.durable);
    let mut t = Table::new(head);
    for (_, e) in &b.events {
        for r in common(head, &cut, e, names).unwrap_or_else(|| rows(&cut, e, names)) {
            t.row(r);
        }
    }
    t
}

pub fn latest(c: &Ctx<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let clock = c.clock.clone();
    let with = |cut: &str, event: &str, cells: Vec<Cell>| {
        let mut r = vec![cut.into(), event.into()];
        r.extend(cells);
        r
    };
    run(
        c,
        Query::Latest(c.selection()),
        None,
        LATEST,
        out,
        |cut, e, names| match e {
            LiveEvent::Opened(Answer::Latest(v)) => v
                .iter()
                .map(|(id, l)| with(cut, "opened", show::latest(names.0.get(id), *id, l, &clock)))
                .collect(),
            LiveEvent::Updated(Updated::Live { series, live }) => vec![with(
                cut,
                "updated",
                show::latest(names.0.get(series), *series, live, &clock),
            )],
            LiveEvent::Joined {
                series,
                info,
                part: Part::Live(l),
                ..
            } => {
                names.0.insert(*series, (**info).clone());
                vec![with(
                    cut,
                    "joined",
                    show::latest(Some(info), *series, l, &clock),
                )]
            }
            _ => Vec::new(),
        },
    )
}

/// `kvik tail`: from `since` (commit time at or after it, Q-10784), and with `once` only until the mark read as it opens (Q-10785).
pub fn tail(
    c: &Ctx<'_>,
    since: Option<Since>,
    once: bool,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let clock = c.clock.clone();
    let start = match since {
        None => kvik::Start::Now,
        Some(Since::At(t)) => kvik::Start::Time(t),
        Some(Since::Ago(d)) => {
            let ago = i64::try_from(d.as_nanos()).unwrap_or(i64::MAX);
            kvik::Start::Time(Timestamp(c.env.clock.wall().0.saturating_sub(ago)))
        }
    };
    let until_at = if once {
        Some(c.reader.refresh()?.durable)
    } else {
        None
    };
    let query = Query::Tail {
        sel: c.selection(),
        start,
    };
    run(c, query, until_at, TAIL, out, |cut, e, names| match e {
        LiveEvent::Opened(_) => vec![marker(TAIL, cut, "opened", String::new())],
        LiveEvent::Appended(Appended::Facts(facts)) => facts
            .iter()
            .map(|f| {
                let mut r = vec![cut.into(), "fact".into()];
                r.extend(show::fact(f, names.0.get(&f.series), &clock));
                r
            })
            .collect(),
        LiveEvent::Joined { series, info, .. } => {
            names.0.insert(*series, (**info).clone());
            vec![marker(TAIL, cut, "joined", format!("series {}", series.0))]
        }
        _ => Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvik::{CloseReason, Position};

    #[test]
    fn a_run_until_a_position_ends_at_a_cut_equal_to_it_or_above_and_not_below() {
        let at = Position::new(1, 9);
        assert!(reached(Some(at), at));
        assert!(reached(Some(at), Position::new(1, 10)));
        assert!(!reached(Some(at), Position::new(1, 8)));
        assert!(!reached(None, at));
    }

    #[test]
    fn markers_name_each_lifecycle_event() {
        let mut names = Names(BTreeMap::new());
        let p = |s| Position::new(0, s);
        let events = [
            LiveEvent::Reset { above: p(7) },
            LiveEvent::Gap {
                first: p(8),
                last: p(9),
            },
            LiveEvent::Lagged {
                from: p(10),
                to: p(12),
            },
            LiveEvent::Left {
                series: SeriesId(3),
            },
            LiveEvent::Closed(CloseReason::Idle),
        ];
        let mut out = Vec::new();
        for head in [LATEST, TAIL] {
            let mut t = Table::new(head);
            for e in &events {
                for r in common(head, "0:12", e, &mut names).unwrap() {
                    t.row(r);
                }
            }
            t.write(Format::Csv, true, &mut out).unwrap();
        }
        insta::assert_snapshot!(String::from_utf8(out).unwrap());
    }
}
