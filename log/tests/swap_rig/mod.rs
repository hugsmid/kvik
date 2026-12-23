//! A store stepped by hand whose sealed segments are damaged, recorded lost and replaced by their plan
//! (`kvik_log::reseal`).

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use kvik_log::batch::SegmentIdentity;
use kvik_log::content::Item;
use kvik_log::facts::{FactFlags, FactRow, Quality, Value};
use kvik_log::fs::{Fs, MemFs, OpenMode};
use kvik_log::manifest::{LossCause, LostRange, RECORD_LOST_RANGE, encode_record, read_manifest};
use kvik_log::mark::{MarkSlot, read_mark};
use kvik_log::name::SegmentName;
use kvik_log::reader::{FoundFact, LogReader, ReadEvent, ReaderConfig, Wanted, WantedAt};
use kvik_log::reseal::plan;
use kvik_log::scan::{ScanLimit, scan};
use kvik_log::store::{MANIFEST, NewStore, StoreDir};
use kvik_log::writer::{
    Call, CallSource as _, IngestQueue, LogWriter, MarkSync, Position, SystemClock, WriterConfig,
    create_segment, seal_segment_described,
};

pub const STORE_ID: [u8; 16] = [4; 16];
pub const T0: i64 = 1_767_225_600_000_000_000;

pub fn dir() -> PathBuf {
    PathBuf::from("store")
}

pub fn cfg() -> WriterConfig {
    WriterConfig {
        mark_sync: MarkSync::EveryCommit,
        segment_size: 4096,
        max_batch_bytes: 1024,
        disk_critical: 0,
        disk_low_bytes: 0,
        relaxed_limits: true,
        ..WriterConfig::default()
    }
}

pub fn segment(file_id: u64, sealed: bool) -> PathBuf {
    let n = SegmentName {
        generation: 0,
        file_id,
        sealed,
    };
    dir().join("log").join(n.to_string())
}

/// The segment under the name it has now.
pub fn present(fs: &MemFs, file_id: u64) -> PathBuf {
    let p = segment(file_id, true);
    if fs.read(&p).is_some() {
        p
    } else {
        segment(file_id, false)
    }
}

pub fn mark(fs: &MemFs) -> MarkSlot {
    read_mark(&fs.read(&dir().join("log/MARK")).unwrap(), &STORE_ID)
        .unwrap()
        .unwrap()
        .1
}

pub fn fact(series_id: u32, t: i64) -> Item {
    Item::Fact(FactRow {
        series_id,
        t,
        quality: Quality::Good,
        flags: FactFlags::default(),
        value: Value::F64(t as u64),
        changed_at: None,
    })
}

/// A store and its writer, stepped by hand.
pub struct Rig {
    pub fs: MemFs,
    pub w: LogWriter,
    pub q: IngestQueue,
    pub now: Duration,
    pub t: i64,
    /// Whether the running writer seals; a start does otherwise.
    pub seals: bool,
}

impl Rig {
    pub fn new(seals: bool) -> Self {
        let fs = MemFs::new();
        Self {
            w: open(&fs, Duration::ZERO),
            fs,
            q: IngestQueue::new(cfg().ingest_queue, u64::MAX),
            now: Duration::ZERO,
            t: T0,
            seals,
        }
    }

    /// Commits one batch of `n` facts over `series` series; the mark after it.
    pub fn commit(&mut self, n: usize, series: u32) -> MarkSlot {
        let items = (0..n as i64)
            .map(|k| fact(1 + (self.t + k - T0) as u32 % series, self.t + k))
            .collect();
        self.t += n as i64;
        self.q
            .push(Call::new(items, cfg().call_limit()).unwrap())
            .unwrap();
        while !self.q.is_empty() {
            let s = self
                .w
                .step(self.now, T0 + self.now.as_nanos() as i64, &mut self.q);
            assert!(s.done.iter().all(|(_, r)| r.is_ok()));
            if let Some(req) = self.w.segment_request(T0) {
                let r = create_segment(&self.fs, &req, &self.w.halt());
                self.w.segment_created(r);
            }
            if self.seals {
                self.seal();
            }
            self.now += Duration::from_millis(10);
        }
        mark(&self.fs)
    }

    /// Commits batches of `n` facts until the mark is in segment `file_id`.
    pub fn commit_into(&mut self, file_id: u64, n: usize, series: u32) {
        for _ in 0..1000 {
            if self.commit(n, series).file_id >= file_id {
                return;
            }
        }
        panic!("the mark never reached segment {file_id}");
    }

    pub fn seal(&mut self) {
        for job in self.w.take_seal_jobs(self.now) {
            let r = seal_segment_described(&self.fs, &job, &self.w.halt());
            self.w.seal_done(job, r, self.now);
        }
        assert!(self.w.fault().is_none());
    }

    /// The writer ends and a start seals what it left unsealed.
    pub fn restart(self) -> MemFs {
        let Self { fs, w, now, .. } = self;
        drop(w);
        fs.restart();
        let mut w = open(&fs, now);
        for job in w.take_seal_jobs(now) {
            let r = seal_segment_described(&fs, &job, &w.halt());
            w.seal_done(job, r, now);
        }
        assert!(w.fault().is_none());
        fs
    }
}

pub fn open(fs: &MemFs, now: Duration) -> LogWriter {
    let new = NewStore {
        store_id: STORE_ID,
        created_at: T0,
        site_zone: "Etc/UTC".into(),
        tzdata: "2026a".into(),
        software: "kvik test".into(),
    };
    let store = StoreDir::open(Arc::new(fs.clone()), &dir(), Some(&new)).unwrap();
    let w = LogWriter::open(store, cfg(), Some([1; 16]), now, T0 + now.as_nanos() as i64).unwrap();
    assert!(w.fault().is_none());
    w
}

pub fn reader(fs: &MemFs, id: u8) -> LogReader {
    LogReader::open(ReaderConfig::new(
        dir(),
        Arc::new(fs.clone()),
        Arc::new(SystemClock::default()),
        Some([1; 16]),
        [id; 16],
    ))
    .unwrap()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Batch {
    pub offset: u64,
    pub end: u64,
    pub first: u64,
    pub last: u64,
}

pub fn identity(file_id: u64) -> SegmentIdentity {
    SegmentIdentity {
        store_id: STORE_ID,
        file_id,
        generation: 0,
    }
}

/// The complete batches of segment `file_id`.
pub fn batches(fs: &MemFs, file_id: u64) -> Vec<Batch> {
    let bytes = fs.read(&present(fs, file_id)).unwrap();
    scan(&bytes, &identity(file_id), ScanLimit::End)
        .unwrap()
        .batches
        .iter()
        .map(|b| Batch {
            offset: b.offset,
            end: b.end(),
            first: b.commit.first_sequence,
            last: b.commit.last_sequence,
        })
        .collect()
}

pub fn damage(fs: &MemFs, file_id: u64, lost: &[Batch]) {
    let p = present(fs, file_id);
    let bytes = fs.read(&p).unwrap();
    for b in lost {
        let (o, e) = (b.offset as usize, b.end as usize);
        let flipped: Vec<u8> = bytes[o..e].iter().map(|x| x ^ 0x5a).collect();
        fs.poke(&p, o, &flipped);
    }
}

/// Replaces sealed segment `file_id` by its plan ([`plan`]); the new bytes. An unsealed one is sealed by it.
pub fn swap(fs: &MemFs, file_id: u64) -> Vec<u8> {
    let (from, to) = (present(fs, file_id), segment(file_id, true));
    let old = fs.read(&from).unwrap();
    let new = plan(&old, &identity(file_id), &HashMap::new())
        .unwrap()
        .bytes(&old);
    let side = to.with_extension("copy.tmp");
    let f = fs.open(&side, OpenMode::CreateNew).unwrap();
    f.write_at(&new, 0).unwrap();
    f.sync_all().unwrap();
    fs.rename(&side, &to).unwrap();
    if from != to {
        fs.remove_file(&from).unwrap();
    }
    fs.sync_dir(&dir().join("log")).unwrap();
    new
}

/// Records the batches of `lost`, in offset order, as lost: one range for each run of them.
pub fn record(fs: &MemFs, file_id: u64, lost: &[Batch]) {
    for run in lost.chunk_by(|a, b| a.end == b.offset) {
        let (a, z) = (run[0], run[run.len() - 1]);
        let l = LostRange {
            identity: (0, a.first),
            first: (0, a.first),
            last: (0, z.last),
            file_id,
            offset: a.offset,
            length: z.end - a.offset,
            cause: LossCause::Corruption,
            boot_id: [1; 16],
            id_floor: 0,
            time_before: None,
            time_after: None,
            extends: false,
            stamp: None,
            positions: None,
        };
        let path = dir().join(MANIFEST);
        let bytes = fs.read(&path).unwrap();
        let epoch = read_manifest(&bytes, &STORE_ID).unwrap().last_epoch() + 1;
        let f = fs.open(&path, OpenMode::ReadWrite).unwrap();
        let block = encode_record(RECORD_LOST_RANGE, epoch, 0, 0, Some(&l));
        f.write_at(&block, bytes.len() as u64).unwrap();
        f.sync_all().unwrap();
    }
}

pub fn recorded(fs: &MemFs) -> Vec<LostRange> {
    read_manifest(&fs.read(&dir().join(MANIFEST)).unwrap(), &STORE_ID)
        .unwrap()
        .lost_ranges()
        .cloned()
        .collect()
}

pub fn is_lost(ranges: &[LostRange], sequence: u64) -> bool {
    ranges
        .iter()
        .any(|l| l.first.1 <= sequence && sequence <= l.last.1)
}

/// What a range lookup and a lookup of each of `at` find, with what is complete; the recorded ranges are lost.
pub type Found = [(Vec<FoundFact>, Vec<bool>); 2];

pub fn look(r: &mut LogReader, fs: &MemFs, at: &Facts) -> Found {
    let ranges = recorded(fs);
    let lost = |f: u64, a: u64, z: u64| {
        ranges
            .iter()
            .any(|l| l.file_id == f && l.offset <= a && z <= l.offset + l.length)
    };
    let mid = at.values().nth(at.len() / 2).map_or(T0, |r| r.t);
    let wanted: Vec<_> = (0..=8)
        .flat_map(|series_id| {
            [(i64::MIN, i64::MAX), (mid - 9, mid + 9)].map(|(from, to)| Wanted {
                series_id,
                from,
                to,
            })
        })
        .collect();
    let wanted_at: Vec<_> = at
        .iter()
        .map(|(&sequence, r)| WantedAt {
            series_id: r.series_id,
            t: r.t,
            position: Position {
                generation: 0,
                sequence,
            },
        })
        .collect();
    [
        r.lookup(&wanted, &lost).unwrap(),
        r.lookup_at(&wanted_at, &lost).unwrap(),
    ]
    .map(|l| (l.facts, l.complete))
}

/// Refreshes until nothing is new.
pub fn drain(r: &mut LogReader) -> Vec<ReadEvent> {
    let mut out = Vec::new();
    loop {
        let events = r.refresh().unwrap().events;
        if events.is_empty() {
            return out;
        }
        out.extend(events);
    }
}

pub type Facts = BTreeMap<u64, FactRow>;

/// Applies `events` to the facts taken so far, by sequence.
pub fn apply(facts: &mut Facts, events: &[ReadEvent]) {
    for e in events {
        match e {
            ReadEvent::Batch(b) => {
                let mut s = b.first.sequence;
                for item in &b.content.items {
                    if let Item::Fact(r) = item {
                        facts.insert(s, r.clone());
                    }
                    s += item.sequences();
                }
            }
            ReadEvent::Void { above, .. } => {
                facts.split_off(&(above.sequence + 1));
            }
            ReadEvent::Corruption { .. } | ReadEvent::Hole { .. } => {}
        }
    }
}

pub fn read_all(fs: &MemFs, id: u8) -> Facts {
    let mut facts = Facts::new();
    apply(&mut facts, &drain(&mut reader(fs, id)));
    facts
}
