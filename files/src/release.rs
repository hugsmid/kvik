//! The release check (`spec.md` §7 Release; chunk track design 6.1): the only maker of a [`Release`]. Pure: it reads
//! state already in memory and makes no device call, so the executor runs it in every step that needs it.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use crate::catalogue::{Catalogue, Loss};
use crate::compaction::compacted_through;
use crate::desc::{FileRef, kind};
use kvik_log::manifest::RecordPosition;

/// Licence to unlink one log segment, valid only in the driver step that made it (Q-3617).
#[derive(Debug, PartialEq, Eq)]
pub struct Release {
    segment: (u32, u64),
    under_file_loss: bool,
    over_log_loss: bool,
}

impl Release {
    /// The segment, as `(generation, file_id)`.
    pub fn segment(&self) -> (u32, u64) {
        self.segment
    }

    /// Whether a retired lost file's range meets the segment (the no-holder branch of Q-7100 (b)).
    pub fn under_file_loss(&self) -> bool {
        self.under_file_loss
    }

    /// Whether a recorded log-scoped loss, acknowledged by now, meets the segment (R-4).
    pub fn over_log_loss(&self) -> bool {
        self.over_log_loss
    }
}

/// The first precondition of 6.1 a segment fails.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Held {
    /// Item 1: not a sealed, listed segment; no run names it; it is not inside C(g); or no live compacted file and no
    /// retired file named by a file-scoped loss meets it.
    NotCompacted,
    /// Item 1: a holder is retired, missing from the catalogue, or marked damaged.
    HolderNotLive(FileRef),
    /// Item 2: the generation's live compacted files do not hold every position at or below C(g).
    CountsNotConserved,
    /// Item 3: a holder's layout is not `complete`, or it has none.
    Incomplete(FileRef),
    /// Item 4: a holder has no read-back at publish, or its publishing record's `written_at` is unknown.
    NoPublishReadBack(FileRef),
    /// Item 4: a holder has no device read-back of this process run that licenses a removal.
    NoDeviceReadBack(FileRef),
    /// Item 5: the engine clock is not synchronised.
    Unsynchronised,
    /// Item 5: `release_after` has not passed since the latest of the last commit, each holder's publish and each
    /// meeting retired lost file's first loss record, or it is `never`, or one of those record times is unknown.
    Hold,
    /// Item 5: the grace hour has not passed since the start.
    Grace,
    /// Item 6: a lower segment of the generation is still local, or this is the highest sealed one.
    Order,
    /// Item 7: a provisional rebuild or a held catalogue.
    Manifest,
    /// Item 7: the lowest unacknowledged log-scoped loss meeting the segment, by identity (R-2).
    LossOpen(RecordPosition),
    /// Item 8: no checked registry seed at or above the segment's last position.
    NoSeed,
    /// The store has a backup: its regime is not built (Q-3588).
    BackupRegime,
    /// Item 9: the segment holds a label change and no label part in force covers it (A.19 Release; Q-9986).
    NoLabelPart,
}

/// One read-back of a holder (6.1 item 4), keyed in [`Evidence`] by the file hash it compared against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadBack {
    /// When it started, on the engine clock (nanoseconds).
    pub started_at: i64,
    /// Whether the file's cached pages were dropped through the `Fs` seam first (Q-3589).
    pub cache_dropped: bool,
    /// Whether the SHA-256 read equals the manifest's.
    pub matched: bool,
}

/// Read-backs by holder: the one at publish and the latest device read-back of this process run, keyed by the
/// file hash, so a read-back of a file since replaced counts for nothing.
#[derive(Clone, Debug, Default)]
pub struct Evidence {
    /// Holders that passed the canonical read-back at their publish.
    pub at_publish: BTreeSet<(FileRef, [u8; 32])>,
    /// The latest device read-back of each holder in this process run.
    pub device: BTreeMap<(FileRef, [u8; 32]), ReadBack>,
}

/// The segment and the store state around it that the catalogue does not hold.
#[derive(Clone, Debug)]
pub struct Facts<'a> {
    /// `(generation, file_id)`.
    pub segment: (u32, u64),
    /// The segment's last commit time (nanoseconds, engine clock).
    pub last_commit: i64,
    /// Sealed segments of the generation still present locally, by `file_id`; a segment named by a residence record
    /// and still present is among them (Q-4020).
    pub local: &'a BTreeSet<u64>,
    /// The `written_at` of every record epoch of the manifest image: publishes and loss records alike.
    pub written_at: &'a BTreeMap<u64, i64>,
    /// Positions of the generation at or below C(g), outside recorded lost ranges.
    pub expected_positions: u64,
    /// Compacted files marked damaged in this process run or quarantined (Q-7086).
    pub damaged: &'a crate::damage::Damaged,
    /// A manifest rebuild is provisional or the catalogue is held.
    pub manifest_held: bool,
    /// The lowest unacknowledged log-scoped loss meeting the segment ([`open_log_loss`]); a file-scoped part never
    /// holds it (Q-7636).
    pub open_loss: Option<RecordPosition>,
    /// The last sequence a checked registry seed of the generation covers.
    pub seed_through: Option<u64>,
    /// The store has a backup attached.
    pub backup: bool,
    /// The segment's A.8 index carries `has_labels`, or could not be read.
    pub has_labels: bool,
    /// The last sequence of the generation that durable label parts, compared equal while the segments were local,
    /// cover; `None` until label parts are built.
    pub labels_through: Option<u64>,
}

/// Item 9 (A.19 Release): a segment holding a label change waits for a covering part; with a backup always, as no
/// part is uploaded yet (Q-9995).
pub fn label_part_missing(f: &Facts, last_sequence: u64) -> bool {
    f.has_labels && (f.backup || f.labels_through.is_none_or(|t| t < last_sequence))
}

/// The clocks the check reads.
#[derive(Clone, Copy, Debug)]
pub struct Clocks {
    /// Engine clock (nanoseconds).
    pub now: i64,
    /// Whether the engine clock is synchronised.
    pub synchronised: bool,
    /// Monotonic time since the writer's start.
    pub since_start: Duration,
}

/// The configuration the check reads.
#[derive(Clone, Copy, Debug)]
pub struct Rules {
    /// `log.release_after`; `None` is `never`.
    pub release_after: Option<Duration>,
    /// The grace period on the monotonic clock.
    pub grace: Duration,
}

/// 6.1's check for a store with no backup.
pub fn release_check(
    c: &Catalogue,
    f: &Facts,
    e: &Evidence,
    clocks: Clocks,
    rules: Rules,
) -> Result<Release, Held> {
    if f.backup {
        return Err(Held::BackupRegime);
    }
    let (g, id) = f.segment;
    let seg = FileRef {
        kind: kind::LOG_SEGMENT,
        file_id: id,
    };
    let Some(range) = c
        .file(seg)
        .filter(|s| s.is_live() && s.description.generation == g)
        .and_then(|s| s.description.range)
    else {
        return Err(Held::NotCompacted);
    };
    let last_sequence = range.1.1;
    if compacted_through(c)
        .get(&g)
        .is_none_or(|t| *t < last_sequence)
    {
        return Err(Held::NotCompacted);
    }
    // A holder is any live compacted file whose range meets the segment's: the run's outputs, or a merge of them.
    let live: Vec<_> = c
        .live()
        .filter(|h| {
            h.description.kind == kind::COMPACTED
                && h.description
                    .range
                    .is_some_and(|(a, b)| a <= range.1 && range.0 <= b)
        })
        .collect();
    // Q-7100 (b): a retired file named by a file-scoped loss meets the segment; it has no read-back.
    let lost: Vec<FileRef> = c
        .lost_files()
        .filter(|l| {
            l.record.first <= range.1
                && range.0 <= l.record.last
                && c.file(l.file).is_some_and(|e| !e.is_live())
        })
        .map(|l| l.file)
        .collect();
    // C(g) counts inputs named by retired files too, so it can be met with no live holder (Q-4395); the first
    // exception is a retired lost file (Q-7636).
    if live.is_empty() && lost.is_empty() {
        return Err(Held::NotCompacted);
    }
    if let Some(h) = live
        .iter()
        .find(|h| f.damaged.contains(&h.description.file_ref()))
    {
        return Err(Held::HolderNotLive(h.description.file_ref()));
    }
    let held: u64 = c
        .live()
        .filter_map(|h| c.layout(h.description.file_ref()))
        .flat_map(|l| {
            l.positions
                .iter()
                .filter(|(pg, _)| *pg == g)
                .map(|(_, n)| *n)
        })
        .sum();
    if held != f.expected_positions {
        return Err(Held::CountsNotConserved);
    }
    let mut origin = f.last_commit;
    for h in &live {
        let r = h.description.file_ref();
        if !c.layout(r).is_some_and(|l| l.complete) {
            return Err(Held::Incomplete(r));
        }
        let key = (r, h.description.hash);
        if !e.at_publish.contains(&key) {
            return Err(Held::NoPublishReadBack(r));
        }
        let published = h.published.and_then(|p| f.written_at.get(&p)).copied();
        let Some(published) = published else {
            return Err(Held::NoPublishReadBack(r));
        };
        origin = origin.max(published);
    }
    // Q-7695 (H-9): the hold runs from the operator's act too; an unknown record time holds.
    let mut known = true;
    for l in &lost {
        match c.lost_file_epoch(*l).and_then(|e| f.written_at.get(&e)) {
            Some(t) => origin = origin.max(*t),
            None => known = false,
        }
    }
    // R-3 (Q-9682, Q-9700): and from the first log-scoped record of each loss meeting the segment.
    let log_losses = log_losses_holding(c, id, range);
    for l in &log_losses {
        match l.log_epoch.and_then(|e| f.written_at.get(&e)) {
            Some(t) => origin = origin.max(*t),
            None => known = false,
        }
    }
    if !clocks.synchronised {
        return Err(Held::Unsynchronised);
    }
    let Some(after) = rules.release_after.filter(|_| known) else {
        return Err(Held::Hold);
    };
    let hold_end = origin.saturating_add(nanos(after));
    if clocks.now < hold_end {
        return Err(Held::Hold);
    }
    for h in &live {
        let key = (h.description.file_ref(), h.description.hash);
        // Started after the hold's end, so also `release_after` after the publish: 6.1 item 4's time rule.
        // The hold and the clock are reported before missing device evidence, which cannot count during the hold
        // (Q-4332).
        let fresh = e.device.get(&key).is_some_and(|b| {
            b.matched
                && b.cache_dropped
                && b.started_at >= hold_end
                && b.started_at <= clocks.now
                && clocks.now.saturating_sub(b.started_at) <= nanos(DAY)
        });
        if !fresh {
            return Err(Held::NoDeviceReadBack(h.description.file_ref()));
        }
    }
    if clocks.since_start < rules.grace {
        return Err(Held::Grace);
    }
    if !f.local.contains(&id)
        || f.local.range(..id).next().is_some()
        || f.local.last().is_none_or(|top| *top <= id)
    {
        return Err(Held::Order);
    }
    if f.manifest_held {
        return Err(Held::Manifest);
    }
    if let Some(i) = f.open_loss {
        return Err(Held::LossOpen(i));
    }
    if f.seed_through.is_none_or(|s| s < last_sequence) {
        return Err(Held::NoSeed);
    }
    if label_part_missing(f, last_sequence) {
        return Err(Held::NoLabelPart);
    }
    Ok(Release {
        segment: f.segment,
        under_file_loss: !lost.is_empty(),
        over_log_loss: !log_losses.is_empty(),
    })
}

/// The second read-back's latest start before an unlink (Q-4021).
const DAY: Duration = Duration::from_secs(24 * 3600);

/// Positions of generation `g` at or below C(g) that its log segments listed (outside recorded lost ranges, which
/// the check holds on separately), less the positions recorded file losses took (Q-7024) and those compactions left
/// out of segments taken with a gap (K-3 R-1).
pub fn expected_positions(c: &Catalogue, g: u32) -> u64 {
    let Some(&through) = compacted_through(c).get(&g) else {
        return 0;
    };
    c.files()
        .filter(|f| f.description.kind == kind::LOG_SEGMENT && f.description.generation == g)
        .filter(|f| f.retired.is_none())
        .filter_map(|f| f.description.range)
        .filter(|(_, b)| b.1 <= through)
        .map(|(a, b)| b.1.saturating_sub(a.1).saturating_add(1))
        .fold(0, u64::saturating_add)
        .saturating_sub(c.lost_file_positions(g))
        .saturating_sub(c.left_out(g))
}

/// The lowest identity among unacknowledged log-scoped losses holding segment `file_id` of described `range` (R-2;
/// H-3: file-scoped losses do not hold, Q-7636).
pub fn open_log_loss(
    c: &Catalogue,
    file_id: u64,
    range: ((u32, u64), (u32, u64)),
) -> Option<RecordPosition> {
    log_losses_holding(c, file_id, range)
        .into_iter()
        .filter(|l| !l.log_acknowledged)
        .map(|l| l.identity())
        .min()
}

/// A loss holds the segment a log-scoped record of it names by file, as well as any whose range it meets: a
/// rebuild in place may cut the lost head or tail off the described range (self-repair A2.4, Q-10933).
fn log_losses_holding(c: &Catalogue, file_id: u64, range: ((u32, u64), (u32, u64))) -> Vec<&Loss> {
    let (a, b) = range;
    c.losses()
        .filter(|l| {
            l.log.as_ref().is_some_and(|r| r.first <= b && a <= r.last)
                || l.log_spans.iter().any(|s| s.0 == file_id)
        })
        .collect()
}

fn nanos(d: Duration) -> i64 {
    i64::try_from(d.as_nanos()).unwrap_or(i64::MAX)
}
