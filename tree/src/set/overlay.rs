//! The overlay rule of section 3.3 over parts read by block: a k-way merge of one cursor per live part, holding one
//! decoded block per input; it gives exactly `visible`'s entries (Q-2392).

use crate::part::{Cursor, Entry, PartFile};
use crate::read::PartError;
use crate::root::{PartRef, Root};

use super::{SetError, above_floors, keep};

/// The winning entry of a key and the `seq` of its part.
#[derive(Clone, Debug, PartialEq)]
pub struct Won {
    /// Span start.
    pub start: i64,
    /// The part's `seq`.
    pub seq: u64,
    /// The entry; an empty marker when it hides an older one.
    pub entry: Entry,
}

/// Why an overlay could not go on.
#[derive(Debug, thiserror::Error)]
pub enum OverlayError {
    /// A live part would not read or check.
    #[error("part {file_id:#x}: {source}")]
    Part {
        /// The part.
        file_id: u64,
        /// What failed.
        source: PartError,
    },
    /// The root lists a part not supplied, or two parts of the winning `seq` hold one key.
    #[error(transparent)]
    Set(#[from] SetError),
}

/// The overlay of one `(series, level)` over `[from, to)` of a root's live parts, in ascending start.
#[derive(Debug)]
pub struct Overlay<'a> {
    root: &'a Root,
    series: u64,
    level: u8,
    inputs: Vec<(u64, u64, Cursor<'a>)>,
}

/// Whether the part `r` records may hold entries of `series` in `[from, to)`.
pub fn may_hold(r: &PartRef, series: u64, from: i64, to: i64) -> bool {
    r.least_series <= series
        && series <= r.greatest_series
        && r.least_start < to
        && from < r.greatest_end
}

impl<'a> Overlay<'a> {
    /// Opens a cursor on each live part above the floors whose record in `root` may hold the span; `files` must
    /// hold every such part, and others are ignored.
    pub fn new(
        root: &'a Root,
        files: &[&'a PartFile],
        series: u64,
        level: u8,
        from: i64,
        to: i64,
    ) -> Result<Self, OverlayError> {
        let mut inputs = Vec::new();
        for r in root.parts.iter().filter(|r| may_hold(r, series, from, to)) {
            let f = files
                .iter()
                .find(|f| f.header().file_id == r.file_id)
                .ok_or(SetError::Missing(r.file_id))?;
            if !above_floors(root, series, f.seq()) {
                continue;
            }
            let c = f
                .cursor(series, level, from, to)
                .map_err(|source| OverlayError::Part {
                    file_id: r.file_id,
                    source,
                })?;
            inputs.push((r.file_id, f.seq(), c));
        }
        Ok(Overlay {
            root,
            series,
            level,
            inputs,
        })
    }

    /// Estimated heap of the blocks its cursors hold.
    pub fn held(&self) -> usize {
        self.inputs.iter().map(|(_, _, c)| c.held()).sum()
    }

    /// The next key's winner, empty markers included (the merge's view).
    pub fn next_won(&mut self) -> Result<Option<Won>, OverlayError> {
        let mut least: Option<i64> = None;
        for (file_id, _, c) in &mut self.inputs {
            let head = c.peek().map_err(|source| OverlayError::Part {
                file_id: *file_id,
                source,
            })?;
            if let Some(e) = head {
                least = Some(least.map_or(e.start, |l| l.min(e.start)));
            }
        }
        let Some(start) = least else {
            return Ok(None);
        };
        let mut best: Option<(u64, Entry)> = None;
        let mut tied = false;
        for (_, seq, c) in &mut self.inputs {
            if c.peek().ok().flatten().is_none_or(|e| e.start != start) {
                continue;
            }
            let e = c.next_entry().ok().flatten().expect("peeked");
            match &best {
                Some((s, _)) if *s > *seq => {}
                Some((s, _)) if *s == *seq => tied = true,
                _ => {
                    tied = false;
                    best = Some((*seq, e));
                }
            }
        }
        let (seq, entry) = best.expect("a cursor held the least start");
        if tied {
            return Err(SetError::SameSeq {
                seq,
                series: self.series,
                level: self.level,
                start,
            }
            .into());
        }
        Ok(Some(Won { start, seq, entry }))
    }

    /// The next entry of `visible(R)` (section 3.3): a winner of a served series inside `covered`, not an empty
    /// marker.
    pub fn next_visible(&mut self) -> Result<Option<Won>, OverlayError> {
        while let Some(w) = self.next_won()? {
            if keep(self.root, (self.series, self.level, w.start), &w.entry) {
                return Ok(Some(w));
            }
        }
        Ok(None)
    }
}
