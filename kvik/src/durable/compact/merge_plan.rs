//! The merge planner for the hour and day levels (chunks design 7.1 C4b): a pure function of the live compacted
//! files and now. One merge at a time, so no file is planned into two open merges (G-4).

use std::collections::BTreeMap;

use kvik_chunk::file::Level;
use kvik_files::catalogue::Catalogue;
use kvik_files::desc::{FileClass, FileDescription, kind};

use super::merge::MergeInput;

const HOUR: i64 = 3_600_000_000_000;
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

/// The live compacted files of `c`, each with its layout; a file with no layout is left out.
pub(crate) fn live(c: &Catalogue) -> Vec<Live> {
    c.live()
        .filter(|e| e.description.kind == kind::COMPACTED)
        .filter_map(|e| {
            let l = c.layout(e.description.file_ref())?;
            Some(Live {
                description: e.description.clone(),
                level: level(l.level)?,
                period: (l.period_start, l.period_len),
                first_commit_time: l.first_commit_time,
            })
        })
        .collect()
}

/// The next merge, earliest partition first: a day merge of an ended day that has no day file yet (every live file
/// of it), else an hour merge of a partition's L0 files once it has [`HOUR_FILES`] current ones, or two with the oldest
/// an hour old. The twelve are current files, as G-6 counts them; the merge takes both classes. Hour files of a day are not merged with each other before the day ends,
/// so G-6's 24 hour files assume at most twelve runs an hour (Q-4350).
pub(crate) fn next_merge(files: &[Live], now: i64) -> Option<MergePlan> {
    let mut parts: BTreeMap<(i64, i64), Vec<&Live>> = BTreeMap::new();
    for f in files {
        parts.entry(f.period).or_default().push(f);
    }
    let plan = |level, period, chosen: Vec<&Live>| {
        let mut chosen = chosen;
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
    };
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
    None
}

/// The earliest time at which [`next_merge`] would plan a merge with no new file, if any.
pub(crate) fn next_due(files: &[Live]) -> Option<i64> {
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
    due
}
