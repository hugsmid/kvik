//! The records of positions that no segment holds and no segment's own examination names (Q-13018, Q-13019).

use kvik_files::catalogue::{Catalogue, Tier};
use kvik_files::compaction::compacted_through;
use kvik_files::damage::Damaged;
use kvik_files::desc::kind;
use kvik_files::release::covering;

use super::super::repair::copy::{CopyAnswer, CopyOracle};
use super::super::repair::segment::Listed;
use super::super::repair::segment::hole::ranges::{Ranges, minus};
use super::super::repair::segment::hole::{Below, HoleLoss};
use super::super::repair::segment::loss::{LossOutcome, LostSpan, Marked, Recorder};
use super::segment_loss::listed;
use super::{DriveError, StoreManifest};

/// The positions of `first..=last` that no log-scoped loss names, no released segment held and no undamaged live
/// compacted file serves. Judged by positions: the loss of a file that is gone has no bytes (Q-13247).
fn owed(c: &Catalogue, g: u32, (first, last): (u64, u64), damaged: &Damaged) -> Ranges {
    let through = compacted_through(c).get(&g).copied().unwrap_or(0).min(last);
    let served = first <= through && covering(c, ((g, first), (g, through)), damaged).is_some();
    let from = if served { through + 1 } else { first };
    if from > last {
        return Vec::new();
    }
    let of = |(a, z): ((u32, u64), (u32, u64))| {
        let lo = if a.0 < g { 0 } else { a.1 };
        let hi = if z.0 > g { u64::MAX } else { z.1 };
        (a.0 <= g && g <= z.0).then_some((lo, hi))
    };
    let lost = c.losses().filter_map(|l| l.log.as_ref());
    let mut known: Ranges = lost.filter_map(|r| of((r.first, r.last))).collect();
    known.extend(
        c.files()
            .filter(|e| e.description.kind == kind::LOG_SEGMENT)
            .filter(|e| !e.is_live() || e.tier != Tier::Hot)
            .filter_map(|e| e.description.range.and_then(of)),
    );
    minus(vec![(from, last)], &known)
}

impl StoreManifest {
    /// [`owed`], with `marked` the files this run found damaged; `None` while a provisional rebuild may lack records.
    pub(crate) fn owed_positions(
        &self,
        generation: u32,
        range: (u64, u64),
        marked: Marked,
    ) -> Option<Ranges> {
        let c = self.appender.catalogue();
        (!self.appender.holds()).then(|| owed(c, generation, range, &Damaged::of(marked, c)))
    }

    /// The highest segment under `file_id` described with positions of `generation` below `first` only.
    pub(crate) fn described_below(&self, generation: u32, file_id: u64, first: u64) -> Below {
        self.appender
            .catalogue()
            .files()
            .map(|e| &e.description)
            .filter(|d| d.kind == kind::LOG_SEGMENT && d.file_id < file_id)
            .filter_map(|d| d.range.map(|(_, z)| (d.file_id, z)))
            .filter(|(_, z)| z.0 == generation && z.1 < first)
            .max()
            .map_or_else(Below::default, |(id, z)| Below { id, last: z.1 })
    }

    /// Appends one log-scoped `0x23` per span of `l` still owed, all of it judged by the catalogue as it stands here.
    /// `found` is told of each before the first append and after everything else has said yes, so that no loss is
    /// shown that a copy, a release or a compacted file takes back.
    pub(crate) fn record_hole_loss(
        &mut self,
        l: &HoleLoss<'_>,
        copy: &dyn CopyOracle,
        marked: Marked,
        by: Recorder,
        written_at: i64,
        found: &dyn Fn(&LostSpan),
    ) -> Result<LossOutcome, DriveError> {
        let c = self.appender.catalogue();
        let now = listed(c, l.file_id).map(|e| Listed::of(&e.description));
        if now != l.listed || self.appender.holds() {
            return Ok(LossOutcome::Conflict);
        }
        let damaged = Damaged::of(marked, c);
        let ends = |s: &LostSpan| {
            let r = owed(c, l.generation, (s.first, s.last), &damaged);
            Some((r.first()?.0, r.last()?.1))
        };
        let spans: Vec<LostSpan> = l
            .spans
            .iter()
            .filter_map(|s| ends(s).map(|(first, last)| LostSpan { first, last, ..*s }))
            .collect();
        if spans.is_empty() {
            return Ok(LossOutcome::Nothing);
        }
        if l.listed.is_some() && copy.answer(l.file_id, written_at) == CopyAnswer::MayCome {
            return Ok(LossOutcome::MayCome);
        }
        spans.iter().for_each(found);
        for s in &spans {
            self.append_lost(l.generation, l.file_id, s, by, written_at)?;
        }
        Ok(LossOutcome::Recorded(spans.len()))
    }
}
