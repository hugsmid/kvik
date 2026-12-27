//! The status file on `kvik-maint` (`format.md` A.18): on its interval, at a change of level or pressure and at a new reason, and once
//! more when the store turns read-only (Q-13673) or stops cleanly (Q-13677).

use std::time::Duration;

use super::pressure::PressureHold;
use super::{Directories, Position, STATUS_INTERVAL, STATUS_POLL, StatusContent, Work};
use crate::directory::status::{StatusFile, counter, flag, stop};
use crate::directory::{self, Family};

#[derive(Debug, Default)]
pub(super) struct Status {
    at: Option<Duration>,
    polled: Option<Duration>,
    /// The level, pressure flag and reason codes of the last file.
    last: Option<(u8, bool, Vec<u16>)>,
    pressure: PressureHold,
    /// The file of a read-only store is written: no other follows it.
    ended: bool,
}

impl Directories {
    pub(super) fn status(
        &mut self,
        synced: Position,
        now: Duration,
        wall: i64,
    ) -> Option<Duration> {
        self.opts.hook.as_ref()?;
        if let Some(t) = self.status.polled.filter(|t| now < *t + STATUS_POLL) {
            return Some(t + STATUS_POLL - now);
        }
        self.status.polled = Some(now);
        let Some((level, waits, reasons)) = self.call(|h| h.health()) else {
            return Some(
                self.last_status(false, synced, now, wall)
                    .unwrap_or(STATUS_POLL),
            );
        };
        let hold = self.opts.status_interval.unwrap_or(STATUS_INTERVAL);
        let pressure = self.status.pressure.observe(waits, now, wall, hold);
        // A reason that ended waits for the interval, so one that comes and goes writes no file each time (A.18).
        let changed = self.status.last.as_ref().is_none_or(|(l, p, named)| {
            (*l, *p) != (level, pressure) || reasons.iter().any(|r| !named.contains(r))
        });
        let due = self
            .opts
            .status_interval
            .is_some_and(|i| self.status.at.is_none_or(|t| now >= t + i));
        if (changed || due)
            && !self.backing_off(Work::Status, now)
            && let Some(content) = self.call(|h| h.status())
        {
            let last = (content.health, pressure, content.reasons.clone());
            let since = self.status.pressure.since;
            if self.write_status(content, stop::RUNNING, (pressure, since), synced, now, wall) {
                self.status.at = Some(now);
                self.status.last = Some(last);
            }
        }
        Some(STATUS_POLL)
    }

    /// Writes the one status file of a store that turned read-only, where the disk takes it (Q-13673): the only file
    /// operation after a fault. Returns how long until it is to be tried again; `None` once nothing is owed.
    pub(in crate::writer) fn last_status(
        &mut self,
        halted: bool,
        synced: Position,
        now: Duration,
        wall: i64,
    ) -> Option<Duration> {
        self.opts.hook.as_ref()?;
        if self.status.ended || self.refused.contains(&Family::Status) {
            return None;
        }
        if let Some(wait) = self.retry_in(Work::Status, now) {
            return Some(wait);
        }
        let Some(content) = self.call(|h| h.last_status(halted)) else {
            return Some(STATUS_POLL);
        };
        if self.number_status().is_err() {
            self.failed(Work::Status, now);
        } else {
            self.status.ended =
                self.write_status(content, stop::RUNNING, (false, None), synced, now, wall);
        }
        if self.status.ended {
            None
        } else {
            Some(self.retry_in(Work::Status, now).unwrap_or(STATUS_POLL))
        }
    }

    /// [`Directories::last_status`] at a stop: one try, whatever the waits.
    pub(in crate::writer) fn stop_status(
        &mut self,
        halted: bool,
        synced: Position,
        now: Duration,
        wall: i64,
    ) {
        self.backoff.remove(&Work::Status);
        self.last_status(halted, synced, now, wall);
    }

    /// Marks a clean stop in one more file, after [`Directories::stop_status`] and tried once: no other says that the
    /// writer shut down (Q-13677).
    pub(in crate::writer) fn clean_stop(&mut self, synced: Position, now: Duration, wall: i64) {
        if self.status.ended || self.refused.contains(&Family::Status) {
            return;
        }
        if let Some(content) = self.call(|h| h.stop_status())
            && self.number_status().is_ok()
        {
            self.status.ended =
                self.write_status(content, stop::CLEAN, (false, None), synced, now, wall);
        }
    }

    /// Before the start's first step the files on disk are not known, and a reader takes the highest id.
    fn number_status(&mut self) -> std::io::Result<()> {
        if self.listed() {
            return Ok(());
        }
        let next = self.next_id.entry(Family::Status).or_insert(1);
        for (family, id, _) in directory::list(&*self.fs, &self.dir)? {
            if family == Family::Status {
                *next = (*next).max(id + 1);
            }
        }
        Ok(())
    }

    fn write_status(
        &mut self,
        content: StatusContent,
        stop: u8,
        (pressure, pressure_since): (bool, Option<i64>),
        synced: Position,
        now: Duration,
        wall: i64,
    ) -> bool {
        let mut counters = content.counters;
        counters.retain(|(id, _)| *id != counter::DERIVED_FAILED && *id != counter::UNLISTED);
        counters.push((counter::DERIVED_FAILED, self.stats.failed));
        counters.push((counter::UNLISTED, self.stats.unlisted));
        counters.sort_unstable();
        let s = StatusFile {
            interval_ns: self
                .opts
                .status_interval
                .map(|i| u64::try_from(i.as_nanos()).unwrap_or(u64::MAX)),
            mark_synced: synced,
            health: content.health,
            flags: if content.partial { flag::PARTIAL } else { 0 },
            stop,
            pressure,
            pressure_since,
            slot_count: content.slot_count,
            reasons: content.reasons,
            counters,
        };
        let store_id = self.store_id;
        self.write(
            Family::Status,
            |f| s.encode(f, store_id).unwrap_or_default(),
            now,
            wall,
        )
    }
}
