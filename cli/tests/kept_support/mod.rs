//! Kept stores (`docs/format.md` A.3; Q-13277): how `tests/kept` holds a store's files, and what the stores hold.
//! Shared by the test that reads them and the example that makes one.

#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::Duration;

use kvik::env::{Env, FixedEntropy, Fs, ManualClock, MemFs, OpenMode};
use kvik::{
    Aggregate, Funnel, Gate, Input, Level, Quality, Reader, Select, SeriesId, Span, TimeRange,
    Timestamp, Value, View, Window,
};
use sha2::{Digest, Sha256};

/// 1 January 2026, the clock when the stores are created.
pub const T0: Timestamp = Timestamp(1_767_225_600_000_000_000);
/// The directory a store has in memory; the lock is held by path.
pub const DIR: &str = "store";
pub const FIRST_ZONE: &str = "Etc/UTC";
pub const ZONE: &str = "Europe/London";
pub const CONSUMER: &str = "alarms";
pub const GATE: &str = "warm";
pub const ALIAS: &str = "site/hall/warmth";
pub const DAYS: i64 = 4;

pub const TEMPERATURE: &str = "site/hall/temperature";
pub const ENERGY: &str = "site/meter/energy";
pub const LEVEL: &str = "site/tank/level";
pub const DOOR: &str = "site/hall/door";
pub const MODE: &str = "site/hall/mode";
pub const NOTE: &str = "site/hall/note";
pub const AMOUNT: &str = "site/meter/amount";
pub const REVISED: &str = "site/meter/revised";
pub const NAMES: [&str; 8] = [
    TEMPERATURE,
    ENERGY,
    LEVEL,
    DOOR,
    MODE,
    NOTE,
    AMOUNT,
    REVISED,
];

struct Unpark(Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

pub fn block_on<F: Future>(f: F) -> F::Output {
    let mut f = std::pin::pin!(f);
    let waker = Waker::from(Arc::new(Unpark(thread::current())));
    let mut cx = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
        thread::park_timeout(Duration::from_secs(1));
    }
}

pub fn sha256(b: &[u8]) -> String {
    Sha256::digest(b)
        .iter()
        .fold(String::new(), |s, x| s + &format!("{x:02x}"))
}

/// One file of a store, by its true length and its bytes without the zeros at its end.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stored {
    pub len: u64,
    pub bytes: Vec<u8>,
}

/// A store's files and directories by path under the store directory, `/` between names.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Image {
    pub dirs: BTreeSet<String>,
    pub files: BTreeMap<String, Stored>,
}

impl Image {
    pub fn of(fs: &MemFs) -> Image {
        let mut image = Image::default();
        for path in fs.paths() {
            let name: Vec<_> = path
                .strip_prefix(DIR)
                .expect("a file outside the store")
                .iter()
                .map(|c| c.to_str().expect("a UTF-8 name"))
                .collect();
            for n in 1..name.len() {
                image.dirs.insert(name[..n].join("/"));
            }
            let mut bytes = fs.read(&path).expect("a listed file");
            let len = bytes.len() as u64;
            bytes.truncate(bytes.iter().rposition(|b| *b != 0).map_or(0, |i| i + 1));
            image.files.insert(name.join("/"), Stored { len, bytes });
        }
        image
    }

    /// The text of `FILES`: a line for each directory, then for each file.
    pub fn list(&self) -> String {
        let mut out = String::new();
        for d in &self.dirs {
            writeln!(out, "dir {d}").unwrap();
        }
        for (name, f) in &self.files {
            writeln!(out, "file {} {} {name}", f.len, sha256(&f.bytes)).unwrap();
        }
        out
    }

    /// The store on a new in-memory file system, every file at its true length and synced.
    pub fn load(&self) -> MemFs {
        let fs = MemFs::new();
        let root = Path::new(DIR);
        fs.create_dir_all(root).unwrap();
        for d in &self.dirs {
            fs.create_dir_all(&root.join(d)).unwrap();
        }
        for (name, f) in &self.files {
            let mut bytes = f.bytes.clone();
            bytes.resize(f.len as usize, 0);
            let file = fs.open(&root.join(name), OpenMode::CreateNew).unwrap();
            file.write_at(&bytes, 0).unwrap();
            file.sync_all().unwrap();
        }
        for d in self.dirs.iter().map(|d| root.join(d)) {
            fs.sync_dir(&d).unwrap();
        }
        fs.sync_dir(root).unwrap();
        fs
    }
}

/// The files of one kept store as they are in the tree, by path under its directory.
pub type Tree = BTreeMap<String, Vec<u8>>;

pub fn read_tree(dir: &Path) -> Tree {
    fn walk(dir: &Path, prefix: &str, out: &mut Tree) {
        for e in std::fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            let name = format!("{prefix}{}", e.file_name().to_str().unwrap());
            if e.file_type().unwrap().is_dir() {
                walk(&e.path(), &format!("{name}/"), out);
            } else {
                out.insert(name, std::fs::read(e.path()).unwrap());
            }
        }
    }
    let mut out = Tree::new();
    walk(dir, "", &mut out);
    out
}

/// The image `tree` holds, when its two lists have the hashes given, and its store files are exactly those `FILES`
/// lists, each with its hash.
pub fn check(tree: &Tree, files_sha256: &str, facts_sha256: &str) -> Result<Image, String> {
    for (name, hash) in [("FILES", files_sha256), ("facts.txt", facts_sha256)] {
        let found = sha256(tree.get(name).ok_or(format!("{name} is missing"))?);
        if found != hash {
            return Err(format!("{name} has SHA-256 {found}, recorded {hash}"));
        }
    }
    let list = std::str::from_utf8(&tree["FILES"]).map_err(|e| e.to_string())?;
    let mut image = Image::default();
    for line in list.lines() {
        if let Some(d) = line.strip_prefix("dir ") {
            image.dirs.insert(d.into());
            continue;
        }
        let fields: Vec<&str> = line.splitn(4, ' ').collect();
        let ["file", len, hash, name] = fields[..] else {
            return Err(format!("FILES: {line}"));
        };
        let bytes = tree
            .get(&format!("store/{name}"))
            .ok_or(format!("{name} is missing"))?;
        let len = len.parse().map_err(|e| format!("FILES: {line}: {e}"))?;
        if bytes.len() as u64 > len {
            let held = bytes.len();
            return Err(format!(
                "{name} holds {held} bytes, its true length is {len}"
            ));
        }
        let found = sha256(bytes);
        if found != hash {
            return Err(format!("{name} has SHA-256 {found}, recorded {hash}"));
        }
        let bytes = bytes.clone();
        image.files.insert(name.into(), Stored { len, bytes });
    }
    let known = |n: &str| {
        n == "FILES"
            || n == "facts.txt"
            || n.strip_prefix("store/")
                .is_some_and(|n| image.files.contains_key(n))
    };
    match tree.keys().find(|n| !known(n)) {
        Some(extra) => Err(format!("{extra} is not listed")),
        None => Ok(image),
    }
}

/// The environment of a process that opens a kept store: its reader ids are not those the store was made with.
pub fn env(fs: &MemFs, clock: &ManualClock, seed: u64) -> Env {
    let mut env = Env::test(clock.clone());
    env.fs = Arc::new(fs.clone());
    env.entropy = Arc::new(FixedEntropy::new(seed));
    env.background_timers = false;
    env
}

/// What `kvik verify --no-lease` prints for the store on `fs`, and whether it passed.
pub fn verify(env: Env) -> (String, bool) {
    let args = ["verify", "--no-lease", "--format", "csv"].map(String::from);
    let mut out = Vec::new();
    let done = kvik_cli::run(&args, Some(PathBuf::from(DIR)), env, &mut out);
    (String::from_utf8(out).unwrap(), done.is_ok())
}

/// The rows of [`verify`] that are not `ok`.
pub fn not_ok(rows: &str) -> Vec<&str> {
    rows.lines()
        .skip(1)
        .filter(|r| !r.contains(",ok,"))
        .collect()
}

pub fn funnel(door: SeriesId) -> Funnel {
    Funnel::facts(Select::Ids(vec![door]))
}

pub fn gate(temperature: SeriesId) -> Gate {
    Gate::levels(Input::value(temperature), [Level::above(22.0).clear(20.0)])
}

fn value(v: &Value) -> String {
    match v {
        Value::F64(v) => format!("f64 {v:?}"),
        Value::Decimal { units, scale } => format!("decimal {units}e-{scale}"),
        Value::State(s) => format!("state {s}"),
        Value::Bool(b) => format!("bool {b}"),
        Value::Text(t) => format!("text {t}"),
        Value::Absent => "absent".into(),
        other => panic!("{other:?}"),
    }
}

fn quality(q: Quality) -> &'static str {
    match q {
        Quality::Good => "good",
        Quality::Estimated => "estimated",
        Quality::Suspect => "suspect",
        Quality::Bad => "bad",
        other => panic!("{other:?}"),
    }
}

/// Every fact of [`NAMES`] in the current and history views up to `until`, one a line under a line for the series and
/// the view: `t`, position, `received_at`, `changed_at`, quality now and as supplied, whether late, and the value. The
/// form is fixed: the kept stores' `facts.txt` are compared with it.
pub fn facts(r: &Reader, until: Timestamp) -> String {
    let mut out = String::new();
    for name in NAMES {
        let id = r.series(name).unwrap().id;
        for (what, view) in [("current", View::Current), ("history", View::History)] {
            writeln!(out, "{name} {what}").unwrap();
            let range = TimeRange::new(Timestamp(0), until);
            for f in r.facts(id, range, view).unwrap() {
                let f = f.unwrap();
                writeln!(
                    out,
                    "{} {}:{} {} {} {} {} {} {}",
                    f.t.0,
                    f.position.generation,
                    f.position.sequence,
                    f.received_at.0,
                    f.changed_at.map_or("-".into(), |c| c.to_string()),
                    quality(f.quality),
                    quality(f.supplied_quality),
                    if f.flags.late { "late" } else { "-" },
                    value(&f.value),
                )
                .unwrap();
            }
        }
    }
    out
}

/// Two aggregates over each of the first [`DAYS`] days, one day a line. The values behind them are small multiples of
/// 1/4, so no order of adding them rounds.
pub fn windows(r: &Reader) -> String {
    let temperature = r.series(TEMPERATURE).unwrap().id;
    let energy = r.series(ENERGY).unwrap().id;
    let mut out = String::new();
    for day in 0..DAYS {
        let from = T0 + Span::from_secs(day * 86_400);
        let w = Window::absolute(TimeRange::new(from, from + Span::from_secs(86_400)));
        let integral = r.window(temperature, w.clone(), Aggregate::Integral);
        let increase = r.window(energy, w, Aggregate::Increase);
        writeln!(
            out,
            "window {day} integral {:?} increase {:?}",
            integral.unwrap().number(),
            increase.unwrap().number()
        )
        .unwrap();
    }
    out
}

/// The text of `facts.txt`: [`facts`] up to `until`, then [`windows`].
pub fn dump(r: &Reader, until: Timestamp) -> String {
    facts(r, until) + &windows(r)
}
