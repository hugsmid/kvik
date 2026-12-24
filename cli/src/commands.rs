//! The static commands: `series`, `latest`, `health` and `info`.

use std::io::Write;

use kvik::env::Env;
use kvik::{Health, Live, Reader, Select, Selection, SeriesId, Snapshot, Timestamp};
use kvik_log::directory::Frame;
use kvik_log::directory::status::{StatusFile, flag, health, stop};

use crate::Error;
use crate::args::Args;
use crate::files;
use crate::out::{Cell, Table, num};
use crate::show::{self, Clock, lower, position, snake};

/// What every command works with.
pub struct Ctx<'a> {
    pub args: &'a Args,
    pub reader: &'a Reader,
    pub env: &'a Env,
    pub clock: &'a Clock,
}

impl Ctx<'_> {
    /// The series the patterns select; every series without one.
    pub fn selection(&self) -> Selection {
        if self.args.patterns.is_empty() {
            Selection::all()
        } else {
            Selection::new(self.args.patterns.iter().cloned().map(Select::Names))
        }
    }

    pub fn table(&self, t: &Table, out: &mut dyn Write) -> Result<(), Error> {
        t.write(self.args.format, true, out)?;
        Ok(())
    }

    /// [`Ctx::table`] for an answer from the reader's snapshot: an error after it when the reader knows of a loss.
    pub fn answer(&self, t: &Table, out: &mut dyn Write) -> Result<(), Error> {
        self.table(t, out)?;
        self.losses()
    }

    /// An error when the reader knows of a loss: the answer before it may lack data (section 6).
    pub fn losses(&self) -> Result<(), Error> {
        let losses: Vec<String> = self
            .reader
            .losses()
            .iter()
            .map(|l| format!("{} {}", lower(l.kind), lower(l.cause)))
            .collect();
        if losses.is_empty() {
            Ok(())
        } else {
            Err(Error::Losses(losses))
        }
    }
}

/// The selected series of `snap`, in id order.
pub fn selected(c: &Ctx<'_>, snap: &Snapshot) -> Result<Vec<SeriesId>, Error> {
    let mut ids = snap.select(&c.selection())?;
    ids.sort();
    Ok(ids)
}

pub fn series(c: &Ctx<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let snap = c.reader.snapshot()?;
    let mut t = Table::new(&[
        "id",
        "name",
        "kind",
        "unit",
        "latest_t",
        "facts",
        "names",
        "retired_at",
    ]);
    for id in selected(c, &snap)? {
        let i = snap.series(id)?;
        t.row(vec![
            num(id.0),
            i.name.clone().into(),
            show::kind(&i.spec.kind).into(),
            i.spec.unit.clone().into(),
            c.clock.cell(i.latest_t),
            num(snap.fact_count(id)?),
            Cell::Text(i.names.join(" ")),
            c.clock.cell(i.retired_at),
        ]);
    }
    c.answer(&t, out)
}

pub fn latest(c: &Ctx<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let snap = c.reader.snapshot()?;
    let mut t = Table::new(show::LATEST);
    for id in selected(c, &snap)? {
        let info = snap.series(id)?;
        let live: Live = snap.live(id)?;
        t.row(show::latest(Some(&info), id, &live, c.clock));
    }
    c.answer(&t, out)
}

const SECTIONED: &[&str] = &["section", "item", "value"];

fn add(t: &mut Table, section: &str, item: impl Into<Cell>, value: impl Into<Cell>) {
    t.row(vec![section.into(), item.into(), value.into()]);
}

/// The variant name of a `Debug` form.
pub(crate) fn variant(d: impl std::fmt::Debug) -> String {
    let s = format!("{d:?}");
    let end = s.find(['(', ' ', '{']).unwrap_or(s.len());
    snake(&s[..end])
}

pub fn health(c: &Ctx<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let dir = &c.args.store;
    let fs = &*c.env.fs;
    let st = c.reader.refresh()?;
    let mut t = Table::new(SECTIONED);
    let mut attention: Vec<String> = Vec::new();
    let seen = c.reader.health();
    if seen.needs_attention() {
        attention.push(format!("reader {}", variant(&seen)));
    }
    match seen {
        Health::Ok => add(&mut t, "reader", "health", "ok"),
        Health::Degraded { reasons } => {
            add(&mut t, "reader", "health", "degraded");
            for r in reasons {
                if r.needs_attention() {
                    attention.push(variant(&r));
                }
                add(&mut t, "reader", "reason", variant(r));
            }
        }
        other => add(&mut t, "reader", "health", variant(other)),
    }
    add(&mut t, "reader", "durable", position(st.durable));
    add(&mut t, "reader", "generation", num(st.generation));
    add(&mut t, "reader", "epoch", num(st.epoch));
    add(
        &mut t,
        "reader",
        "reset_stamp",
        format!("{}/{:016x}", st.stamp.sequence, st.stamp.nonce),
    );
    for l in c.reader.losses() {
        let range = match (l.first, l.last) {
            (Some(f), Some(l)) => format!("{}..{}", position(f), position(l)),
            _ => "unknown".into(),
        };
        let state = match (l.recorded, l.acknowledged) {
            (_, true) => "acknowledged",
            (true, false) => "recorded",
            (false, false) => "found",
        };
        add(
            &mut t,
            "loss",
            position(l.identity),
            format!("{} {} {range} {state}", lower(l.kind), lower(l.cause)),
        );
    }
    let all = files::walk(fs, dir);
    let count = |ext: &str| {
        all.iter()
            .filter(|(p, _)| p.starts_with("log/") && p.ends_with(ext))
            .count()
    };
    add(&mut t, "log", "sealed_segments", num(count(".kvl")));
    add(&mut t, "log", "open_segments", num(count(".open")));
    let log_bytes: u64 = all
        .iter()
        .filter(|(p, _)| p.starts_with("log/"))
        .map(|(_, l)| *l)
        .sum();
    add(&mut t, "log", "bytes", num(log_bytes));
    let total: u64 = all.iter().map(|(_, l)| *l).sum();
    add(&mut t, "tier", "local_bytes", num(total));
    add(&mut t, "tier", "cold", "not configured");
    if let Some(d) = files::descriptor(fs, dir) {
        let leases = files::leases(fs, dir, &d.store_id);
        add(&mut t, "leases", "count", num(leases.len()));
        for (id, slot) in leases {
            let what = match slot {
                Some(s) => format!(
                    "epoch {} renewals {} created {}",
                    s.epoch,
                    s.refresh_counter,
                    c.clock.time(kvik::Timestamp(s.created_at))
                ),
                None => "invalid".into(),
            };
            add(&mut t, "lease", files::hex(&id), what);
        }
        match files::series_directory(fs, dir, &d.store_id) {
            Err(e) => add(&mut t, "series_directory", "unsupported", e.to_string()),
            Ok(Some((frame, s))) => {
                add(&mut t, "series_directory", "file_id", num(frame.file_id));
                add(
                    &mut t,
                    "series_directory",
                    "through",
                    format!("{}:{}", s.through.generation, s.through.sequence),
                );
                add(&mut t, "series_directory", "entries", num(s.entries.len()));
                add(
                    &mut t,
                    "series_directory",
                    "written_at",
                    c.clock.time(kvik::Timestamp(frame.written_at)),
                );
            }
            Ok(None) => add(&mut t, "series_directory", "state", "none"),
        }
        if kvik_log::directory::series_voided(fs, dir) {
            add(&mut t, "series_directory", "voided", "true");
        }
        status(c, &d.store_id, &mut t, &mut attention);
    }
    c.table(&t, out)?;
    if attention.is_empty() {
        Ok(())
    } else {
        Err(Error::Unhealthy { reasons: attention })
    }
}

/// How old a status file is, and whether that is more than twice its interval; one without an interval has no age it
/// must keep (`format.md` A.18).
fn age(now: Timestamp, frame: &Frame, s: &StatusFile) -> (i64, bool) {
    let age = now.0.saturating_sub(frame.written_at);
    let stale = s
        .interval_ns
        .is_some_and(|i| age > i64::try_from(i.saturating_mul(2)).unwrap_or(i64::MAX));
    (age, stale)
}

/// The status file's rows, and why it needs attention. The lock is looked at only where a running writer would have
/// written a file by now: beside one out of date or torn, or none (Q-13674, Q-13675, Q-13828).
fn status(c: &Ctx<'_>, store_id: &[u8; 16], t: &mut Table, attention: &mut Vec<String>) {
    let (dir, fs) = (&c.args.store, &*c.env.fs);
    let now = c.env.clock.wall();
    let read = || files::status(fs, dir, store_id);
    let mut found = read();
    let overdue = match &found {
        Err(_) => false,
        Ok(Some((f, s))) => age(now, f, s).1 && s.health != health::READ_ONLY,
        Ok(None) => !files::is_drill(fs, dir, store_id),
    };
    let torn = || files::status_torn(fs, dir, store_id);
    let writer = (overdue || torn()).then(|| kvik_log::store::writer_holds(fs, dir));
    if writer.is_some() {
        // The writer may have written since the first look, its last file at a stop too.
        found = read();
    }
    let held = matches!(writer, Some(Ok(true)));
    let free = matches!(writer, Some(Ok(false)));
    let silent = "a writer holds the store and has written no status";
    let unclean = "the store stopped without a shutdown";
    if free && torn() {
        attention.push(format!(
            "{unclean}, or lost power just after one: its last status file does not read"
        ));
    }
    match &found {
        Err(e) => add(t, "status", "unsupported", e.to_string()),
        Ok(None) => {
            add(t, "status", "state", "none or invalid");
            if held {
                attention.push(format!("{silent} file"));
            }
        }
        Ok(Some((frame, s))) => {
            let (age, stale) = age(now, frame, s);
            // The last file of a store that turned read-only holds until a writer replaces it (Q-13676).
            let last = s.health == health::READ_ONLY;
            add(t, "status", "age_ms", num(age / 1_000_000));
            if !last && (stale || s.interval_ns.is_none()) {
                add(t, "status", "health", "unknown (stale)");
                add(t, "status", "pressure", "unknown (stale)");
                if stale && held {
                    attention.push(format!("{silent} for {} s", age / 1_000_000_000));
                } else if stale && free && s.stop == stop::RUNNING {
                    let at = c.clock.time(kvik::Timestamp(frame.written_at));
                    attention.push(format!("{unclean} and last wrote its status at {at}"));
                }
            } else {
                if s.health != health::OK {
                    attention.push(format!("status {}", files::health_name(s.health)));
                    attention.extend(s.reasons.iter().map(|r| files::reason_name(*r)));
                }
                add(t, "status", "health", files::health_name(s.health));
                add(
                    t,
                    "status",
                    "pressure",
                    s.pressure_in_force(frame.written_at, now.0).to_string(),
                );
            }
        }
    }
    match writer {
        None => {}
        Some(Ok(true)) => add(t, "status", "writer", "running"),
        Some(Ok(false)) => add(t, "status", "writer", "none"),
        Some(Err(_)) => add(t, "status", "writer", "unknown"),
    }
    if let Ok(Some((_, s))) = found {
        if s.flags & flag::PARTIAL != 0 {
            add(t, "status", "partial", "true");
        }
        for r in &s.reasons {
            add(t, "status", "reason", files::reason_name(*r));
        }
        for (id, v) in &s.counters {
            add(t, "status", files::counter_name(*id), num(v));
        }
    }
}

pub fn info(c: &Ctx<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let dir = &c.args.store;
    let fs = &*c.env.fs;
    let mut t = Table::new(SECTIONED);
    if let Some(d) = files::descriptor(fs, dir) {
        add(&mut t, "store", "store_id", files::hex(&d.store_id));
        add(
            &mut t,
            "store",
            "created_at",
            c.clock.time(kvik::Timestamp(d.created_at)),
        );
        add(
            &mut t,
            "store",
            "site_zone_at_creation",
            d.site_zone.clone(),
        );
        add(&mut t, "store", "tzdata_at_creation", d.tzdata.clone());
        add(&mut t, "store", "software", d.software.clone());
        let (zone, tzdata) = files::in_force(fs, dir, &d);
        add(&mut t, "store", "site_zone", zone);
        add(&mut t, "store", "tzdata", tzdata);
    }
    let snap = c.reader.snapshot()?;
    add(&mut t, "store", "series", num(selected(c, &snap)?.len()));
    for (kind, (n, bytes)) in files::by_kind(&files::walk(fs, dir)) {
        add(&mut t, "files", kind, format!("{n} files, {bytes} bytes"));
    }
    c.table(&t, out)
}
