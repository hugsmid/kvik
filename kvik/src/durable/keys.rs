//! Key-history lookups in local data (roadmap 11.0): every local fact of a key `(series, t)` in position order, or
//! of a series over a span of event time, read from the local log through the segment indexes (`format.md` A.8) and
//! a scan of every segment without one. The decision's slow path and the deliverer call it through [`LocalFacts`];
//! a later read path (roadmap 9.0a) builds on the same primitive.
//!
//! An invalid region the store's start passed over, or one a scanning reader of this process reported lost, is lost
//! (spec §3 Recovery rule 2, Q-922): its positions are out of the log, as they are out of the decision state. Any
//! other damage, and a segment that cannot be read, is never taken as absence: the keys it may hold are reported
//! unreadable (Q-750).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use kvik_log::reader::{FoundFact, LogReader, Lookup, ReaderError, Wanted, Within};
use kvik_log::writer::Position as LogPos;

use super::history::Key;
use super::loss::{Latch, Regions};
use super::read::chunks::Chunks;

const TOP: LogPos = LogPos {
    generation: u32::MAX,
    sequence: u64::MAX,
};

pub(crate) mod chunks;

/// What a lookup found.
#[derive(Debug, Default)]
pub(crate) struct Found {
    /// The facts of each key asked for, in position order; absent for a key without one.
    pub(crate) facts: HashMap<Key, Vec<FoundFact>>,
    /// Keys some place that may hold them could not be read.
    pub(crate) unreadable: HashSet<Key>,
}

/// Facts in local data by key or span.
pub(crate) trait LocalFacts: Send + std::fmt::Debug {
    /// Every local fact of each key, in position order; a key some place may hold that could not be read is
    /// unreadable, never absent.
    fn at(&mut self, keys: &[Key]) -> Found;
    /// Every local fact of a series with `t` from `from` to `to`, both inclusive, that could be read, in position
    /// order, and whether every place that may hold one was read.
    fn read_between(&mut self, series: u32, from: i64, to: i64) -> (Vec<FoundFact>, bool);
    /// [`LocalFacts::at`] over the positions above C(g) of `chunks` only (Q-10447).
    fn at_above(&mut self, keys: &[Key], chunks: &Chunks) -> Found {
        let _ = chunks;
        self.at(keys)
    }
    /// [`LocalFacts::read_between`] over the positions above C(g) of `chunks` only.
    fn read_between_above(
        &mut self,
        series: u32,
        from: i64,
        to: i64,
        chunks: &Chunks,
    ) -> (Vec<FoundFact>, bool) {
        let _ = chunks;
        self.read_between(series, from, to)
    }
    /// [`LocalFacts::read_between`], `None` when it was incomplete.
    fn between(&mut self, series: u32, from: i64, to: i64) -> Option<Vec<FoundFact>> {
        let (facts, complete) = self.read_between(series, from, to);
        complete.then_some(facts)
    }
    /// Bytes its reader keeps between refreshes.
    #[cfg(test)]
    fn kept_bytes(&self) -> usize {
        0
    }
}

/// [`LocalFacts`] on a log reader of this process, skipping the regions the start passed over and those the latch
/// holds.
#[derive(Debug)]
pub(crate) struct OnLog<'a> {
    pub(crate) reader: &'a mut LogReader,
    pub(crate) lost: &'a Regions,
    pub(crate) latch: &'a Latch,
}

impl OnLog<'_> {
    fn lookup(
        &mut self,
        wanted: &[Wanted],
        skipped: &dyn Fn(u64, u64, u64) -> bool,
        within: Within,
    ) -> Result<Lookup, ReaderError> {
        self.latch.followed_by(self.reader);
        self.reader.lookup_within(wanted, skipped, within)
    }

    fn skip(lost: &Regions, latch: &Latch, file_id: u64, start: u64, end: u64) -> bool {
        latch.judge(|f, a, z| lost.covers(f, a, z), file_id, start, end)
    }
}

impl LocalFacts for OnLog<'_> {
    fn at(&mut self, keys: &[Key]) -> Found {
        self.at_within(keys, Within::default(), &|_| false)
    }

    fn at_above(&mut self, keys: &[Key], chunks: &Chunks) -> Found {
        let mut out = Found::default();
        for (above, upto) in chunks.tail_spans(None, TOP) {
            let within = Within {
                above,
                upto: Some(upto),
                ..Within::default()
            };
            let f = self.at_within(keys, within, &|f| chunks.below(f));
            out.unreadable.extend(f.unreadable);
            for (k, fs) in f.facts {
                out.facts.entry(k).or_default().extend(fs);
            }
        }
        for fs in out.facts.values_mut() {
            fs.sort_by_key(|f| f.position);
        }
        out
    }

    fn read_between_above(
        &mut self,
        series: u32,
        from: i64,
        to: i64,
        chunks: &Chunks,
    ) -> (Vec<FoundFact>, bool) {
        let mut facts = Vec::new();
        let mut complete = true;
        for (above, upto) in chunks.tail_spans(None, TOP) {
            let within = Within {
                above,
                upto: Some(upto),
                ..Within::default()
            };
            let (fs, c) = self.read_between_within(series, from, to, within, &|f| chunks.below(f));
            facts.extend(fs);
            complete &= c;
        }
        facts.sort_by_key(|f| f.position);
        (facts, complete)
    }

    fn read_between(&mut self, series: u32, from: i64, to: i64) -> (Vec<FoundFact>, bool) {
        self.read_between_within(series, from, to, Within::default(), &|_| false)
    }
}

impl OnLog<'_> {
    /// A lookup within `within` that also passes over any region of a segment `below` names: compacted files serve
    /// its positions (Q-10447).
    fn at_within(&mut self, keys: &[Key], within: Within, below: &dyn Fn(u64) -> bool) -> Found {
        let wanted: Vec<Wanted> = keys
            .iter()
            .map(|&(series_id, t)| Wanted {
                series_id,
                from: t,
                to: t,
            })
            .collect();
        let mut out = Found::default();
        let (lost, latch) = (self.lost, self.latch);
        let skipped = |f, a, z| below(f) || OnLog::skip(lost, latch, f, a, z);
        match self.lookup(&wanted, &skipped, within) {
            Ok(l) => {
                for (k, complete) in keys.iter().zip(&l.complete) {
                    if !complete {
                        out.unreadable.insert(*k);
                    }
                }
                for f in l.facts {
                    out.facts
                        .entry((f.row.series_id, f.row.t))
                        .or_default()
                        .push(f);
                }
                for fs in out.facts.values_mut() {
                    fs.sort_by_key(|f| f.position);
                }
            }
            Err(_) => out.unreadable.extend(keys.iter().copied()),
        }
        out
    }

    fn read_between_within(
        &mut self,
        series: u32,
        from: i64,
        to: i64,
        within: Within,
        below: &dyn Fn(u64) -> bool,
    ) -> (Vec<FoundFact>, bool) {
        let wanted = [Wanted {
            series_id: series,
            from,
            to,
        }];
        let (lost, latch) = (self.lost, self.latch);
        let skipped = |f, a, z| below(f) || OnLog::skip(lost, latch, f, a, z);
        match self.lookup(&wanted, &skipped, within) {
            Ok(l) => {
                let mut facts = l.facts;
                facts.sort_by_key(|f| f.position);
                (facts, l.complete[0])
            }
            Err(_) => (Vec::new(), false),
        }
    }
}

impl OnLog<'_> {
    /// The series' facts with `t` in `from..=to` at positions above `above`, at or below `upto` and above C(g) of
    /// `chunks`, in position order; none when a place that may hold one could not be read.
    pub(crate) fn within(
        &mut self,
        series: u32,
        (from, to): (i64, i64),
        (above, upto): (Option<LogPos>, LogPos),
        chunks: &Chunks,
    ) -> Option<Vec<FoundFact>> {
        let mut facts = Vec::new();
        for (above, upto) in chunks.tail_spans(above, upto) {
            let within = Within {
                above,
                upto: Some(upto),
                ..Within::default()
            };
            let l = self.lookup_above(series, (from, to), within, chunks)?;
            if !l.complete[0] || l.overflowed {
                return None;
            }
            facts.extend(l.facts);
        }
        facts.sort_by_key(|f| f.position);
        Some(facts)
    }

    /// Whether [`OnLog::within`] may find a fact: it keeps none, and says yes when a place could not be read.
    pub(crate) fn any(
        &mut self,
        series: u32,
        span: (i64, i64),
        (above, upto): (Option<LogPos>, LogPos),
        chunks: &Chunks,
    ) -> bool {
        chunks
            .tail_spans(above, upto)
            .into_iter()
            .any(|(above, upto)| {
                let within = Within {
                    budget: 1,
                    above,
                    upto: Some(upto),
                    expect: 0,
                };
                self.lookup_above(series, span, within, chunks)
                    .is_none_or(|l| l.overflowed || !l.complete[0] || !l.facts.is_empty())
            })
    }

    fn lookup_above(
        &mut self,
        series_id: u32,
        (from, to): (i64, i64),
        within: Within,
        chunks: &Chunks,
    ) -> Option<Lookup> {
        let wanted = [Wanted {
            series_id,
            from,
            to,
        }];
        let (lost, latch) = (self.lost, self.latch);
        let skipped = |f, a, z| chunks.below(f) || OnLog::skip(lost, latch, f, a, z);
        self.lookup(&wanted, &skipped, within).ok()
    }
}

/// [`LocalFacts`] on a log reader it owns.
#[derive(Debug)]
pub(crate) struct LogFacts {
    reader: LogReader,
    /// Invalid regions the start passed over, by segment and offset.
    lost: Regions,
    latch: Arc<Latch>,
}

impl LogFacts {
    pub(crate) fn new(reader: LogReader, lost: Regions, latch: Arc<Latch>) -> Self {
        LogFacts {
            reader,
            lost,
            latch,
        }
    }

    fn on(&mut self) -> OnLog<'_> {
        OnLog {
            reader: &mut self.reader,
            lost: &self.lost,
            latch: &self.latch,
        }
    }
}

impl LocalFacts for LogFacts {
    fn at(&mut self, keys: &[Key]) -> Found {
        self.on().at(keys)
    }

    fn at_above(&mut self, keys: &[Key], chunks: &Chunks) -> Found {
        self.on().at_above(keys, chunks)
    }

    fn read_between_above(
        &mut self,
        series: u32,
        from: i64,
        to: i64,
        chunks: &Chunks,
    ) -> (Vec<FoundFact>, bool) {
        self.on().read_between_above(series, from, to, chunks)
    }

    fn read_between(&mut self, series: u32, from: i64, to: i64) -> (Vec<FoundFact>, bool) {
        self.on().read_between(series, from, to)
    }

    #[cfg(test)]
    fn kept_bytes(&self) -> usize {
        self.reader.kept_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_read_skips_a_span_the_start_passed_over_by_the_latchs_rule() {
        let mut lost = Regions::default();
        lost.insert(3, 0, 10);
        let latch = Latch::default();
        assert!(OnLog::skip(&lost, &latch, 3, 0, 10));
        assert!(!OnLog::skip(&lost, &latch, 3, 0, 11));
        assert!(!OnLog::skip(&lost, &latch, 4, 0, 10));
    }

    #[test]
    fn a_lookup_that_fails_reports_every_key_unreadable() {
        use std::path::Path;
        use std::time::Duration;

        use kvik_log::fs::{Fs, MemFs};
        use kvik_log::reader::ReaderConfig;
        use kvik_log::store::{MARK, NewStore, StoreDir};
        use kvik_log::writer::{Log, LogWriter, SystemClock, WriterConfig};

        let fs = Arc::new(MemFs::new());
        let new = NewStore {
            store_id: [1; 16],
            created_at: 0,
            site_zone: "Etc/UTC".into(),
            tzdata: "2026a".into(),
            software: "test".into(),
        };
        let store = StoreDir::open(fs.clone(), Path::new("s"), Some(&new)).unwrap();
        let w = LogWriter::open(
            store,
            WriterConfig::default(),
            Some([2; 16]),
            Duration::ZERO,
            0,
        )
        .unwrap();
        let log = Log::start(w, Arc::new(SystemClock::default())).unwrap();
        log.shutdown().unwrap();
        let clock = Arc::new(SystemClock::default());
        let reader = LogReader::open(ReaderConfig::new(
            "s",
            fs.clone(),
            clock,
            Some([2; 16]),
            [9; 16],
        ))
        .unwrap();
        let mut facts = LogFacts::new(reader, Regions::default(), Arc::default());
        fs.remove_file(&Path::new("s").join("log").join(MARK))
            .unwrap();
        let found = facts.at(&[(1, 10), (2, 20)]);
        assert!(found.facts.is_empty());
        assert_eq!(found.unreadable.len(), 2);
        assert!(facts.between(1, 0, 10).is_none());
        assert_eq!(facts.read_between(1, 0, 10), (Vec::new(), false));
    }

    #[test]
    fn a_region_the_latch_holds_is_skipped_and_any_other_makes_the_keys_it_may_hold_unreadable() {
        use std::path::Path;
        use std::time::Duration;

        use kvik_log::content::Item;
        use kvik_log::facts::{FactFlags, FactRow, Quality, Value};
        use kvik_log::fs::MemFs;
        use kvik_log::reader::ReaderConfig;
        use kvik_log::store::{NewStore, StoreDir};
        use kvik_log::writer::{Log, LogWriter, SystemClock, WriterConfig};

        let fs = Arc::new(MemFs::new());
        let new = NewStore {
            store_id: [1; 16],
            created_at: 0,
            site_zone: "Etc/UTC".into(),
            tzdata: "2026a".into(),
            software: "test".into(),
        };
        let store = StoreDir::open(fs.clone(), Path::new("s"), Some(&new)).unwrap();
        let w = LogWriter::open(
            store,
            WriterConfig::default(),
            Some([2; 16]),
            Duration::ZERO,
            0,
        )
        .unwrap();
        let log = Log::start(w, Arc::new(SystemClock::default())).unwrap();
        for (t, text) in [(10, "KEY-ONE"), (20, "KEY-TWO"), (30, "KEY-THREE")] {
            let row = FactRow {
                series_id: 1,
                t,
                quality: Quality::Good,
                flags: FactFlags::default(),
                value: Value::Text(text.into()),
                changed_at: None,
            };
            log.submit(vec![Item::Fact(row)]).unwrap().wait().unwrap();
        }
        log.shutdown().unwrap();
        let (path, bytes) = fs
            .paths()
            .into_iter()
            .filter_map(|p| fs.read(&p).map(|b| (p, b)))
            .find(|(p, b)| {
                p.extension().is_some_and(|e| e == "open") && b.windows(7).any(|x| x == b"KEY-TWO")
            })
            .unwrap();
        let at = bytes.windows(7).position(|x| x == b"KEY-TWO").unwrap();
        fs.poke(&path, at, b"X");
        let reader = || {
            let clock = Arc::new(SystemClock::default());
            LogReader::open(ReaderConfig::new(
                "s",
                fs.clone(),
                clock,
                Some([2; 16]),
                [9; 16],
            ))
            .unwrap()
        };
        let mut scan = reader();
        let u = scan.refresh().unwrap();
        let latch = Arc::new(Latch::default());
        latch.note(&super::super::loss::Finder::default().apply(&u.events, u.state.durable));
        assert_eq!(latch.found().len(), 1);
        let keys = [(1, 10), (1, 20)];

        let found = LogFacts::new(reader(), Regions::default(), latch).at(&keys);
        assert!(found.unreadable.is_empty(), "{found:?}");
        assert_eq!(found.facts.get(&(1, 10)).map(Vec::len), Some(1));
        assert!(!found.facts.contains_key(&(1, 20)));

        let found = LogFacts::new(reader(), Regions::default(), Arc::default()).at(&keys);
        assert!(found.unreadable.contains(&(1, 20)), "{found:?}");
    }
}
