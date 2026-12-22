//! Moves from hot to cold as pure decisions (`spec.md` §8 Eviction, Retention class, Fill pressure; roadmap 8.1e):
//! [`move_plan`] says which files should move, [`unlink_check`] when a moved file's hot copy may go (invariant 29).
//!
//! A plan removes nothing; only [`unlink_check`] licenses an unlink. What the fold does not check of a move (the file
//! is live, on the tier it leaves, verified on cold; Q-10160) is checked by whoever writes the record, at the write.
//! A returned file (on hot, with [`Catalogue::moved_at`] set) can be planned again at once: the wait before that is
//! the mover's.

use std::collections::BTreeMap;
use std::time::Duration;

use kvik_log::fs::Space;

use crate::catalogue::{Catalogue, FileEntry, Tier};
use crate::damage::Damaged;
use crate::desc::{FileClass, FileRef, kind};

/// Current detail reaching into the last seven days never moves by fill (`spec.md` §8 Fill pressure).
const FILL_FLOOR: Duration = Duration::from_secs(7 * 86_400);

/// The tier settings a plan follows.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TierPolicy {
    /// A cold path is configured.
    pub cold: bool,
    /// Hot and cold are on one device: nothing moves (Q-12797).
    pub same_device: bool,
    /// The age at which log segments, and revision files of [`MoveAge::Default`], move.
    pub cold_age: Duration,
    /// The part of hot in use above which files move by fill.
    pub fill_threshold: f64,
    /// Bytes a plan leaves free on cold.
    pub cold_low_mark: u64,
}

/// The age at which a revision file moves.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MoveAge {
    /// At [`TierPolicy::cold_age`].
    #[default]
    Default,
    /// At this age.
    After(Duration),
    /// Never by age.
    Never,
}

/// What the catalogue does not hold about one file (Q-12796).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileFacts {
    /// Its length in bytes.
    pub size: u64,
    /// When it was sealed; for a merged file, the seal of its oldest input. Unknown holds it from moving by age.
    pub sealed_at: Option<i64>,
    /// The longest age over its series; read for revision files only.
    pub age: MoveAge,
    /// The longest retention period over its series; `None` when any of them is long-term.
    pub retention: Option<Duration>,
}

/// The state around the catalogue a plan depends on.
#[derive(Clone, Copy, Debug)]
pub struct PlanFacts<'a> {
    /// Facts by file; a file without them is not planned.
    pub files: &'a BTreeMap<FileRef, FileFacts>,
    /// The damaged files.
    pub damaged: &'a Damaged,
    /// A manifest rebuild is provisional or the catalogue is held.
    pub manifest_held: bool,
    /// The cold path answers as this store's.
    pub cold_available: bool,
}

/// Why a file should move.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoveReason {
    /// It reached its age.
    Age,
    /// Its span ended more than its retention period ago.
    Retention,
    /// Hot is above the fill threshold.
    Fill,
}

/// One file to move from hot to cold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Move {
    /// The file.
    pub file: FileRef,
    /// Why.
    pub why: MoveReason,
    /// The manifest records a copy on cold: read it back before copying again. A hint, charged no room: if the
    /// read-back fails the file is copied afresh, and the mover checks cold's room itself then (Q-12798).
    pub copied: bool,
}

/// The files to move, in order: by age and retention, oldest first, then by fill until hot is at its threshold
/// (sealed log segments, then the oldest current detail; `spec.md` §12 D4). `pending` is the bytes on hot already
/// waiting to be removed. The plan ends at the first file cold has no room for (Q-12798).
pub fn move_plan(
    c: &Catalogue,
    cfg: &TierPolicy,
    facts: &PlanFacts,
    now: i64,
    hot: Space,
    cold: Space,
    pending: u64,
) -> Vec<Move> {
    if !cfg.cold || cfg.same_device || !facts.cold_available || facts.manifest_held {
        return Vec::new();
    }
    let candidates: Vec<(&FileEntry, FileRef, &FileFacts)> = c
        .live()
        .map(|e| (e, e.description.file_ref()))
        .filter(|(e, f)| {
            e.tier == Tier::Hot && !c.released().contains_key(f) && !is_damaged(c, facts.damaged, f)
        })
        .filter_map(|(e, f)| facts.files.get(&f).map(|x| (e, f, x)))
        .collect();

    let mut by_age = Vec::new();
    let mut segments = Vec::new();
    let mut current = Vec::new();
    for (e, f, x) in candidates {
        let copied = e.verified.contains(&Tier::Cold);
        let step = |why| {
            (
                Move {
                    file: f,
                    why,
                    copied,
                },
                x.size,
            )
        };
        if let Some((at, why)) = due(c, cfg, e, x, now) {
            by_age.push((at, f, step(why)));
        } else if f.kind == kind::LOG_SEGMENT {
            segments.push((e.description.range, f, step(MoveReason::Fill)));
        } else if e.description.class == FileClass::Current
            && let Some(reach) = reach_of(c, f)
            && age(reach, now) >= nanos(FILL_FLOOR)
        {
            current.push((reach, f, step(MoveReason::Fill)));
        }
    }
    by_age.sort_by_key(|(at, f, _)| (*at, *f));
    segments.sort_by_key(|(range, f, _)| (*range, *f));
    current.sort_by_key(|(reach, f, _)| (*reach, *f));

    let mut plan = Plan {
        moves: Vec::new(),
        freed: pending,
        room: cold.free.checked_sub(cfg.cold_low_mark),
    };
    for (_, _, step) in by_age {
        if !plan.take(step) {
            return plan.moves;
        }
    }
    let Some(total) = hot.known_total() else {
        return plan.moves;
    };
    let in_use = total.saturating_sub(hot.free);
    let limit = cfg.fill_threshold * total as f64;
    let by_fill = segments
        .into_iter()
        .map(|(_, _, s)| s)
        .chain(current.into_iter().map(|(_, _, s)| s));
    for step in by_fill {
        let over = in_use.saturating_sub(plan.freed) as f64 > limit;
        if !over || !plan.take(step) {
            break;
        }
    }
    plan.moves
}

struct Plan {
    moves: Vec<Move>,
    /// Bytes hot gets back: those pending and those of the moves so far.
    freed: u64,
    /// Bytes cold can still take above its low mark; `None` when it is already below.
    room: Option<u64>,
}

impl Plan {
    /// Adds a file, unless cold has no room for it.
    fn take(&mut self, (m, size): (Move, u64)) -> bool {
        if !m.copied {
            let Some(left) = self.room.and_then(|r| r.checked_sub(size)) else {
                return false;
            };
            self.room = Some(left);
        }
        self.freed = self.freed.saturating_add(size);
        self.moves.push(m);
        true
    }
}

/// Why `e` is due by its age or its retention period, with the time it is ordered by.
fn due(
    c: &Catalogue,
    cfg: &TierPolicy,
    e: &FileEntry,
    x: &FileFacts,
    now: i64,
) -> Option<(i64, MoveReason)> {
    let limit = match (e.description.kind, e.description.class, x.age) {
        (kind::LOG_SEGMENT, _, _) | (_, FileClass::Revision, MoveAge::Default) => {
            Some(cfg.cold_age)
        }
        (_, FileClass::Revision, MoveAge::After(d)) => Some(d),
        _ => None,
    };
    if let (Some(at), Some(limit)) = (x.sealed_at, limit)
        && age(at, now) >= nanos(limit)
    {
        return Some((at, MoveReason::Age));
    }
    let (reach, period) = (reach_of(c, e.description.file_ref())?, x.retention?);
    (age(reach, now) > nanos(period)).then_some((reach, MoveReason::Retention))
}

/// The greatest reach of a compacted file's facts. A file with none has 0 in its layout, which is not a time.
fn reach_of(c: &Catalogue, f: FileRef) -> Option<i64> {
    c.layout(f)
        .filter(|l| l.fact_count > 0)
        .map(|l| l.max_reach)
}

fn age(at: i64, now: i64) -> i128 {
    i128::from(now) - i128::from(at)
}

fn nanos(d: Duration) -> i128 {
    i128::try_from(d.as_nanos()).unwrap_or(i128::MAX)
}

/// Marked damaged in this run, or quarantined by a record since `damaged` was taken.
fn is_damaged(c: &Catalogue, damaged: &Damaged, f: &FileRef) -> bool {
    damaged.contains(f) || c.quarantined().contains_key(f)
}

/// The second device read-back of a cold copy, made in this process run (Q-12799).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SecondCheck {
    /// Time since it started, on the monotonic clock.
    pub age: Duration,
    /// Whether the copy's cached pages were dropped first.
    pub cache_dropped: bool,
    /// Whether the SHA-256 read equals the manifest's.
    pub matched: bool,
}

/// The state around the catalogue that [`unlink_check`] reads, taken at the unlink itself.
#[derive(Clone, Copy, Debug)]
pub struct MoveFacts<'a> {
    /// The damaged files.
    pub damaged: &'a Damaged,
    /// A manifest rebuild is provisional or the catalogue is held.
    pub manifest_held: bool,
    /// The cold path answers as this store's.
    pub cold_available: bool,
    /// A record after the move's ([`Catalogue::moved_at`]) is synced.
    pub irreversible: bool,
    /// No live lease is below the move's epoch; false when the leases could not be listed.
    pub leases_clear: bool,
    /// Time since the later of the move's record and the start, on the monotonic clock.
    pub since_move: Duration,
    /// The grace period.
    pub grace: Duration,
    /// The latest second read-back.
    pub second: Option<SecondCheck>,
}

/// The first precondition that keeps a moved file's hot copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoveHeld {
    /// A provisional rebuild or a held catalogue removes nothing (`spec.md` §7).
    Manifest,
    /// The file is unknown, retired, released, or does not reside on cold.
    NotResident,
    /// The file is damaged or quarantined.
    Damaged,
    /// The cold path does not answer.
    ColdUnavailable,
    /// The grace period has not passed.
    Grace,
    /// The move's record could still be lost.
    NotIrreversible,
    /// A reader may still use the hot copy.
    Lease,
    /// No second read-back that matched, with the cache dropped, started after the grace period.
    SecondCheck,
}

/// Whether the hot copy of a file moved to cold may be unlinked. Cold need not be in [`FileEntry::verified`], which a
/// rebuild clears: the second read-back is the proof.
pub fn unlink_check(c: &Catalogue, f: FileRef, facts: &MoveFacts) -> Result<(), MoveHeld> {
    if facts.manifest_held {
        return Err(MoveHeld::Manifest);
    }
    let resident = c
        .file(f)
        .is_some_and(|e| e.is_live() && e.tier == Tier::Cold)
        && !c.released().contains_key(&f);
    if !resident {
        return Err(MoveHeld::NotResident);
    }
    if is_damaged(c, facts.damaged, &f) {
        return Err(MoveHeld::Damaged);
    }
    if !facts.cold_available {
        return Err(MoveHeld::ColdUnavailable);
    }
    if facts.since_move < facts.grace {
        return Err(MoveHeld::Grace);
    }
    if !facts.irreversible {
        return Err(MoveHeld::NotIrreversible);
    }
    if !facts.leases_clear {
        return Err(MoveHeld::Lease);
    }
    let proven = facts.second.is_some_and(|s| {
        s.matched
            && s.cache_dropped
            && facts
                .since_move
                .checked_sub(s.age)
                .is_some_and(|started| started >= facts.grace)
    });
    if !proven {
        return Err(MoveHeld::SecondCheck);
    }
    Ok(())
}
