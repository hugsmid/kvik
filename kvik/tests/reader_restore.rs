//! A reader in another process, on the real file system, kept open while the store's directory is emptied and restored
//! from its bucket (`docs/spec.md` §7 Readers, §8 Restore step 1). The bucket's log ends at a segment it never got a
//! good copy of and it lists those after it, so the restore sets facts aside.

mod common;

use std::io::{BufRead, BufReader, Lines, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::durable::gauge;
use common::{at, block_on, start};
use kvik::env::{Env, ManualClock};
use kvik::{
    Aggregate, Encryption, Live, Position, Reader, ReaderConfig, Reading, Resolution, RestoreMode,
    SeriesId, Store, StoreConfig, Timestamp, Value, View, Window,
};
use kvik_backup::LocalStore;
use kvik_backup::envelope::ChunkedXChaCha;
use kvik_backup::fake::{DirectPort, MemSink};
use kvik_backup::keys::Keys;
use kvik_backup::upload::{BackupDriver, Step, UploadConfig, Uploader};
use kvik_files::appender::{Appender, Opened};
use kvik_files::desc::{FileClass, FileDescription, kind};
use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
use kvik_files::record::Body;
use kvik_log::directory::catalogue::read_trailer;
use kvik_log::fs::{Fs, StdFs};
use kvik_log::name::SegmentName;
use sha2::{Digest, Sha256};

const DIR: &str = "KVIK_READER_RESTORE_DIR";
const KEY: Encryption = Encryption::Key([7; 32]);
const NAMES: [&str; 3] = ["site/a/power", "site/b/power", "site/c/power"];
const EVERY: Position = Position {
    generation: u32::MAX,
    sequence: u64::MAX,
};

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// What `r` answers of the series `name`: its id, every fact with its generation, its live value, and its last value
/// over a window and by quarter-hour.
fn answer(r: &Reader, name: &str) -> String {
    let id = match r.series(name) {
        Ok(s) => s.id,
        Err(e) => return format!("{name}: {e:?}"),
    };
    let facts = r.facts(id, Timestamp(0)..Timestamp(i64::MAX), View::History);
    let facts: Vec<(u32, f64)> = match facts.and_then(Iterator::collect::<Result<Vec<_>, _>>) {
        Ok(f) => {
            let of = |f: &kvik::Fact| (f.position.generation, f.number().unwrap());
            f.iter().map(of).collect()
        }
        Err(e) => return format!("{name}: {} {e:?}", id.0),
    };
    let live = match r.live(id) {
        Ok(Live::Value(v)) => format!("{:?}", v.fact.number()),
        other => format!("{other:?}"),
    };
    let (from, to) = (at(0), at(100));
    let window = r.window(id, Window::absolute(from..to), Aggregate::Last);
    let buckets = r.buckets(id, from..to, Resolution::Step(Duration::from_secs(900)));
    format!("{name}: {} {facts:?} {live} {window:?} {buckets:?}", id.0).replace('\n', " ")
}

#[test]
#[ignore = "run as a child process by the tests of this file"]
fn answers_each_line() {
    let Some(dir) = std::env::var_os(DIR) else {
        return;
    };
    let r = Reader::open(ReaderConfig::new(PathBuf::from(dir))).unwrap();
    println!("\n@open");
    for name in std::io::stdin().lines() {
        println!("\n@{}", answer(&r, &name.unwrap()));
    }
}

struct Kept {
    child: Child,
    ask: ChildStdin,
    said: Lines<BufReader<ChildStdout>>,
}

impl Kept {
    fn open(dir: &Path) -> Self {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--ignored", "--nocapture", "answers_each_line"])
            .env(DIR, dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let ask = child.stdin.take().unwrap();
        let said = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut k = Kept { child, ask, said };
        assert_eq!(k.line(), "open");
        k
    }

    fn line(&mut self) -> String {
        let said = self.said.by_ref().map(Result::unwrap);
        let mut answers = said.filter_map(|l| l.strip_prefix('@').map(str::to_owned));
        answers.next().expect("the child ended")
    }

    fn answer(&mut self, name: &str) -> String {
        writeln!(self.ask, "{name}").unwrap();
        self.line()
    }
}

impl Drop for Kept {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Site {
    dir: PathBuf,
    clock: ManualClock,
    sink: Arc<MemSink>,
}

impl Drop for Site {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Site {
    fn config(&self, seal_interval: Duration) -> StoreConfig {
        let mut env = Env::default();
        env.clock = Arc::new(self.clock.clone());
        let mut c = StoreConfig::new(&self.dir, "Etc/UTC")
            .create_if_missing(true)
            .env(env);
        c.log.segment_size = 16 << 20;
        c.log.seal_interval = seal_interval;
        c
    }

    /// The open store, which seals no segment by itself.
    fn open(&self) -> Store {
        block_on(Store::open(self.config(Duration::from_secs(3_600)))).unwrap()
    }

    fn emit(&self, s: &Store, id: SeriesId, values: std::ops::Range<i64>) {
        for i in values {
            block_on(s.emit(&[Reading::new(id, at(i), Value::F64(i as f64))])).unwrap();
        }
    }

    /// Seals what `s` wrote, and nothing less: the interval runs by the machine's clock, so it is short only in a run
    /// that writes nothing.
    fn seal(&self, s: Store) -> Store {
        block_on(s.shutdown()).unwrap();
        let sealer = self.config(Duration::from_millis(1));
        let sealer = block_on(Store::open(sealer)).unwrap();
        until("no segment was sealed", || {
            sealer.stats().log.sealed_segments > 0
        });
        block_on(sealer.shutdown()).unwrap();
        self.clock.advance(Duration::from_secs(1));
        self.open()
    }

    /// A closed store of four segments: `a` 0 and 1; `a` 2 and 3; `b` and `a` 4 and 5; `c` and `a` 6 and 7. The bucket
    /// has other content under the second one's key and a copy of each other one.
    fn new(name: &str) -> Site {
        let name = format!("kvik-reader-restore-{name}-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&dir);
        let clock = ManualClock::new(start());
        let sink = Arc::new(MemSink::new());
        let site = Site { dir, clock, sink };
        let mut s = site.open();
        let a = block_on(s.define_series(gauge(NAMES[0]))).unwrap();
        site.emit(&s, a, 0..2);
        s = site.seal(s);
        site.emit(&s, a, 2..4);
        s = site.seal(s);
        for (k, name) in (4..).step_by(2).zip(&NAMES[1..]) {
            let id = block_on(s.define_series(gauge(name))).unwrap();
            site.emit(&s, id, k..k + 2);
            site.emit(&s, a, k..k + 2);
            s = site.seal(s);
        }
        let id = s.reader().store_id();
        block_on(s.shutdown()).unwrap();
        site.back_up(id);
        site
    }

    /// Lists the sealed segments in the closed store's manifest, the second one's object judged to hold other content,
    /// and uploads what is left to upload. By hand, as a store that lists its segments also compacts them, and a
    /// compacted file would hold the second one's facts.
    fn back_up(&self, id: [u8; 16]) {
        let fs: Arc<dyn Fs> = Arc::new(StdFs);
        let Opened::Ready(mut app) = Appender::open(&*fs, &self.dir, id, 0).unwrap() else {
            panic!("the manifest does not open");
        };
        let log = self.dir.join("log");
        let names = self.segments();
        assert_eq!(names.len(), 4, "{names:?}");
        for (i, name) in names.iter().enumerate() {
            let path = log.join(name);
            let (_, t) = read_trailer(&*fs, &path).unwrap();
            let d = FileDescription {
                kind: kind::LOG_SEGMENT,
                class: FileClass::None,
                generation: 0,
                file_id: SegmentName::parse(name).unwrap().file_id,
                range: Some(((0, t.first_sequence), (0, t.last_sequence))),
                hash: Sha256::digest(std::fs::read(&path).unwrap()).into(),
                inputs: Vec::new(),
            };
            app.append(Body::Sealed(vec![d.clone()]), 0).unwrap();
            if i == 1 {
                let key = Keys::new(id).file(&d, 0);
                self.sink.set(&key, b"another writer's bytes");
                let q = Quarantine {
                    file: d,
                    reason: Reason::DamagedInDeep,
                    copy_tried: CopyTried::Deep,
                };
                app.append(q.to_body(), 0).unwrap();
            }
        }
        let local = LocalStore {
            fs,
            dir: self.dir.clone(),
        };
        let mut d = Uploader::new(
            self.sink.clone(),
            ChunkedXChaCha::new([7; 32], id),
            Keys::new(id),
            local.clone(),
            DirectPort::new(*app, local, id, 0),
            UploadConfig {
                max_object: 1 << 30,
                retry_first: Duration::from_secs(1),
                retry_max: Duration::from_secs(60),
            },
        );
        let mut nonce = 100;
        let mut next = || {
            nonce += 1;
            nonce
        };
        block_on(d.probe(&mut next)).unwrap();
        loop {
            match block_on(d.step(Duration::ZERO)) {
                Step::Progress => {}
                Step::Idle => return,
                s => panic!("{s:?}"),
            }
        }
    }

    /// The sealed segments' file names, in order.
    fn segments(&self) -> Vec<String> {
        let names = std::fs::read_dir(self.dir.join("log")).unwrap();
        let names = names.map(|e| e.unwrap().file_name().into_string().unwrap());
        let mut v: Vec<String> = names.filter(|n| n.ends_with(".kvl")).collect();
        v.sort();
        v
    }

    /// Empties the directory, restores the bucket into it and opens the store.
    fn restore(&self) -> Store {
        for e in std::fs::read_dir(&self.dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                std::fs::remove_dir_all(&p).unwrap();
            } else {
                std::fs::remove_file(&p).unwrap();
            }
        }
        let env = self.config(Duration::from_secs(3_600)).env;
        let restored = Store::restore_in(&self.dir, self.sink.clone(), KEY, RestoreMode::Full, env);
        let got = block_on(restored).unwrap();
        assert_eq!(got.restored_end.sequence, 3, "{got:?}");
        let s = self.open();
        let aside = s.export_set_aside(Position::default()..=EVERY).unwrap();
        assert_eq!(aside.len(), 8, "{aside:?}");
        s
    }

    fn new_reader(&self) -> Reader {
        Reader::open(ReaderConfig::new(&self.dir)).unwrap()
    }
}

#[test]
fn a_reader_in_another_process_knows_every_series_after_a_restore_into_its_directory() {
    let site = Site::new("series");
    let mut kept = Kept::open(&site.dir);
    for name in NAMES {
        assert_eq!(kept.answer(name), answer(&site.new_reader(), name));
    }
    let s = site.restore();
    let d = block_on(s.define_series(gauge("site/d/power"))).unwrap();
    site.emit(&s, d, 20..22);
    for name in NAMES.into_iter().chain(["site/d/power"]) {
        assert_eq!(kept.answer(name), answer(&site.new_reader(), name));
    }
    assert!(kept.answer(NAMES[0]).contains("(0, 1.0)"));
    assert!(kept.answer("site/d/power").contains("(1, 21.0)"));
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_reader_in_another_process_serves_nothing_a_real_restore_set_aside() {
    let site = Site::new("aside");
    let mut kept = Kept::open(&site.dir);
    assert!(kept.answer(NAMES[0]).contains("(0, 7.0)"));
    let s = site.restore();
    let a = s.series(NAMES[0]).unwrap().id;
    site.emit(&s, a, 5..6);
    let got = kept.answer(NAMES[0]);
    assert_eq!(got, answer(&site.new_reader(), NAMES[0]));
    let want = [(0, 0.0), (0, 1.0), (1, 5.0)];
    let told = format!("{}: {} {want:?} Some(5.0) ", NAMES[0], a.0);
    assert!(got.starts_with(&told), "{got}");
    block_on(s.shutdown()).unwrap();
}
