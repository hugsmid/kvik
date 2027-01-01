//! The release executor's turn in the chunk job (chunk track design §6.2 C3f2): it runs while the job waits and once as
//! each wait ends, one governed step at a time, under the manifest slot.

use std::time::Duration;

use kvik_files::catalogue::Catalogue;
use kvik_files::damage::Damaged;
use kvik_files::desc::FileRef;
use kvik_files::release::Backup;
use kvik_log::writer::share::Next;

use super::retire::READ_BACK_PIECE;
use super::{Compactor, RETRY, lock};
use crate::durable::loss::Latch;
use crate::durable::release_executor::{Did, Inputs};

/// The files that hold a release as not live holders (Q-7060): marked damaged or refused in this run.
pub(crate) fn release_holds(
    latch: &crate::durable::loss::Latch,
) -> std::collections::BTreeSet<kvik_files::desc::FileRef> {
    super::repair::holding(latch)
}

impl Compactor {
    /// The copy of `f` replaced it under the lock the caller holds: what was read of the old file licenses, holds and
    /// marks nothing (Q-11994).
    pub(crate) fn swapped(&mut self, f: FileRef) {
        if let Some(r) = &mut self.releaser {
            r.forget(f);
        }
        if matches!(&self.state, super::State::ReadBack(_, (g, _)) if *g == f) {
            self.state = super::State::Plan;
        }
        self.evidence.device.retain(|(g, _), _| *g != f);
        self.tries.remove(&f);
        self.replan();
    }

    /// Q-9562: a store with a backup, attached in this run or recorded, is held by the backup rows (3.3). Read under the
    /// slot in the step that unlinks, never earlier: `attach_backup` sets `attached` under it.
    pub(super) fn backup(&self, c: &Catalogue) -> Option<Backup> {
        let now = Duration::from_nanos(self.env_clock.monotonic().0);
        let r = self.gauge.read(now);
        (r.attached || c.has_backup()).then_some(Backup {
            attached: r.attached,
            uploaded_through: r.marked_through,
            stalled: r.stalled,
        })
    }

    pub(super) fn release_next(&mut self) -> Next {
        let due = self
            .release_at
            .is_none_or(|t| kvik_log::writer::Clock::monotonic(&*self.clock) >= t);
        if self.releaser.is_some() && self.ctx.get().is_some() && due {
            Next::Device(0)
        } else {
            Next::Idle
        }
    }

    pub(super) fn release_step(&mut self) {
        self.release_owed = false;
        let Some(ctx) = self.ctx.get() else {
            return;
        };
        if self.releaser.is_none() {
            return;
        }
        let mut d = match ctx.slot.drive() {
            Ok(d) => d,
            Err(_) => {
                #[cfg(test)]
                {
                    self.held = true;
                }
                self.release_at = Some(kvik_log::writer::Clock::monotonic(&*self.clock) + RETRY);
                return;
            }
        };
        let damaged = Damaged::of(release_holds(&self.latch), d.appender().catalogue());
        let x = Inputs {
            fs: &*self.fs,
            dir: &self.dir,
            store_id: self.store_id,
            now: self.env_clock.wall().0,
            synchronised: self.env_clock.synchronised(),
            monotonic: self.env_clock.monotonic(),
            damaged: &damaged,
            backup: self.backup(d.appender().catalogue()),
            budget: READ_BACK_PIECE,
        };
        let Some(releaser) = self.releaser.as_mut() else {
            return;
        };
        let did = releaser.step(&mut *d, &x, &mut self.leases);
        mark_mismatches(
            &self.latch,
            d.appender().catalogue(),
            releaser.take_mismatches(),
        );
        drop(d);
        let stats = releaser.stats().clone();
        let faulted = matches!(did, Ok(Did::Faulted)) || releaser.faulted();
        lock(&self.report).release = stats;
        if faulted {
            // Q-7710: no run, retire or release follows in this process run (A1.3).
            return self.stop();
        }
        let again = match did {
            Ok(Did::Read | Did::Recorded(_) | Did::Unlinked(_) | Did::KeptAside) => Duration::ZERO,
            Ok(Did::Nothing | Did::Held(_) | Did::Faulted) | Err(_) => RETRY,
        };
        self.release_at = Some(kvik_log::writer::Clock::monotonic(&*self.clock) + again);
    }
}

/// Q-7083, H-6: marks each mismatched holder only while the catalogue still lists it live with the compared hash, so a
/// repair published since is not marked.
pub(super) fn mark_mismatches(latch: &Latch, c: &Catalogue, mismatched: Vec<(FileRef, [u8; 32])>) {
    for (h, hash) in mismatched {
        if let Some(f) = c
            .file(h)
            .filter(|f| f.is_live() && f.description.hash == hash)
        {
            latch.mark_damaged(
                (f.description.generation, h.file_id),
                "the release's device read-back did not match the manifest's hash".into(),
            );
        }
    }
}
