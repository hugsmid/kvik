//! The release and retire rules on a store with a backup (`spec.md` §7 Release; backup design 3.3, I-6): what the
//! bucket must hold before a local copy goes, stated over the records the rule reads. The local preconditions are
//! the no-backup rule's and are not restated here.

use std::collections::BTreeSet;

/// The backup state the rules read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Backup {
    /// A backup is attached in this run.
    pub attached: bool,
    /// The epoch through which records are uploaded and vouched (no restore can miss one at or below it).
    pub uploaded_through: u64,
    /// The upload is stalled or its driver has ended.
    pub stalled: bool,
}

/// One record: its epoch and its `written_at`, `None` when unknown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rec {
    /// Its epoch.
    pub epoch: u64,
    /// When it was written (nanoseconds, engine clock).
    pub at: Option<i64>,
}

/// What one segment's release rests on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Segment {
    /// The fresh record that verified the segment's deep copy, if one has since the last rebuild.
    pub copy: Option<Rec>,
    /// The same for each live holder.
    pub holder_copies: Vec<Option<Rec>>,
    /// The segment's sealed record, each live holder's publishing record and each lost-range record meeting the
    /// segment; `None` where the epoch is unknown.
    pub records: Vec<Option<u64>>,
    /// The latest time the local hold runs from; `None` when one of its times is unknown.
    pub origin: Option<i64>,
}

/// A backup row a release fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ReleaseHeld {
    /// No backup is attached in this run.
    Detached,
    /// The upload is stalled.
    Stalled,
    /// The segment has no fresh deep copy.
    NotCopied,
    /// A live holder has no fresh deep copy.
    HolderNotCopied,
    /// A record the release rests on is above `uploaded_through`, or its epoch is unknown.
    NotUploaded,
    /// `release_after` has not passed since the latest of the local origin and every copy record.
    Hold,
}

/// A backup row a retired file's removal fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RetireKept {
    /// No backup is attached in this run.
    Detached,
    /// The upload is stalled.
    Stalled,
    /// A live holder has no fresh deep copy at or below `uploaded_through`.
    HolderNotCopied,
}

/// Every backup row segment `s` fails at `now`; empty exactly when the bucket holds everything a restore needs to
/// read the segment's positions back. `release_after` `None` is `never`.
pub fn release_holds(
    b: Backup,
    s: &Segment,
    now: i64,
    release_after: Option<i64>,
) -> BTreeSet<ReleaseHeld> {
    let mut out = BTreeSet::new();
    if !b.attached {
        out.insert(ReleaseHeld::Detached);
    }
    if b.stalled {
        out.insert(ReleaseHeld::Stalled);
    }
    if s.copy.is_none() {
        out.insert(ReleaseHeld::NotCopied);
    }
    if s.holder_copies.iter().any(Option::is_none) {
        out.insert(ReleaseHeld::HolderNotCopied);
    }
    let copies: Vec<Rec> = s
        .copy
        .iter()
        .chain(s.holder_copies.iter().flatten())
        .copied()
        .collect();
    let up = |e: &u64| *e <= b.uploaded_through;
    if !copies.iter().map(|c| c.epoch).all(|e| up(&e))
        || !s.records.iter().all(|r| r.as_ref().is_some_and(up))
    {
        out.insert(ReleaseHeld::NotUploaded);
    }
    let times: Option<Vec<i64>> = std::iter::once(s.origin)
        .chain(copies.iter().map(|c| c.at))
        .collect();
    let passed = match (times, release_after) {
        (Some(t), Some(after)) => t.iter().all(|t| now >= t.saturating_add(after)),
        _ => false,
    };
    if !passed {
        out.insert(ReleaseHeld::Hold);
    }
    out
}

/// Every backup row a retired compacted file fails, given each live holder's copy epoch (spec §7: inputs are kept
/// until the file is verified in another tier).
pub fn retire_keeps(b: Backup, holder_copies: &[Option<u64>]) -> BTreeSet<RetireKept> {
    let mut out = BTreeSet::new();
    if !b.attached {
        out.insert(RetireKept::Detached);
    }
    if b.stalled {
        out.insert(RetireKept::Stalled);
    }
    if !holder_copies
        .iter()
        .all(|c| c.is_some_and(|e| e <= b.uploaded_through))
    {
        out.insert(RetireKept::HolderNotCopied);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const UP: Backup = Backup {
        attached: true,
        uploaded_through: 10,
        stalled: false,
    };

    fn rec(epoch: u64, at: i64) -> Option<Rec> {
        Some(Rec {
            epoch,
            at: Some(at),
        })
    }

    fn copied() -> Segment {
        Segment {
            copy: rec(5, 50),
            holder_copies: vec![rec(6, 60)],
            records: vec![Some(1), Some(2)],
            origin: Some(40),
        }
    }

    #[test]
    fn a_segment_copied_and_uploaded_with_holders_past_the_hold_is_not_held() {
        assert!(release_holds(UP, &copied(), 160, Some(100)).is_empty());
    }

    #[test]
    fn each_release_row_holds_alone() {
        let one = |b: Backup, s: Segment, now: i64| release_holds(b, &s, now, Some(100));
        let cases = [
            (
                Backup {
                    attached: false,
                    ..UP
                },
                copied(),
                160,
                ReleaseHeld::Detached,
            ),
            (
                Backup {
                    stalled: true,
                    ..UP
                },
                copied(),
                160,
                ReleaseHeld::Stalled,
            ),
            (
                Backup {
                    uploaded_through: 5,
                    ..UP
                },
                copied(),
                160,
                ReleaseHeld::NotUploaded,
            ),
            (
                UP,
                Segment {
                    records: vec![None],
                    ..copied()
                },
                160,
                ReleaseHeld::NotUploaded,
            ),
            (
                UP,
                Segment {
                    records: vec![Some(11)],
                    ..copied()
                },
                160,
                ReleaseHeld::NotUploaded,
            ),
            (UP, copied(), 159, ReleaseHeld::Hold),
            (
                UP,
                Segment {
                    copy: Some(Rec { epoch: 5, at: None }),
                    ..copied()
                },
                160,
                ReleaseHeld::Hold,
            ),
        ];
        for (b, s, now, want) in cases {
            assert_eq!(one(b, s, now), BTreeSet::from([want]));
        }
        let no_copy = one(
            UP,
            Segment {
                copy: None,
                ..copied()
            },
            160,
        );
        assert_eq!(no_copy, BTreeSet::from([ReleaseHeld::NotCopied]));
        let no_holder = one(
            UP,
            Segment {
                holder_copies: vec![None],
                ..copied()
            },
            160,
        );
        assert_eq!(no_holder, BTreeSet::from([ReleaseHeld::HolderNotCopied]));
        assert!(release_holds(UP, &copied(), i64::MAX, None).contains(&ReleaseHeld::Hold));
    }

    #[test]
    fn a_retired_file_goes_only_attached_unstalled_with_every_holder_copied_at_or_below_the_mark() {
        assert!(retire_keeps(UP, &[Some(10), Some(3)]).is_empty());
        assert!(retire_keeps(UP, &[]).is_empty());
        assert_eq!(
            retire_keeps(UP, &[Some(11)]),
            BTreeSet::from([RetireKept::HolderNotCopied])
        );
        assert_eq!(
            retire_keeps(UP, &[None]),
            BTreeSet::from([RetireKept::HolderNotCopied])
        );
        let b = Backup {
            attached: false,
            stalled: true,
            ..UP
        };
        assert_eq!(
            retire_keeps(b, &[Some(1)]),
            BTreeSet::from([RetireKept::Detached, RetireKept::Stalled])
        );
    }
}
