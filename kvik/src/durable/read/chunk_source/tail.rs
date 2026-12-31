//! Reads of the log tail above C(g) in a store that keeps the segments below it (Q-13723, Q-13724).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kvik_chunk::file::Level;
use kvik_log::fs::{DirEntry, Fs, FsFile, OpenMode, Space};
use kvik_log::reader::{Wanted, Within};
use kvik_log::store::LOG_DIR;
use proptest::prelude::*;
use proptest::test_runner::TestRunner;

use super::super::cache::Sizes;
use super::super::chunk_rig::{ChunkRig, T0};
use super::split::{agree, read, readers, segments};
use crate::durable::buckets;
use crate::durable::index::Stored;
use crate::durable::reader::DurableReader;
use crate::durable::reader::facts::{at, facts, facts_of};
use crate::env::MemFs;
use crate::error::QueryError;
use crate::read::{Resolution, View as ReadView};
use crate::time::{TimeRange, Timestamp};
use crate::types::{Fact, Position};

const H: i64 = 3_600_000_000_000;
const MS: i64 = 1_000_000;

fn all() -> TimeRange {
    TimeRange::new(Timestamp(i64::MIN), Timestamp(i64::MAX))
}

/// A new reader of the rig's store as `fs` holds it.
fn reader_on(rig: &ChunkRig, fs: Arc<dyn Fs>) -> Arc<DurableReader> {
    let mut env = rig.config.env.clone();
    env.fs = fs;
    let long = Duration::from_secs(3_600);
    Arc::new(DurableReader::open(rig.path(), &env, long, long).unwrap())
}

/// Counts the opens of each path, found or not, and the listings of the log that ask for every file's length.
#[derive(Clone, Debug)]
pub(crate) struct Opens {
    inner: MemFs,
    pub(crate) opened: Arc<Mutex<BTreeMap<PathBuf, u64>>>,
    lengths: Arc<AtomicU64>,
}

impl Opens {
    pub(crate) fn new(inner: MemFs) -> Self {
        Opens {
            inner,
            opened: Arc::default(),
            lengths: Arc::default(),
        }
    }

    /// The opens under `dir` since the last call: how many, and of how many paths.
    fn take(&self, dir: &Path) -> (u64, usize) {
        let opened = std::mem::take(&mut *self.opened.lock().unwrap());
        let under: Vec<u64> = opened
            .into_iter()
            .filter(|(p, _)| p.starts_with(dir))
            .map(|(_, n)| n)
            .collect();
        (under.iter().sum(), under.len())
    }
}

impl Fs for Opens {
    fn open(&self, path: &Path, mode: OpenMode) -> std::io::Result<Box<dyn FsFile>> {
        let mut o = self.opened.lock().unwrap();
        *o.entry(path.to_path_buf()).or_default() += 1;
        self.inner.open(path, mode)
    }
    fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        self.inner.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> std::io::Result<Vec<DirEntry>> {
        let of_log = path.ends_with(LOG_DIR);
        self.lengths.fetch_add(u64::from(of_log), Ordering::Relaxed);
        self.inner.read_dir(path)
    }
    fn read_names(&self, path: &Path) -> std::io::Result<Vec<String>> {
        self.inner.read_names(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        self.inner.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> std::io::Result<()> {
        self.inner.remove_file(path)
    }
    fn sync_dir(&self, path: &Path) -> std::io::Result<()> {
        self.inner.sync_dir(path)
    }
    fn space(&self, path: &Path) -> std::io::Result<Space> {
        self.inner.space(path)
    }
}

/// `kept` segments below C(g), and one sealed and one unsealed above it, each with every series, as is the last
/// below it; no tree, as its reads depend on how far it is behind.
fn kept_below(name: &str, kept: usize) -> ChunkRig {
    let mut rig = ChunkRig::with_tree(name, 4, false);
    let row = |k: usize| [(k % 4, k as i64 * MS, 1.0)];
    let every = |k: usize| [0, 1, 2, 3].map(|s| (s, k as i64 * MS, 1.0));
    rig.emit(&row(0));
    for k in 1..=kept {
        if k + 1 < kept {
            rig.seal_then(&row(k));
        } else {
            rig.seal_then(&every(k));
        }
        // A description names a bounded number of inputs.
        if k % 100 == 0 || k == kept {
            assert!(rig.compact() > 0);
        }
    }
    rig.seal_then(&every(kept + 1));
    // A seal by the clock takes the batch that follows it or not: the segment in use holds one either way.
    rig.emit(&every(kept + 2));
    rig
}

/// The segment opens, and the paths opened, of the first read of a new reader, for each shape.
fn first_reads(rig: &ChunkRig) -> Vec<(&'static str, u64, usize)> {
    type Shape = (&'static str, fn(&Arc<DurableReader>, &ChunkRig) -> usize);
    let shapes: [Shape; 3] = [
        ("raw", |r, rig| {
            let f = facts(r.clone(), rig.ids[0], all(), ReadView::Current).unwrap();
            f.map(Result::unwrap).count()
        }),
        ("buckets", |r, rig| {
            let range = TimeRange::new(Timestamp(T0), Timestamp(T0 + H));
            let step = Resolution::Step(Duration::from_secs(900));
            let chart = buckets(r, rig.ids[0], range, step).unwrap();
            format!("{chart:?}").len()
        }),
        ("many series", |r, rig| {
            let f = facts_of(r.clone(), &rig.ids, all(), ReadView::Current).unwrap();
            f.map(Result::unwrap).count()
        }),
    ];
    let log = rig.path().join(LOG_DIR);
    shapes
        .into_iter()
        .map(|(name, shape)| {
            let fs = Opens::new(rig.fs.clone());
            let r = reader_on(rig, Arc::new(fs.clone()));
            r.snapshot().unwrap();
            fs.take(&log);
            fs.lengths.store(0, Ordering::Relaxed);
            assert!(shape(&r, rig) > 0);
            let (opens, paths) = fs.take(&log);
            assert_eq!(fs.lengths.load(Ordering::Relaxed), 0, "{name}");
            (name, opens, paths)
        })
        .collect()
}

fn opens_do_not_grow(few: usize, many: usize) {
    let (small, large) = (kept_below("opens-few", few), kept_below("opens-many", many));
    assert_eq!(segments(&large).len() - segments(&small).len(), many - few);
    let (a, b) = (first_reads(&small), first_reads(&large));
    println!("{few}: {a:?}\n{many}: {b:?}");
    assert_eq!(a, b);
    assert!(a.iter().all(|&(_, opens, _)| opens > 0), "{a:?}");
}

#[test]
fn the_first_read_of_each_shape_opens_as_many_segments_at_200_kept_below_the_compacted_prefix_as_at_2_000()
 {
    opens_do_not_grow(200, 2_000);
}

#[test]
#[ignore = "25 minutes of sealing, run by hand"]
fn the_first_read_of_each_shape_opens_as_many_segments_at_1_000_kept_below_the_compacted_prefix_as_at_10_000()
 {
    opens_do_not_grow(1_000, 10_000);
}

/// After a read of the whole store, `at` as of ever older positions below C(g), each with an empty first span, so that it
/// asks what lies before: the segment opens of each.
fn opens_as_of_older_positions(rig: &ChunkRig) -> Vec<u64> {
    let fs = Opens::new(rig.fs.clone());
    let r = reader_on(rig, Arc::new(fs.clone()));
    let read = || facts(r.clone(), rig.ids[0], all(), ReadView::Current).unwrap();
    assert!(read().map(Result::unwrap).count() > 0);
    let v = r.snapshot().unwrap();
    let (&generation, &through) = v.chunks().through().iter().next().unwrap();
    let log = rig.path().join(LOG_DIR);
    fs.take(&log);
    let mut opens = Vec::new();
    for part in [4, 3, 2, 1] {
        let sequence = through * part / 5;
        let view = ReadView::AsOf(Position {
            generation,
            sequence,
        });
        let asked = r.lookups();
        let got = at(&r, rig.ids[0], Timestamp(T0 + 10 * H), view).unwrap();
        assert!(got.unwrap().position.sequence <= sequence);
        assert!(r.lookups() > asked, "it asks the log");
        opens.push(fs.take(&log).0);
    }
    assert_eq!(read().map(Result::unwrap).count(), read().count());
    opens
}

#[test]
fn at_as_of_older_and_older_positions_below_the_compacted_prefix_opens_as_many_segments_at_40_as_at_200()
 {
    let of = |name, kept| opens_as_of_older_positions(&kept_below(name, kept));
    let (few, many) = (of("as-of-few", 40), of("as-of-many", 200));
    assert_eq!(few, many);
    assert!(few.iter().all(|&n| n == few[0] && n <= 10), "{few:?}");
}

/// Whether the batch is sealed behind, whether a run compacts what is sealed and a merge follows it, and the rows.
type Step = (bool, bool, bool, Vec<(usize, i64, i8)>);

fn steps() -> impl Strategy<Value = Vec<Step>> {
    let rows = prop::collection::vec((0usize..3, 0i64..40, any::<i8>()), 1..4);
    let step = (
        any::<bool>(),
        prop::bool::weighted(0.7),
        any::<bool>(),
        rows,
    );
    prop::collection::vec(step, 1..5)
}

/// C(g) moves from step to step under a live tail, sealed and unsealed, that revises what lies below it: a reader kept
/// throughout and a new one each time answer as the log alone.
#[test]
fn reads_while_the_compacted_prefix_moves_equal_the_log_alone() {
    let cases = std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|c| c.parse().ok())
        .unwrap_or(32u32)
        .min(1024);
    let mut runner = TestRunner::new(ProptestConfig {
        cases,
        max_shrink_iters: 64,
        ..ProptestConfig::default()
    });
    let n = AtomicU64::new(0);
    runner
        .run(&steps(), |steps| {
            let k = n.fetch_add(1, Ordering::Relaxed);
            let mut rig = ChunkRig::new(&format!("tail-moves-{k}"), 3);
            rig.emit(&[(0, 0, 0.5)]);
            let (kept, _) = readers(&rig);
            let mut times = Vec::new();
            for (n, (seal, compact, merge, rows)) in steps.iter().enumerate() {
                let rows: Vec<_> = rows
                    .iter()
                    .map(|&(s, t, v)| (s, t * H / 8, f64::from(v)))
                    .collect();
                if *seal {
                    rig.seal_then(&rows);
                } else {
                    rig.emit(&rows);
                }
                times.push(rig.clock.wall().0);
                if *compact {
                    rig.compact();
                    if *merge {
                        rig.merge(Level::Hour);
                    }
                }
                // A value of its own, so that the batch is written and the segment before it seals.
                let t = (n as i64 * 7 % 40) * H / 8;
                rig.seal_then(&[(n % 3, t, 1_000.5 + n as f64)]);
                times.push(rig.clock.wall().0);
                kept.refresh().unwrap();
                let (new, oracle) = readers(&rig);
                agree(&rig, &times, &kept, &oracle)?;
                agree(&rig, &times, &new, &oracle)?;
            }
            Ok(())
        })
        .unwrap();
}

/// Four segments below C(g), then two sealed ones and an unsealed one, every one with both series; the sealed ones.
fn four_below_two_above(name: &str) -> (ChunkRig, Vec<PathBuf>) {
    let mut rig = ChunkRig::with_tree(name, 2, false);
    let rows = |k: i64| [(0, k * H / 8, k as f64), (1, k * H / 8 + 1, -k as f64)];
    rig.emit(&rows(0));
    for k in 1..=4 {
        rig.seal_then(&rows(k));
    }
    assert!(rig.compact() > 0);
    rig.seal_then(&rows(5));
    rig.seal_then(&rows(6));
    let mut s = segments(&rig);
    s.retain(|p| p.extension().is_some_and(|e| e == "kvl"));
    assert_eq!(s.len(), 6, "{s:?}");
    (rig, s)
}

/// Each shape of read over the whole store, and one that asks for nothing above C(g).
fn answers(r: &Arc<DurableReader>, rig: &ChunkRig) -> Vec<(&'static str, Result<String, String>)> {
    let said = |r: Result<String, QueryError>| {
        r.map_err(|e| {
            let gone = matches!(e, QueryError::NotAvailable { .. });
            assert!(gone, "{e:?}");
            "not available".to_owned()
        })
    };
    let facts = |ids: &[_], view| {
        let got =
            facts_of(r.clone(), ids, all(), view).and_then(|s| s.collect::<Result<Vec<Fact>, _>>());
        said(got.map(|f| format!("{f:?}")))
    };
    let range = TimeRange::new(Timestamp(T0), Timestamp(T0 + H));
    let step = Resolution::Step(Duration::from_secs(900));
    let v = r.snapshot().unwrap();
    let wanted = [Wanted {
        series_id: rig.ids[0].0,
        from: i64::MIN,
        to: i64::MAX,
    }];
    let within = Within {
        budget: u64::MAX / 4,
        ..Within::default()
    };
    vec![
        ("raw", facts(&rig.ids[..1], ReadView::Current)),
        ("history", facts(&rig.ids[..1], ReadView::History)),
        ("many series", facts(&rig.ids, ReadView::Current)),
        (
            "buckets",
            said(buckets(r, rig.ids[0], range, step).map(|c| format!("{c:?}"))),
        ),
        (
            "lookup",
            said(
                r.lookup_within(&v, &wanted, within)
                    .map(|l| format!("{:?}", l.0)),
            ),
        ),
    ]
}

#[test]
fn a_segment_missing_below_the_compacted_prefix_changes_no_answer_and_one_across_or_above_it_is_not_available()
 {
    let (rig, s) = four_below_two_above("tail-missing");
    let (_, oracle) = readers(&rig);
    let whole = answers(&oracle, &rig);
    assert!(whole.iter().all(|(_, a)| a.is_ok()), "{whole:?}");
    let reader = |fs: &MemFs| reader_on(&rig, Arc::new(fs.clone()));
    let through = readers(&rig)
        .0
        .snapshot()
        .unwrap()
        .chunks()
        .through()
        .clone();
    let (&generation, &sequence) = through.iter().next().unwrap();
    let below = ReadView::AsOf(Position {
        generation,
        sequence,
    });
    let held = read(&oracle, &rig, all(), below);
    let upto_prefix = |r: &Arc<DurableReader>| {
        let wanted = [Wanted {
            series_id: rig.ids[0].0,
            from: i64::MIN,
            to: i64::MAX,
        }];
        let within = Within {
            budget: u64::MAX / 4,
            upto: Some(kvik_log::writer::Position {
                generation,
                sequence,
            }),
            ..Within::default()
        };
        let v = r.snapshot().unwrap();
        r.lookup_within(&v, &wanted, within).unwrap().0.unwrap()
    };
    let looked = upto_prefix(&oracle);
    assert!(!looked.is_empty());
    // The fourth is the last below C(g).
    for (gone, lost) in [
        (&s[1..2], false),
        (&s[1..4], false),
        (&s[3..5], true),
        (&s[4..5], true),
    ] {
        let fs = rig.fs.snapshot();
        let (open, taken) = (reader(&fs), reader(&fs));
        assert_eq!(answers(&open, &rig), whole);
        taken.snapshot().unwrap();
        for p in gone {
            fs.remove_file(p).unwrap();
        }
        let new = reader(&fs);
        // What a new reader folds into its latest values is gone too, so it may have no view to read under.
        let viewless = matches!(new.snapshot(), Err(QueryError::NotAvailable { .. }));
        assert!(lost || !viewless, "without {gone:?}");
        for (which, r) in [("open", &open), ("with a view", &taken), ("new", &new)] {
            if which == "new" && viewless {
                continue;
            }
            // What the compacted files hold is there whatever the log lost.
            assert_eq!(
                read(r, &rig, all(), below),
                held,
                "{which} without {gone:?}"
            );
            assert_eq!(upto_prefix(r), looked, "{which} without {gone:?}");
            for ((shape, got), (_, want)) in answers(r, &rig).into_iter().zip(&whole) {
                if lost {
                    assert!(got.is_err(), "{which} {shape} without {gone:?}: {got:?}");
                } else {
                    assert_eq!(&got, want, "{which} {shape} without {gone:?}");
                }
            }
        }
    }
}

/// Memory for passes of about `facts` rows.
fn passes_of(facts: u64) -> Sizes {
    let rows = facts * std::mem::size_of::<Stored>() as u64 * 4 / 3;
    Sizes {
        cap: rows * 4,
        block: 0,
        min_rows: 1,
        lookups: 0,
    }
}

/// The older view asks above a lower C(g) than the newer one, whose read has made the reader's list of segments: that
/// list is made again from lower down, which no pass of the newer read takes for a segment gone.
#[test]
fn a_read_under_a_view_from_before_a_later_compaction_is_answered_beside_one_under_the_new_view() {
    let mut rig = ChunkRig::with_tree("tail-two-views", 1, false);
    let mut k = 0;
    let mut rows = || {
        k += 8;
        (k - 8..k)
            .map(|k| (0, k * H / 64, k as f64))
            .collect::<Vec<_>>()
    };
    rig.emit(&rows());
    rig.seal_then(&rows());
    assert!(rig.compact() > 0);
    // Sealed before the older view is taken: a seal moves the clock by an hour, past a lease.
    rig.seal_then(&rows());
    rig.seal_then(&rows());
    let long = Duration::from_secs(3_600);
    let r = DurableReader::open(rig.path(), &rig.config.env, long, long);
    let r = Arc::new(r.unwrap().with_memory(passes_of(4)));
    let id = rig.ids[0];
    let history = |r: &Arc<DurableReader>| {
        let f = facts(r.clone(), id, all(), ReadView::History).unwrap();
        f.map(Result::unwrap).collect::<Vec<Fact>>()
    };
    let older = facts(r.clone(), id, all(), ReadView::History).unwrap();
    let through = r.snapshot().unwrap().chunks().through().clone();
    let want_older = history(&readers(&rig).1);

    assert!(rig.compact() > 0);
    rig.emit(&rows());
    r.refresh().unwrap();
    assert_ne!(r.snapshot().unwrap().chunks().through(), &through);
    let want = history(&readers(&rig).1);
    assert_eq!((want_older.len(), want.len()), (32, 40));

    let mut newer = facts(r.clone(), id, all(), ReadView::History).unwrap();
    let mut got = vec![newer.next().unwrap().unwrap()];
    let asked = r.lookups();
    assert!(asked > 0, "the first pass asks the log");
    assert_eq!(older.collect::<Result<Vec<_>, _>>().unwrap(), want_older);
    let between = r.lookups();
    assert!(between > asked);
    got.extend(newer.map(Result::unwrap));
    assert!(r.lookups() > between, "the read goes on in further passes");
    assert_eq!(got, want);
}

/// The estimate of a list of segments that begins above the compacted facts does not count them (Q-13725); the rows do.
#[test]
fn max_scan_still_refuses_a_read_of_compacted_facts_above_it() {
    let mut rig = ChunkRig::with_tree("tail-max-scan", 1, false);
    rig.emit(&(0..40).map(|k| (0, k * MS, 1.0)).collect::<Vec<_>>());
    rig.seal_then(&[(0, H, 2.0)]);
    assert!(rig.compact() > 0);
    rig.seal_then(&[(0, 2 * H, 3.0)]);
    let long = Duration::from_secs(3_600);
    let reader = |max| {
        let r = DurableReader::open(rig.path(), &rig.config.env, long, long).unwrap();
        Arc::new(r.with_limits(Some(max), true))
    };
    let count = |r: &Arc<DurableReader>| {
        let f = facts(r.clone(), rig.ids[0], all(), ReadView::Current)?;
        Ok::<_, QueryError>(f.collect::<Result<Vec<_>, _>>()?.len())
    };
    let r = reader(20);
    // The second time the reader has met the segments, and has an estimate.
    for _ in 0..2 {
        let got = count(&r);
        assert!(matches!(got, Err(QueryError::TooLarge { .. })), "{got:?}");
    }
    let wide = reader(42);
    for _ in 0..2 {
        assert_eq!(count(&wide).unwrap(), 42);
    }
}
