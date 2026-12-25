//! Recording a read's outcome: the catalogue check of a finding, the synced state, then the mark.

use std::collections::BTreeMap;

use kvik_files::desc::kind;

use super::handle::Retry;
use super::state::{self, PENDING_CAP};
use super::{Entry, Key, Look, Outcome, RETRY, RETRY_FIRST, RETRY_MAX, Scrub, Why, Work};
use crate::durable::lock;
use crate::time::Timestamp;

impl Scrub {
    /// Records a read's outcome: the catalogue check of a finding, the synced state, then the mark (repair design
    /// 2.2 A finding; Q-10386: the cursor passes a finding once it is pending in a synced `SCRUB`).
    pub(super) fn record(&mut self) {
        let Work::Record {
            entry,
            why,
            outcome,
        } = std::mem::replace(&mut self.work, Work::None)
        else {
            return;
        };
        let key = entry.item.key;
        let finding = match outcome {
            Outcome::Mismatch => match self.source.look(key) {
                None => {
                    self.busy = true;
                    self.work = Work::Record {
                        entry,
                        why,
                        outcome,
                    };
                    return;
                }
                Some(Look::Live(h)) => h == entry.item.hash && self.repairs(key) == entry.repairs,
                Some(_) => false,
            },
            _ => false,
        };
        self.resolve();
        let mut pending = self.pending.clone();
        if matches!(outcome, Outcome::Clean { .. } | Outcome::Skipped) {
            pending.remove(&key);
        }
        let mut hold = None;
        if finding && !pending.contains(&key) {
            if pending.len() < PENDING_CAP {
                pending.insert(key);
            } else if why == Why::Scheduled {
                hold = Some((key, entry.before));
            }
        }
        let now = self.now();
        let pop = why == Why::Scheduled
            && self
                .pass
                .as_ref()
                .is_some_and(|p| p.todo.front().map(|e| e.item.key) == Some(key));
        if let Some(p) = &self.pass
            && (pop || self.dirty || pending != self.pending)
        {
            let st = p.state_after(&pending, pop, hold, now);
            if let Err(e) = state::write(&*self.fs, &self.dir, &st) {
                self.work = Work::Record {
                    entry,
                    why,
                    outcome,
                };
                self.failed_write(e);
                return;
            }
            self.dirty = false;
        }
        if let Some(p) = &mut self.pass {
            if let Some((k, before)) = hold {
                p.held.insert(k, before);
            }
            if pop {
                p.todo.pop_front();
                if p.todo.is_empty() && !p.through {
                    p.through = true;
                    p.last_complete = Some(now);
                    lock(&self.handle.0).stats.last_pass_completed = Some(Timestamp(now));
                }
            }
        }
        self.pending = pending;
        if finding {
            self.found.insert(key, entry.item.hash);
        }
        self.retry_at = None;
        self.apply(entry, why, outcome, finding);
    }

    /// How often the compacted file `key` was repaired in this run.
    pub(super) fn repairs(&self, key: Key) -> u64 {
        if key.kind == kind::COMPACTED {
            self.latch.repairs((key.generation, key.file_id))
        } else {
            0
        }
    }

    /// Counts the outcome and makes the mark, after the state that names the finding is synced.
    pub(super) fn apply(&mut self, entry: Entry, why: Why, outcome: Outcome, finding: bool) {
        let key = entry.item.key;
        let mono = self.mono();
        let mut s = lock(&self.handle.0);
        s.stats.error = None;
        match outcome {
            Outcome::Clean { verified } => {
                s.stats.files_checked += 1;
                s.stats.bytes_checked += entry.len;
                if !verified {
                    s.stats.unverified += 1;
                }
                s.unreadable.remove(&key);
            }
            Outcome::Unreadable => {
                let wait = match (why, s.unreadable.get(&key)) {
                    (Why::Retry, Some(r)) => (r.wait * 2).min(RETRY_MAX),
                    (_, Some(r)) => r.wait,
                    (_, None) => RETRY_FIRST,
                };
                s.unreadable.insert(
                    key,
                    Retry {
                        item: entry.item,
                        wait,
                        at: mono.saturating_add(wait.as_nanos() as u64),
                    },
                );
            }
            Outcome::Mismatch | Outcome::Skipped => {
                s.unreadable.remove(&key);
            }
        }
        s.recount();
        if finding {
            let new = if key.kind == kind::COMPACTED {
                let f = (key.generation, key.file_id);
                let new = self.latch.damage(f).is_none();
                self.latch.mark_damaged_at(
                    f,
                    entry.repairs,
                    "the scheduled check read a hash other than the catalogue's twice".into(),
                );
                new && self.latch.damage(f).is_some()
            } else {
                s.damaged.insert(key.file_id, entry.item).is_none()
            };
            if new {
                s.stats.findings += 1;
            }
        }
    }

    /// Drops pending and held findings, damaged segments and retries that a quarantine record now names or that are
    /// gone; a dropped pending entry makes the state dirty.
    pub(super) fn resolve(&mut self) {
        let mut keys: BTreeMap<Key, Option<[u8; 32]>> = BTreeMap::new();
        {
            let s = lock(&self.handle.0);
            keys.extend(s.damaged.values().map(|i| (i.key, Some(i.hash))));
            keys.extend(
                s.unreadable
                    .values()
                    .map(|r| (r.item.key, Some(r.item.hash))),
            );
        }
        // Q-10754: live under another hash resolves a pending or held finding as a retirement does; a rebuild in place
        // restated the file, which the next pass reads under its new hash.
        let found = |k: &Key| (*k, self.found.get(k).copied());
        keys.extend(self.pending.iter().map(found));
        if let Some(p) = &self.pass {
            keys.extend(p.held.keys().map(found));
        }
        for (key, hash) in keys {
            let resolved = match self.source.look(key) {
                None => false,
                Some(Look::Live(h)) => hash.is_some_and(|x| x != h),
                Some(_) => true,
            };
            if !resolved {
                continue;
            }
            self.found.remove(&key);
            if self.pending.remove(&key) {
                self.dirty = true;
            }
            if let Some(p) = &mut self.pass
                && p.held.remove(&key).is_some()
            {
                self.dirty = true;
            }
            let mut s = lock(&self.handle.0);
            if s.damaged.get(&key.file_id).is_some_and(|i| i.key == key) {
                s.damaged.remove(&key.file_id);
            }
            s.unreadable.remove(&key);
            s.recount();
        }
    }

    pub(super) fn failed_write(&mut self, e: std::io::Error) {
        self.retry_at = Some(self.now().saturating_add(RETRY.as_nanos() as i64));
        lock(&self.handle.0).stats.error = Some(format!("the state file cannot be written: {e}"));
    }
}
