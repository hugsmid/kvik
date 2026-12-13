//! The facts a restore set aside (`spec.md` §8 Restore step 1): reported in health and exported for re-ingest
//! (restore-83 §2.1, §5).

use std::collections::BTreeMap;
use std::ops::RangeInclusive;
use std::path::Path;
use std::sync::Arc;

use kvik_log::content::Item;
use kvik_log::entries::Entry;
use kvik_log::reader::{LogReader, ReadEvent, ReaderConfig};
use kvik_log::setaside::SetAside;

use super::LogClock;
use super::index::{Stored, fact_out};
use crate::env::Env;
use crate::error::BackupError;
use crate::health::SetAsideReport;
use crate::time::Timestamp;
use crate::types::{Fact, Position};

/// A set-aside fact with its commit time and its series' name, when the log defines it.
pub(super) struct Aside {
    commit: i64,
    name: Option<String>,
    pub(super) fact: Fact,
}

/// Every set-aside fact in the local log, ascending by position; empty when nothing is set aside. The scan holds
/// `part` items of the log at a time (and one batch past them) beside the names and the facts it keeps.
pub(super) fn scan(
    dir: &Path,
    env: &Env,
    aside: &SetAside,
    part: usize,
) -> Result<Vec<Aside>, BackupError> {
    if aside.ends().is_empty() {
        return Ok(Vec::new());
    }
    let mut id = [0u8; 16];
    env.entropy.fill(&mut id);
    let cfg = ReaderConfig::new(
        dir,
        env.fs.clone(),
        Arc::new(LogClock::new(env.clock.clone())),
        env.boot.current(),
        id,
    );
    let io = |e: &dyn std::fmt::Display| BackupError::RestoreFailed {
        file_id: 0,
        reason: format!("reading the set-aside log: {e}"),
    };
    let mut reader = LogReader::open(cfg).map_err(|e| io(&e))?;
    let mut names: BTreeMap<u32, String> = BTreeMap::new();
    let mut facts: Vec<(u32, Aside)> = Vec::new();
    loop {
        let (u, more) = reader.refresh_some(part).map_err(|e| io(&e))?;
        keep(u.events, aside, &mut names, &mut facts);
        if !more {
            break;
        }
    }
    let _ = reader.close();
    let mut out: Vec<Aside> = facts
        .into_iter()
        .map(|(id, mut a)| {
            a.name = names.get(&id).cloned();
            a
        })
        .collect();
    out.sort_by_key(|a| a.fact.position);
    Ok(out)
}

/// Keeps from `events` the series names and the facts `aside` holds.
fn keep(
    events: Vec<ReadEvent>,
    aside: &SetAside,
    names: &mut BTreeMap<u32, String>,
    facts: &mut Vec<(u32, Aside)>,
) {
    for e in events {
        let ReadEvent::Batch(b) = e else { continue };
        for (sequence, item) in (b.first.sequence..).zip(&b.content.items) {
            let p = (b.first.generation, sequence);
            match item {
                Item::Entry(e) => match &**e {
                    Entry::Definition(d) => {
                        names.entry(d.id).or_insert_with(|| d.name.clone());
                    }
                    Entry::Alias { id, name } => {
                        names.entry(*id).or_insert_with(|| name.clone());
                    }
                    _ => {}
                },
                Item::Fact(row) if aside.holds(p) => {
                    let stored = Stored {
                        position: kvik_log::writer::Position {
                            generation: p.0,
                            sequence: p.1,
                        },
                        received_at: b.content.received_at,
                        row: row.clone(),
                    };
                    facts.push((
                        row.series_id,
                        Aside {
                            commit: b.commit_time,
                            name: None,
                            fact: fact_out(&stored),
                        },
                    ));
                }
                Item::Fact(_) => {}
            }
        }
    }
}

/// One report per carried end with set-aside facts, ascending by first position.
pub(crate) fn reports(
    dir: &Path,
    env: &Env,
    aside: &SetAside,
) -> Result<Vec<SetAsideReport>, BackupError> {
    let mut by_end: BTreeMap<u32, SetAsideReport> = BTreeMap::new();
    for a in scan(dir, env, aside, super::start::PART)? {
        let p = a.fact.position;
        let Some(end) = aside
            .ends()
            .iter()
            .filter(|e| p.generation < e.generation && (p.generation, p.sequence) > e.end)
            .map(|e| e.generation)
            .min()
        else {
            continue;
        };
        let t = Timestamp(a.commit);
        by_end
            .entry(end)
            .and_modify(|r| {
                r.first = r.first.min(p);
                r.last = r.last.max(p);
                r.facts += 1;
                r.commit_time_first = r.commit_time_first.min(t);
                r.commit_time_last = r.commit_time_last.max(t);
            })
            .or_insert(SetAsideReport {
                first: p,
                last: p,
                facts: 1,
                commit_time_first: t,
                commit_time_last: t,
            });
    }
    let mut out: Vec<SetAsideReport> = by_end.into_values().collect();
    out.sort_by_key(|r| r.first);
    Ok(out)
}

/// The set-aside facts in `range`, each with its series name (`docs/api.md` `Store::export_set_aside`); a fact
/// whose series the local log does not define is named by its id (`#<id>`).
pub(crate) fn export(
    dir: &Path,
    env: &Env,
    aside: &SetAside,
    range: &RangeInclusive<Position>,
) -> Result<Vec<(String, Fact)>, BackupError> {
    Ok(scan(dir, env, aside, super::start::PART)?
        .into_iter()
        .filter(|a| range.contains(&a.fact.position))
        .map(|a| {
            let name = a.name.unwrap_or_else(|| format!("#{}", a.fact.series.0));
            (name, a.fact)
        })
        .collect())
}
