//! Files recorded lost and listed again: a publish that retires nothing lists a retired file a file-scoped loss names,
//! its copy swapped in (`format.md` A.14 `0x21`, Q-12876).

use std::collections::BTreeMap;

use kvik_log::manifest::RecordPosition;

use super::loss::{inside, union};
use super::{Catalogue, Loss, LostFile};
use crate::corruption::Corruption;
use crate::desc::{FileDescription, FileRef, kind};
use crate::quarantine::Reason;
use crate::record::Publish;

/// The listings of files a loss names, in memory only.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Relisted {
    /// The epoch of each file's latest listing written after a record named it lost.
    listed: BTreeMap<FileRef, u64>,
    /// The epoch of a publish of a lost file no earlier record describes: the listing of a damaged image, or the
    /// publish a rebuild restates before its retirement (Q-13684).
    unproven: BTreeMap<FileRef, u64>,
    /// The epochs each file was retired for before it was listed again: from the retirement to below the listing.
    absent: BTreeMap<FileRef, Vec<(u64, u64)>>,
}

/// A loss whose files are all listed again ([`Catalogue::restored_losses`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RestoredLoss {
    /// Its identity.
    pub identity: RecordPosition,
    /// The first position of its files' ranges.
    pub first: RecordPosition,
    /// The last position of its files' ranges.
    pub last: RecordPosition,
    /// The positions its files hold: the sum of [`LostFile::positions`].
    pub positions: u64,
}

impl Catalogue {
    /// Whether `f` is listed again: its latest listing is above the latest record naming it lost under its identity.
    pub fn is_back(&self, f: &LostFile) -> bool {
        self.relisted
            .listed
            .get(&f.file)
            .is_some_and(|e| *e > f.latest_epoch)
    }

    /// Whether a publish that retires nothing may list the retired `d` again: a loss names it, its retirement is above
    /// the latest record that does, and it has not been listed since. `trusted` waives all three: a damaged image may
    /// lack the records that show them, and a record a rebuild carries was checked when it was first written.
    pub(super) fn may_relist(&self, d: &FileDescription, trusted: bool) -> bool {
        let f = d.file_ref();
        let Some(retired) = self.files.get(&f).and_then(|e| e.retired) else {
            return false;
        };
        let lost = |l: &LostFile| l.latest_epoch < retired && !self.is_back(l);
        f.kind == kind::COMPACTED
            && (trusted
                || (self.losses_naming(f).next().is_some() && self.losses_naming(f).all(lost)))
    }

    /// Whether a publish that retires nothing lists `d` again: a record before it names it retired or lost.
    pub(crate) fn lists_again(&self, d: &FileDescription) -> bool {
        let f = d.file_ref();
        self.files.get(&f).is_some_and(|e| e.retired.is_some())
            || self.losses_naming(f).next().is_some()
    }

    /// Whether `p` only lists retired files again.
    pub fn is_relist(&self, p: &Publish) -> bool {
        p.retired.is_empty()
            && !p.published.is_empty()
            && p.published.iter().all(|d| self.may_relist(d, false))
    }

    fn losses_naming(&self, f: FileRef) -> impl Iterator<Item = &LostFile> {
        self.losses
            .values()
            .flat_map(|l| l.files.iter())
            .filter(move |l| l.file == f)
    }

    /// Applies the listing side of a publish record, before its files are entered. A `trusted` listing of a merge's
    /// output retires the merge's inputs, whose retirement may be among the corrupt records.
    pub(super) fn apply_listing(&mut self, epoch: u64, p: &Publish, trusted: bool) {
        if p.retired.is_empty() {
            for d in &p.published {
                if !(trusted && self.lists_again(d)) {
                    continue;
                }
                for i in d.inputs.iter().filter(|i| i.kind == kind::COMPACTED) {
                    if let Some(e) = self.files.get_mut(i) {
                        e.retired.get_or_insert(epoch);
                    }
                }
            }
            for f in p.published.iter().map(FileDescription::file_ref) {
                if self.losses_naming(f).next().is_some() {
                    if self.files.contains_key(&f) {
                        self.relisted.listed.insert(f, epoch);
                        self.relisted.unproven.remove(&f);
                    } else {
                        self.relisted.unproven.insert(f, epoch);
                    }
                }
                if let Some(from) = self.files.get_mut(&f).and_then(|e| e.retired.take()) {
                    let windows = self.relisted.absent.entry(f).or_default();
                    windows.push((from, epoch));
                }
            }
        }
        for d in &p.retired {
            self.relisted.unproven.remove(&d.file_ref());
        }
    }

    /// Applies the clearing of a finding of `f` from its copy: the swap of a lost file writes it after the listing, so
    /// a publish that alone does not show one is one (Q-13684).
    pub(super) fn prove_listing(&mut self, f: FileRef) {
        if let Some(epoch) = self.relisted.unproven.remove(&f) {
            self.relisted.listed.insert(f, epoch);
        }
    }

    /// Whether `f` was retired at `epoch` and is listed again since.
    pub(super) fn absent_at(&self, f: FileRef, epoch: u64) -> bool {
        self.relisted
            .absent
            .get(&f)
            .is_some_and(|v| v.iter().any(|(a, b)| *a <= epoch && epoch < *b))
    }

    /// The files of `l` still lost.
    pub fn still_lost<'a>(&'a self, l: &'a Loss) -> impl Iterator<Item = &'a LostFile> {
        l.files.iter().filter(|f| !self.is_back(f))
    }

    /// When a record last judged the copy of a file still lost under `l` lost in the bucket (Q-10377).
    pub fn copy_judged_at(&self, l: &Loss) -> Option<i64> {
        self.still_lost(l)
            .filter_map(|f| self.findings.get(&f.file))
            .flatten()
            .filter(|e| self.finding_reasons.get(e) == Some(&Reason::LostInBucket))
            .filter_map(|e| self.found_at(*e))
            .max()
    }

    /// The open losses of files to close as restored in full: every file listed again, its hot copy found damaged and
    /// every such finding cleared (Q-13684). A closing record closes by range whatever identity it names, so a
    /// log-scoped part or a file still lost in any loss whose range meets it keeps it open (Q-12879). One an operator
    /// or the wait closed is never restored (Q-246).
    pub fn restored_losses(&self) -> Vec<RestoredLoss> {
        let closed = self.closed_ranges();
        self.losses
            .values()
            .filter(|l| !l.files.is_empty())
            .filter(|l| {
                self.meeting(l).all(|m| {
                    m.log.is_none()
                        && m.files
                            .iter()
                            .all(|f| self.is_back(f) && self.healed(f.file))
                })
            })
            .filter_map(|l| {
                let (first, last) = l.extent();
                (!inside(&closed, first, last)).then(|| RestoredLoss {
                    identity: l.identity(),
                    first,
                    last,
                    positions: l
                        .files
                        .iter()
                        .map(|f| f.positions)
                        .fold(0, u64::saturating_add),
                })
            })
            .collect()
    }

    /// Whether a quarantine record says the hot copy of `f` was damaged, and every such finding is cleared.
    fn healed(&self, f: FileRef) -> bool {
        let hot = |e: &u64| self.finding_reasons.get(e) == Some(&Reason::DamagedOnHot);
        self.findings.get(&f).is_some_and(|v| v.iter().any(hot)) && !self.damaged_on_hot(f)
    }

    /// The finding of the retired compacted file `f` that a swap of its copy clears before `f` is listed again: the
    /// latest uncleared one of its hot copy, while every loss naming `f` still holds it lost and open. `None` once an
    /// operator or the wait closed it (Q-246).
    pub fn restorable(&self, f: FileRef) -> Option<u64> {
        if f.kind != kind::COMPACTED || self.files.get(&f)?.retired.is_none() {
            return None;
        }
        self.losses_naming(f).next()?;
        let closed = self.closed_ranges();
        let open = |l: &LostFile| !self.is_back(l) && !self.file_closed(&closed, l);
        if !self.losses_naming(f).all(open) {
            return None;
        }
        self.findings
            .get(&f)?
            .iter()
            .rev()
            .find(|e| {
                self.finding_reasons.get(e) == Some(&Reason::DamagedOnHot)
                    && !self.cleared.contains(&Corruption::File {
                        file: f,
                        epoch: **e,
                    })
            })
            .copied()
    }

    /// The union of the ranges of every closing record not void.
    fn closed_ranges(&self) -> Vec<(RecordPosition, RecordPosition)> {
        union(
            self.closings()
                .filter(|(_, c)| !self.closing_void(c))
                .map(|(_, c)| (c.first, c.last))
                .collect(),
        )
    }

    /// Whether an operator or the engine closed the part of a loss that `l` is: its range inside `closed`, and its
    /// finding seen or a closing record above it. One below it closed another file of the run.
    fn file_closed(&self, closed: &[(RecordPosition, RecordPosition)], l: &LostFile) -> bool {
        let (first, last) = (l.record.first, l.record.last);
        inside(closed, first, last)
            && (self.seen.contains(&l.finding)
                || self
                    .closings()
                    .any(|(_, c)| c.epoch > l.latest_epoch && c.first <= first && last <= c.last))
    }

    /// Every loss folded with `l` when reported: ranges that meet, directly or through another, are one loss (Q-1102).
    fn meeting<'a>(&'a self, l: &Loss) -> impl Iterator<Item = &'a Loss> {
        let meets = |(a, b): (RecordPosition, RecordPosition), m: &Loss| {
            let (c, d) = m.extent();
            a <= d && c <= b
        };
        let mut range = l.extent();
        loop {
            let wider = self
                .losses
                .values()
                .filter(|m| meets(range, m))
                .map(Loss::extent)
                .fold(range, |r, m| (r.0.min(m.0), r.1.max(m.1)));
            if wider == range {
                break;
            }
            range = wider;
        }
        self.losses.values().filter(move |m| meets(range, m))
    }
}
