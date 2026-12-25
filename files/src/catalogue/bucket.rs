//! The fold of what the check of the bucket finds: a copy judged lost or damaged there (`0x26` reasons 4 and 3,
//! `format.md` A.14; `spec.md` §8 Self-repair; Q-12777).

use super::{Catalogue, Tier};
use crate::corruption::Corruption;
use crate::desc::FileRef;
use crate::quarantine::Reason;

/// Whether a finding of this reason is about the copy in the bucket, not a local file.
fn in_bucket(r: Reason) -> bool {
    matches!(r, Reason::DamagedInDeep | Reason::LostInBucket)
}

impl Catalogue {
    /// A finding about the copy in the bucket takes the file's verified mark in the same fold step, so no release
    /// rests on that copy; the copy record stays, as restores and the upload read it.
    pub(super) fn unverify_deep(&mut self, f: FileRef, epoch: u64, reason: Reason) {
        if !in_bucket(reason) || self.settled(f, epoch) {
            return;
        }
        if let Some(e) = self.files.get_mut(&f) {
            e.verified.remove(&Tier::Deep);
            e.deep_verified_at = None;
        }
    }

    /// A deep copy record settles `f`'s bucket findings below its identity epoch; carried records fold alike in any
    /// order.
    pub(super) fn settle_bucket(&mut self, f: FileRef, identity: u64) {
        let s = self.bucket_settled.entry(f).or_default();
        *s = (*s).max(identity);
        self.refresh_quarantined(f);
    }

    /// Apart from `cleared`, which says a kept `.damaged-<epoch>` file exists.
    pub(super) fn settled(&self, f: FileRef, epoch: u64) -> bool {
        self.finding_reasons
            .get(&epoch)
            .is_some_and(|r| in_bucket(*r))
            && self.bucket_settled.get(&f).is_some_and(|s| epoch < *s)
    }

    fn latest_finding(&self, f: FileRef, of: impl Fn(Reason) -> bool) -> Option<(u64, Reason)> {
        if self.is_withdrawn(f) {
            return None;
        }
        self.findings.get(&f)?.iter().rev().find_map(|e| {
            let r = *self.finding_reasons.get(e)?;
            let open = of(r)
                && !self
                    .cleared
                    .contains(&Corruption::File { file: f, epoch: *e })
                && !self.settled(f, *e);
            open.then_some((*e, r))
        })
    }

    /// The latest finding about `f`'s copy in the bucket that no later copy settled, with its identity epoch.
    pub fn bucket_finding(&self, f: FileRef) -> Option<(u64, Reason)> {
        self.latest_finding(f, in_bucket)
    }

    /// The latest uncleared finding about a copy of `f` that is not in the bucket (reasons 1 and 2), with its identity
    /// epoch.
    pub fn local_finding(&self, f: FileRef) -> Option<(u64, Reason)> {
        self.latest_finding(f, |r| !in_bucket(r))
    }

    /// The latest uncleared finding that says `f`'s hot file is damaged (reason 1), by identity epoch.
    pub fn hot_finding(&self, f: FileRef) -> Option<u64> {
        self.latest_finding(f, |r| r == Reason::DamagedOnHot)
            .map(|(e, _)| e)
    }

    /// Whether a finding above `epoch`, settled or not, says `f`'s copy in the bucket was lost or damaged.
    pub fn bucket_copy_judged_after(&self, f: FileRef, epoch: u64) -> bool {
        self.findings.get(&f).is_some_and(|v| {
            v.range(epoch.saturating_add(1)..)
                .any(|e| self.finding_reasons.get(e).copied().is_some_and(in_bucket))
        })
    }
}
