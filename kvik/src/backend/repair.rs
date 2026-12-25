//! Self-repair on the model backend (`spec.md` §8 Self-repair): losses, corruptions, attention and the step, all read
//! from the model's records at each call.

use km::engine::{Alert as ModelAlert, Corruption, FileClass, FileId};
use kvik_files::desc::kind;
use kvik_model as km;

use super::convert::{dur_nanos, mpos, pos, ts};
use super::{Result, Slot, convert};
use crate::config::{RepairAcknowledge, RepairConfig};
use crate::health::{
    Alert, Closed, CorruptionId, CorruptionReport, Health, LossCause, LossKind, LossReport,
    LossState, MarkState, Reason, ResendRequest,
};
use crate::time::{Span, Timestamp};
use crate::types::Position;

/// The model's keys; the lost-object rule keeps the model's defaults, as this backend checks no bucket.
pub(super) fn model_repair(c: &RepairConfig) -> Result<km::engine::RepairConfig> {
    Ok(km::engine::RepairConfig {
        manual: c.acknowledge == RepairAcknowledge::Manual,
        resend_wait: dur_nanos(c.resend_wait, "repair.resend_wait")?,
        suspect_after: c.suspect_after,
        suspect_within: dur_nanos(c.suspect_within, "repair.suspect_within")?,
        ..km::engine::RepairConfig::default()
    })
}

impl Slot {
    /// Closes the losses whose re-send stage has ended (Q-12748); a store that cannot write closes none.
    pub(super) fn repair_step(&mut self) -> Result<()> {
        match self.model.repair() {
            Ok(_) | Err(km::engine::Error::ReadOnly) => Ok(()),
            Err(e) => Err(convert::error(e)),
        }
    }

    /// A stopped store keeps the time it stopped at.
    fn sync_open_clock(&mut self) {
        if self.open {
            self.sync_clock();
        }
    }

    pub(crate) fn losses(&mut self) -> Vec<LossReport> {
        self.sync_open_clock();
        let losses = self.model.losses();
        losses.into_iter().map(|l| self.loss_report(l)).collect()
    }

    fn loss_report(&self, l: km::recovery::Loss) -> LossReport {
        LossReport {
            identity: pos(l.identity),
            kind: match l.kind {
                km::recovery::LossKind::DataLost => LossKind::DataLost,
                km::recovery::LossKind::PossibleLoss => LossKind::PossibleLoss,
            },
            cause: match l.cause {
                km::recovery::LossCause::Corruption => LossCause::Corruption,
                km::recovery::LossCause::TruncatedTail => LossCause::TruncatedTail,
                km::recovery::LossCause::LostInBucket => LossCause::LostInBucket,
            },
            first: l.first.map(pos),
            last: l.last.map(pos),
            file_id: None,
            bytes: 0,
            readable_commit_blocks: l.tail.batches,
            mark_state: match l.mark_state {
                km::recovery::MarkState::Readable => MarkState::Readable,
                km::recovery::MarkState::Missing => MarkState::Missing,
                km::recovery::MarkState::Unreadable => MarkState::Unreadable,
                km::recovery::MarkState::Stale => MarkState::Stale,
            },
            boot_id: None,
            commit_time_before: None,
            commit_time_after: None,
            cursors_missing: self
                .consumers
                .iter()
                .filter(|(_, c)| l.cursors_missing.contains(&c.id))
                .map(|(name, _)| name.clone())
                .collect(),
            recorded: l.recorded,
            acknowledged: l.acknowledged,
            absorbed: l.absorbed.into_iter().map(pos).collect(),
            state: l.state.map(loss_state),
        }
    }

    pub(crate) fn acknowledge_losses(&mut self, epoch: u64, ids: &[Position]) -> Result<()> {
        self.writable(epoch)?;
        let ids: Vec<_> = ids.iter().copied().map(mpos).collect();
        self.model.acknowledge_losses(&ids).map_err(convert::error)
    }

    pub(crate) fn acknowledge_corruptions(
        &mut self,
        epoch: u64,
        ids: &[CorruptionId],
    ) -> Result<()> {
        self.writable(epoch)?;
        let ids: Vec<Corruption> = ids.iter().filter_map(|id| self.corruption(id)).collect();
        self.model
            .acknowledge_corruptions(&ids)
            .map_err(convert::error)
    }

    pub(crate) fn repair_done(&mut self, epoch: u64, identity: Position) -> Result<()> {
        self.writable(epoch)?;
        self.model
            .repair_done(mpos(identity))
            .map_err(convert::error)?;
        self.wake_all();
        Ok(())
    }

    pub(crate) fn resend_requests(&mut self) -> Vec<ResendRequest> {
        self.sync_open_clock();
        self.model
            .resend_requests()
            .into_iter()
            .map(|r| ResendRequest {
                identity: pos(r.identity),
                first: pos(r.first),
                last: pos(r.last),
                received_after: None,
                received_before: None,
                until: ts(r.until),
                series: None,
            })
            .collect()
    }

    /// What asks for a person (`spec.md` §8 Attention); never `BackupFailed` (Q-12747).
    pub(crate) fn attention(&mut self) -> Vec<Alert> {
        self.sync_open_clock();
        let reports = self.model.corruptions();
        let mut out = Vec::new();
        for a in self.model.attention() {
            match a {
                ModelAlert::Corruption(id) => out.extend(
                    reports
                        .iter()
                        .find(|c| c.id == id)
                        .map(|c| Alert::Corruption(self.corruption_report(c, &reports))),
                ),
                ModelAlert::StorageSuspect(corruptions) => out.push(Alert::StorageSuspect {
                    corruptions,
                    within: self.suspect_within(),
                }),
                ModelAlert::Fault => {
                    if let Health::ReadOnly { cause, .. } = self.health() {
                        out.push(Alert::Fault(cause));
                    }
                }
                ModelAlert::BackupStalled => {}
            }
        }
        out
    }

    /// `Reason::StorageSuspect`, while it holds.
    pub(crate) fn suspect(&mut self) -> Option<Reason> {
        self.sync_open_clock();
        self.model.health().reasons.iter().find_map(|r| match r {
            km::engine::Reason::StorageSuspect(n) => Some(self.suspect_reason(*n)),
            _ => None,
        })
    }

    pub(super) fn suspect_reason(&self, corruptions: u32) -> Reason {
        Reason::StorageSuspect {
            corruptions,
            within: self.suspect_within(),
        }
    }

    fn suspect_within(&self) -> Span {
        Span(self.model.config.repair.suspect_within)
    }

    /// `c` among `all`. As on the durable backend, only the latest finding of a file stands for its present state.
    fn corruption_report(
        &self,
        c: &km::engine::CorruptionReport,
        all: &[km::engine::CorruptionReport],
    ) -> CorruptionReport {
        let d = &self.model.disk;
        let latest = |f: FileId, epoch: Option<u64>| {
            let later = |e: Option<u64>| epoch.is_some_and(|x| e.is_none_or(|e| e > x));
            !all.iter()
                .any(|o| matches!(o.id, Corruption::File(g, e) if g == f && later(e)))
        };
        let (id, repaired) = match c.id {
            Corruption::File(f, epoch) => (
                CorruptionId::File {
                    kind: self.file_kind(f),
                    file_id: f.0,
                    epoch,
                },
                !(latest(f, epoch) && (d.quarantined.contains(&f) || d.judged_lost.contains(&f)))
                    && !d
                        .lost_files()
                        .iter()
                        .any(|(g, _, e)| *g == f && Some(*e) == epoch),
            ),
            Corruption::Range(p) => (CorruptionId::Range(pos(p)), false),
        };
        CorruptionReport {
            id,
            found_at: c.at.map_or(Timestamp(0), ts),
            loss: c.loss.map(pos),
            repaired,
            kept: None,
        }
    }

    /// The model's name of a corruption; `None` for one it cannot hold.
    fn corruption(&self, id: &CorruptionId) -> Option<Corruption> {
        match *id {
            CorruptionId::File {
                kind,
                file_id,
                epoch,
            } => {
                let f = FileId(file_id);
                (self.file_kind(f) == kind).then_some(Corruption::File(f, epoch))
            }
            CorruptionId::Range(p) => Some(Corruption::Range(mpos(p))),
            CorruptionId::ManifestRecord { .. } => None,
        }
    }

    /// A file the model no longer holds counts as a log segment, so that a finding of it can still be named seen.
    fn file_kind(&self, f: FileId) -> u8 {
        match self.model.disk.files.get(&f).map(|x| x.class) {
            Some(FileClass::Segment) | None => kind::LOG_SEGMENT,
            Some(_) => kind::COMPACTED,
        }
    }
}

fn loss_state(s: km::recovery::LossState) -> LossState {
    use km::recovery::{LossState as M, Outcome};
    match s {
        M::Found => LossState::Found,
        M::Copying => LossState::Copying,
        M::AwaitingResend { until } => LossState::AwaitingResend {
            until: Timestamp(until),
        },
        M::AwaitingOperator => LossState::AwaitingOperator,
        M::Closed(Outcome::Restored(positions)) => {
            LossState::Closed(Closed::Restored { positions })
        }
        M::Closed(Outcome::ResendEnded) => LossState::Closed(Closed::ResendEnded),
        M::Closed(Outcome::Operator) => LossState::Closed(Closed::Operator),
    }
}
