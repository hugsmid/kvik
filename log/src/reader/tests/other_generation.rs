//! A reader told the generation its restored ends were read for refuses the log of another; one told none follows it.

use super::parts_and_lookup::{fact, names, store};
use super::*;
use crate::fs::{DirEntry, Fs, FsFile, OpenMode, Space};
use crate::mark::{MarkSlot, ResetStamp, encode_mark_file, read_mark};
use crate::setaside::{RestoredEnd, SetAside};
use crate::store::{LOG_DIR, MARK, StoreDir};
use crate::writer::{
    GenerationStart, Log, LogWriter, StartOptions, SystemClock, WriterConfig, init_generation,
};

const END: RestoredEnd = RestoredEnd {
    generation: 1,
    end: (0, 40),
};

fn never(_: u64, _: u64, _: u64) -> bool {
    false
}

fn config(fs: &Arc<MemFs>, id: u8) -> ReaderConfig {
    let clock = Arc::new(SystemClock::default());
    ReaderConfig::new("s", fs.clone(), clock, Some([2; 16]), [id; 16])
}

/// A reader told `generation`; not refreshed yet.
fn told(fs: &Arc<MemFs>, id: u8, generation: Option<u32>) -> LogReader {
    let cfg = ReaderConfig {
        generation,
        ..config(fs, id)
    };
    LogReader::open(cfg).unwrap()
}

/// Ends the log and starts generation 1 beside its sealed segments, set aside past the first, with one fact.
fn restored(fs: &Arc<MemFs>, log: Log) -> Log {
    let open = log.stats().open_file_id.unwrap();
    log.shutdown().unwrap();
    let dir = Path::new("s").join(LOG_DIR);
    for e in fs.read_dir(&dir).unwrap() {
        if e.name == MARK || e.name.ends_with(".open") {
            fs.remove_file(&dir.join(&e.name)).unwrap();
        }
    }
    let start = GenerationStart {
        generation: 1,
        stamp: ResetStamp {
            sequence: 1,
            nonce: 8,
        },
        set_aside: SetAside::new(vec![END]),
        first_file_id: open + 3,
    };
    let store = StoreDir::open(fs.clone(), Path::new("s"), None).unwrap();
    init_generation(&store, &start, 0).unwrap();
    let cfg = WriterConfig {
        disk_critical: 0,
        disk_low_bytes: 0,
        ..WriterConfig::default()
    };
    let opts = StartOptions {
        generation: Some(start),
        ..StartOptions::default()
    };
    let w = LogWriter::open_with(store, cfg, Some([2; 16]), Duration::ZERO, 0, opts).unwrap();
    let log = Log::start(w, Arc::new(SystemClock::default())).unwrap();
    log.submit(vec![fact(1, 500, 9)]).unwrap().wait().unwrap();
    log
}

#[test]
fn a_reader_told_its_generation_refuses_a_mark_of_another_in_every_call() {
    let (fs, log) = store(30);
    let mut read = told(&fs, 1, Some(0));
    read.refresh().unwrap();
    // Never refreshed, so that each start may run.
    let mut fresh = told(&fs, 2, Some(0));
    let held = read.state();
    let log = restored(&fs, log);
    // Opened after the restore with the ends of before it: the open itself is not refused.
    let mut late = told(&fs, 3, Some(0));
    let at = Position {
        generation: 0,
        sequence: 30,
    };
    let wanted = [Wanted {
        series_id: 3,
        from: 0,
        to: 1_000,
    }];
    let one = [WantedAt {
        series_id: 3,
        t: 0,
        position: at,
    }];
    for (name, r) in [
        ("read", &mut read),
        ("fresh", &mut fresh),
        ("late", &mut late),
    ] {
        let mut calls: Vec<(&str, Result<(), ReaderError>)> = vec![
            ("refresh", r.refresh().map(drop)),
            ("refresh_some", r.refresh_some(3).map(drop)),
            ("refresh_upto", r.refresh_upto(3, at).map(drop)),
            ("lookup", r.lookup(&wanted, &never).map(drop)),
            ("lookup_at", r.lookup_at(&one, &never).map(drop)),
            ("position_at", r.position_at(i64::MAX, &never).map(drop)),
            ("mark_holds", r.mark_holds(&held).map(drop)),
        ];
        if name != "read" {
            calls.push(("start_after", r.start_after(at).map(drop)));
            calls.push(("start_from", r.start_from(at).map(drop)));
            calls.push(("start_past", r.start_past(0, 1).map(drop)));
            calls.push(("reread", r.reread().map(drop)));
        }
        for (call, got) in calls {
            assert!(
                matches!(got, Err(ReaderError::OtherGeneration { held: 0, found: 1 })),
                "{name} {call}: {got:?}"
            );
        }
        assert!(r.mark_moved().unwrap(), "{name}");
    }
    assert_eq!(read.state(), held);
    let mut now = told(&fs, 4, Some(1));
    assert_eq!(now.refresh().unwrap().state.generation, 1);
    log.shutdown().unwrap();
}

#[test]
fn a_reader_told_no_generation_voids_what_it_took_and_reads_the_new_one_on() {
    let (fs, log) = store(30);
    let mut r = told(&fs, 1, None);
    r.refresh().unwrap();
    let log = restored(&fs, log);
    let u = r.refresh().unwrap();
    assert_eq!(
        u.events[0],
        ReadEvent::Void {
            above: Position::default(),
            cause: VoidCause::Generation { from: 0, to: 1 },
        }
    );
    let last = u.events.iter().rev().find_map(|e| match e {
        ReadEvent::Batch(b) => Some(b.last.generation),
        _ => None,
    });
    assert_eq!((u.state.generation, last), (1, Some(1)));
    log.shutdown().unwrap();
}

/// Puts `mark` in place once a sealed segment is opened: during a pass, after it read the mark.
#[derive(Debug)]
struct MarksInAPass {
    inner: Arc<MemFs>,
    mark: std::sync::Mutex<Option<Vec<u8>>>,
}

impl Fs for MarksInAPass {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
        if path.extension().is_some_and(|e| e == "kvl")
            && let Some(mark) = self.mark.lock().unwrap().take()
        {
            self.inner
                .poke(&Path::new("s").join(LOG_DIR).join(MARK), 0, &mark);
        }
        self.inner.open(path, mode)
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

#[test]
fn a_pass_during_which_the_generation_changes_is_discarded() {
    let (fs, log) = store(30);
    log.shutdown().unwrap();
    let mark = fs.read(&Path::new("s").join(LOG_DIR).join(MARK)).unwrap();
    let (_, m) = read_mark(&mark, &[1; 16]).unwrap().unwrap();
    let next = MarkSlot {
        generation: 1,
        counter: m.counter + 5,
        ..m
    };
    let cfg = ReaderConfig {
        fs: Arc::new(MarksInAPass {
            inner: fs.clone(),
            mark: std::sync::Mutex::new(Some(encode_mark_file([Some(next), None]))),
        }),
        generation: Some(0),
        ..config(&fs, 5)
    };
    let mut r = LogReader::open(cfg).unwrap();
    let u = r.refresh().unwrap();
    assert!(u.discarded && u.events.is_empty(), "{u:?}");
    assert!(matches!(
        r.refresh(),
        Err(ReaderError::OtherGeneration { held: 0, found: 1 })
    ));
}

/// A restore installs the listed segments past the one its log ends at, so what lies between them is missing on disk.
#[test]
fn a_segment_missing_among_those_a_restore_set_aside_leaves_every_lookup_whole() {
    let (fs, log) = store(300);
    let sealed: Vec<_> = names(&fs).into_iter().filter(|n| n.sealed).collect();
    assert!(sealed.len() > 4);
    let log = restored(&fs, log);
    let gone = Path::new("s").join(LOG_DIR).join(sealed[2].to_string());
    fs.remove_file(&gone).unwrap();
    let cfg = ReaderConfig {
        set_aside: SetAside::new(vec![END]),
        ..config(&fs, 6)
    };
    let mut r = LogReader::open(cfg).unwrap();
    r.refresh().unwrap();
    let wanted = [Wanted {
        series_id: 1,
        from: 0,
        to: 1_000,
    }];
    let got = r.lookup(&wanted, &never).unwrap();
    assert_eq!(got.complete, [true]);
    let g0 = got.facts.iter().filter(|f| f.position.generation == 0);
    assert!(g0.clone().count() > 0);
    assert!(g0.clone().all(|f| f.position.sequence <= END.end.1));
    assert!(got.facts.iter().any(|f| f.position.generation == 1));
    log.shutdown().unwrap();
}

/// The store of `.0` on a platform that cannot tell whether an open file still has a name.
#[derive(Debug)]
struct NamesUntold(Arc<MemFs>);

#[derive(Debug)]
struct NameUntold(Box<dyn FsFile>);

impl FsFile for NameUntold {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        self.0.read_at(buf, offset)
    }
    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        self.0.write_at(buf, offset)
    }
    fn sync_data(&self) -> io::Result<()> {
        self.0.sync_data()
    }
    fn sync_all(&self) -> io::Result<()> {
        self.0.sync_all()
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.0.set_len(len)
    }
    fn len(&self) -> io::Result<u64> {
        self.0.len()
    }
    fn try_lock_exclusive(&self) -> io::Result<bool> {
        self.0.try_lock_exclusive()
    }
    fn linked(&self) -> io::Result<bool> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

impl Fs for NamesUntold {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
        Ok(Box::new(NameUntold(self.0.open(path, mode)?)))
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.0.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        self.0.read_dir(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.0.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.0.remove_file(path)
    }
    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        self.0.sync_dir(path)
    }
    fn space(&self, path: &Path) -> io::Result<Space> {
        self.0.space(path)
    }
}

#[test]
fn a_mark_made_again_is_met_by_every_call_where_no_file_tells_that_it_was_removed() {
    let (fs, log) = store(30);
    let cfg = ReaderConfig {
        fs: Arc::new(NamesUntold(fs.clone())),
        generation: Some(0),
        ..config(&fs, 7)
    };
    let mut r = LogReader::open(cfg).unwrap();
    let held = r.refresh().unwrap().state;
    assert!(!r.mark_moved().unwrap());
    let log = restored(&fs, log);
    assert!(r.mark_moved().unwrap());
    let wanted = [Wanted {
        series_id: 3,
        from: 0,
        to: 1_000,
    }];
    for got in [
        r.lookup(&wanted, &never).map(drop),
        r.mark_holds(&held).map(drop),
        r.refresh().map(drop),
    ] {
        assert!(
            matches!(got, Err(ReaderError::OtherGeneration { held: 0, found: 1 })),
            "{got:?}"
        );
    }
    log.shutdown().unwrap();
}
