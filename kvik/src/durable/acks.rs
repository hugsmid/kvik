//! What the manifest says is acknowledged and seen, read from the catalogue only (corruption-ack design 3.1 B1,
//! section 5; `spec.md` §8 Acknowledging a loss, Attention).

use std::collections::BTreeMap;
use std::path::Path;

use kvik_files::catalogue::Catalogue;
use kvik_files::corruption::Corruption;
use kvik_files::desc::{FileRef, kind};
use kvik_files::record::AckedLoss;
use kvik_log::fs::Fs;
use kvik_log::manifest::RecordPosition;

use super::loss;
use super::loss::stage::{StageFacts, stage};
use crate::config::RepairConfig;
use crate::health::{Alert, Closed, CorruptionId, CorruptionReport, LossState};
use crate::{LossReport, Position, Timestamp};

/// The acknowledgement state of one catalogue.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Acks {
    closings: BTreeMap<Position, Latest>,
    losses: BTreeMap<Position, Recorded>,
    corruptions: Vec<(Corruption, bool, CorruptionReport)>,
}

/// The latest field-1 entry of an identity: its extent when last acknowledged or closed. The catalogue takes the union
/// of all live entries, so the two can differ only towards open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Latest {
    epoch: u64,
    first: Position,
    last: Position,
    closed: Closed,
    /// An outcome 1 that a later lost-range record meets (`format.md` A.14).
    void: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Recorded {
    acknowledged: bool,
    log: bool,
    findings: Vec<Corruption>,
    written_at: i64,
}

fn closed(c: &kvik_files::catalogue::Closing) -> Closed {
    match c.outcome {
        kvik_files::record::OUTCOME_RESTORED => Closed::Restored {
            positions: c.restored.unwrap_or(0),
        },
        kvik_files::record::OUTCOME_RESEND_ENDED => Closed::ResendEnded,
        _ => Closed::Operator,
    }
}

fn position((generation, sequence): RecordPosition) -> Position {
    Position::new(generation, sequence)
}

fn record_position(p: Position) -> RecordPosition {
    (p.generation, p.sequence)
}

impl Acks {
    pub(crate) fn of(c: &Catalogue) -> Self {
        let closings = c
            .closings()
            .map(|(id, k)| {
                let l = Latest {
                    epoch: k.epoch,
                    first: position(k.first),
                    last: position(k.last),
                    closed: closed(k),
                    void: c.closing_void(k),
                };
                (position(id), l)
            })
            .collect();
        let losses = c
            .losses()
            .map(|l| {
                let r = Recorded {
                    acknowledged: l.acknowledged,
                    log: l.log.is_some(),
                    findings: (l.files.iter().map(|f| f.finding))
                        .chain(c.segment_findings(l).flatten())
                        .collect(),
                    written_at: l.written_at,
                };
                (position(l.identity()), r)
            })
            .collect();
        let loss_of = |c2: &Corruption| match c2 {
            Corruption::Loss(id) => Some(position(*id)),
            Corruption::File { .. } => c
                .losses()
                .find(|l| {
                    l.files.iter().any(|f| f.finding == *c2)
                        || c.segment_findings(l).any(|f| f == Some(*c2))
                })
                .map(|l| position(l.identity())),
            Corruption::Record(_) => None,
        };
        // A loss with no log-scoped part is the corruption of its files' findings, not of its range; nor is one all of
        // whose records came from findings of segments, until such a finding is seen without it (Q-12744).
        let corruptions = c
            .corruptions()
            .filter(|(k, _)| match k {
                Corruption::Loss(id) => {
                    let alerts = |f: Option<Corruption>| f.is_some_and(|f| !c.seen().contains(&f));
                    let own = |l| !c.segment_findings(l).all(alerts);
                    c.loss(*id).is_some_and(|l| l.log.is_some() && own(l))
                }
                _ => true,
            })
            .map(|(k, seen)| {
                let (id, epoch, repaired, kept) = match k {
                    Corruption::File { file, epoch } => (
                        CorruptionId::File {
                            kind: file.kind,
                            file_id: file.file_id,
                            epoch: Some(epoch),
                        },
                        Some(epoch),
                        file_repaired(c, file, epoch),
                        kept_of(c, &k, seen),
                    ),
                    Corruption::Loss(id) => (
                        CorruptionId::Range(position(id)),
                        c.loss(id).and_then(|l| l.epochs.first().copied()),
                        false,
                        None,
                    ),
                    Corruption::Record(epoch) => {
                        (CorruptionId::ManifestRecord { epoch }, None, false, None)
                    }
                };
                let report = CorruptionReport {
                    id,
                    found_at: Timestamp(epoch.and_then(|e| c.found_at(e)).unwrap_or(0)),
                    loss: loss_of(&k),
                    repaired,
                    kept,
                };
                (k, seen, report)
            })
            .collect();
        Self {
            closings,
            losses,
            corruptions,
        }
    }

    /// The acknowledgement state of the manifest in `dir`; `None` when it cannot be read or replayed.
    pub(crate) fn read(fs: &dyn Fs, dir: &Path, store_id: &[u8; 16]) -> Option<Self> {
        catalogue(fs, dir, store_id).map(|c| Self::of(&c))
    }

    /// How the records close `l`, as the model folds them (Q-1108): per identity it stands for, the latest entry,
    /// left out when an outcome 1 is void or `l` holds positions no record names; closed when those cover its extent
    /// and the catalogue closes every recorded identity, with the latest one's outcome.
    fn closing(&self, l: &LossReport) -> Option<Closed> {
        let ids = || std::iter::once(l.identity).chain(l.absorbed.iter().copied());
        let latest = |i: Position| {
            self.closings.get(&i).filter(|c| {
                !(matches!(c.closed, Closed::Restored { .. }) && (c.void || !l.recorded))
            })
        };
        let ranged = loss::acknowledged(l, |i| latest(i).map(|c| (c.first, c.last)));
        let recorded = ids()
            .filter_map(|i| self.losses.get(&i))
            .all(|r| r.acknowledged);
        if !(ranged && recorded) {
            return None;
        }
        ids()
            .filter_map(latest)
            .max_by_key(|c| c.epoch)
            .map(|c| c.closed)
    }

    /// Sets `state` and `acknowledged` on each report (repair-85c 2.3): `acknowledged` is `state` closed.
    pub(crate) fn mark(&self, reports: &mut [LossReport], repair: &RepairConfig, now: i64) {
        self.mark_with(reports, repair, now, &|_| (false, false));
    }

    /// `mark`, with `held(l)` giving whether `l` is guarded and whether `repair_done` ended its wait (repair-85c 2.4).
    pub(crate) fn mark_with(
        &self,
        reports: &mut [LossReport],
        repair: &RepairConfig,
        now: i64,
        held: &dyn Fn(&LossReport) -> (bool, bool),
    ) {
        for l in reports {
            let (guarded, done) = held(l);
            let recorded_at = std::iter::once(l.identity)
                .chain(l.absorbed.iter().copied())
                .filter_map(|i| self.losses.get(&i).map(|r| r.written_at))
                .max();
            let facts = StageFacts {
                closing: self.closing(l),
                copy_pending: false,
                recorded_at,
                repair,
                now,
                guarded,
                done,
            };
            l.state = stage(l, &facts);
            l.acknowledged = matches!(l.state, Some(LossState::Closed(_)));
        }
    }

    /// The field 1 entries and field 5 corruptions that acknowledge `l`: its extent under each identity it stands
    /// for, and the corruption each recorded one came from (`spec.md` §8 Attention).
    pub(crate) fn acknowledging(&self, l: &LossReport) -> (Vec<AckedLoss>, Vec<Corruption>) {
        let (Some(first), Some(last)) = (l.first, l.last) else {
            return (Vec::new(), Vec::new());
        };
        let ids: Vec<_> = std::iter::once(l.identity)
            .chain(l.absorbed.iter().copied())
            .collect();
        let losses = ids
            .iter()
            .map(|i| AckedLoss {
                identity: record_position(*i),
                first: record_position(first),
                last: record_position(last),
            })
            .collect();
        let seen = ids
            .iter()
            .filter_map(|i| self.losses.get(i).map(|r| (i, r)))
            .flat_map(|(i, r)| {
                r.log
                    .then_some(Corruption::Loss(record_position(*i)))
                    .into_iter()
                    .chain(r.findings.iter().copied())
            })
            .collect();
        (losses, seen)
    }

    /// Every corruption no record names as seen.
    pub(crate) fn alerts(&self) -> Vec<Alert> {
        self.corruptions
            .iter()
            .filter(|(_, seen, _)| !seen)
            .map(|(_, _, r)| Alert::Corruption(r.clone()))
            .collect()
    }

    /// The corruptions `ids` name that the records show; others are left out. A segment's finding stands for the losses
    /// recorded from it that do not alert by themselves (Q-12744), so it names them seen too.
    pub(crate) fn resolve(&self, ids: &[CorruptionId]) -> Vec<Corruption> {
        let mut out: Vec<_> = self
            .corruptions
            .iter()
            .filter(|(_, _, r)| ids.contains(&r.id))
            .map(|(k, _, _)| *k)
            .collect();
        let listed = |k| self.corruptions.iter().any(|(c, _, _)| *c == k);
        let from = |f: &Corruption| {
            matches!(f, Corruption::File { file, .. } if file.kind == kind::LOG_SEGMENT)
                && out.contains(f)
        };
        let stood_for: Vec<_> = self
            .losses
            .iter()
            .filter(|(_, r)| r.log && r.findings.iter().any(from))
            .map(|(id, _)| Corruption::Loss(record_position(*id)))
            .filter(|k| !listed(*k))
            .collect();
        out.extend(stood_for);
        out
    }
}

/// A finding is repaired once it is neither an open finding of its file, on hot or in the bucket, nor the finding of a
/// lost file.
fn file_repaired(c: &Catalogue, file: FileRef, epoch: u64) -> bool {
    let finding = Corruption::File { file, epoch };
    let open = c.quarantined().get(&file) == Some(&epoch)
        || c.hot_finding(file) == Some(epoch)
        || c.bucket_finding(file).is_some_and(|(e, _)| e == epoch);
    !open && !c.lost_files().any(|f| f.finding == finding)
}

/// The kept file of a finding cleared by outcome 5 or 6 and not yet seen: only those clear without seeing.
fn kept_of(c: &Catalogue, k: &Corruption, seen: bool) -> Option<std::path::PathBuf> {
    let Corruption::File { file, epoch } = k else {
        return None;
    };
    if seen || !c.cleared(k) {
        return None;
    }
    super::repair_copy::kept_name(&c.file(*file)?.description, *epoch)
}

/// The catalogue of the manifest in `dir`; `None` when it cannot be read or replayed.
pub(crate) fn catalogue(fs: &dyn Fs, dir: &Path, store_id: &[u8; 16]) -> Option<Catalogue> {
    let f = fs
        .open(
            &dir.join(kvik_files::MANIFEST),
            kvik_log::fs::OpenMode::Read,
        )
        .ok()?;
    let bytes = super::compact::read_whole(&*f).ok()?;
    let image = kvik_files::image::read(&bytes, store_id).ok()?;
    Catalogue::replay(image.records()).ok()
}

#[cfg(test)]
mod tests;
