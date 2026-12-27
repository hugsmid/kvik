//! `kvik verify` on a store that rebuilt a damaged sealed segment in place while it ran (`format.md` A.14, A.18).

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{S, T0, block_on};
use kvik::env::{Env, ManualClock, MemFs};
use kvik::{
    CompactionConfig, Kind, LossKind, Reading, SeriesSpec, Store, StoreConfig, Timestamp,
    TreeConfig, Value, ValueType,
};
use kvik_files::appender::{Appender, Opened};
use kvik_files::desc::{FileClass, FileDescription, kind};
use kvik_files::record::Body;
use kvik_log::batch::SegmentIdentity;
use kvik_log::name::SegmentName;
use kvik_log::store::read_descriptor;
use kvik_log::writer::describe_sealed;

struct Rig {
    fs: MemFs,
    clock: ManualClock,
    env: Env,
    dir: PathBuf,
}

impl Rig {
    fn open(&self, maintenance: bool) -> Store {
        let mut config = StoreConfig::new(&self.dir, "Etc/UTC")
            .create_if_missing(true)
            .tree(TreeConfig::default().enabled(false))
            .compaction(CompactionConfig::default().enabled(maintenance))
            .env(self.env.clone());
        config.log.seal_interval = Duration::from_millis(300);
        block_on(Store::open(config)).unwrap()
    }

    fn until(&self, what: &str, store: &Store, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(90);
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            self.clock.advance(Duration::from_secs(1));
            let _ = store.tick();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Where the file at `path` holds the bytes of `v`.
    fn place(&self, path: &Path, v: f64) -> Option<usize> {
        let bytes = v.to_bits().to_le_bytes();
        self.fs.read(path)?.windows(8).position(|x| x == bytes)
    }

    /// Lists every sealed segment, as the maintenance does before anything else.
    fn list(&self) {
        let id = read_descriptor(&self.fs, &self.dir).unwrap().store_id;
        let of = self.sealed().into_iter().map(|p| {
            let n = SegmentName::parse(p.file_name().unwrap().to_str().unwrap()).unwrap();
            let seg = SegmentIdentity {
                store_id: id,
                file_id: n.file_id,
                generation: n.generation,
            };
            let f = describe_sealed(&self.fs, p.parent().unwrap(), &seg).unwrap();
            FileDescription {
                kind: kind::LOG_SEGMENT,
                class: FileClass::None,
                generation: n.generation,
                file_id: n.file_id,
                range: f
                    .sequences
                    .map(|(a, b)| ((n.generation, a), (n.generation, b))),
                hash: f.sha256,
                inputs: Vec::new(),
            }
        });
        let body = Body::Sealed(of.collect());
        let Opened::Ready(mut a) = Appender::open(&self.fs, &self.dir, id, 0).unwrap() else {
            panic!("the manifest does not open");
        };
        a.append(body, T0).unwrap();
    }

    fn sealed(&self) -> Vec<PathBuf> {
        let mut v = self.fs.paths();
        v.retain(|p| p.extension().is_some_and(|e| e == "kvl"));
        v.sort();
        v
    }

    /// The rows of `verify` that are not ok, on a copy of the store as it is now.
    fn verify(&self) -> Vec<String> {
        let mut env = self.env.clone();
        env.fs = Arc::new(self.fs.snapshot());
        let args = ["verify", "--no-lease", "--format", "csv"].map(String::from);
        let mut out = Vec::new();
        let _ = kvik_cli::run(&args, Some(self.dir.clone()), env, &mut out);
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("derived/logdir-"), "{out}");
        out.lines()
            .skip(1)
            .filter(|l| !l.contains(",ok,"))
            .map(String::from)
            .collect()
    }
}

const BATCHES: i64 = 3;

fn value(i: i64) -> f64 {
    1_000.25 + i as f64
}

/// Seals groups of batches until one lies whole in a segment that is not the first or last, then damages batch `k` of
/// it and opens the store with its maintenance on, which meets the damage and rebuilds the segment.
fn rebuilt(k: i64) -> (Rig, Store) {
    let clock = ManualClock::new(Timestamp(T0));
    let fs = MemFs::new();
    let mut env = Env::test(clock.clone());
    env.fs = Arc::new(fs.clone());
    env.background_timers = false;
    let r = Rig {
        fs,
        clock,
        env,
        dir: "store".into(),
    };
    let s = r.open(false);
    let kind = Kind::Gauge {
        value: ValueType::F64,
    };
    let id = block_on(s.define_series(SeriesSpec::new("site/meter/power", kind, "W"))).unwrap();
    let group = |g: i64| g * BATCHES..(g + 1) * BATCHES;
    let mut g = 0;
    let (path, first) = loop {
        for i in group(g) {
            let at = Timestamp(T0 + i * S);
            block_on(s.emit(&[Reading::new(id, at, Value::F64(value(i)))])).unwrap();
        }
        let last = value(group(g).end - 1);
        r.until("never sealed", &s, || {
            r.sealed().iter().any(|p| r.place(p, last).is_some())
        });
        g += 1;
        // The seal timer may cut a group on a slow host.
        let held = (1..g - 1).find_map(|g| {
            let all = |p: &PathBuf| group(g).all(|i| r.place(p, value(i)).is_some());
            Some((r.sealed().into_iter().find(all)?, group(g).start))
        });
        if let Some(h) = held {
            break h;
        }
    };
    r.until("never clean", &s, || r.verify().is_empty());
    block_on(s.shutdown()).unwrap();
    r.list();
    let at = r.place(&path, value(first + k)).unwrap();
    r.fs.poke(&path, at, &[r.fs.read(&path).unwrap()[at] ^ 0xFF]);
    let damaged = r.fs.read(&path).unwrap();
    assert!(!r.verify().is_empty());
    let s = r.open(true);
    r.until("never rebuilt", &s, || r.fs.read(&path).unwrap() != damaged);
    (r, s)
}

/// The damaged file under its second name is all that is said.
fn kept_alone(rows: &[String]) -> bool {
    matches!(rows, [r] if r.contains(".kvl.damaged-") && r.contains(",kept,warning,A.12,"))
}

#[test]
fn verify_names_only_the_kept_file_after_a_rebuild_with_no_restart() {
    for k in [0, BATCHES - 1] {
        let (r, s) = rebuilt(k);
        r.until("the log directory was never read again", &s, || {
            kept_alone(&r.verify())
        });
        let l = s.losses();
        assert_eq!(l.iter().filter(|l| l.kind == LossKind::DataLost).count(), 1);
        block_on(s.shutdown()).unwrap();
        let mut rows = r.verify();
        // A compaction output still in flight at the stop (Q-7661).
        rows.retain(|l| !(l.starts_with("data/") && l.contains(".kvc.tmp,temp,warning,A.12,")));
        assert!(kept_alone(&rows), "{rows:?}");
    }
}
