//! A loss's self-repair stage from the manifest's records, the clock and the configuration (`spec.md` §8 Self-repair;
//! repair-85c 2.3).

use crate::config::{RepairAcknowledge, RepairConfig};
use crate::health::{Closed, LossKind, LossReport, LossState};
use crate::time::Timestamp;

/// What `stage` reads besides the report.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StageFacts<'a> {
    /// How the closing records close it, if they do.
    pub(crate) closing: Option<Closed>,
    /// Whether a copy is being swapped in: the bucket answers for a file still lost under it (Q-12877), or every file
    /// is listed again and only the closing record is missing (Q-249).
    pub(crate) copy_pending: bool,
    /// The latest `written_at` of a lost-range record of its identity or one it absorbed, or of a later record that
    /// judged the copy of a file lost under it lost in the bucket (Q-10377).
    pub(crate) recorded_at: Option<i64>,
    pub(crate) repair: &'a RepairConfig,
    pub(crate) now: i64,
    /// Whether the engine writes no outcome 2 for it beyond `Manual`: a copy may still answer (repair-85c A1.5).
    pub(crate) guarded: bool,
    /// Whether `repair_done` ended its stage 2 in this process.
    pub(crate) done: bool,
}

/// What the writer's process knows of a loss beside its records; a reader knows none of it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Held {
    /// [`StageFacts::guarded`].
    pub(crate) guarded: bool,
    /// [`StageFacts::done`].
    pub(crate) done: bool,
    /// Whether the bucket answers for a file still lost under it (Q-12877).
    pub(crate) copying: bool,
    /// When this run judged the copy of a file still lost under it lost, with no record (Q-10377).
    pub(crate) judged: Option<i64>,
}

/// The model's state of `l` (repair-85c I-5); `None` for a possible loss.
pub(crate) fn stage(l: &LossReport, f: &StageFacts) -> Option<LossState> {
    if l.kind == LossKind::PossibleLoss {
        return None;
    }
    Some(match f.closing {
        Some(c) => LossState::Closed(c),
        None if !l.recorded => LossState::Found,
        None if f.copy_pending => LossState::Copying,
        None => {
            let wait = i64::try_from(f.repair.resend_wait.as_nanos()).unwrap_or(i64::MAX);
            let until = f.recorded_at.unwrap_or(f.now).saturating_add(wait);
            let ended = wait == 0 || f.now >= until || f.done;
            let held = f.repair.acknowledge == RepairAcknowledge::Manual || f.guarded;
            if held && ended {
                LossState::AwaitingOperator
            } else {
                LossState::AwaitingResend {
                    until: Timestamp(until),
                }
            }
        }
    })
}
