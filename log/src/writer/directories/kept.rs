//! The manifest's lost ranges as the derived files count them, and which series directory they leave in force
//! (`format.md` A.18 Validation, as the writer applies it).

use std::collections::BTreeMap;
use std::path::Path;

use super::{DirectoryStart, Position};
use crate::directory::logdir::LostEntry;
use crate::directory::series::SeriesDirectory;
use crate::directory::{self, DerivedError, Family, Frame, read_latest};
use crate::fs::Fs;
use crate::manifest::{
    LostRange, RECORD_REBUILD, read_manifest, read_path, released_prefix, segment_gone,
};
use crate::store::MANIFEST;

/// The positions of `through`'s generation at or below it that lost ranges cover, saturating at `u32::MAX` (A.18
/// series directory offset 12): a loss extended under its identity counts the positions it gained.
pub fn lost_below(lost: &[LostEntry], through: Position) -> u32 {
    let mut ranges: Vec<(u64, u64)> = lost
        .iter()
        .filter(|l| l.first.generation == through.generation && l.first <= through)
        .map(|l| (l.first.sequence, l.last.min(through).sequence))
        .collect();
    ranges.sort_unstable();
    let (mut n, mut next) = (0u64, 0u64);
    for (a, z) in ranges {
        let a = a.max(next);
        if z >= a {
            n += z - a + 1;
            next = z + 1;
        }
    }
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// The manifest's lost ranges, one per identity, widened to every range recorded for it, in position order: what a
/// series directory's `lost` counts, for its writer and its readers alike (`format.md` A.18).
pub fn lost_entries<'a>(ranges: impl IntoIterator<Item = &'a LostRange>) -> Vec<LostEntry> {
    let p = |(generation, sequence)| Position {
        generation,
        sequence,
    };
    let mut by: BTreeMap<(u32, u64), LostEntry> = BTreeMap::new();
    for l in ranges {
        let e = by.entry(l.identity).or_insert(LostEntry {
            first: p(l.first),
            last: p(l.last),
            file_id: l.file_id,
            cause: l.cause as u8,
        });
        e.first = e.first.min(p(l.first));
        e.last = e.last.max(p(l.last));
    }
    let mut v: Vec<LostEntry> = by.into_values().collect();
    v.sort_by_key(|l| l.first);
    v
}

/// The newest series directory that is still a function of the kept log (A.18 Validation, as the writer applies
/// it): of this generation, not behind a reset of this start, with no lost range at or below its `through` recorded
/// since it was written, and complete where the log may have released a segment (A.18 Released log).
pub fn kept_series(
    fs: &dyn Fs,
    dir: &Path,
    store_id: &[u8; 16],
    start: &DirectoryStart,
) -> Option<(Frame, SeriesDirectory)> {
    if directory::series_voided(fs, dir) {
        return None;
    }
    let manifest = read_path(fs, &dir.join(MANIFEST));
    let read = manifest.as_ref().map(|b| (b, read_manifest(b, store_id)));
    let lost = match &read {
        Ok((_, Ok(m))) => lost_entries(m.lost_ranges()),
        _ => Vec::new(),
    };
    // Asked only of a directory without `complete`: it lists the log directory.
    let released = || match &read {
        // The manifest of a restored generation does not say what the one before it released.
        _ if start.generation > 0 => true,
        Ok((b, Ok(m))) => {
            m.records.iter().any(|r| r.record_type == RECORD_REBUILD)
                || released_prefix(b, m).is_some()
                || segment_gone(fs, dir, store_id, b, m)
        }
        Ok((_, Err(_))) => true,
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    };
    read_latest(fs, dir, Family::Series, |b| {
        let (f, d) = SeriesDirectory::decode(b, store_id)?;
        let lost_since = d.lost == u32::MAX || lost_below(&lost, d.through) > d.lost;
        if !start.keeps(f.generation, d.stamp, d.through) || lost_since {
            return Err(DerivedError::Invalid("behind a reset or a loss"));
        }
        if !d.complete && released() {
            return Err(DerivedError::Invalid("not complete over a released log"));
        }
        Ok((f, d))
    })
    .ok()
    .flatten()
}
