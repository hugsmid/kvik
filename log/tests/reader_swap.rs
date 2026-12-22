//! Readers of a sealed segment replaced, under its own name, by the same segment sealed without the batches it lost
//! (`kvik_log::reseal`): it may be shorter than the file they read before (`format.md` A.9).

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use kvik_log::batch::SegmentIdentity;
use kvik_log::content::Item;
use kvik_log::facts::{FactFlags, FactRow, Quality, Value};
use kvik_log::fs::{Fs, MemFs, OpenMode};
use kvik_log::mark::{MarkSlot, read_mark};
use kvik_log::name::SegmentName;
use kvik_log::reader::{LogReader, ReadEvent, ReaderConfig};
use kvik_log::reseal::plan;
use kvik_log::scan::{ScanLimit, scan};
use kvik_log::store::{NewStore, StoreDir};
use kvik_log::writer::{
    Call, CallSource as _, IngestQueue, LogWriter, MarkSync, SystemClock, WriterConfig,
    create_segment, seal_segment_described,
};

const STORE_ID: [u8; 16] = [4; 16];
const T0: i64 = 1_767_225_600_000_000_000;

fn dir() -> PathBuf {
    PathBuf::from("store")
}

fn cfg() -> WriterConfig {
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

fn segment(file_id: u64, sealed: bool) -> PathBuf {
    let n = SegmentName {
        generation: 0,
        file_id,
        sealed,
    };
    dir().join("log").join(n.to_string())
}

/// The segment under the name it has now.
fn present(fs: &MemFs, file_id: u64) -> PathBuf {
    let p = segment(file_id, true);
    if fs.read(&p).is_some() {
        p
    } else {
        segment(file_id, false)
    }
}

fn mark(fs: &MemFs) -> MarkSlot {
    read_mark(&fs.read(&dir().join("log/MARK")).unwrap(), &STORE_ID)
        .unwrap()
        .unwrap()
        .1
}

fn fact(series_id: u32, t: i64) -> Item {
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
struct Rig {
    fs: MemFs,
    w: LogWriter,
    q: IngestQueue,
    now: Duration,
    t: i64,
    /// Whether the running writer seals; a start does otherwise.
    seals: bool,
}

impl Rig {
    fn new(seals: bool) -> Self {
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
    fn commit(&mut self, n: usize, series: u32) -> MarkSlot {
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
    fn commit_into(&mut self, file_id: u64, n: usize, series: u32) {
        for _ in 0..1000 {
            if self.commit(n, series).file_id >= file_id {
                return;
            }
        }
        panic!("the mark never reached segment {file_id}");
    }

    fn seal(&mut self) {
        for job in self.w.take_seal_jobs(self.now) {
            let r = seal_segment_described(&self.fs, &job, &self.w.halt());
            self.w.seal_done(job, r, self.now);
        }
        assert!(self.w.fault().is_none());
    }

    /// The writer ends and a start seals what it left unsealed.
    fn restart(self) -> MemFs {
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

fn open(fs: &MemFs, now: Duration) -> LogWriter {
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

fn reader(fs: &MemFs, id: u8) -> LogReader {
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
struct Batch {
    offset: u64,
    end: u64,
    first: u64,
    last: u64,
}

fn identity(file_id: u64) -> SegmentIdentity {
    SegmentIdentity {
        store_id: STORE_ID,
        file_id,
        generation: 0,
    }
}

/// The complete batches of segment `file_id`.
fn batches(fs: &MemFs, file_id: u64) -> Vec<Batch> {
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

fn damage(fs: &MemFs, file_id: u64, lost: &[Batch]) {
    let p = present(fs, file_id);
    let bytes = fs.read(&p).unwrap();
    for b in lost {
        let (o, e) = (b.offset as usize, b.end as usize);
        let flipped: Vec<u8> = bytes[o..e].iter().map(|x| x ^ 0x5a).collect();
        fs.poke(&p, o, &flipped);
    }
}

#[expect(dead_code)]
/// Replaces sealed segment `file_id` by its plan ([`plan`]); the new bytes. An unsealed one is sealed by it.
fn swap(fs: &MemFs, file_id: u64) -> Vec<u8> {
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

/// Refreshes until nothing is new.
fn drain(r: &mut LogReader) -> Vec<ReadEvent> {
    let mut out = Vec::new();
    loop {
        let events = r.refresh().unwrap().events;
        if events.is_empty() {
            return out;
        }
        out.extend(events);
    }
}

type Facts = BTreeMap<u64, FactRow>;

/// Applies `events` to the facts taken so far, by sequence.
fn apply(facts: &mut Facts, events: &[ReadEvent]) {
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

fn read_all(fs: &MemFs, id: u8) -> Facts {
    let mut facts = Facts::new();
    apply(&mut facts, &drain(&mut reader(fs, id)));
    facts
}

#[test]
fn a_pass_that_met_a_damaged_tail_under_the_mark_goes_on_after_the_segment_is_sealed_shorter() {
    let mut rig = Rig::new(false);
    let mut follower = reader(&rig.fs, 9);
    let mut taken = Facts::new();
    rig.commit_into(2, 2, 1);
    for _ in 0..12 {
        assert_eq!(rig.commit(2, 1).file_id, 2);
    }
    apply(&mut taken, &drain(&mut follower));
    let tail = batches(&rig.fs, 2).len();
    rig.commit(2, 1);
    damage(&rig.fs, 2, &batches(&rig.fs, 2)[tail..]);
    let met = drain(&mut follower);
    assert!(
        matches!(met[..], [ReadEvent::Corruption { file_id: 2, .. }]),
        "{met:?}"
    );
    // The mark leaves segment 2 with nothing after the damage in it.
    while rig.commit(2, 1).file_id == 2 {
        let b = batches(&rig.fs, 2);
        damage(&rig.fs, 2, &b[tail.min(b.len())..]);
    }
    rig.commit_into(4, 2, 1);
    let fs = rig.restart();
    let sealed = fs.read(&segment(2, true)).unwrap();
    let kept = batches(&fs, 2);
    assert_eq!(kept.len(), tail, "{} bytes", sealed.len());
    let events = drain(&mut follower);
    assert!(
        events.iter().all(|e| matches!(e, ReadEvent::Batch(_))),
        "the start recorded the loss"
    );
    apply(&mut taken, &events);
    assert_eq!(taken, read_all(&fs, 8));
}
