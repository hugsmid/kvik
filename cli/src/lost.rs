//! `record-lost` and `lost-check` (spec §8; release-holds design A1.2: both lists are printed).

use std::io::Write;

use crate::commands::variant;
use crate::out::{Cell, Table, num};
use crate::{Args, Error, block_on};

const SECTIONED: &[&str] = &["section", "item", "value"];

fn add(t: &mut Table, section: &str, item: &str, value: impl Into<Cell>) {
    t.row(vec![section.into(), item.into(), value.into()]);
}

fn file(t: &mut Table, section: &str, f: kvik::CompactedFile) {
    add(t, section, "generation", num(f.generation));
    add(t, section, "file_id", num(f.file_id));
}

fn abandoned(t: &mut Table, a: &kvik::Abandoned) {
    add(t, "abandoned", "segments", num(a.segments.len()));
    add(t, "abandoned", "kept_inputs", num(a.kept_inputs.len()));
    for s in &a.segments {
        add(t, "abandoned_segment", "file_id", num(s));
    }
    for i in &a.kept_inputs {
        add(t, "kept_input", "file_id", num(i));
    }
}

fn recorded(
    f: kvik::CompactedFile,
    (first, last): (Option<kvik::Position>, Option<kvik::Position>),
    bytes: u64,
    a: &kvik::Abandoned,
) -> Table {
    let pos = |p: Option<kvik::Position>| -> Cell {
        p.map(|p| format!("{}:{}", p.generation, p.sequence)).into()
    };
    let mut t = Table::new(SECTIONED);
    file(&mut t, "recorded", f);
    add(&mut t, "recorded", "first", pos(first));
    add(&mut t, "recorded", "last", pos(last));
    add(&mut t, "recorded", "bytes", num(bytes));
    abandoned(&mut t, a);
    t
}

fn would_record(f: kvik::CompactedFile, a: &kvik::Abandoned) -> Table {
    let mut t = Table::new(SECTIONED);
    file(&mut t, "would_record", f);
    abandoned(&mut t, a);
    t
}

fn refused(
    format: crate::Format,
    f: kvik::CompactedFile,
    r: kvik::LostRefusal,
    out: &mut dyn Write,
) -> Result<(), Error> {
    use kvik::LostRefusal as R;
    let mut t = Table::new(SECTIONED);
    file(&mut t, "refused", f);
    add(&mut t, "refused", "reason", variant(&r));
    match &r {
        R::LogHolds { file_id } | R::FileHolds { file_id } | R::InputsHeld { file_id } => {
            add(&mut t, "refused", "holder_file_id", num(file_id));
        }
        R::ReadsClean { cleared } => {
            add(&mut t, "refused", "quarantine_cleared", cleared.to_string())
        }
        _ => {}
    }
    t.write(format, true, out)?;
    Err(Error::Refused(r))
}

/// Opens the store as its writer, runs `f`, then shuts the store down; `f`'s value survives a failed shutdown.
fn as_writer<T>(
    a: &Args,
    env: &kvik::env::Env,
    f: impl FnOnce(&kvik::Store) -> T,
) -> Result<(T, Result<(), Error>), Error> {
    let store = crate::open_writer(a, env).map_err(Error::Writer)?;
    let v = f(&store);
    let shut = block_on(store.shutdown()).map_err(|e| Error::Writer(e.to_string()));
    Ok((v, shut))
}

pub fn record(
    a: &Args,
    call: kvik::RecordLost,
    env: &kvik::env::Env,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let (res, shut) = as_writer(a, env, |s| block_on(s.record_file_lost(call)))?;
    let shown = match res {
        Ok(rec) => {
            let r = &rec.report;
            recorded(call.file, (r.first, r.last), r.bytes, &rec.abandoned)
                .write(a.format, true, out)
                .map_err(Error::from)
        }
        Err(kvik::RecordLostError::Refused(r)) => refused(a.format, call.file, r, out),
        Err(e) => Err(Error::Writer(e.to_string())),
    };
    shut.and(shown)
}

pub fn check(
    format: crate::Format,
    reader: &kvik::Reader,
    f: kvik::CompactedFile,
    abandon_sources: bool,
    out: &mut dyn Write,
) -> Result<(), Error> {
    show_check(
        format,
        f,
        reader.lost_check(f, abandon_sources),
        Ok(()),
        out,
    )
}

/// The answer is written before a shutdown error is returned: the abandon lists are kept nowhere else.
fn show_check(
    format: crate::Format,
    f: kvik::CompactedFile,
    res: Result<kvik::Abandoned, kvik::LostRefusal>,
    shut: Result<(), Error>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let shown = match res {
        Ok(ab) => would_record(f, &ab)
            .write(format, true, out)
            .map_err(Error::from),
        Err(r) => refused(format, f, r, out),
    };
    shut.and(shown)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Format;

    const F: kvik::CompactedFile = kvik::CompactedFile {
        generation: 0,
        file_id: 7,
    };

    fn both() -> kvik::Abandoned {
        let mut a = kvik::Abandoned::default();
        a.segments = vec![3, 4];
        a.kept_inputs = vec![5];
        a
    }

    fn shown(t: &Table, format: Format) -> String {
        let mut out = Vec::new();
        t.write(format, true, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn a_recorded_file_shows_its_range_bytes_and_both_abandoned_lists() {
        let p = |s| {
            Some(kvik::Position {
                generation: 0,
                sequence: s,
            })
        };
        let t = recorded(F, (p(10), p(99)), 4096, &both());
        insta::assert_snapshot!(shown(&t, Format::Table));
        insta::assert_snapshot!(shown(&t, Format::Jsonl));
    }

    #[test]
    fn a_recorded_file_with_nothing_abandoned_shows_zero_counts_and_no_rows() {
        let t = recorded(F, (None, None), 0, &kvik::Abandoned::default());
        insta::assert_snapshot!(shown(&t, Format::Table));
    }

    #[test]
    fn a_failed_shutdown_still_shows_the_check_and_returns_the_shutdown_error() {
        let mut out = Vec::new();
        let shut = Err(Error::Writer("shutdown failed".into()));
        let r = show_check(Format::Table, F, Ok(both()), shut, &mut out);
        assert!(matches!(r, Err(Error::Writer(m)) if m == "shutdown failed"));
        assert_eq!(
            String::from_utf8(out).unwrap(),
            shown(&would_record(F, &both()), Format::Table)
        );
    }

    #[test]
    fn a_passing_check_shows_what_it_would_abandon() {
        insta::assert_snapshot!(shown(&would_record(F, &both()), Format::Table));
    }
}
