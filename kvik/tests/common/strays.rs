//! A store with small segments, driven to compact and release them, and the copies of its sealed segments put beside
//! them (`docs/format.md` A.12).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use kvik::env::{Fs, OpenMode};
use kvik::{Health, OpenError, Reader, ReaderConfig, Reason, SeriesId, Store, StoreConfig};
use kvik_log::fs::aside_name;
use kvik_log::name::SegmentName;

use super::block_on;
use super::durable::{World, gauge, num};
use super::settle::settle_retrying;

pub const HOLD: Duration = Duration::from_secs(3_600);
const SEAL: Duration = Duration::from_millis(20);
/// Most release turns before a segment counts as never released: under load a turn may end before the job acted.
pub const TURNS: u32 = 200;

pub struct Rig {
    pub w: World,
    pub config: StoreConfig,
    pub store: Option<Store>,
    pub series: Vec<SeriesId>,
    /// The files put in the log directory that lie where they were put, with their bytes; see [`Rig::look`].
    pub copies: BTreeMap<SegmentName, Vec<u8>>,
    /// Those a seal has moved aside since, by the name they have now.
    pub aside: BTreeMap<String, Vec<u8>>,
    /// Every segment seen sealed, with its bytes.
    pub sealed: BTreeMap<SegmentName, Vec<u8>>,
    next: i64,
    /// The highest file id at the last start, above which the writer takes its next ones.
    floor: u64,
}

impl Rig {
    pub fn new(name: &str) -> Rig {
        let w = World::new(name);
        let mut config = w.config();
        config.log.min_sync_interval = Duration::ZERO;
        config.log.release_after = Some(HOLD);
        config.log.seal_interval = SEAL;
        config.compaction.enabled = true;
        let store = block_on(Store::open(config.clone())).unwrap();
        let series = ["a/b/c", "a/b/d", "a/b/e"]
            .map(|n| block_on(store.define_series(gauge(n))).unwrap())
            .to_vec();
        Rig {
            w,
            config,
            store: Some(store),
            series,
            copies: BTreeMap::new(),
            aside: BTreeMap::new(),
            sealed: BTreeMap::new(),
            next: 0,
            floor: 0,
        }
    }

    /// A rig with `n` segments sealed, its store running.
    pub fn with_sealed(name: &str, n: usize) -> Rig {
        let mut r = Rig::new(name);
        for _ in 0..n {
            r.seal();
        }
        r
    }

    pub fn store(&self) -> &Store {
        self.store.as_ref().unwrap()
    }

    pub fn path(&self, n: SegmentName) -> PathBuf {
        self.log().join(n.to_string())
    }

    pub fn is_there(&self, n: SegmentName) -> bool {
        self.w.fs.read(&self.path(n)).is_some()
    }

    /// Every segment file of the log by name, copies included.
    pub fn names(&self) -> Vec<SegmentName> {
        let log = self.log();
        let mut v: Vec<_> = self
            .w
            .fs
            .paths()
            .iter()
            .filter(|p| p.starts_with(&log))
            .filter_map(|p| SegmentName::parse(p.file_name()?.to_str()?))
            .collect();
        v.sort_by_key(|n| (n.file_id, n.generation));
        v
    }

    /// The log's own sealed segments now, lowest first; their bytes are kept.
    pub fn segments(&mut self) -> Vec<SegmentName> {
        self.look();
        let v: Vec<_> = self
            .names()
            .into_iter()
            .filter(|n| n.sealed && !self.copies.contains_key(n))
            .collect();
        for n in &v {
            if let Some(b) = self.w.fs.read(&self.path(*n)) {
                self.sealed.entry(*n).or_insert(b);
            }
        }
        v
    }

    pub fn top(&self) -> u64 {
        self.names().last().map_or(0, |n| n.file_id)
    }

    /// The first free id above the highest sealed segment: a reader's open ends its look a few absent ids above the mark
    /// (Q-12819), and unsealed files that starts left may lie higher.
    pub fn above_sealed(&self) -> u64 {
        let names = self.names();
        let sealed = names.iter().rfind(|n| n.sealed).unwrap().file_id;
        (sealed + 1..)
            .find(|id| names.iter().all(|n| n.file_id != *id))
            .unwrap()
    }

    /// Ten readings, and a wait until the segment that holds them is sealed.
    pub fn seal(&mut self) {
        let facts: Vec<_> = (self.next..self.next + 10)
            .map(|i| num(self.series[0], i, i as f64))
            .collect();
        self.next += 10;
        self.sealing(|s| {
            block_on(s.emit(&facts)).unwrap();
        });
    }

    /// `emit`, which commits something, and a wait until the segment that holds it is sealed.
    pub fn sealing<T>(&mut self, emit: impl FnOnce(&Store) -> T) -> T {
        let before = self.segments().last().map(|n| n.file_id);
        let out = emit(self.store());
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.segments().last().map(|n| n.file_id) <= before {
            assert!(Instant::now() < deadline, "no sealed segment");
            std::thread::sleep(Duration::from_millis(2));
        }
        out
    }

    /// Takes in what seals did to the files put: each has its bytes, under its own name or one a seal gave it.
    pub fn look(&mut self) {
        let displaced: Vec<_> = self
            .copies
            .iter()
            .filter(|(n, b)| self.w.fs.read(&self.path(**n)).as_ref() != Some(b))
            .map(|(n, _)| *n)
            .collect();
        for n in displaced {
            let bytes = self.copies.remove(&n).unwrap();
            let name = (0..8)
                .map(|k| aside_name(&n.to_string(), k))
                .find(|a| {
                    !self.aside.contains_key(a)
                        && self.w.fs.read(&self.log().join(a)).as_ref() == Some(&bytes)
                })
                .unwrap_or_else(|| panic!("the file put at {n} is lost"));
            self.aside.insert(name, bytes);
        }
        for (name, b) in &self.aside {
            assert!(
                self.w.fs.read(&self.log().join(name)).as_ref() == Some(b),
                "{name}"
            );
        }
    }

    fn log(&self) -> PathBuf {
        Path::new(&self.w.dir).join("log")
    }

    /// The file ids the running writer has issued and not sealed: the one in use and the one created ahead, waited for.
    pub fn unsealed(&self) -> [u64; 2] {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let names = self.names();
            let open: Vec<_> = names.iter().filter(|n| !n.sealed).collect();
            if let [a, b] = open[..] {
                return [a.file_id, b.file_id];
            }
            assert!(Instant::now() < deadline, "unsealed: {open:?}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// The `k`th id the running writer seals next: the one in use, the one created ahead, then those to come.
    pub fn next_id(&self, k: u64) -> u64 {
        let [in_use, ahead] = self.unsealed();
        match k {
            0 => in_use,
            1 => ahead,
            _ => ahead.max(self.floor) + k - 1,
        }
    }

    pub fn put(&mut self, n: SegmentName, bytes: &[u8]) {
        let path = self.path(n);
        let f = self.w.fs.open(&path, OpenMode::CreateNew).unwrap();
        f.write_at(bytes, 0).unwrap();
        f.sync_all().unwrap();
        self.w.fs.sync_dir(path.parent().unwrap()).unwrap();
        self.copies.insert(n, bytes.to_vec());
    }

    /// Puts a copy of `original` under `file_id`.
    pub fn copy(&mut self, original: SegmentName, file_id: u64) -> SegmentName {
        self.segments();
        let bytes = self.sealed[&original].clone();
        let n = SegmentName {
            file_id,
            ..original
        };
        self.put(n, &bytes);
        n
    }

    pub fn close(&mut self) {
        if let Some(s) = self.store.take() {
            block_on(s.shutdown()).unwrap();
        }
    }

    pub fn try_open(&mut self) -> Result<(), OpenError> {
        self.close();
        self.floor = self.top();
        self.store = Some(block_on(Store::open(self.config.clone()))?);
        Ok(())
    }

    pub fn reopen(&mut self) {
        self.try_open().unwrap();
    }

    pub fn try_reader(&self) -> Result<Reader, OpenError> {
        // The store's own entropy: a fresh test source would give each reader the same lease name.
        Reader::open(ReaderConfig::new(&self.w.dir).env(self.config.env.clone()))
    }

    pub fn settle(&mut self) {
        settle_retrying(|| self.store().settle());
        self.segments();
    }

    /// A start with the clock moved past the release hold and the job's grace, and the release turns it runs: a
    /// segment's record and its unlink take a start each. The clock also passes the expiry of the leases readers
    /// left, which are removed here as a writer that ran on would.
    pub fn release_turn(&mut self) {
        self.release_turn_after(1);
    }

    /// The `turn`th in a row: each waits longer than the one before for the job to stand still.
    fn release_turn_after(&mut self, turn: u32) {
        self.close();
        self.w.clock.advance(2 * HOLD);
        let leases = Path::new(&self.w.dir).join("leases");
        for p in self.w.fs.paths() {
            if p.starts_with(&leases) {
                self.w.fs.remove_file(&p).unwrap();
            }
        }
        self.reopen();
        self.w.clock.advance(2 * HOLD + Duration::from_secs(1));
        self.quiet(12 + turn);
    }

    /// Release turns until every segment but the highest sealed one is released.
    pub fn release_all(&mut self) {
        for turn in 1..=TURNS {
            self.release_turn_after(turn);
            let why = self.store().stats().maintenance.awaiting_release;
            if self.segments().len() <= 1 && why.is_none_or(|w| w == "Order") {
                return;
            }
        }
        let m = self.store().stats().maintenance;
        panic!("{:?} not released: {m:?}", self.segments());
    }

    /// Wakes the job, and waits until it neither reads nor writes and its release figures stand still for `still` looks:
    /// a merge under way comes before a release, and a stop throws it away. Where each of a merge's hundreds of short
    /// waits lasts a tick of 15.6 ms, as on Windows, it takes seconds.
    fn quiet(&mut self, still: u32) {
        self.settle();
        let (mut last, mut same) = (None, 0);
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            let m = self.store().stats().maintenance;
            let now = (
                (m.bytes_read, m.bytes_written, m.work_time),
                m.released_segments,
                m.awaiting_release_bytes,
                m.awaiting_release,
            );
            same = if last.as_ref() == Some(&now) {
                same + 1
            } else {
                0
            };
            if same >= still {
                break;
            }
            last = Some(now);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Compacts and releases until `n` is gone.
    pub fn release(&mut self, n: SegmentName) {
        self.settle();
        for turn in 1..=TURNS {
            if !self.is_there(n) {
                return;
            }
            self.release_turn_after(turn);
        }
        panic!("{n} not released: {:?}", self.store().stats().maintenance);
    }

    /// The strays the store's health names, in order.
    pub fn named_strays(&self) -> Vec<String> {
        strays_in(&self.store().health())
    }

    /// The names the files put have now, as health gives them.
    pub fn copy_names(&mut self) -> Vec<String> {
        self.look();
        let put = self.copies.keys().map(|n| n.to_string());
        let mut v: Vec<_> = put
            .chain(self.aside.keys().cloned())
            .map(|n| format!("log/{n}"))
            .collect();
        v.sort();
        v
    }

    /// Waits until health names the files put, and no other, by the names they have now.
    pub fn wait_named(&mut self) {
        self.wait_until(|named, put| named == put);
    }

    /// Waits until health names nothing but files put, by the names they have now.
    pub fn wait_none_other_named(&mut self) {
        self.wait_until(|named, put| named.iter().all(|n| put.contains(n)));
    }

    fn wait_until(&mut self, agree: impl Fn(&[String], &[String]) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !agree(&self.named_strays(), &self.copy_names()) {
            let (named, put) = (self.named_strays(), self.copy_names());
            assert!(Instant::now() < deadline, "{named:?}, put {put:?}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Every file put is there with its bytes, under the name it was given.
    pub fn copies_unchanged(&mut self) {
        self.look();
        assert_eq!(self.aside.keys().collect::<Vec<_>>(), [""; 0]);
    }
}

fn strays_in(h: &Health) -> Vec<String> {
    let reasons = match h {
        Health::Degraded { reasons } | Health::ReadOnly { reasons, .. } => &reasons[..],
        _ => &[],
    };
    let mut v: Vec<_> = reasons
        .iter()
        .filter_map(|r| match r {
            Reason::StrayFile { file } => Some(file.clone()),
            _ => None,
        })
        .collect();
    v.sort();
    v
}
