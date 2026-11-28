//! `dirty_from_log` (design 7.1b sections 5 Start and 6 The stretch): the quarter-hours touched by facts in `(K, P]`
//! and the series named by node-changing entries there, from one pass over that stretch of the log.

use std::collections::BTreeMap;
use std::path::Path;

use kvik_log::content::Item;
use kvik_log::entries::Entry;
use kvik_log::reader::{LogReader, ReadEvent, ReaderError};
use kvik_log::writer::Position as LogPos;

use super::dirty::{Key, quarter_of};
use crate::env::Env;

/// What a stretch of the log dirties.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Stretch {
    /// Each pair touched, at the highest position that touched it.
    pub(crate) keys: BTreeMap<Key, LogPos>,
    /// Series a node-changing entry names. A definition counts whatever was defined before, as the pass does not know
    /// the registry at K (Q-1832).
    /// Each at the highest position that named it (Q-2590).
    pub(crate) series: BTreeMap<u32, LogPos>,
}

impl Stretch {
    /// Takes in one batch's items from position `first`, those at or below `after` and above `upto` left out.
    pub(crate) fn take(&mut self, first: LogPos, items: &[Item], after: LogPos, upto: LogPos) {
        let mut seq = first.sequence;
        for item in items {
            let at = LogPos {
                generation: first.generation,
                sequence: seq,
            };
            seq = seq.saturating_add(item.sequences());
            if at <= after || at > upto {
                continue;
            }
            match item {
                Item::Fact(r) => {
                    if let Some(q) = quarter_of(r.t) {
                        let e = self.keys.entry((r.series_id, q)).or_default();
                        *e = (*e).max(at);
                    }
                }
                Item::Entry(e) => {
                    if let Some(id) = changes_nodes(e) {
                        let s = self.series.entry(id).or_default();
                        *s = (*s).max(at);
                    }
                }
            }
        }
    }
}

/// [`super::dirty::node_changing`] without the registry: a definition always counts.
fn changes_nodes(e: &Entry) -> Option<u32> {
    match e {
        Entry::Definition(d) => Some(d.id),
        other => super::dirty::node_changing(&super::super::registry::Registry::default(), other),
    }
}

/// The stretch `(after, upto]` of the log in `dir`, read in parts.
pub(crate) fn dirty_from_log(
    dir: &Path,
    env: &Env,
    after: LogPos,
    upto: LogPos,
) -> Result<Stretch, ReaderError> {
    let Some(mut s) = Scanning::open(dir, env, after, upto)? else {
        return Ok(Stretch::default());
    };
    while s.piece()? {}
    Ok(s.finish())
}

/// [`dirty_from_log`] read a piece at a time (tree-memory design section 6 Start), for a paced start.
pub(crate) struct Scanning {
    reader: Option<LogReader>,
    out: Stretch,
    after: LogPos,
    upto: LogPos,
}

impl Scanning {
    /// `None` when the stretch is empty.
    pub(crate) fn open(
        dir: &Path,
        env: &Env,
        after: LogPos,
        upto: LogPos,
    ) -> Result<Option<Self>, ReaderError> {
        if upto <= after {
            return Ok(None);
        }
        let mut reader = crate::durable::start::log_reader(dir, env)?;
        if after.sequence > 0 {
            let _ = reader.start_after(after)?;
        }
        Ok(Some(Scanning {
            reader: Some(reader),
            out: Stretch::default(),
            after,
            upto,
        }))
    }

    /// Takes in the next piece of [`PART`] items; returns whether more follow. The segment in hand is kept between
    /// pieces (Q-2551): released after each, the next piece read the rest of the segment again.
    pub(crate) fn piece(&mut self) -> Result<bool, ReaderError> {
        let reader = self.reader.as_mut().expect("open until finished");
        let (u, more) = reader.refresh_upto(PART, self.upto)?;
        for e in &u.events {
            if let ReadEvent::Batch(b) = e {
                self.out
                    .take(b.first, &b.content.items, self.after, self.upto);
            }
        }
        Ok(more)
    }

    /// What the pieces taken so far dirty.
    pub(crate) fn finish(mut self) -> Stretch {
        std::mem::take(&mut self.out)
    }
}

impl Drop for Scanning {
    fn drop(&mut self) {
        if let Some(r) = self.reader.take() {
            let _ = r.close();
        }
    }
}

/// Items read per part of the pass: about 40 ms of a scan on the local kit (Q-2652).
#[cfg(not(test))]
const PART: usize = 1 << 12;
/// Small enough that a test's backlog takes several pieces.
#[cfg(test)]
const PART: usize = 1 << 6;

#[cfg(test)]
mod tests {
    use kvik_log::facts::{FactFlags, FactRow, Quality, Value};
    use kvik_tree::set::QUARTER;

    use super::*;

    fn fact(t: i64) -> Item {
        Item::Fact(FactRow {
            series_id: 1,
            t,
            quality: Quality::Good,
            flags: FactFlags::default(),
            value: Value::F64(0),
            changed_at: None,
        })
    }

    fn p(s: u64) -> LogPos {
        LogPos {
            generation: 1,
            sequence: s,
        }
    }

    #[test]
    fn take_keeps_items_above_after_and_at_or_below_upto_only() {
        let mut s = Stretch::default();
        let items: Vec<Item> = (0..5).map(|i| fact(i * QUARTER)).collect();
        s.take(p(10), &items, p(11), p(13));
        let got: Vec<(Key, LogPos)> = s.keys.into_iter().collect();
        assert_eq!(got, [((1, 2 * QUARTER), p(12)), ((1, 3 * QUARTER), p(13))]);
    }

    #[test]
    fn take_leaves_out_facts_whose_quarter_hour_does_not_fit() {
        let mut s = Stretch::default();
        s.take(
            p(1),
            &[fact(i64::MIN + 1), fact(i64::MAX), fact(0)],
            p(0),
            p(9),
        );
        assert_eq!(s.keys.into_keys().collect::<Vec<_>>(), [(1, 0)]);
    }
}
