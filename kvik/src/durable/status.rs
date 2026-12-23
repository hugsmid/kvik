//! Health, losses and statistics of the durable store (spec §11).

use super::manifest::Rebuilds;
use super::*;
use crate::health::{Alert, CorruptionId, LossState, MaintenanceStats, PathStats, Waits};
use kvik_files::appender::AcknowledgeError;

#[cfg(test)]
thread_local! {
    /// Set by tests: run once by this thread's next repair step, between its read of the losses and its append.
    pub(super) static LOSSES_READ: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

impl Writer {
    /// `f` on the deliverer once it has taken what is acknowledged and its summaries are exact.
    pub(super) fn held<R>(&self, f: impl FnOnce(&deliver::Deliverer) -> R) -> Option<R> {
        self.hub.as_ref()?.run_quiet(|d, c| d.held(c).then(|| f(d)))
    }

    pub(crate) fn losses(&self) -> Vec<LossReport> {
        self.loss_reports().0
    }

    /// Every loss report this process holds, and why the files could not be read, if they could not: the reports
    /// the files hold, then those of the start that could not record them, then those of this process's reads,
    /// less the positions live compacted files serve (Q-10445). The files' reports come from the loss watch after
    /// it caught up (Q-926, Q-927).
    pub(crate) fn loss_reports(&self) -> (Vec<LossReport>, Option<String>) {
        let (mut out, error, chunks) = self.held_reports();
        if out.iter().any(|l| l.kind == LossKind::DataLost)
            && let Some(chunks) = chunks.or_else(|| {
                read::chunks::Chunks::try_read(&*self.env.fs, &self.dir, &self.store_id, u64::MAX)
                    .ok()
                    .map(Arc::new)
            })
        {
            loss::unserved(&mut out, &chunks, &|f| self.latch.serves(f));
        }
        (out, error)
    }

    /// The reports of [`Writer::loss_reports`] with served positions kept, and the watch's catalogue view.
    fn held_reports(
        &self,
    ) -> (
        Vec<LossReport>,
        Option<String>,
        Option<Arc<read::chunks::Chunks>>,
    ) {
        let (read, records, latched, chunks) = {
            let mut w = lock(&self.watch);
            let read = match self.catch_up(&mut w) {
                Ok(()) => Ok(w.reports()),
                Err(e) => Err(reader::query_error(&self.dir, e)),
            };
            let chunks = w.chunks(&*self.env.fs, &self.dir, &self.store_id);
            let latched = self.latch.found_unrecorded(w.recorded());
            (read, loss::identities(w.recorded()), latched, chunks)
        };
        let (read, error) = match read {
            Ok(v) => (v, None),
            Err(e) => (Vec::new(), Some(e.to_string())),
        };
        // Q-11596: the watch passes over a removed segment the compacted files serve; the process's reader does not.
        let error = error.or_else(|| {
            let r = lock(&self.reader).clone()?;
            r.missing().map(|e| e.to_string())
        });
        let (mut out, found): (Vec<_>, Vec<_>) = read.into_iter().partition(|l| l.recorded);
        loss::merge(&mut out, self.start_losses.iter().cloned(), &records);
        loss::merge(&mut out, found, &records);
        loss::merge(&mut out, latched, &records);
        lock(&self.acks).mark_with(&mut out, &self.repair, self.env.clock.wall().0, &|l| {
            self.driver.held(l)
        });
        (out, error, chunks)
    }

    /// Catches the loss watch up, passing over a missing segment that lies wholly at or below C(g) as the key lookups
    /// pass over damage there (Q-11333).
    fn catch_up(&self, w: &mut loss::Watch) -> Result<(), kvik_log::reader::ReaderError> {
        loop {
            let missing = match w.catch_up(&self.latch) {
                Err(kvik_log::reader::ReaderError::SegmentMissing { file_id }) => file_id,
                r => return r,
            };
            let gone = kvik_log::reader::ReaderError::SegmentMissing { file_id: missing };
            let Some(g) = w
                .chunks(&*self.env.fs, &self.dir, &self.store_id)
                .and_then(|c| c.below_in(missing))
            else {
                return Err(gone);
            };
            if !w.pass_over(start::log_reader(&self.dir, &self.env)?, g, missing)? {
                return Err(gone);
            }
        }
    }

    /// Acknowledges `data_lost` losses in one manifest record (W5): each one's extent under every identity it stands
    /// for, and the corruptions they came from named seen; `acknowledged` is then read from the catalogue only.
    pub(crate) fn acknowledge_losses(&self, ids: &[Position]) -> Result<(), WriteError> {
        self.writable().map_err(|e| e.write(&self.dir))?;
        let acks = lock(&self.acks).clone();
        let held = self.held_reports().0;
        // Q-11331: identities resolve against the reports before served positions are left out.
        let closed: Vec<_> = held
            .iter()
            .filter(|l| {
                ids.contains(&l.identity)
                    && l.kind == LossKind::DataLost
                    && l.state != Some(LossState::Copying)
            })
            .collect();
        let (losses, seen) = closed.iter().map(|l| acks.acknowledging(l)).fold(
            (Vec::new(), Vec::new()),
            |(mut a, mut b), (x, y)| {
                a.extend(x);
                b.extend(y);
                (a, b)
            },
        );
        self.acknowledge(losses, seen)?;
        // Q-12171: every closing record ends `repair_done`'s note, and a refused one keeps it.
        for l in closed {
            self.driver.forget(l);
        }
        Ok(())
    }

    /// The driver's step (repair-85c 2.4): under `Automatic`, closes each loss whose stage 2 ended with outcome 2;
    /// writes nothing while the store cannot write. Returns how many records were written.
    pub(crate) fn drive_repair(&self) -> usize {
        self.close_step().unwrap_or(0)
    }

    fn close_step(&self) -> Result<usize, WriteError> {
        self.writable().map_err(|e| e.write(&self.dir))?;
        let unwritable = |why: &str| Error::ReadOnly(why.to_string()).write(&self.dir);
        let Some(slot) = self.manifest.as_ref().and_then(|m| m.slot.clone()) else {
            return Ok(0);
        };
        if self.repair.acknowledge == crate::config::RepairAcknowledge::Manual {
            return Ok(0);
        }
        let wall = self.env.clock.wall().0;
        if repair::driver::due(&self.losses(), wall, &self.driver).is_empty() {
            return Ok(0);
        }
        let hold = || slot.wait().map_err(|_| Error::Closed.write(&self.dir));
        let before = {
            let d = hold()?;
            self.driver.note_catalogue(d.appender().catalogue());
            repair::driver::closed(d.appender().catalogue())
        };
        let due = repair::driver::due(&self.losses(), wall, &self.driver);
        if due.is_empty() {
            return Ok(0);
        }
        #[cfg(test)]
        if let Some(f) = LOSSES_READ.take() {
            f();
        }
        // S4: a closing another writer added after `before` was read decides; the step writes only what is left.
        let mut d = hold()?;
        let now = repair::driver::closed(d.appender().catalogue());
        let mut n = 0;
        for l in &due {
            let left = repair::driver::standing(d.appender().catalogue(), l);
            n += repair::driver::close(&mut d, l, repair::driver::RESEND_ENDED, wall, |id| {
                now.get(&id) > before.get(&id) || left.contains(&id)
            })
            .map_err(|e| unwritable(&e.to_string()))?;
            self.driver.forget(l);
        }
        Ok(n)
    }

    /// `repair_done` (repair-85c 2.4): ends the stage of a loss awaiting re-send; others write nothing. Under
    /// `Automatic` an unguarded loss is closed before it returns.
    pub(crate) fn repair_done(&self, identity: Position) -> Result<(), WriteError> {
        self.writable().map_err(|e| e.write(&self.dir))?;
        let awaiting = |ls: Vec<LossReport>| {
            ls.into_iter().find(|l| {
                l.identity == identity && matches!(l.state, Some(LossState::AwaitingResend { .. }))
            })
        };
        if awaiting(self.losses()).is_none() {
            return Ok(());
        }
        self.driver.note_done(identity);
        self.close_step().map(|_| ())
    }

    /// The open re-send requests (repair-85c 2.4).
    pub(crate) fn resend_requests(&self) -> Vec<crate::health::ResendRequest> {
        repair::driver::requests(&self.losses(), self.env.clock.wall().0, &self.driver)
    }

    /// Names corruptions seen (`spec.md` §8 Attention); an id the records do not show is left out.
    pub(crate) fn acknowledge_corruptions(&self, ids: &[CorruptionId]) -> Result<(), WriteError> {
        self.writable().map_err(|e| e.write(&self.dir))?;
        let seen = lock(&self.acks).resolve(ids);
        self.acknowledge(Vec::new(), seen)
    }

    /// Every corruption no manifest record names as seen.
    pub(crate) fn attention(&self) -> Vec<Alert> {
        lock(&self.acks).alerts()
    }

    fn acknowledge(
        &self,
        losses: Vec<kvik_files::record::AckedLoss>,
        seen: Vec<kvik_files::corruption::Corruption>,
    ) -> Result<(), WriteError> {
        if losses.is_empty() && seen.is_empty() {
            return Ok(());
        }
        let unwritable = |why: &str| Error::ReadOnly(why.to_string()).write(&self.dir);
        let slot = self
            .manifest
            .as_ref()
            .and_then(|m| m.slot.clone())
            .ok_or_else(|| unwritable("the manifest cannot take records in this process"))?;
        let mut d = slot.wait().map_err(|_| Error::Closed.write(&self.dir))?;
        d.acknowledge(losses, seen, self.env.clock.wall().0)
            .map_err(|e| unwritable(&e.to_string()))?;
        drop(d);
        Ok(())
    }

    /// P-12 as changed by restore design Amendment 3: an epoch no rebuild record has is a no-op (Q-8298), as is any
    /// epoch when the writer has no manifest appender (a corrupt record met after the start).
    pub(crate) fn acknowledge_manifest_rebuild(&self, epoch: u64) -> Result<(), WriteError> {
        self.writable().map_err(|e| e.write(&self.dir))?;
        let unwritable = |why: &str| Error::ReadOnly(why.to_string()).write(&self.dir);
        let Some(slot) = self.manifest.as_ref().and_then(|m| m.slot.clone()) else {
            return Ok(());
        };
        let mut d = slot.wait().map_err(|_| Error::Closed.write(&self.dir))?;
        match d.acknowledge_rebuild(epoch, self.env.clock.wall().0) {
            Ok(_) => Ok(()),
            Err(AcknowledgeError::NotFinal) => Err(WriteError::NotFinal),
            Err(e) => Err(unwritable(&e.to_string())),
        }
    }

    fn rebuilds(&self) -> Rebuilds {
        self.manifest
            .as_ref()
            .map(|m| *lock(&m.rebuilds))
            .unwrap_or_default()
    }

    pub(crate) fn health(&self) -> Health {
        if self.closed.load(Ordering::SeqCst) {
            return Health::Closed;
        }
        let mut reasons: Vec<Reason> = Vec::new();
        if let Some((epoch, provisional)) = self.rebuilds().unacknowledged {
            reasons.push(Reason::ManifestRebuilt { epoch, provisional });
        }
        if let Some(log) = self.log().as_ref() {
            reasons.extend(log.reasons().into_iter().map(health_reason));
        }
        for &file_id in &lock(&self.counters).start_unreadable {
            if !reasons.contains(&Reason::SegmentUnreadable { file_id }) {
                reasons.push(Reason::SegmentUnreadable { file_id });
            }
        }
        // Q-13018: until the records speak for it.
        for file_id in self.latch.unreadable_holes() {
            if !reasons.contains(&Reason::SegmentUnreadable { file_id }) {
                reasons.push(Reason::SegmentUnreadable { file_id });
            }
        }
        let (losses, error) = self.loss_reports();
        reasons.extend(
            losses
                .into_iter()
                .filter(|l| l.kind == LossKind::DataLost && !l.acknowledged)
                .map(Reason::DataLost),
        );
        if let Some(error) = error {
            reasons.push(Reason::LossesUnknown { error });
        }
        if let Some(r) = &self.restore {
            reasons.extend(r.reports.iter().cloned().map(Reason::SetAside));
        }
        // Q-750, Q-755, Q-929: decisions made this run without data that could not be read, and damaged regions no
        // lost range and no report of the process stands for, from their own counts (not `duplicates_unchecked`,
        // which a fact on no local tier also raises).
        let (readings, start_regions) = {
            let c = lock(&self.counters);
            (c.unchecked_readings, c.start_regions)
        };
        let (delivery, consumer_regions) = self
            .hub
            .as_ref()
            .map(|h| h.run_quiet(|d, _| (d.delivery_stats(), d.regions_unreported())))
            .unwrap_or_default();
        let regions = start_regions + consumer_regions;
        if readings + delivery.unchecked + delivery.evaluations_unchecked + regions > 0 {
            reasons.push(Reason::LocalDataUnreadable {
                readings,
                deliveries: delivery.unchecked,
                evaluations: delivery.evaluations_unchecked,
                regions,
            });
        }
        if let Some(cause) = self.tree.as_ref().and_then(|t| t.behind()) {
            reasons.push(Reason::TreeBehind { cause });
        }
        if let Some((lag, cause)) = self
            .job
            .as_ref()
            .and_then(|j| lock(j).behind(self.env.clock.wall().0))
        {
            reasons.push(Reason::CompactionBehind { lag, cause });
        }
        let mark_held = reasons
            .iter()
            .any(|r| matches!(r, Reason::DiskLow { .. } | Reason::DiskCritical { .. }));
        if let Some(r) = self.disk_look(mark_held).and_then(|(r, _)| r) {
            reasons.push(r);
        }
        let now = self.mono();
        reasons.extend(
            self.latch
                .damage_reasons()
                .into_iter()
                .map(|r| self.copy.annotate(r, now)),
        );
        if let Some(m) = &self.manifest {
            let attached = self.backup.gauge.attached.load(Ordering::SeqCst);
            let damaged = lock(&m.damaged).reasons(attached, &self.latch);
            reasons.extend(
                damaged
                    .into_iter()
                    .filter(|r| !reasons.contains(r))
                    .collect::<Vec<_>>(),
            );
        }
        if let Some(s) = &self.scrub {
            reasons.extend(
                s.reasons()
                    .into_iter()
                    .filter(|r| !reasons.contains(r))
                    .collect::<Vec<_>>(),
            );
        }
        reasons.extend(self.backup.reason(&*self.env.clock));
        match (self.fault().map(|f| self.fault_of(&f)), reasons.is_empty()) {
            (Some(cause), _) => Health::ReadOnly { cause, reasons },
            (None, true) => Health::Ok,
            (None, false) => Health::Degraded { reasons },
        }
    }

    pub(crate) fn stats(&self) -> Stats {
        let log = self.log();
        let ls = log.as_ref().map(Log::stats);
        let waiting = log.as_ref().and_then(|l| {
            l.reasons().into_iter().find_map(|r| match r {
                LogReason::IngestWaiting(w) => Some(wait_out(w)),
                _ => None,
            })
        });
        let queue_depth = log.as_ref().map_or(0, Log::queue_depth);
        let waits = log.as_ref().map(Log::maint_wait_totals);
        drop(log);
        let maintenance = self.maintenance_stats(waits);
        let c = lock(&self.counters);
        let mut sorted: Vec<Duration> = c.latencies.iter().copied().collect();
        sorted.sort();
        let pct = |p: usize| {
            sorted
                .get((sorted.len() * p / 100).min(sorted.len().saturating_sub(1)))
                .copied()
                .unwrap_or_default()
        };
        let free = self.env.fs.space(&self.dir).map_or(0, |s| s.free);
        let paths = self
            .disk_look(true)
            .map(|(_, p)| vec![p])
            .unwrap_or_default();
        Stats {
            ingest: IngestStats {
                queue_depth,
                waiting,
                waited: c.waited,
                waits: c.waits.clone(),
                batches: ls.as_ref().map_or(0, |s| s.batches),
                syncs: ls.as_ref().map_or(0, |s| s.syncs),
                sync_holds: ls.as_ref().map_or(0, |s| s.sync_holds),
                sync_hold_time: ls.as_ref().map_or(Duration::ZERO, |s| s.sync_hold_time),
                commit_latency: Latency {
                    p50: pct(50),
                    p99: pct(99),
                    max: c.max_latency,
                },
                slow_path: c.slow_path,
                start_whole: c.start_whole,
                start_seeded: c.start_seeded,
                start_scanning: lock(&self.scan).as_ref().is_some_and(|s| !s.done()),
            },
            log: LogStats {
                durable: ls.as_ref().map_or(Position::ORIGIN, |s| pos(s.durable)),
                mark_synced: ls.as_ref().map_or(Position::ORIGIN, |s| pos(s.mark_synced)),
                mark_sync: match ls.as_ref().map(|s| s.mark_sync) {
                    Some(LogMarkSyncMode::EveryCommit { reason }) => MarkSyncMode::EveryCommit {
                        reason: format!("{reason:?}"),
                    },
                    _ => MarkSyncMode::Interval,
                },
                open_file_id: ls.as_ref().and_then(|s| s.open_file_id),
                sealed_segments: ls.as_ref().map_or(0, |s| s.sealed_segments),
                bytes: ls.as_ref().map_or(0, |s| s.bytes),
                sync_interval: ls.as_ref().map_or(Duration::ZERO, |s| s.sync_interval),
                sync_time: ls.as_ref().and_then(|s| s.sync_time),
                manifest_rebuilds: self.rebuilds().count,
                loss_identities_rebuilt: 0,
            },
            disk: DiskStats { free, paths },
            clock: ClockStats::default(),
            delivery: self
                .hub
                .as_ref()
                .map(|h| h.run_quiet(|d, _| d.delivery_stats()))
                .unwrap_or_default(),
            maintenance,
            restore: self.restore_stats(),
            scrub: self
                .scrub
                .as_ref()
                .map(|s| s.stats(self.env.clock.wall()))
                .unwrap_or_default(),
            backup: self.backup.stats(),
        }
    }

    /// The hot path's disk ladder and statistics; `None` with no free-space source (§3).
    fn disk_look(&self, mark_held: bool) -> Option<(Option<Reason>, PathStats)> {
        let fs = &*self.env.fs;
        let kvik_log::fs::Space { free, total } = fs.space(&self.dir).ok()?;
        let ls = self.log().as_ref().map(Log::stats);
        let low_mark = kvik_log::fs::low_mark(
            (total > 0).then_some(total),
            self.limits.disk_low.percent(),
            self.limits.disk_low.bytes,
        );
        let mono = self.env.clock.monotonic().0 / 1_000_000_000;
        let look = crate::disk::Look {
            free,
            total,
            low_mark,
            store_bytes: ls.as_ref().map_or(0, |s| s.bytes),
            device: fs.device(&self.dir).ok().flatten(),
            generation: ls.as_ref().map_or(0, |s| pos(s.durable).generation),
            wall_secs: self.env.clock.wall().0.div_euclid(1_000_000_000),
            mono_secs: i64::try_from(mono).unwrap_or(i64::MAX),
            mark_held,
        };
        Some(lock(&self.disk).look(fs, &self.dir, look))
    }

    pub(super) fn maintenance_stats(
        &self,
        waits: Option<(kvik_log::writer::WaitTotals, kvik_log::writer::WaitTotals)>,
    ) -> MaintenanceStats {
        use std::sync::atomic::Ordering::Relaxed;
        let mut m = MaintenanceStats::default();
        if let Some((creation, seal)) = waits {
            m.creation_waits = Waits::from(creation);
            m.seal_waits = Waits::from(seal);
        }
        if let Some(j) = &self.job {
            let r = lock(j);
            m.work_time = r.work;
            m.bytes_read = r.bytes.read.load(Relaxed);
            m.bytes_written = r.bytes.written.load(Relaxed);
            m.runs = r.runs;
            m.failed_runs = r.failed_runs;
            m.rows_compacted = r.rows;
            m.chunk_bytes = r.chunk_bytes;
            m.longest_step = r.longest_step;
            m.repairs_failed = r.repairs_failed;
            m.repair_error = r.repair_error.clone();
            m.repairs_unavailable = r.repairs_unavailable;
            m.released_segments = r.release.released_segments;
            m.released_bytes = r.release.released_bytes;
            m.awaiting_release_bytes = r.release.awaiting_bytes;
            m.awaiting_release = r.release.awaiting_why.clone();
            m.held_at_unlink = r.release.held_at_unlink;
            m.released_under_file_loss = r.release.released_under_file_loss;
            m.read_back_cache_kept = r.release.read_back_cache_kept;
            m.lag = r.waiting_since.map_or(Duration::ZERO, |t| {
                Duration::from_nanos(u64::try_from(self.env.clock.wall().0 - t).unwrap_or(0))
            });
        }
        m
    }

    pub(crate) fn series_stats(&self, id: SeriesId) -> Option<SeriesStats> {
        lock(&self.decider).registry.get(id.0)?;
        let mut st = lock(&self.counters)
            .series
            .get(&id.0)
            .cloned()
            .unwrap_or_default();
        match self.held(|d| d.latest_t(id.0)) {
            Some(t) => st.latest_t = t.map(Timestamp),
            None => {
                if let Ok(r) = self.reader() {
                    let _ = r.with_again(|i, _| {
                        st.latest_t = i.latest_t(id.0).map(Timestamp);
                        Ok(())
                    });
                }
            }
        }
        Some(st)
    }

    /// Orphaned facts with positions in a range (spec §2.1).
    /// `Store::export_set_aside` (restore-83 §2.1): the facts the restores set aside in `range`, with series names.
    pub(crate) fn export_set_aside(
        &self,
        range: std::ops::RangeInclusive<Position>,
    ) -> Result<Vec<(String, Fact)>, crate::error::BackupError> {
        match &self.restore {
            Some(r) => super::set_aside::export(&self.dir, &self.env, &r.aside, &range),
            None => Ok(Vec::new()),
        }
    }

    /// `Stats.restore` (restore-83 §2.1): a store opens only once its restore is complete (Q-8120).
    fn restore_stats(&self) -> crate::health::RestoreStats {
        self.restore
            .as_ref()
            .map(|r| crate::health::RestoreStats {
                generation: r.generation,
                restored_end: Some(r.end),
                ..Default::default()
            })
            .unwrap_or_default()
    }

    pub(crate) fn export_orphaned(
        &self,
        range: std::ops::RangeInclusive<Position>,
    ) -> Result<Vec<Fact>, QueryError> {
        self.reader()?.with(|i, _| Ok(orphaned(i, &range)))
    }
}

pub(super) fn orphaned(i: &Index, range: &std::ops::RangeInclusive<Position>) -> Vec<Fact> {
    let mut out: Vec<Fact> = i
        .orphaned()
        .keys()
        .flat_map(|id| i.series_facts(*id))
        .filter(|s| range.contains(&pos(s.position)))
        .map(fact_out)
        .collect();
    out.sort_by_key(|f| f.position);
    out
}

/// A log reason as a health reason; one this version does not name stays visible as [`Reason::Other`] (Q-221 (d)).
fn health_reason(r: LogReason) -> Reason {
    match r {
        LogReason::IngestWaiting(w) => Reason::IngestWaiting(wait_out(w)),
        LogReason::DiskLow { free } => Reason::DiskLow { free },
        LogReason::DiskCritical { free } => Reason::DiskCritical { free },
        LogReason::SealBlocked { file_id } => Reason::SealBlocked { file_id },
        LogReason::SegmentDamaged { file_id } => Reason::SegmentDamaged { file_id },
        LogReason::SegmentUnreadable { file_id } => Reason::SegmentUnreadable { file_id },
        other => Reason::Other {
            reason: format!("{other:?}"),
        },
    }
}

#[cfg(test)]
mod reason_tests {
    use super::{LogReason, Reason, health_reason};

    #[test]
    fn a_log_reason_the_mapping_does_not_name_stays_in_health_with_its_name() {
        let r = health_reason(LogReason::Unmapped);
        assert_eq!(
            r,
            Reason::Other {
                reason: "Unmapped".into()
            }
        );
        assert_eq!(r.to_string(), "log reason Unmapped");
        assert_eq!(
            health_reason(LogReason::SegmentUnreadable { file_id: 4 }),
            Reason::SegmentUnreadable { file_id: 4 }
        );
    }
}
