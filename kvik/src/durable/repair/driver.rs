//! The repair driver: closing records of outcome 2, `repair_done` and re-send requests (repair-85c 2.4, A1.5).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use kvik_files::catalogue::Catalogue;
use kvik_files::desc::FileRef;

use kvik_files::record::{
    AckedLoss, Acknowledgement, Body, OUTCOME_RESEND_ENDED, OUTCOME_RESTORED,
};
use kvik_log::manifest::RecordPosition;

use super::super::lock;
use super::super::manifest::{DriveError, StoreManifest};
use super::copy::{Attachment, CopyAnswer, CopyOracle, Oracle};
use super::segment::loss::{LostSpan, Range};
use crate::health::{LossKind, LossReport, LossState, ResendRequest};
use crate::{Position, SeriesId, Timestamp};

/// Each series with its span of `t` (`ResendRequest.series`).
pub(crate) type SeriesSpans = Arc<Vec<(SeriesId, Timestamp, Timestamp)>>;

/// A segment's range and the series it held.
type SegmentSeries = ((Position, Position), SeriesSpans);

/// The driver's state: identities `repair_done` ended, held in memory only (2.4), and what A1.4's oracle reads.
#[derive(Debug)]
pub(crate) struct RepairDriver {
    done: Mutex<BTreeSet<Position>>,
    /// By loss identity, of the segments this process examined (Q-10258).
    series: Mutex<BTreeMap<Position, SegmentSeries>>,
    attached: Arc<crate::durable::backup::Gauge>,
    has_backup: AtomicBool,
}

impl RepairDriver {
    pub(crate) fn new(attached: Arc<crate::durable::backup::Gauge>) -> Self {
        Self {
            done: Mutex::new(BTreeSet::new()),
            series: Mutex::default(),
            attached,
            has_backup: AtomicBool::new(false),
        }
    }

    /// Reads A1.4's "the store has a backup" from the catalogue; it only ever turns on (Q-11565).
    pub(crate) fn note_catalogue(&self, c: &Catalogue) {
        if Attachment::of(c, false).has_backup {
            self.note_copy();
        }
    }

    /// Notes that a copy is being recorded: the store has a backup.
    pub(crate) fn note_copy(&self) {
        self.has_backup.store(true, Ordering::SeqCst);
    }

    /// Brings the copy answers up to `c` and to the files `judged` in this run.
    pub(crate) fn refresh(&self, c: &Catalogue, judged: Vec<FileRef>) {
        self.attached.answers.refresh(c, judged);
    }

    /// Whether a copy of damaged file `f` may still come (`spec.md` §8 Self-repair).
    pub(crate) fn copy_answer(&self, f: FileRef) -> CopyAnswer {
        Oracle {
            attachment: Attachment {
                attached: self.attached.attached.load(Ordering::SeqCst),
                has_backup: self.has_backup.load(Ordering::SeqCst),
            },
            answers: &self.attached.answers,
        }
        .answer(f, 0)
    }

    /// Whether `l` is guarded (I-18) and whether `repair_done` ended its wait. A loss with no file is never guarded.
    pub(crate) fn held(&self, l: &LossReport) -> (bool, bool) {
        let answers = &self.attached.answers;
        let guarded = l.file_id.is_some_and(|f| {
            self.copy_answer(answers.file_of(l.identity, f)) == CopyAnswer::MayCome
        });
        (guarded, lock(&self.done).contains(&l.identity))
    }

    /// Drops `repair_done`'s note and the series of every identity `l` stands for once its closing record is written
    /// (Q-12005, Q-12171).
    pub(crate) fn forget(&self, l: &LossReport) {
        self.forget_all(&identities(l));
    }

    /// `forget`, for the identities themselves.
    pub(crate) fn forget_all(&self, identities: &[Position]) {
        let (mut done, mut series) = (lock(&self.done), lock(&self.series));
        for id in identities {
            done.remove(id);
            series.remove(id);
        }
    }

    /// Whether the application ended `identity`'s stage 2 and no closing record has been written since.
    pub(crate) fn noted(&self, identity: Position) -> bool {
        lock(&self.done).contains(&identity)
    }

    /// Notes what a segment of `range` held under every open loss of `c` that `spans` of it stand in.
    pub(crate) fn note_series(
        &self,
        c: &Catalogue,
        range: Range,
        spans: &[LostSpan],
        held: &SeriesSpans,
    ) {
        let position = |p: RecordPosition| Position::new(p.0, p.1);
        let g = range.0.0;
        let mut series = lock(&self.series);
        for l in c.losses().filter(|l| !l.acknowledged) {
            let (a, z) = l.extent();
            if spans.iter().any(|s| a <= (g, s.last) && (g, s.first) <= z) {
                let range = (position(range.0), position(range.1));
                series.insert(position(l.identity()), (range, held.clone()));
            }
        }
    }

    /// The series `l` may have held; `None`, every series, unless one examined segment holds its whole range.
    fn series(&self, l: &LossReport) -> Option<Vec<(SeriesId, Timestamp, Timestamp)>> {
        let series = lock(&self.series);
        std::iter::once(&l.identity)
            .chain(&l.absorbed)
            .filter_map(|id| series.get(id))
            .find(|((a, z), _)| Some(*a) <= l.first && l.last <= Some(*z))
            .map(|(_, s)| s.to_vec())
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
                    series: driver.series(l),
                })
            }
            _ => None,
        })
        .collect()
}

/// Every identity `l` stands for, its own first.
fn identities(l: &LossReport) -> Vec<Position> {
    std::iter::once(l.identity)
        .chain(l.absorbed.iter().copied())
        .collect()
}

/// Closes `l` with `outcome` through [`close_with`], leaving out the identities `skip` names.
pub(crate) fn close(
    m: &mut StoreManifest,
    l: &LossReport,
    outcome: u8,
    wall: i64,
    skip: impl Fn(Position) -> bool,
) -> Result<usize, DriveError> {
    let (Some(first), Some(last)) = (l.first, l.last) else {
        return Ok(0);
    };
    let mut ids = identities(l);
    ids.retain(|i| !skip(*i));
    close_with(m, &ids, (first, last), outcome, None, wall)
}

/// The one closing-record writer: one `0x24` per identity, each with exactly one field-1 entry over `first..=last`,
/// the outcome, field 4 with outcome 1 only, and no field 2 or 5 (2.4, Q-11586). Refused when a position is above the
/// synced mark (invariant 26).
pub(crate) fn close_with(
    m: &mut StoreManifest,
    identities: &[Position],
    (first, last): (Position, Position),
    outcome: u8,
    restored: Option<u64>,
    wall: i64,
) -> Result<usize, DriveError> {
    let pos = |p: Position| (p.generation, p.sequence);
    let mut n = 0;
    for &identity in identities {
        let body = Body::Acknowledgement(Acknowledgement {
            restated: None,
            losses: vec![AckedLoss {
                identity: pos(identity),
                first: pos(first),
                last: pos(last),
            }],
            rebuild: None,
            outcome: Some(outcome),
            restored,
            seen: Vec::new(),
        });
        m.append(body, wall)?;
        n += 1;
    }
    Ok(n)
}

/// The identities of `l` whose part a closing record already ends, as a step cut short between two of its records
/// leaves them (Q-12170). Outcome 1 is left out: a record above it can void it.
pub(crate) fn standing(c: &Catalogue, l: &LossReport) -> BTreeSet<Position> {
    let at = |p: RecordPosition| Position::new(p.0, p.1);
    let ends = |id: &Position| {
        let latest = c.closings().filter(|(i, _)| at(*i) == *id).last();
        c.losses()
            .any(|x| at(x.identity()) == *id && x.acknowledged)
            && latest.is_some_and(|(_, k)| {
                k.outcome != OUTCOME_RESTORED
                    && Some(at(k.first)) <= l.first
                    && l.last <= Some(at(k.last))
            })
    };
    std::iter::once(l.identity)
        .chain(l.absorbed.iter().copied())
        .filter(ends)
        .collect()
}

/// How many closing records each identity has in `c`.
pub(crate) fn closed(c: &Catalogue) -> BTreeMap<Position, usize> {
    let mut m = BTreeMap::new();
    for (id, _) in c.closings() {
        *m.entry(Position::new(id.0, id.1)).or_default() += 1;
    }
    m
}

/// Outcome 2.
pub(crate) const RESEND_ENDED: u8 = OUTCOME_RESEND_ENDED;

/// `until` of a request, for the dedupe key of `repairs()`.
pub(crate) fn key(r: &ResendRequest) -> (Position, Position, Position, Timestamp) {
    (r.identity, r.first, r.last, r.until)
}
