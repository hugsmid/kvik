//! The deliverer's part of a seeded start (`spec.md` §3 Order of a start): the state at the seed from the registry
//! file and the series directory, the log above it taken in the writer's pass, and what lies below it read from the
//! log only when a call needs it.

use super::*;
use crate::backend::Error;
use crate::durable::history::span_of;
use crate::durable::index::Known;
use crate::durable::read::chunk_source::last_committed;
use crate::durable::read::chunks::Chunks;
use crate::durable::seed::Seed;
use kvik_log::facts::FactRow;

/// The log could not be read as far as an answer needs.
struct Unreadable;

impl Deliverer {
    /// Takes the state at the seed: the registry entries, routes and reset points up to it, each series' recent
    /// window empty above its latest `t`, and its last arrival where the series directory decides it.
    pub(crate) fn seed(&mut self, seed: &Seed) {
        let fold = self.index.take_fold();
        self.index = Index::seeded(seed.through, seed.entries(), &seed.series);
        if let Some(f) = fold {
            self.index.set_fold(f);
        }
        for (p, _, e) in seed.entries().filter(|e| !e.2.is_label()) {
            self.view.apply(p, e);
            if let Entry::Recovery(r) = e {
                let after = LogPos {
                    generation: p.generation,
                    sequence: r.after,
                };
                self.resets.insert(p, after);
                for c in &r.consumers {
                    let l = self.lost.entry(c.clone()).or_insert(after);
                    *l = (*l).min(after);
                }
            }
            self.entries.insert(p, e.clone());
        }
        self.finder.seed_recoveries(seed.recoveries());
        let mut unknown = self.arrival_unknown.borrow_mut();
        for e in &seed.series {
            let (Some(latest), Some(c)) = (e.latest_t, e.counts) else {
                continue;
            };
            self.recent.seed(
                e.series_id,
                latest,
                span_of(&self.view.registry, e.series_id),
            );
            if c.last_revisable {
                unknown.insert(e.series_id, None);
            } else {
                self.last_arrival.insert(e.series_id, c.last_received_at);
            }
        }
        drop(unknown);
        self.head = seed.through;
        // Nothing at or below the seed is held: a consumer behind reads it from the log.
        self.items_from = next(seed.through);
        self.seeded = Some(seed.through);
    }

    /// Takes the recorded lost ranges as damaged regions, as the start from the whole log meets them in its read; a
    /// seeded start reads none of the log below its seed.
    pub(crate) fn seed_lost(&mut self, recorded: &[kvik_log::manifest::LostRange]) {
        for l in recorded {
            self.damaged
                .insert(l.file_id, l.offset, l.offset.saturating_add(l.length));
        }
    }

    /// Takes the batch at the seed, which the writer's pass reads first, for its commit time alone.
    pub(crate) fn seed_commit(&mut self, at_seed: &ReadEvent) {
        let _ = self.finder.apply(std::slice::from_ref(at_seed), self.head);
        if let ReadEvent::Batch(b) = at_seed {
            self.last_commit_time = self.last_commit_time.max(b.commit_time);
        }
    }

    /// Takes a part of the log above the seed, as the writer's pass read it.
    pub(crate) fn take_shared(&mut self, events: Vec<ReadEvent>, durable: LogPos, ctx: &Ctx<'_>) {
        self.take_events(events, durable);
        self.take_pending(ctx);
    }

    /// Starts the deliverer's own reader after what the writer's pass gave it; `false` if it cannot start there.
    pub(crate) fn resume_after_pass(&mut self) -> bool {
        let head = self.head;
        self.reader
            .get_mut()
            .as_mut()
            .is_some_and(|r| r.start_after(head).unwrap_or(false))
    }

    /// The receive time of a series' last fact that was not outranked (`spec.md` §6 Restart and resume): for a series
    /// whose last fact at the seed may have been outranked, or with one below the kept log only, read once (Q-13823).
    pub(crate) fn last_arrival_of(&self, s: u32, ctx: &Ctx<'_>) -> Option<i64> {
        if let Some(r) = self.last_arrival.get(s) {
            return Some(*r);
        }
        let mut unknown = self.arrival_unknown.borrow_mut();
        // A start from the log knows every arrival the log holds, and which series the compacted files hold facts of.
        if self.seeded.is_none() && self.recent.floor(s) > i64::MIN {
            unknown.entry(s).or_insert(None);
        }
        let slot = unknown.get_mut(&s)?;
        if slot.is_none() {
            let logged = match self.seeded {
                Some(through) => self.read_last_arrival(s, through, ctx),
                None => Ok(None),
            };
            let through = self.seeded.unwrap_or(self.head);
            *slot = Some(match logged {
                Ok(None) => self.chunks.borrow().last_arrival(s, through),
                Ok(at) => at,
                Err(Unreadable) => None,
            });
        }
        slot.flatten()
    }

    /// The last arrival of series `s` among its facts at or below the seed, read from the log: the receive time of the
    /// last one by position that no earlier fact of its key outranks (`spec.md` §4 Outranked facts). The log is read
    /// back from the seed a window at a time, and each candidate's key looked up, so an answer near the seed reads
    /// little of the log.
    fn read_last_arrival(
        &self,
        s: u32,
        through: LogPos,
        ctx: &Ctx<'_>,
    ) -> Result<Option<i64>, Unreadable> {
        self.slow.set(self.slow.get() + 1);
        let mut span = BACK_WINDOW;
        loop {
            let mut facts: Vec<(LogPos, i64, FactRow)> = Vec::new();
            let whole = read_window((ctx.dir, ctx.env), through, span, |events| {
                for e in events {
                    match e {
                        ReadEvent::Batch(b) => {
                            let mut sequence = b.first.sequence;
                            for item in &b.content.items {
                                let position = LogPos {
                                    generation: b.first.generation,
                                    sequence,
                                };
                                sequence += item.sequences();
                                if let Item::Fact(row) = item
                                    && row.series_id == s
                                    && position <= through
                                {
                                    facts.push((position, b.content.received_at, row.clone()));
                                }
                            }
                        }
                        ReadEvent::Void { above, .. } => facts.retain(|(p, _, _)| p <= above),
                        ReadEvent::Hole { .. } => {}
                        ReadEvent::Corruption { .. } => {}
                    }
                }
            })
            .ok_or(Unreadable)?;
            for (position, received_at, row) in facts.iter().rev() {
                let Some(c) = row.changed_at else {
                    return Ok(Some(*received_at));
                };
                drop(self.local().ok_or(Unreadable)?);
                let found = self.keys_found(&[(s, row.t)]);
                if !found.unreadable.is_empty() {
                    return Err(Unreadable);
                }
                let outranked = found
                    .facts
                    .get(&(s, row.t))
                    .into_iter()
                    .flatten()
                    .filter(|f| f.position < *position)
                    .any(|f| f.row.changed_at.is_some_and(|b| b > c));
                if !outranked {
                    return Ok(Some(*received_at));
                }
            }
            if whole {
                return Ok(None);
            }
            span = span.saturating_mul(2);
        }
    }

    /// The last position committed at or before `at` (`spec.md` §2.3 As-of time): among the batches the index holds,
    /// else, below them, read from the log, else (seeded or not) from the compacted files of a released prefix; `NotAvailable`
    /// when one of those cannot be read.
    pub(super) fn commit_at(&self, at: i64, ctx: &Ctx<'_>) -> Result<LogPos, Error> {
        let through = match self.index.commit_at(at) {
            Known::Held(Some(p)) => return Ok(p),
            Known::Held(None) => self.head,
            Known::Below(f) => {
                self.slow.set(self.slow.get() + 1);
                if let Some(p) = read_commit_at(ctx, f.at, at) {
                    return Ok(p);
                }
                f.at
            }
        };
        // The kept log holds no such batch: a released prefix's batches are only in the compacted files (Q-8082).
        let unreadable = || {
            Error::NotAvailable(
                "a compacted file that may hold the time's batch cannot be read".into(),
            )
        };
        let chunks = Chunks::try_read(&*ctx.env.fs, ctx.dir, &self.store_id, u64::MAX)
            .map_err(|_| unreadable())?;
        last_committed(&*ctx.env.fs, ctx.dir, self.store_id, &chunks, at, through)
            .map(Option::unwrap_or_default)
            .map_err(|_| unreadable())
    }
}

/// Positions in the first window read back from a seed; each further window doubles it.
const BACK_WINDOW: u64 = 1 << 16;

/// Reads the log after `through` less `span` up to `through`, part by part, with a reader of its own; from the log's
/// start when `span` reaches it or the reader cannot start there. Returns whether it read from the log's start.
pub(super) fn read_window(
    (dir, env): (&Path, &Env),
    through: LogPos,
    span: u64,
    mut take: impl FnMut(&[ReadEvent]),
) -> Option<bool> {
    let mut reader = crate::durable::start::log_reader(dir, env).ok()?;
    let whole = match through.sequence.checked_sub(span).filter(|s| *s > 0) {
        Some(sequence) => !reader
            .start_after(LogPos {
                generation: through.generation,
                sequence,
            })
            .unwrap_or(false),
        None => true,
    };
    let read = loop {
        let Ok((u, more)) = reader.refresh_upto(super::opening::LOAD_PART, through) else {
            break None;
        };
        take(&u.events);
        if !more {
            break Some(whole);
        }
    };
    let _ = reader.close();
    read
}

/// The last position up to `through` whose batch was committed at or before `at`, in log order after its voids; read
/// back from `through` a window at a time.
fn read_commit_at(ctx: &Ctx<'_>, through: LogPos, at: i64) -> Option<LogPos> {
    let mut span = BACK_WINDOW;
    loop {
        // Only batches committed by `at` can answer; a void drops those it passes over.
        let mut commits: Vec<LogPos> = Vec::new();
        let whole = read_window((ctx.dir, ctx.env), through, span, |events| {
            for e in events {
                match e {
                    ReadEvent::Batch(b) if b.last <= through && b.commit_time <= at => {
                        commits.push(b.last)
                    }
                    ReadEvent::Void { above, .. } => commits.retain(|p| p <= above),
                    _ => {}
                }
            }
        })?;
        if let Some(p) = commits.last() {
            return Some(*p);
        }
        if whole {
            return None;
        }
        span = span.saturating_mul(2);
    }
}
