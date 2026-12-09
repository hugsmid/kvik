//! The release executor's turn in the chunk job (chunk track design §6.2 C3f2): it runs while the job waits, one
//! governed step at a time, under the manifest slot.

use std::time::Duration;

use kvik_files::damage::Damaged;
use kvik_files::desc::{FileRef, kind};
use kvik_log::writer::share::Next;

use super::{Compactor, RETRY, lock};
use crate::durable::release_executor::{Did, Inputs};

/// Bytes one read-back step reads.
const READ_BACK_PIECE: usize = 1 << 20;

impl Compactor {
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
        let Some(ctx) = self.ctx.get() else {
            return;
        };
        if self.releaser.is_none() {
            return;
        }
        let mut d = match ctx.slot.drive() {
            Ok(d) => d,
            Err(_) => {
                self.release_at = Some(kvik_log::writer::Clock::monotonic(&*self.clock) + RETRY);
                return;
            }
        };
        let marks = self
            .latch
            .damaged()
            .into_iter()
            .map(|((_, file_id), _)| FileRef {
                kind: kind::COMPACTED,
                file_id,
            });
        let damaged = Damaged::of(marks, d.appender().catalogue());
        let x = Inputs {
            fs: &*self.fs,
            dir: &self.dir,
            store_id: self.store_id,
            now: self.env_clock.wall().0,
            synchronised: self.env_clock.synchronised(),
            monotonic: self.env_clock.monotonic(),
            damaged: &damaged,
            backup: false,
            budget: READ_BACK_PIECE,
        };
        let Some(releaser) = self.releaser.as_mut() else {
            return;
        };
        let did = releaser.step(&mut *d, &x);
        drop(d);
        let stats = releaser.stats().clone();
        lock(&self.report).release = stats;
        let again = match did {
            Ok(Did::Read | Did::Recorded(_) | Did::Unlinked(_)) => Duration::ZERO,
            Ok(Did::Nothing | Did::Held(_)) | Err(_) => RETRY,
        };
        self.release_at = Some(kvik_log::writer::Clock::monotonic(&*self.clock) + again);
    }
}
