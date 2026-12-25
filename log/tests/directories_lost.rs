//! The series directory after a loss recorded while the store runs (`format.md` A.18 Cadence, Voided series
//! directories; Q-13718): what it counts, when it is written and what it never brings back.

mod dirs_rig;

use std::ops::RangeInclusive;

use dirs_rig::*;
use kvik_log::fs::FaultOp;
use kvik_log::mark::ResetStamp;
use kvik_log::writer::{lost_below, lost_entries};

/// A file lost: positions, and the series it held at them.
#[derive(Clone, Debug)]
struct Lost {
    at: RangeInclusive<u64>,
    series: RangeInclusive<u32>,
}

impl Lost {
    fn holds(&self, series: u32, sequence: u64) -> bool {
        self.at.contains(&sequence) && self.series.contains(&series)
    }
}

/// The entries judged without the losses it was told of, as of `through`.
#[derive(Debug)]
struct Judge {
    batches: Batches,
    through: u64,
    without: Mutex<Vec<Lost>>,
    /// Gives the losses judged with the entries.
    says: AtomicBool,
    judged: AtomicBool,
    reread: AtomicBool,
    /// Gives no entries.
    held: AtomicBool,
}

impl Judge {
    fn judge(&self, l: Lost) {
        self.without.lock().unwrap().push(l);
        self.judged.store(true, Ordering::SeqCst);
    }
}

impl SealHook for Judge {
    fn series(&self, limit: Position, written_at: i64) -> Option<SeriesEntries> {
        if self.held.load(Ordering::SeqCst) {
            return None;
        }
        let without = self.without.lock().unwrap();
        let mut kept = self.batches.clone();
        for (_, _, c) in &mut kept {
            let mut sequence = c.first_sequence;
            for i in &mut c.items {
                let at = sequence;
                sequence += i.sequences();
                if let Item::Fact(f) = i
                    && without.iter().any(|l| l.holds(f.series_id, at))
                {
                    f.quality = Quality::Bad;
                }
            }
        }
        let (through, entries) = fold(&kept, self.through.min(limit.sequence), written_at);
        let m: Vec<_> = without.iter().map(|l| entry(&l.at)).collect();
        Some(SeriesEntries {
            through,
            judged_at: written_at,
            entries,
            lost: self.says.load(Ordering::SeqCst).then_some(m),
        })
    }
    fn series_judged(&self) -> bool {
        self.judged.swap(false, Ordering::SeqCst)
    }
    fn reread(&self) -> bool {
        self.reread.swap(false, Ordering::SeqCst)
    }
}

fn entry(at: &RangeInclusive<u64>) -> logdir::LostEntry {
    let p = |sequence| Position {
        generation: 0,
        sequence,
    };
    logdir::LostEntry {
        first: p(*at.start()),
        last: p(*at.end()),
        file_id: 77,
        cause: 1,
    }
}

fn record(fs: &MemFs, l: &Lost) {
    record_loss(fs, 77, (*l.at.start(), *l.at.end()), 0, 1);
}

struct World {
    fs: MemFs,
    start: DirectoryStart,
    synced: Position,
    now: Duration,
    wall: i64,
    hook: Arc<Judge>,
    through: u64,
}

impl World {
    /// A store with a series directory, stopped.
    fn new() -> Self {
        let mut r = Rig::new(cfg());
        ingest(&mut r, 400, 0);
        r.settle();
        let through = r.series().unwrap().1.through.sequence;
        let w = r.w.as_ref().unwrap();
        World {
            fs: r.fs.snapshot(),
            start: w.directory_start(),
            synced: w.stats().mark_synced,
            now: r.clock.monotonic(),
            wall: r.clock.wall(),
            hook: Arc::new(Judge {
                batches: batches(&r.fs),
                through,
                without: Mutex::default(),
                says: AtomicBool::new(true),
                judged: AtomicBool::default(),
                reread: AtomicBool::default(),
                held: AtomicBool::default(),
            }),
            through,
        }
    }

    fn directories(&self) -> Directories {
        let opts = DirectoryOptions {
            hook: Some(self.hook.clone()),
            status_interval: None,
        };
        let fs = Arc::new(self.fs.clone());
        Directories::new(fs, &dir(), STORE_ID, self.start.clone(), opts)
    }

    fn run(&self, d: &mut Directories) {
        d.run(self.synced, self.now, self.wall);
        while !d.started() {
            d.run(self.synced, self.now, self.wall);
        }
        d.run(self.synced, self.now, self.wall);
    }

    /// The newest `n` positions of the directory, of `series`; 100 reach below the older generation on disk too.
    fn newest(&self, n: u64, series: RangeInclusive<u32>) -> Lost {
        Lost {
            at: self.through - n + 1..=self.through,
            series,
        }
    }

    fn files(&self) -> Vec<u64> {
        let of = directory::generations(&self.fs, &dir(), Family::Series);
        of.into_iter().map(|g| g.0).collect()
    }

    fn on_disk(&self) -> SeriesDirectory {
        let d = |b: &[u8]| SeriesDirectory::decode(b, &STORE_ID);
        let found = read_latest(&self.fs, &dir(), Family::Series, d);
        found.unwrap().unwrap().1
    }

    /// The directory the next start or a new reader takes.
    fn taken(&self) -> Option<SeriesDirectory> {
        kept_series(&self.fs, &dir(), &STORE_ID, &self.start).map(|(_, d)| d)
    }
}

/// Whether an entry comes from a file in `lost`.
fn names(d: &SeriesDirectory, lost: &[Lost]) -> bool {
    d.entries.iter().any(|e| {
        let c = e.candidate.map(|c| c.position.sequence);
        c.is_some_and(|c| lost.iter().any(|l| l.holds(e.series_id, c)))
    })
}

#[test]
fn a_directory_counts_the_losses_its_entries_were_judged_without_and_no_other() {
    let w = World::new();
    let mut d = w.directories();
    w.run(&mut d);
    let (one, two) = (w.newest(100, 1..=3), w.newest(200, 1..=5));
    assert!(names(&w.taken().unwrap(), std::slice::from_ref(&one)));
    record(&w.fs, &one);
    assert_eq!(w.taken(), None, "the count grew");
    record(&w.fs, &two);
    w.hook.judge(one.clone());
    w.run(&mut d);
    assert_eq!(w.on_disk().lost, 100);
    assert_eq!(w.taken(), None, "one loss is not judged");
    w.hook.judge(two.clone());
    w.run(&mut d);
    let last = w.taken().unwrap();
    assert_eq!(last.lost, 200);
    assert!(!names(&last, &[one, two]));
}

#[test]
fn a_loss_judged_again_makes_a_directory_due_at_once_at_the_same_through() {
    // The start's steps under way, or done.
    for begun in [false, true] {
        let w = World::new();
        let mut d = w.directories();
        if begun {
            w.run(&mut d);
        }
        let before = (w.files()[0], w.on_disk());
        let one = w.newest(100, 1..=3);
        record(&w.fs, &one);
        w.hook.judge(one.clone());
        d.run(w.synced, w.now, w.wall);
        assert_eq!((d.started(), w.files()[0]), (begun, before.0 + 1));
        let last = w.taken().unwrap();
        assert_eq!((last.through, last.lost), (before.1.through, 100));
        assert!(!names(&last, &[one]));
        w.run(&mut d);
        assert_eq!(w.files()[0], before.0 + 1, "written once");
    }
}

/// The hook holds its entries back while a loss is being recorded, and the wait that follows does not outlast it.
#[test]
fn a_directory_owed_after_a_held_hook_is_written_at_the_next_try() {
    let w = World::new();
    let mut d = w.directories();
    w.run(&mut d);
    let (before, one) = (w.files()[0], w.newest(100, 1..=3));
    record(&w.fs, &one);
    w.hook.held.store(true, Ordering::SeqCst);
    w.hook.judge(one);
    let again = d.run(w.synced, w.now, w.wall).unwrap();
    assert_eq!(w.files()[0], before);
    assert!(again <= Duration::from_secs(1), "{again:?}");
    w.hook.held.store(false, Ordering::SeqCst);
    d.run(w.synced, w.now + again, w.wall);
    assert_eq!(w.files()[0], before + 1);
}

#[test]
fn a_shutdown_writes_the_directory_a_judged_loss_asks_for() {
    for begun in [false, true] {
        let w = World::new();
        let mut d = w.directories();
        if begun {
            w.run(&mut d);
        }
        let one = w.newest(100, 1..=3);
        record(&w.fs, &one);
        w.hook.judge(one.clone());
        d.finish(w.synced, w.now, w.wall);
        assert!(!names(&w.taken().unwrap(), &[one]), "begun {begun}");
    }
}

/// Nothing is judged without a hook, so a stop before the start's first step leaves that step to the next start.
#[test]
fn a_shutdown_before_the_start_began_does_none_of_it_without_a_hook() {
    let w = World::new();
    directory::mark_series_void(&w.fs, &dir()).unwrap();
    let opts = DirectoryOptions {
        hook: None,
        status_interval: None,
    };
    let fs = Arc::new(w.fs.clone());
    let mut d = Directories::new(fs, &dir(), STORE_ID, w.start.clone(), opts);
    w.fs.clear_ops();
    d.finish(w.synced, w.now, w.wall);
    assert!(w.fs.ops().is_empty(), "{:?}", w.fs.ops());
}

/// The kept directory's entries are from before the loss, which a loss under positions already lost does not show.
#[test]
fn a_kept_directory_is_not_copied_after_a_loss_was_judged() {
    let mut w = World::new();
    w.start.stamp = Some(ResetStamp {
        sequence: 9_000,
        nonce: 3,
    });
    w.start.reset_after = Some(w.synced);
    let before = w.files();
    let mut d = w.directories();
    // The copy fails, so the directory is still kept when the loss is judged.
    let kind = std::io::ErrorKind::Other;
    w.fs.fail_nth(FaultOp::Rename, "derived/series", 0, kind);
    d.run(w.synced, w.now, w.wall);
    assert_eq!(w.files(), before);
    w.hook.held.store(true, Ordering::SeqCst);
    w.hook.judge(w.newest(100, 1..=3));
    for k in 1..100 {
        d.run(w.synced, w.now + k * Duration::from_secs(1), w.wall);
    }
    assert!(d.started());
    assert_eq!(w.files(), before, "no copy, and no entries to write");
    w.hook.held.store(false, Ordering::SeqCst);
    d.run(w.synced, w.now + Duration::from_secs(3_600), w.wall);
    assert!(!names(&w.taken().unwrap(), &[w.newest(100, 1..=3)]));
}

#[test]
fn no_directory_is_written_while_a_void_asked_for_by_a_loss_fails() {
    let w = World::new();
    let mut d = w.directories();
    w.run(&mut d);
    let before = w.files();
    let one = w.newest(100, 1..=3);
    directory::mark_series_void(&w.fs, &dir()).unwrap();
    record(&w.fs, &one);
    w.hook.judge(one.clone());
    for _ in 0..3 {
        let kind = std::io::ErrorKind::Other;
        w.fs.fail_nth(FaultOp::Remove, "series-", 0, kind);
        assert!(d.run(w.synced, w.now, w.wall).is_some(), "asked again");
        assert_eq!(w.files(), before);
        assert!(directory::series_voided(&w.fs, &dir()));
    }
    d.run(w.synced, w.now, w.wall);
    assert_eq!(w.files(), [before[0] + 1], "the others are removed");
    assert!(!names(&w.taken().unwrap(), &[one]));
}

#[test]
fn a_crash_at_any_step_after_a_judged_loss_leaves_no_directory_counting_an_unjudged_one() {
    for nested in [false, true] {
        let mut written = false;
        for n in 0..40 {
            for seed in 0..5 {
                let w = World::new();
                let mut d = w.directories();
                w.run(&mut d);
                let (outer, inner) = (w.newest(200, 1..=3), w.newest(100, 4..=5));
                let mut lost = vec![outer.clone()];
                if nested {
                    record(&w.fs, &outer);
                    w.hook.judge(outer);
                    w.run(&mut d);
                    // The count will not grow, so the marker comes before the record.
                    assert!(names(&w.taken().unwrap(), std::slice::from_ref(&inner)));
                    directory::mark_series_void(&w.fs, &dir()).unwrap();
                    lost.push(inner);
                }
                let last = lost.last().unwrap();
                record(&w.fs, last);
                w.hook.judge(last.clone());
                w.fs.crash_after(n);
                w.run(&mut d);
                if seed == 0 {
                    w.fs.restart();
                } else {
                    w.fs.power_loss_partial(seed);
                }
                if let Some(found) = w.taken() {
                    assert!(!names(&found, &lost), "nested {nested}, n {n}, seed {seed}");
                    assert_eq!(found.lost, 200);
                    written = true;
                }
            }
        }
        assert!(written, "nested {nested}");
    }
}

#[test]
fn a_reread_does_not_count_a_loss_the_hook_has_not_judged() {
    let w = World::new();
    w.hook.says.store(false, Ordering::SeqCst);
    let mut d = w.directories();
    w.run(&mut d);
    let one = w.newest(100, 1..=3);
    record(&w.fs, &one);
    w.hook.reread.store(true, Ordering::SeqCst);
    w.run(&mut d);
    let root = read_latest(&w.fs, &dir(), Family::Root, |b| Root::decode(b, &STORE_ID));
    assert_eq!(root.unwrap().unwrap().1.lost.len(), 1, "the root lists it");
    // A directory is due for another reason.
    w.hook.judged.store(true, Ordering::SeqCst);
    let before = w.files()[0];
    w.run(&mut d);
    assert_eq!(w.files()[0], before + 1);
    assert_eq!(w.on_disk().lost, 0);
    assert_eq!(w.taken(), None);
}

#[test]
fn the_lost_ranges_of_one_identity_count_once_and_others_where_they_reach() {
    let w = World::new();
    let read = |fs: &MemFs| {
        let m = read_manifest(&fs.read(&dir().join("MANIFEST")).unwrap(), &STORE_ID).unwrap();
        lost_entries(m.lost_ranges())
    };
    let of = |at| Lost { at, series: 1..=1 };
    for l in [of(10..=20), of(10..=14), of(18..=25), of(40..=41)] {
        record(&w.fs, &l);
    }
    let lost = read(&w.fs);
    assert_eq!(lost.len(), 3);
    let below = |sequence| {
        let p = Position {
            generation: 0,
            sequence,
        };
        lost_below(&lost, p)
    };
    assert_eq!([9, 12, 22, 40, 50].map(below), [0, 3, 13, 17, 18]);
}
