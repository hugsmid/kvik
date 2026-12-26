//! The merge planner (chunks design 7.1 C4b, C4d1; compaction design 3.3): a pure function of the live compacted
//! files, the configuration and now. One merge at a time, so no file is planned into two open merges (G-4).

use std::collections::BTreeMap;

use kvik_chunk::file::Level;
use kvik_files::catalogue::Catalogue;
use kvik_files::desc::{FileClass, FileDescription, FileRef, kind};
use kvik_files::retire::left_local_log;
use kvik_log::setaside::RestoredEnd;

use super::merge::MergeInput;

const HOUR: i64 = 3_600_000_000_000;
const DAY: i64 = 24 * HOUR;
const WEEK: i64 = 7 * DAY;
/// Compaction design 3.3: week and sparse merges wait until their period ended two weeks ago.
const UPPER_WAIT: i64 = 2 * WEEK;
/// Sparse files of one level that make one of the next (13 weeks, then 4 of 13 weeks).
const SPARSE_LADDER: [(i64, usize); 2] = [(WEEK, 13), (13 * WEEK, 4)];
/// Live current files of a merged period overlapping one instant beyond which late data is merged.
const LATE_OVERLAP: i32 = 4;
/// Files waiting in a merged period that merge it again within the day.
const LATE_FILES: usize = 16;
/// A sparse merge's output stays under this.
pub(crate) const SPARSE_CAP: u64 = 64 << 20;
/// Current L0 files of a partition that start an hour merge whatever their age.
pub(crate) const HOUR_FILES: usize = 12;

/// A live compacted file as the planner sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Live {
    pub(crate) description: FileDescription,
    pub(crate) level: Level,
    pub(crate) period: (i64, i64),
    /// Its first commit time: its age for the hour trigger.
    pub(crate) first_commit_time: i64,
    /// Its bytes on disk; read for sparse files only, 0 otherwise.
    pub(crate) bytes: u64,
    /// Every position it holds has left the local log (Q-3615).
    pub(crate) left_log: bool,
    /// Its least `t` and greatest reach: the late-data trigger's overlap.
    pub(crate) t_range: (i64, i64),
    /// The wall time of the record that published it; 0 when unknown.
    pub(crate) published: i64,
    /// Made before a restore whose end its position range crosses (compaction design 3.6): merged first.
    pub(crate) restored: bool,
    /// Damaged or quarantined: its period and any week or sparse block around it wait for the repair (Q-4580).
    pub(crate) held: bool,
}

/// The upper levels' switches.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Upper {
    /// Week and sparse merges are planned (off until C4d3).
    pub(crate) on: bool,
    /// `log.release_after` is set: an upper merge waits until all its inputs have left the local log (Q-3615).
    pub(crate) release: bool,
}

/// One planned merge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MergePlan {
    pub(crate) level: Level,
    pub(crate) period: (i64, i64),
    pub(crate) files: Vec<MergeInput>,
    pub(crate) retired: Vec<FileDescription>,
}

pub(crate) fn level(n: u8) -> Option<Level> {
    Some(match n {
        0 => Level::L0,
        1 => Level::Hour,
        2 => Level::Day,
        3 => Level::Week,
        4 => Level::Sparse,
        _ => return None,
    })
}

/// The live compacted files of `c`, each with its layout; a file with no layout is left out. `local` is the sealed
/// segments present in the log directory, `None` when it could not be listed (no file has then left: Q-3615 fails
/// closed); `ends` the restored ends.
pub(crate) fn live(
    c: &Catalogue,
    local: Option<&std::collections::BTreeSet<FileRef>>,
    ends: &[RestoredEnd],
) -> Vec<Live> {
    c.live()
        .filter(|e| e.description.kind == kind::COMPACTED)
        .filter_map(|e| {
            let l = c.layout(e.description.file_ref())?;
            Some(Live {
                description: e.description.clone(),
                level: level(l.level)?,
                period: (l.period_start, l.period_len),
                first_commit_time: l.first_commit_time,
                bytes: 0,
                left_log: local.is_some_and(|l| left_local_log(c, e.description.file_ref(), l)),
                t_range: (l.min_t, l.max_reach),
                published: 0,
                restored: crosses(&e.description, ends),
                held: false,
            })
        })
        .collect()
}

/// The next merge, earliest partition first: a day merge of an ended day that has no day file yet (every live file
/// of it), else an hour merge of a partition's L0 files once it has [`HOUR_FILES`] current ones, or two with the oldest
/// an hour old. The twelve are current files, as G-6 counts them; the merge takes both classes. Hour files of a day are not merged with each other before the day ends,
/// so G-6's 24 hour files assume at most twelve runs an hour (Q-4350).
pub(crate) fn next_merge(files: &[Live], now: i64, upper: Upper) -> Option<MergePlan> {
    let mut parts: BTreeMap<(i64, i64), Vec<&Live>> = BTreeMap::new();
    for f in files {
        parts.entry(f.period).or_default().push(f);
    }
    parts.retain(|_, fs| !fs.iter().any(|f| f.held));
    if upper.on
        && let Some((&period, fs)) = parts.iter().find(|(_, fs)| fs.iter().any(|f| f.restored))
    {
        let level = fs
            .iter()
            .map(|f| f.level)
            .max()
            .expect("one")
            .max(Level::Hour);
        return Some(plan(level, period, fs.clone()));
    }
    // Q-7673: late data goes before the hour trigger, so a merged period is rewritten once; a late week merge is
    // an upper merge for Q-3615.
    if upper.on
        && let Some((&period, fs)) = parts.iter().find(|(_, fs)| {
            late(fs, now)
                && (!upper.release || fs[0].period.1 <= DAY || fs.iter().all(|f| f.left_log))
        })
    {
        let level = fs.iter().map(|f| f.level).max().expect("one");
        return Some(plan(level, period, fs.clone()));
    }
    for (&period, fs) in &parts {
        let day = period.1 == HOUR * 24;
        let ended = period.0.saturating_add(period.1) <= now;
        let has_day = fs.iter().any(|f| f.level >= Level::Day);
        if day && ended && !has_day && fs.len() > 1 {
            return Some(plan(Level::Day, period, fs.clone()));
        }
        let l0: Vec<&Live> = fs
            .iter()
            .copied()
            .filter(|f| f.level == Level::L0)
            .collect();
        let current = l0
            .iter()
            .filter(|f| f.description.class == FileClass::Current)
            .count();
        let oldest = l0.iter().map(|f| f.first_commit_time).min();
        let aged = oldest.is_some_and(|t| t.saturating_add(HOUR) <= now);
        if current >= HOUR_FILES || (l0.len() >= 2 && aged) {
            return Some(plan(Level::Hour, period, l0));
        }
    }
    if !upper.on {
        return None;
    }
    upper_groups(files)
        .into_iter()
        .find(|g| g.due <= now && (!upper.release || g.files.iter().all(|f| f.left_log)))
        .map(|g| plan(g.level, g.period, g.files))
}

/// Late data waits in a merged period (compaction design 3.3): it has a file of its top level, more than
/// [`LATE_OVERLAP`] live current files overlap one instant by their `t` ranges, and its top file was published a
/// day ago or [`LATE_FILES`] files wait.
fn late(fs: &[&Live], now: i64) -> bool {
    let top = if fs[0].period.1 <= DAY {
        Level::Day
    } else {
        Level::Week
    };
    let Some(newest) = fs
        .iter()
        .filter(|f| f.level >= top && f.level != Level::Sparse)
        .map(|f| f.published)
        .max()
    else {
        return false;
    };
    let waiting = fs.iter().filter(|f| f.level < top).count();
    if waiting == 0 {
        return false;
    }
    let current = |f: &&&Live| f.description.class == FileClass::Current;
    // Q-7677: the parts of a split top file count as the one file they are.
    let whole = fs
        .iter()
        .filter(current)
        .filter(|f| f.level >= top)
        .map(|f| f.t_range)
        .reduce(|a, b| (a.0.min(b.0), a.1.max(b.1)));
    let mut edges: Vec<(i64, i32)> = fs
        .iter()
        .filter(current)
        .filter(|f| f.level < top)
        .map(|f| f.t_range)
        .chain(whole)
        .flat_map(|(lo, hi)| [(lo, 1), (hi.max(lo).saturating_add(1), -1)])
        .collect();
    edges.sort_unstable();
    let mut open = 0;
    let deepest = edges
        .iter()
        .map(|e| {
            open += e.1;
            open
        })
        .max()
        .unwrap_or(0);
    deepest > LATE_OVERLAP && (newest.saturating_add(DAY) <= now || waiting >= LATE_FILES)
}

fn plan(level: Level, period: (i64, i64), mut chosen: Vec<&Live>) -> MergePlan {
    chosen.sort_by_key(|f| (f.description.generation, f.description.file_id));
    MergePlan {
        level,
        period,
        files: chosen
            .iter()
            .map(|f| MergeInput {
                generation: f.description.generation,
                file_id: f.description.file_id,
            })
            .collect(),
        retired: chosen.iter().map(|f| f.description.clone()).collect(),
    }
}

/// A week or sparse merge whose inputs are all live, and the time it becomes due.
struct Group<'a> {
    level: Level,
    period: (i64, i64),
    files: Vec<&'a Live>,
    due: i64,
}

/// Week merges (every file inside a week with no week file yet, two or more) and sparse merges (a full set of 13
/// week files, or 4 of 13 weeks, under [`SPARSE_CAP`]), earliest period first, weeks before sparse.
fn upper_groups(files: &[Live]) -> Vec<Group<'_>> {
    let block = |p: (i64, i64), len: i64| {
        let start = p.0.div_euclid(len).saturating_mul(len);
        (p.0.saturating_add(p.1) <= start.saturating_add(len)).then_some((start, len))
    };
    let mut weeks: BTreeMap<(i64, i64), Vec<&Live>> = BTreeMap::new();
    let mut sparse: BTreeMap<((i64, i64), usize), Vec<&Live>> = BTreeMap::new();
    for f in files {
        if f.level == Level::Sparse {
            for (rung, &(len, n)) in SPARSE_LADDER.iter().enumerate() {
                if f.period.1 == len
                    && let Some(b) = block(f.period, len * n as i64)
                {
                    sparse.entry((b, rung)).or_default().push(f);
                }
            }
        } else if f.period.1 <= WEEK
            && let Some(b) = block(f.period, WEEK)
        {
            weeks.entry(b).or_default().push(f);
        }
    }
    let due = |p: (i64, i64)| p.0.saturating_add(p.1).saturating_add(UPPER_WAIT);
    let mut out: Vec<Group<'_>> = weeks
        .into_iter()
        .filter(|(_, fs)| fs.len() > 1 && !fs.iter().any(|f| f.level == Level::Week || f.held))
        .map(|(period, files)| Group {
            level: Level::Week,
            period,
            files,
            due: due(period),
        })
        .collect();
    out.extend(
        sparse
            .into_iter()
            .filter(|((_, rung), fs)| {
                fs.len() >= 2
                    && fs.len() <= SPARSE_LADDER[*rung].1
                    && !fs.iter().any(|f| f.held)
                    && fs.iter().map(|f| f.bytes).fold(0u64, u64::saturating_add) < SPARSE_CAP
            })
            .map(|((period, _), files)| Group {
                level: Level::Sparse,
                period,
                files,
                due: due(period),
            }),
    );
    out
}

/// The earliest time at which [`next_merge`] would plan a merge with no new file, if any.
pub(crate) fn next_due(files: &[Live], upper: Upper) -> Option<i64> {
    let mut parts: BTreeMap<(i64, i64), Vec<&Live>> = BTreeMap::new();
    for f in files {
        parts.entry(f.period).or_default().push(f);
    }
    let mut due: Option<i64> = None;
    for (&period, fs) in &parts {
        let mut at = |t: i64| due = Some(due.map_or(t, |d| d.min(t)));
        if period.1 == HOUR * 24 && fs.len() > 1 && !fs.iter().any(|f| f.level >= Level::Day) {
            at(period.0.saturating_add(period.1));
        }
        let l0: Vec<i64> = fs
            .iter()
            .filter(|f| f.level == Level::L0)
            .map(|f| f.first_commit_time)
            .collect();
        if l0.len() >= 2 {
            at(l0.iter().min().expect("two").saturating_add(HOUR));
        }
    }
    if upper.on {
        for g in upper_groups(files) {
            if !upper.release || g.files.iter().all(|f| f.left_log) {
                due = Some(due.map_or(g.due, |d| d.min(g.due)));
            }
        }
    }
    due
}

/// The weeks with a live week file, as [`super::period`] numbers them: a run places their late facts in the week.
pub(crate) fn weeks_merged(files: &[Live]) -> std::collections::BTreeSet<i64> {
    files
        .iter()
        .filter(|f| f.level == Level::Week)
        .map(|f| f.period.0.div_euclid(WEEK))
        .collect()
}

/// Compaction design 3.6: `d` was made before a restore (an older generation than it claimed) and its position range
/// crosses that restore's end, so it may hold a set-aside row as current.
/// A file wholly past the end is not counted (Q-7831).
pub(crate) fn crosses(d: &FileDescription, ends: &[RestoredEnd]) -> bool {
    d.range.is_some_and(|(lo, hi)| {
        ends.iter()
            .any(|x| d.generation < x.generation && lo <= x.end && x.end < hi)
    })
}

/// Q-7833: publish times matter only to a period with a top file and files waiting under it.
pub(crate) fn publish_times_needed(files: &[Live]) -> bool {
    files.iter().any(|top| {
        top.level >= Level::Day
            && top.level != Level::Sparse
            && files
                .iter()
                .any(|o| o.period == top.period && o.level < top.level)
    })
}
