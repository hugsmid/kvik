//! What the manifest says is acknowledged and seen, read from the catalogue only (corruption-ack design 3.1 B1,
//! section 5; `spec.md` §8 Acknowledging a loss, Attention).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use kvik_files::catalogue::Catalogue;
use kvik_files::corruption::Corruption;
use kvik_files::desc::{FileRef, kind};
use kvik_files::record::AckedLoss;
use kvik_log::fs::Fs;
use kvik_log::manifest::{LossCause, RecordPosition};

use super::loss;
use super::loss::stage::{StageFacts, stage};
use crate::config::RepairConfig;
use crate::health::{Alert, Closed, CorruptionId, CorruptionReport, LossState, Reason};
use crate::{LossReport, Position, Span, Timestamp};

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
    /// The corruptions it came from.
    causes: Vec<Corruption>,
    /// Whether it has a log-scoped part that is a corruption, by itself or through the findings of its segments.
    ranged: bool,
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
        let segments = segment_findings(c);
        let losses: BTreeMap<_, _> = c
            .losses()
            .map(|l| {
                let r = Recorded {
                    acknowledged: l.acknowledged,
                    causes: causes(l, &segments, c.seen()),
                    ranged: ranged(l),
                    written_at: l.written_at,
                };
                (position(l.identity()), r)
            })
            .collect();
        let mut caused: BTreeMap<Corruption, Position> = BTreeMap::new();
        for (id, r) in &losses {
            for k in &r.causes {
                caused.entry(*k).or_insert(*id);
            }
        }
        // Spec §8 Attention: a corrupt manifest record is named by its rebuild's identity epoch, which dates it; a
        // rebuild of a manifest with none names no presumed epoch.
        let records = c
            .rebuilds()
            .filter(|r| r.record.presumed_epoch != 0)
            .map(|r| {
                let k = Corruption::Record(r.identity_epoch);
                (k, r.acknowledged || c.seen().contains(&k))
            });
        let corruptions = c
            .corruptions()
            .filter(|(k, _)| !matches!(k, Corruption::Loss(_)) || caused.contains_key(k))
            .chain(records)
            .map(|(k, seen)| {
                let (id, found_at, repaired, kept) = match k {
                    Corruption::File { file, epoch } => (
                        CorruptionId::File {
                            kind: file.kind,
                            file_id: file.file_id,
                            epoch: Some(epoch),
                        },
                        c.found_at(epoch),
                        file_repaired(c, file, epoch),
                        kept_of(c, &k, seen),
                    ),
                    Corruption::Loss(id) => (
                        CorruptionId::Range(position(id)),
                        c.loss(id)
                            .and_then(|l| l.log_named.first())
                            .map(|r| r.written_at),
                        false,
                        None,
                    ),
                    Corruption::Record(epoch) => (
                        CorruptionId::ManifestRecord { epoch },
                        c.found_at(epoch),
                        false,
                        None,
                    ),
                };
                let report = CorruptionReport {
                    id,
                    found_at: Timestamp(found_at.unwrap_or(0)),
                    loss: caused.get(&k).copied(),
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

    /// The recorded open identities whose wait passed by `now`, or that `noted` ends: a superset of what the driver's
    /// step closes, without reading the log (Q-12045).
    pub(crate) fn due(
        &self,
        repair: &RepairConfig,
        now: i64,
        noted: impl Fn(Position) -> bool,
    ) -> BTreeSet<Position> {
        let wait = i64::try_from(repair.resend_wait.as_nanos()).unwrap_or(i64::MAX);
        self.losses
            .iter()
            .filter(|(_, r)| !r.acknowledged)
            .filter(|(id, r)| r.written_at.saturating_add(wait) <= now || noted(**id))
            .map(|(id, _)| *id)
            .collect()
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
                let own = Corruption::Loss(record_position(*i));
                let own = (r.ranged && !r.causes.contains(&own)).then_some(own);
                own.into_iter().chain(r.causes.iter().copied())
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

    /// Every corruption and whether a record names it as seen.
    #[cfg(test)]
    pub(crate) fn every_corruption(&self) -> Vec<(CorruptionReport, bool)> {
        self.corruptions
            .iter()
            .map(|(_, seen, r)| (r.clone(), *seen))
            .collect()
    }

    /// The number of corruptions found within `repair.suspect_within` of `now`, seen or not, once it reaches
    /// `repair.suspect_after` (Q-247); counted from the records at each call (repair-85c I-13).
    pub(crate) fn suspect(&self, repair: &RepairConfig, now: i64) -> Option<(u32, Span)> {
        let within = Span::try_from(repair.suspect_within).unwrap_or(Span(i64::MAX));
        let since = now.saturating_sub(within.0);
        let n = self
            .corruptions
            .iter()
            .filter(|(k, _, r)| r.found_at.0 >= since && !self.stood_for(k))
            .count();
        let n = u32::try_from(n).unwrap_or(u32::MAX);
        (n >= repair.suspect_after.max(1)).then_some((n, within))
    }

    /// Whether `k` is a loss that alerts by its range only because its segment's finding was seen first (Q-12744): the
    /// finding counts for both (Q-12749).
    fn stood_for(&self, k: &Corruption) -> bool {
        let Corruption::Loss(id) = k else {
            return false;
        };
        let causes = self.losses.get(&position(*id)).map(|r| &r.causes);
        causes.and_then(|c| c.first()).is_some_and(|f| f != k)
    }

    /// [`Self::suspect`] as a health reason.
    pub(crate) fn suspect_reason(&self, repair: &RepairConfig, now: i64) -> Option<Reason> {
        let (corruptions, within) = self.suspect(repair, now)?;
        Some(Reason::StorageSuspect {
            corruptions,
            within,
        })
    }

    /// [`Self::alerts`], then `StorageSuspect` while it holds.
    pub(crate) fn attention(&self, repair: &RepairConfig, now: i64) -> Vec<Alert> {
        let suspect =
            self.suspect(repair, now)
                .map(|(corruptions, within)| Alert::StorageSuspect {
                    corruptions,
                    within,
                });
        self.alerts().into_iter().chain(suspect).collect()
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
            .filter(|(_, r)| r.ranged && r.causes.iter().any(from))
            .map(|(id, _)| Corruption::Loss(record_position(*id)))
            .filter(|k| !listed(*k))
            .collect();
        out.extend(stood_for);
        out
    }
}

/// Every finding of a log segment with a position range: `(first, last, epoch, finding)`.
fn segment_findings(c: &Catalogue) -> Vec<(RecordPosition, RecordPosition, u64, Corruption)> {
    c.findings()
        .filter_map(|k| {
            let Corruption::File { file, epoch } = k else {
                return None;
            };
            let (first, last) = (file.kind == kind::LOG_SEGMENT)
                .then(|| c.file(file)?.description.range)
                .flatten()?;
            Some((first, last, epoch, k))
        })
        .collect()
}

/// The corruptions `l` came from (`spec.md` §8 Attention): its lost files' findings, and for its log-scoped part the
/// latest finding, before each record, of the segment holding that record's first position; its own range where its
/// first record has none, whatever later records name (Q-12749), and while such a finding was seen without the loss
/// (Q-12744). A truncated tail is none.
fn causes(
    l: &kvik_files::catalogue::Loss,
    segments: &[(RecordPosition, RecordPosition, u64, Corruption)],
    seen: &BTreeSet<Corruption>,
) -> Vec<Corruption> {
    let mut out: Vec<Corruption> = Vec::new();
    if ranged(l) {
        for (i, r) in l.log_named.iter().enumerate() {
            let found = segments
                .iter()
                .filter(|(a, b, e, _)| *e < r.identity_epoch && *a <= r.first && r.first <= *b)
                .max_by_key(|(_, _, e, _)| *e)
                .map(|(_, _, _, k)| *k);
            let own = (i == 0).then(|| Corruption::Loss(l.identity()));
            out.extend(found.or(own).filter(|k| !out.contains(k)));
        }
        let own = Corruption::Loss(l.identity());
        if !seen.contains(&own) && !out.contains(&own) && out.iter().any(|f| seen.contains(f)) {
            out.push(own);
        }
    }
    out.extend(l.files.iter().map(|f| f.finding));
    out
}

/// Whether `l` has a log-scoped part that is a corruption; a truncated tail is none.
fn ranged(l: &kvik_files::catalogue::Loss) -> bool {
    let first = l.log_named.first();
    first.is_some_and(|r| r.cause != LossCause::TruncatedTail)
}

/// A finding is repaired once it is neither the file's uncleared finding nor the finding of a lost file.
fn file_repaired(c: &Catalogue, file: FileRef, epoch: u64) -> bool {
    let finding = Corruption::File { file, epoch };
    c.quarantined().get(&file) != Some(&epoch) && !c.lost_files().any(|f| f.finding == finding)
}

/// The kept file of a finding cleared by outcome 5 and not yet seen: only outcome 5 clears without seeing.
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
