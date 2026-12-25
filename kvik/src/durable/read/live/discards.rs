//! A catch-up log read discarded by a reset inside one call (Q-11200, Q-11310): a read hook on the reader's file
//! system lands a power loss and a start at the n-th read of the mark.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kvik_log::fs::{DirEntry, Fs, FsFile, OpenMode, Space};

use super::tests::{TICK, World, apply, note, tail_is_owed};
use crate::config::{LogConfig, MarkSync, ReaderConfig};
use crate::durable::tests::block_on;
use crate::read::{LiveOptions, Query, Selection};
use crate::series::{Kind, SeriesSpec};
use crate::time::Timestamp;
use crate::types::Position;
use crate::{Reader, Start, Store};

type Hook = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;

/// Runs its hook before the n-th read of the mark from the start of a file.
#[derive(Debug)]
struct HookFs {
    inner: Arc<dyn Fs>,
    opens: Arc<AtomicU64>,
    reads: Arc<AtomicU64>,
    at: u64,
    hook: HookCell,
}

struct HookCell(Hook);

impl std::fmt::Debug for HookCell {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HookCell")
    }
}

#[derive(Debug)]
struct HookFile {
    inner: Box<dyn FsFile>,
    reads: Arc<AtomicU64>,
    at: u64,
    hook: HookCell,
}

impl FsFile for HookFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        if offset == 0 && self.reads.fetch_add(1, Ordering::SeqCst) + 1 == self.at {
            let f = self.hook.0.lock().unwrap().take();
            if let Some(f) = f {
                f();
            }
        }
        self.inner.read_at(buf, offset)
    }
    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        self.inner.write_at(buf, offset)
    }
    fn sync_data(&self) -> io::Result<()> {
        self.inner.sync_data()
    }
    fn sync_all(&self) -> io::Result<()> {
        self.inner.sync_all()
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.inner.set_len(len)
    }
    fn len(&self) -> io::Result<u64> {
        self.inner.len()
    }
    fn try_lock_exclusive(&self) -> io::Result<bool> {
        self.inner.try_lock_exclusive()
    }
}

impl Fs for HookFs {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
        self.opens.fetch_add(1, Ordering::SeqCst);
        let f = self.inner.open(path, mode)?;
        if !path.ends_with("MARK") {
            return Ok(f);
        }
        Ok(Box::new(HookFile {
            inner: f,
            reads: self.reads.clone(),
            at: self.at,
            hook: HookCell(self.hook.0.clone()),
        }))
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.inner.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        self.inner.read_dir(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.inner.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.inner.remove_file(path)
    }
    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        self.inner.sync_dir(path)
    }
    fn space(&self, path: &Path) -> io::Result<Space> {
        self.inner.space(path)
    }
}

/// `inner` with `hook` run before the `at`-th read of the mark from the start of a file.
pub(crate) fn hooked(inner: Arc<dyn Fs>, at: u64, hook: Box<dyn FnOnce() + Send>) -> Arc<dyn Fs> {
    Arc::new(HookFs {
        inner,
        opens: Arc::default(),
        reads: Arc::default(),
        at,
        hook: HookCell(Arc::new(Mutex::new(Some(hook)))),
    })
}

/// A `Tail` from the origin caught up in a reader process at `rows` a batch, with a power loss and a start (the
/// mark unsynced, the newest batch torn) and `after` facts landed at the `at`-th mark read of its reader; returns
/// whether that turn's log read was discarded.
fn case(at: u64, rows: usize, after: i64) -> bool {
    let mut w = World::new(&format!("discard-{at}-{rows}-{after}"));
    w.log = LogConfig {
        segment_size: 16 << 20,
        mark_sync: MarkSync::Interval(Duration::from_secs(3_600)),
        ..LogConfig::default()
    };
    let s = w.open();
    let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    for k in 0..8 {
        note(&w, &s, id, k - 8, &format!("DS-{k:02}"));
    }
    let store: Arc<Mutex<Option<Store>>> = Arc::new(Mutex::new(Some(s)));
    let hook: Hook = {
        let (store, fs, boot) = (store.clone(), w.fs.clone(), w.boot.clone());
        let (dir, env, log) = (w.dir.clone(), w.env.clone(), w.log.clone());
        let clock = w.clock.clone();
        Arc::new(Mutex::new(Some(Box::new(move || {
            fs.crash_after(0);
            drop(store.lock().unwrap().take());
            fs.power_loss();
            boot.set(Some([2; 16]));
            for (p, b) in fs
                .paths()
                .into_iter()
                .filter_map(|p| Some((p.clone(), fs.read(&p)?)))
            {
                if p.starts_with(dir.join("log"))
                    && let Some(i) = b.windows(5).position(|x| x == b"DS-07")
                {
                    fs.poke(&p, i, b"X");
                }
            }
            let s = block_on(Store::open(
                crate::config::StoreConfig::new(&dir, "Etc/UTC")
                    .env(env)
                    .log(log),
            ))
            .unwrap();
            for k in 0..after {
                let r = crate::types::Reading::new(
                    id,
                    Timestamp(clock.wall().0 + k),
                    crate::types::Value::Text(format!("DS-NEW-{k}")),
                );
                block_on(s.emit(&[r])).unwrap();
            }
            *store.lock().unwrap() = Some(s);
        }) as Box<dyn FnOnce() + Send>)))
    };
    let mut env = w.env.clone();
    env.fs = Arc::new(HookFs {
        inner: Arc::new(w.fs.clone()),
        opens: Arc::default(),
        reads: Arc::default(),
        at,
        hook: HookCell(hook),
    });
    let r = Reader::open(ReaderConfig::new(&w.dir).env(env)).unwrap();
    let mut session = r.session();
    let q = Query::Tail {
        sel: Selection::all(),
        start: Start::Time(Timestamp(0)),
    };
    // A reset landed while `open` resolves the start time ends it with `CutExpired`; it is opened again.
    let t = loop {
        match session.open(q.clone(), LiveOptions::default().max_rows(rows)) {
            Err(crate::QueryError::CutExpired) => continue,
            other => break other.unwrap(),
        }
    };
    let before = super::catch::DISCARDS.with(|c| c.get());
    let mut held = BTreeMap::new();
    let mut cut = Position::ORIGIN;
    let mut idle = 0;
    while idle < 4 {
        // A reset under the call's view ends it with `CutExpired`; the next call reads again.
        match session.next(Duration::ZERO) {
            Err(crate::QueryError::CutExpired) => continue,
            Err(e) => panic!("{e:?}"),
            Ok(None) => {
                idle += 1;
                w.clock.advance(TICK);
            }
            Ok(Some(b)) => {
                apply(&mut held, &b);
                cut = b.durable;
                idle = 0;
            }
        }
    }
    let s = store.lock().unwrap().take().expect("open");
    tail_is_owed(&w, &s, Position::ORIGIN, cut, &held[&t]);
    block_on(s.shutdown()).unwrap();
    super::catch::DISCARDS.with(|c| c.get()) > before
}

#[test]
fn a_catch_up_read_discarded_by_a_reset_inside_its_call_gives_no_batch_and_loses_nothing() {
    let mut discarded = 0;
    for rows in [1, 3] {
        for at in 1..=24 {
            discarded += usize::from(case(at, rows, 3));
        }
    }
    assert!(discarded > 0, "no injection reached a discarded read");
}

#[test]
fn a_reset_at_the_fourteenth_mark_read_of_a_catch_up_of_one_row_a_batch_skips_no_fact() {
    case(14, 1, 3);
}

#[test]
fn a_tail_sees_a_reset_whose_mark_lands_on_the_counter_last_read_at_its_next_poll() {
    // With 7 facts after the start the new mark's counter is the one the last poll read (Q-12961).
    for (rows, cuts) in [(1, 40..=42), (3, 23..=25)] {
        for at in cuts {
            case(at, rows, 7);
        }
    }
}

#[test]
fn a_poll_of_an_idle_tail_within_a_second_of_its_refresh_reads_the_mark_once_and_opens_nothing() {
    let w = World::new("idle-mark-reads");
    let s = w.open();
    let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    note(&w, &s, id, 0, "IM-0");
    let (opens, reads) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
    let mut env = w.env.clone();
    env.fs = Arc::new(HookFs {
        inner: Arc::new(w.fs.clone()),
        opens: opens.clone(),
        reads: reads.clone(),
        at: 0,
        hook: HookCell(Arc::default()),
    });
    let r = Reader::open(ReaderConfig::new(&w.dir).env(env)).unwrap();
    let mut session = r.session();
    let q = Query::Tail {
        sel: Selection::all(),
        start: Start::Time(Timestamp(0)),
    };
    session.open(q, LiveOptions::default()).unwrap();
    while session.next(Duration::ZERO).unwrap().is_some() {
        w.clock.advance(TICK);
    }
    // Two spans of a second, each one full refresh, which opens the manifest, and four polls of the mark alone.
    let count = || (reads.load(Ordering::SeqCst), opens.load(Ordering::SeqCst));
    let polls: Vec<(u64, u64)> = (0..10)
        .map(|_| {
            w.clock.advance(TICK);
            let (m, o) = count();
            assert!(session.next(Duration::ZERO).unwrap().is_none());
            (count().0 - m, count().1 - o)
        })
        .collect();
    assert!(
        polls.iter().all(|p| p.0 == 1),
        "mark reads, opens: {polls:?}"
    );
    assert_eq!(polls.iter().filter(|p| p.1 == 0).count(), 8, "{polls:?}");
    block_on(s.shutdown()).unwrap();
}
