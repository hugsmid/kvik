//! The repair driver: closing records of outcome 2, `repair_done` and re-send requests (repair-85c 2.4, A1.5).

use std::collections::BTreeSet;
use std::sync::Mutex;

use kvik_files::record::{AckedLoss, Acknowledgement, Body, OUTCOME_RESEND_ENDED};

use super::super::lock;
use super::super::manifest::{DriveError, StoreManifest};
use crate::health::{LossKind, LossReport, LossState, ResendRequest};
use crate::{Position, Timestamp};

/// Whether a copy of a lost file may still answer (repair-85c A1.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CopyAnswer {
    /// A copy is there or may still come.
    MayCome,
    /// No copy will come.
    NoCopy,
}

/// The one place "a copy may come" is asked (repair-85c A1.4).
pub(crate) trait CopyOracle: Send + Sync + std::fmt::Debug {
    /// The answer for the file-scoped part of `l`; `NoCopy` for a loss with no file.
    fn answer(&self, l: &LossReport) -> CopyAnswer;
}

/// A store with no backup: no copy ever comes, so no loss is guarded (A1.5, before B1).
#[derive(Debug)]
pub(crate) struct NoBackup;

impl CopyOracle for NoBackup {
    fn answer(&self, _: &LossReport) -> CopyAnswer {
        CopyAnswer::NoCopy
    }
}

/// The driver's state: identities `repair_done` ended, held in memory only (2.4).
#[derive(Debug)]
pub(crate) struct RepairDriver {
    done: Mutex<BTreeSet<Position>>,
    oracle: Mutex<Box<dyn CopyOracle>>,
}

impl RepairDriver {
    pub(crate) fn new(oracle: Box<dyn CopyOracle>) -> Self {
        Self {
            done: Mutex::new(BTreeSet::new()),
            oracle: Mutex::new(oracle),
        }
    }

    /// Replaces the oracle (the test double of A1.5 until B1 supplies the real one).
    #[cfg(test)]
    pub(crate) fn set_oracle(&self, oracle: Box<dyn CopyOracle>) {
        *lock(&self.oracle) = oracle;
    }

    /// Whether `l` is guarded (I-18) and whether `repair_done` ended its wait.
    pub(crate) fn held(&self, l: &LossReport) -> (bool, bool) {
        let guarded = lock(&self.oracle).answer(l) == CopyAnswer::MayCome;
        (guarded, lock(&self.done).contains(&l.identity))
    }

    /// Notes that the application ended `identity`'s stage 2.
    pub(crate) fn note_done(&self, identity: Position) {
        lock(&self.done).insert(identity);
    }
}

/// The losses the driver closes now: stage 2 ended, not held (I-7). `reports` are marked with `held` folded in, so a
/// held loss whose stage ended reads `AwaitingOperator` and is left out here.
pub(crate) fn due(reports: &[LossReport], now: i64, driver: &RepairDriver) -> Vec<LossReport> {
    reports
        .iter()
        .filter(|l| l.kind == LossKind::DataLost)
        .filter(|l| match l.state {
            Some(LossState::AwaitingResend { until }) => now >= until.0 || driver.held(l).1,
            _ => false,
        })
        .cloned()
        .collect()
}

/// The open re-send requests: every loss in `AwaitingResend` whose stage 2 has not ended (2.4).
pub(crate) fn requests(
    reports: &[LossReport],
    now: i64,
    driver: &RepairDriver,
) -> Vec<ResendRequest> {
    reports
        .iter()
        .filter(|l| l.kind == LossKind::DataLost)
        .filter_map(|l| match l.state {
            Some(LossState::AwaitingResend { until }) if now < until.0 && !driver.held(l).1 => {
                Some(ResendRequest {
                    identity: l.identity,
                    first: l.first?,
                    last: l.last?,
                    received_after: l.commit_time_before,
                    received_before: l.commit_time_after,
                    until,
                    series: None,
                })
            }
            _ => None,
        })
        .collect()
}

/// The one closing-record writer: one `0x24` per identity `l` stands for, each with exactly one field-1 entry, the
/// outcome and no field 2 or 5 (2.4, Q-11586). Refused when a position is above the synced mark (invariant 26).
pub(crate) fn close(
    m: &mut StoreManifest,
    l: &LossReport,
    outcome: u8,
    wall: i64,
) -> Result<usize, DriveError> {
    let (Some(first), Some(last)) = (l.first, l.last) else {
        return Ok(0);
    };
    let pos = |p: Position| (p.generation, p.sequence);
    let mut n = 0;
    for identity in std::iter::once(l.identity).chain(l.absorbed.iter().copied()) {
        let body = Body::Acknowledgement(Acknowledgement {
            losses: vec![AckedLoss {
                identity: pos(identity),
                first: pos(first),
                last: pos(last),
            }],
            rebuild: None,
            outcome: Some(outcome),
            restored: None,
            seen: Vec::new(),
        });
        m.append(body, wall)?;
        n += 1;
    }
    Ok(n)
}

/// Outcome 2.
pub(crate) const RESEND_ENDED: u8 = OUTCOME_RESEND_ENDED;

/// `until` of a request, for the dedupe key of `repairs()`.
pub(crate) fn key(r: &ResendRequest) -> (Position, Position, Position, Timestamp) {
    (r.identity, r.first, r.last, r.until)
}
