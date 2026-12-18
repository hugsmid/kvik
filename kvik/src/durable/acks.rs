//! What the manifest says is acknowledged and seen, read from the catalogue only (corruption-ack design 3.1 B1,
//! section 5; `spec.md` §8 Acknowledging a loss, Attention).

use std::collections::BTreeMap;
use std::path::Path;

use kvik_files::catalogue::Catalogue;
use kvik_files::corruption::Corruption;
use kvik_files::desc::FileRef;
use kvik_files::record::AckedLoss;
use kvik_log::fs::Fs;
use kvik_log::manifest::RecordPosition;

use super::loss;
use crate::health::{Alert, CorruptionId, CorruptionReport};
use crate::{LossReport, Position, Timestamp};

/// The acknowledgement state of one catalogue.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Acks {
    ranges: BTreeMap<Position, (Position, Position)>,
    losses: BTreeMap<Position, Recorded>,
    corruptions: Vec<(Corruption, bool, CorruptionReport)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Recorded {
    acknowledged: bool,
    log: bool,
    findings: Vec<Corruption>,
}

fn position((generation, sequence): RecordPosition) -> Position {
    Position::new(generation, sequence)
}

fn record_position(p: Position) -> RecordPosition {
    (p.generation, p.sequence)
}

impl Acks {
    pub(crate) fn of(c: &Catalogue) -> Self {
        // The latest acknowledged range of an identity stands for it (its extent when last acknowledged).
        let ranges = c
            .acknowledged_ranges()
            .map(|(id, a, b)| (position(id), (position(a), position(b))))
            .collect();
        let losses = c
            .losses()
            .map(|l| {
                let r = Recorded {
                    acknowledged: l.acknowledged,
                    log: l.log.is_some(),
                    findings: l.files.iter().map(|f| f.finding).collect(),
                };
                (position(l.identity()), r)
            })
            .collect();
        let loss_of = |c2: &Corruption| match c2 {
            Corruption::Loss(id) => Some(position(*id)),
            Corruption::File { .. } => c
                .losses()
                .find(|l| l.files.iter().any(|f| f.finding == *c2))
                .map(|l| position(l.identity())),
            Corruption::Record(_) => None,
        };
        // A loss with no log-scoped part is the corruption of its files' findings, not of its range.
        let corruptions = c
            .corruptions()
            .filter(|(k, _)| match k {
                Corruption::Loss(id) => c.loss(*id).is_some_and(|l| l.log.is_some()),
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
            ranges,
            losses,
            corruptions,
        }
    }

    /// The acknowledgement state of the manifest in `dir`; `None` when it cannot be read or replayed.
    pub(crate) fn read(fs: &dyn Fs, dir: &Path, store_id: &[u8; 16]) -> Option<Self> {
        catalogue(fs, dir, store_id).map(|c| Self::of(&c))
    }

    /// Sets `acknowledged` on each report: its extent inside the acknowledged ranges, and every recorded loss it
    /// stands for acknowledged by the catalogue's rule (B1).
    pub(crate) fn mark(&self, reports: &mut [LossReport]) {
        for l in reports {
            let ranged = loss::acknowledged(l, |i| self.ranges.get(&i).copied());
            let recorded = std::iter::once(l.identity)
                .chain(l.absorbed.iter().copied())
                .filter_map(|i| self.losses.get(&i))
                .all(|r| r.acknowledged);
            l.acknowledged = ranged && recorded;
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

    /// The corruptions `ids` name that the records show; others are left out.
    pub(crate) fn resolve(&self, ids: &[CorruptionId]) -> Vec<Corruption> {
        self.corruptions
            .iter()
            .filter(|(_, _, r)| ids.contains(&r.id))
            .map(|(k, _, _)| *k)
            .collect()
    }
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
