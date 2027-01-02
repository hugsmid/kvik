//! Readers beside the store: of its process and of another, and the compare of one with the writer.

use super::seen::{SeenLoss, meets_any, seen_loss};
use super::*;

/// What the new readers of a case met.
#[derive(Clone, Debug, Default)]
pub(super) struct Met {
    /// Reads of a reader that continued a directory, beside a loss and another file damaged.
    pub(super) beside: Cell<usize>,
    /// Refusals.
    pub(super) refused: Cell<usize>,
    /// Series whose newest fact was in a lost file.
    pub(super) older: Cell<usize>,
}

impl Pair {
    /// A new reader of the store's process, which shares its marks, reads the log as a query for facts does. Returns
    /// whether it was not refused for a damaged file (Q-13114).
    pub(super) fn read_beside(&self) -> bool {
        let read = |r: DurableReader| {
            r.with(|_, _| Ok(())).map_err(|e| e.to_string())?;
            r.losses().map(|_| ()).map_err(|e| e.to_string())
        };
        self.unless_refused(|| self.beside().and_then(read))
            .is_some()
    }

    /// [`settled`], or `None` for the refusal of Q-13114. The store's threads write and void its series directories
    /// meanwhile, so a reader may be refused where one just now was not.
    fn unless_refused<T>(&self, f: impl Fn() -> Result<T, String>) -> Option<T> {
        settled(|| match f() {
            Err(e) if self.excused(&e) => Ok(None),
            r => r.map(Some),
        })
    }

    pub(super) fn beside(&self) -> Result<DurableReader, String> {
        let hour = Duration::from_secs(3_600);
        let (clocks, latch) = (self.w.clocks.clone(), self.w.latch.clone());
        let env = &self.config.env;
        DurableReader::open_with(Path::new(DIR), env, (hour, hour), clocks, latch, None)
            .map(|r| r.with_repair(self.config.repair))
            .map_err(|e| e.to_string())
    }

    /// A reader opened now, with the writer's `repair` keys, gives each loss the writer's state and asks for the same,
    /// and no live value of a lost file.
    pub(super) fn compare_reader(&self) {
        // It would find the damage nothing in the store's process has, and need not meet what that has only found.
        let found = |l: &LossReport| !l.recorded && !self.runs_on(l);
        let found = !self.hurt.is_empty() && self.w.losses().iter().any(found);
        if found || !self.unfound.is_empty() {
            return;
        }
        let Some(r) = self.new_reader() else {
            self.met.refused.set(self.met.refused.get() + 1);
            return;
        };
        let (mut losses, attention) = (settled(|| r.losses()), r.attention());
        // The history of a sealed base names no fact's time.
        if self.base != Base::Sealed {
            self.compare_live(&r);
        }
        let now = self.clock.wall();
        // Only the writer knows a `repair_done` it wrote no record for (Q-243).
        for l in losses
            .iter_mut()
            .filter(|l| self.w.driver.noted(l.identity) && !self.asks_the_bucket(l))
        {
            let waits = matches!(l.state, Some(LossState::AwaitingResend { until }) if now < until);
            if waits {
                l.state = Some(LossState::AwaitingOperator);
            }
        }
        let states = |ls: &[LossReport]| {
            let mut v: Vec<SeenLoss> = ls.iter().map(|l| seen_loss(l, &self.twin)).collect();
            v.sort_by(SeenLoss::order);
            v
        };
        let mut writers = self.w.losses();
        // Nor what the bucket said in the writer's run (Q-12877): the reader's state is the recorded one.
        // Marked over the whole loss, as both do: one served in its lower part is reported by the rest of its range.
        let mut asked = BTreeSet::new();
        let (mut whole, ..) = self.w.reports.held_reports();
        lock(&self.w.acks).mark(&mut whole, &self.config.repair, now.0);
        for l in writers.iter_mut().filter(|l| self.asks_the_bucket(l)) {
            asked.insert(self.twin.of(l.identity));
            let recorded = whole.iter().find(|w| w.identity == l.identity).unwrap();
            (l.state, l.acknowledged) = (recorded.state, recorded.acknowledged);
        }
        // Either may have met what the other has not.
        let hidden = [self.hidden(&losses), self.hidden(&writers)].concat();
        for shown in [&mut losses, &mut writers] {
            shown.retain(|l| !meets_any(&hidden, (l.first, l.last)));
        }
        let mut writers = states(&writers);
        let twins = self.twin.model.losses();
        let mut losses = states(&losses);
        // Each finds a listed file damaged by its own reads (Q-13129).
        let restated = |l: &&mut SeenLoss| {
            asked.contains(&l.identity)
                || l.recorded && !self.twin.model.disk.quarantined.is_empty()
        };
        for l in writers.iter_mut().chain(&mut losses).filter(restated) {
            let Some(twin) = twins.iter().find(|t| t.identity == l.identity) else {
                continue;
            };
            let listed = self.twin.first_listed(twin, l.state);
            assert!(l.range.0 == listed || l.range.0 == twin.first, "{l:?}");
            l.range.0 = listed;
        }
        assert_eq!(losses, writers, "a reader's losses");
        // A fault is the writer's own.
        let mut asks = self.w.attention();
        asks.retain(|a| !matches!(a, Alert::Fault(_)));
        assert_eq!(attention, asks, "a reader's attention");
    }

    /// Whether the state of `l` rests on a file still lost under it that the bucket had a copy of.
    fn asks_the_bucket(&self, l: &LossReport) -> bool {
        // The model holds every end of a recorded loss, and not of a find.
        if !l.recorded || l.acknowledged {
            return false;
        }
        let bucket = &self.twin.model.disk.bucket;
        let lost = self.twin.model.disk.lost_files();
        let ids: Vec<P> = std::iter::once(&l.identity)
            .chain(&l.absorbed)
            .map(|p| self.twin.of(*p))
            .collect();
        let under =
            |(f, id, _): &(FileId, P, u64)| ids.contains(id) && bucket.objects.contains_key(f);
        lost.iter().any(under)
    }

    /// A new reader that continues a series directory, waited for while the run can write one: a loss makes it due at
    /// once (Q-13718). In a run that can write none, one that reads the kept log; `None` where that, or a reader that met
    /// damage of the log below its directory, is refused for a damaged file not recorded lost (Q-13114).
    fn new_reader(&self) -> Option<Arc<DurableReader>> {
        if self.base == Base::Sealed {
            // Damage of the log may end the directories of the run, and nothing of it is released.
            let read = |r: DurableReader| r.losses().map(|_| r).map_err(|e| e.to_string());
            return self
                .unless_refused(|| self.reader().and_then(read))
                .map(Arc::new);
        }
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut failed = 0;
        loop {
            let ended = self.by_hand || self.w.made.fold.broken();
            let first = self
                .reader()
                .and_then(|r| r.losses().map(|_| r).map_err(|e| e.to_string()));
            let why = match first {
                Ok(r) if ended || r.seeded() => return Some(Arc::new(r)),
                Ok(_) => "it reads the kept log".to_string(),
                Err(e) if self.excused(&e) => {
                    if ended || (!self.gone.is_empty() && self.all_counted()) {
                        return None;
                    }
                    e
                }
                Err(e) => {
                    // A lease or a cut that expired in a jump of days, as in `settled`.
                    failed += 1;
                    assert!(failed < 3, "{e}");
                    e
                }
            };
            assert!(Instant::now() < deadline, "no directory serves it: {why}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Whether the newest series directory counts every loss recorded. A reader that takes it and starts in a segment
    /// with a damaged batch below its position reads the compacted files' definitions all the same (Q-13289).
    fn all_counted(&self) -> bool {
        use kvik_log::directory::{Family, generations, series::SeriesDirectory};
        let manifest = Path::new(DIR).join(kvik_log::store::MANIFEST);
        let manifest = self.fs.read(&manifest).unwrap();
        let m = kvik_log::manifest::read_manifest(&manifest, &self.w.store_id).unwrap();
        let lost = kvik_log::writer::lost_entries(m.lost_ranges());
        let newest = generations(&self.fs, Path::new(DIR), Family::Series);
        let bytes = newest.first().and_then(|(_, p)| self.fs.read(p));
        bytes.is_some_and(|b| {
            SeriesDirectory::decode(&b, &self.w.store_id)
                .is_ok_and(|(_, d)| kvik_log::writer::lost_below(&lost, d.through) <= d.lost)
        })
    }

    /// Whether a new reader's first read is refused for a damaged file not recorded lost, whatever the run writes.
    pub(super) fn refused(&self) -> bool {
        self.new_reader().is_none()
    }

    /// Every fact of the history and the tail that is not lost, and the `t` of those that are, by series.
    fn facts_left(&self, series: SeriesId) -> (Vec<i64>, BTreeSet<i64>) {
        let lost = self.twin.model.disk.lost_files();
        let lost = |role: usize| lost.iter().any(|(g, ..)| *g == self.twin.files[role].twin);
        let past = Built::get().facts.iter().filter(|p| p.series == series);
        let mut all: Vec<(i64, bool)> = past.map(|p| (p.t, p.role.is_some_and(lost))).collect();
        if series == Built::get().note {
            let notes = self.notes.iter().enumerate();
            all.extend(notes.map(|(k, (_, _, t))| (*t, self.gone.contains(&k))));
        }
        let (gone, left): (Vec<_>, Vec<_>) = all.into_iter().partition(|(_, gone)| *gone);
        let times = |v: Vec<(i64, bool)>| v.into_iter().map(|(t, _)| t);
        (times(left).collect(), times(gone).collect())
    }

    /// `live` and the latest `t` of each series in `r` against the facts left; no two facts of a series share a `t`.
    fn compare_live(&self, r: &Arc<DurableReader>) {
        let now = self.clock.wall().0;
        let built = Built::get();
        // A run that ended its directories, or a start over the kept log alone, may give an older value or none
        // (Q-13299).
        let broken = r.with_latest(|v| Ok(v.latest().broken())).unwrap();
        assert!(!broken || !self.gone.is_empty() || self.by_hand);
        let whole = self.whole && r.seeded() && !broken;
        let named = |e: &str| {
            self.damaged.iter().any(|&role| {
                let f = self.file(role);
                names(e, &final_path(Path::new(DIR), f.generation, f.file_id))
            })
        };
        if r.seeded() && !self.damaged.is_empty() && self.w.losses().iter().any(|l| l.recorded) {
            self.met.beside.set(self.met.beside.get() + 1);
        }
        for series in [built.power, built.note, built.spare] {
            let (left, gone) = self.facts_left(series);
            let newest = left.iter().copied().filter(|t| *t <= now).max();
            if gone.iter().any(|t| Some(*t) > newest) {
                self.met.older.set(self.met.older.get() + 1);
            }
            let mut tries = 0;
            let got = loop {
                match r.with_latest(|v| latest::live(r, v, series, now)) {
                    Err(QueryError::CutExpired) if tries < 3 => tries += 1,
                    got => break got,
                }
            };
            let got = match got {
                Ok(Live::Value(v)) => Some(v.fact.t.0),
                Ok(Live::None) => None,
                Err(e) if named(&e.to_string()) => continue,
                // Met damage in the kept log, which holds no definition of a released prefix (Q-13289).
                Err(QueryError::UnknownSeries) if broken => continue,
                got => panic!("{series:?}: {got:?}"),
            };
            assert!(got.is_none_or(|t| !gone.contains(&t)), "a lost value");
            if whole {
                assert_eq!(got, newest, "live of {series:?}");
            } else {
                assert!(got <= newest, "live of {series:?}: {got:?}, {newest:?}");
            }
            let latest = r
                .with_latest(|v| v.latest().series(&series.into()))
                .unwrap()
                .latest_t
                .map(|t| t.0);
            let of_left = left.iter().copied().max();
            if whole && !self.bounded {
                assert_eq!(latest, of_left, "the latest t of {series:?}");
            } else if whole {
                assert!(latest >= of_left, "{series:?}: {latest:?}, {of_left:?}");
            }
        }
    }

    /// Whether refusal `e` is the one of Q-13114: only once a loss is recorded or a segment damaged, and naming a
    /// damaged file.
    pub(super) fn excused(&self, e: &str) -> bool {
        let lost = !self.recorded_lost().is_empty() || !self.hurt.is_empty();
        lost && e.contains("could not be read over a released prefix")
            && self.damaged.iter().any(|&role| {
                let f = self.file(role);
                names(e, &final_path(Path::new(DIR), f.generation, f.file_id))
            })
    }

    pub(super) fn reader(&self) -> Result<DurableReader, String> {
        let hour = Duration::from_secs(3_600);
        DurableReader::open(Path::new(DIR), &self.config.env, hour, hour)
            .map(|r| r.with_repair(self.config.repair))
            .map_err(|e| e.to_string())
    }
}

/// Whether the text `e` of an error names `path`: errors give it quoted, with the separators of Windows escaped.
fn names(e: &str, path: &Path) -> bool {
    e.contains(&format!("{path:?}"))
}

#[test]
fn an_error_names_its_file_with_the_separators_of_windows_too() {
    for path in ["a/b/data/c.kvc", r"a/b\data\c.kvc"] {
        let e = QueryError::Corrupt { file: path.into() };
        assert!(names(&e.to_string(), Path::new(path)), "{path}");
    }
}

/// `f` until it answers: a lease or a cut that expired in a jump of days is taken again at the next read.
pub(super) fn settled<T, E: std::fmt::Display>(mut f: impl FnMut() -> Result<T, E>) -> T {
    let mut last = String::new();
    for _ in 0..3 {
        match f() {
            Ok(t) => return t,
            Err(e) => last = e.to_string(),
        }
    }
    panic!("{last}")
}
