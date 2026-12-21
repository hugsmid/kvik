//! A.8 bit 1 `has_labels`: set at the live writer's seal and at a seal of a segment recovery reopened, only with
//! bit 0, and refused on read without it.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use kvik_log::batch::SegmentIdentity;
use kvik_log::body::{INDEX_HAS_ENTRIES, INDEX_HAS_LABELS, SegmentIndex};
use kvik_log::content::Item;
use kvik_log::directory::catalogue::read_index;
use kvik_log::entries::{Entry, Label, LabelOp};
use kvik_log::facts::{FactFlags, FactRow, Quality, Value};
use kvik_log::fs::{FaultOp, MemFs};
use kvik_log::name::SegmentName;
use kvik_log::scan::{ScanLimit, scan};
use kvik_log::store::{NewStore, StoreDir};
use kvik_log::writer::{
    Call, CallSource as _, IngestQueue, LogWriter, WriterConfig, create_segment,
    seal_segment_described,
};

const STORE_ID: [u8; 16] = [7; 16];
const T0: i64 = 1_767_225_600_000_000_000;
const SEAL: Duration = Duration::from_secs(60);

struct Rig {
    fs: MemFs,
    cfg: WriterConfig,
    w: Option<LogWriter>,
    q: IngestQueue,
    now: Duration,
}

impl Rig {
    fn new() -> Self {
        let cfg = WriterConfig {
            segment_size: 16 << 10,
            max_batch_bytes: 4 << 10,
            disk_critical: 0,
            disk_low_bytes: 0,
            relaxed_limits: true,
            seal_interval: SEAL,
            ..WriterConfig::default()
        };
        let mut r = Rig {
            fs: MemFs::new(),
            q: IngestQueue::new(cfg.ingest_queue, u64::MAX),
            cfg,
            w: None,
            now: Duration::ZERO,
        };
        r.open();
        r
    }

    fn wall(&self) -> i64 {
        T0 + self.now.as_nanos() as i64
    }

    fn open(&mut self) {
        self.w = None;
        let store = StoreDir::open(
            Arc::new(self.fs.clone()),
            &PathBuf::from("store"),
            Some(&NewStore {
                store_id: STORE_ID,
                created_at: T0,
                site_zone: "Etc/UTC".into(),
                tzdata: "2026a".into(),
                software: "kvik test".into(),
            }),
        )
        .unwrap();
        let w = LogWriter::open(
            store,
            self.cfg.clone(),
            Some([1; 16]),
            self.now,
            self.wall(),
        )
        .unwrap();
        assert!(w.fault().is_none());
        self.w = Some(w);
        self.q = IngestQueue::new(self.cfg.ingest_queue, u64::MAX);
        self.maint();
    }

    fn maint(&mut self) {
        let fs = self.fs.clone();
        let (now, wall) = (self.now, self.wall());
        let w = self.w.as_mut().unwrap();
        for _ in 0..2 {
            if let Some(req) = w.segment_request(wall) {
                let r = create_segment(&fs, &req, &w.halt());
                w.segment_created(r);
            }
            for job in w.take_seal_jobs(now) {
                let r = seal_segment_described(&fs, &job, &w.halt());
                w.seal_done(job, r, now);
            }
        }
    }

    fn step(&mut self) {
        let (now, wall) = (self.now, self.wall());
        self.w.as_mut().unwrap().step(now, wall, &mut self.q);
    }

    fn commit(&mut self, items: Vec<Item>) {
        let call = Call::new(items, self.cfg.call_limit()).unwrap();
        self.q.push(call).unwrap();
        for _ in 0..50 {
            if self.q.is_empty() {
                break;
            }
            self.step();
            self.maint();
            self.now += Duration::from_millis(10);
        }
    }

    /// Runs past `seal_interval` so the segment in use is sealed.
    fn seal_in_use(&mut self) {
        self.now += SEAL + Duration::from_secs(1);
        self.step();
        self.maint();
        self.step();
        self.maint();
    }

    /// The A.8 flags of every sealed segment, in `file_id` order.
    fn sealed_flags(&self) -> Vec<u16> {
        let mut segs: Vec<(SegmentName, Vec<u8>)> = self
            .fs
            .paths()
            .into_iter()
            .filter_map(|p| Some((SegmentName::parse(p.file_name()?.to_str()?)?, p.clone())))
            .filter(|(n, _)| n.sealed)
            .map(|(n, p)| (n, self.fs.read(&p).unwrap()))
            .collect();
        segs.sort_by_key(|s| s.0.file_id);
        segs.iter()
            .map(|(n, b)| {
                let id = SegmentIdentity {
                    store_id: STORE_ID,
                    generation: n.generation,
                    file_id: n.file_id,
                };
                let r = scan(b, &id, ScanLimit::End).unwrap();
                r.seal.unwrap().index.flatten().unwrap().flags
            })
            .collect()
    }
}

fn label(id: u32) -> Item {
    Item::from(Entry::Label(Label {
        id,
        from: None,
        items: vec![("group".into(), LabelOp::Set("a".into()))],
    }))
}

fn fact(t: i64) -> Item {
    Item::Fact(FactRow {
        series_id: 1,
        t: T0 + t,
        quality: Quality::Good,
        flags: FactFlags::default(),
        value: Value::F64(0),
        changed_at: None,
    })
}

const BOTH: u16 = INDEX_HAS_ENTRIES | INDEX_HAS_LABELS;

#[test]
fn the_live_writers_seal_sets_bit_1_only_for_a_segment_holding_a_label_change() {
    let mut r = Rig::new();
    r.commit(vec![label(1), label(2)]);
    r.seal_in_use();
    r.commit(vec![Item::from(Entry::Alias {
        id: 1,
        name: "a1".into(),
    })]);
    r.seal_in_use();
    r.commit(vec![fact(0)]);
    r.seal_in_use();
    r.commit(vec![fact(1), label(3)]);
    r.seal_in_use();
    assert_eq!(r.sealed_flags(), vec![BOTH, INDEX_HAS_ENTRIES, 0, BOTH]);
    let mut read: Vec<(u64, u16)> =
        r.fs.paths()
            .into_iter()
            .filter_map(|p| Some((SegmentName::parse(p.file_name()?.to_str()?)?, p.clone())))
            .filter(|(n, _)| n.sealed)
            .map(|(n, p)| (n.file_id, read_index(&r.fs, &p).unwrap().flags))
            .collect();
    read.sort();
    let read: Vec<u16> = read.into_iter().map(|x| x.1).collect();
    assert_eq!(read, r.sealed_flags(), "read_index gives the seal's flags");
}

#[test]
fn a_segment_recovery_cut_short_and_reopened_is_sealed_with_bit_1() {
    let mut r = Rig::new();
    r.commit(vec![label(1)]);
    // The next batch is synced, but its mark write fails: recovery truncates it.
    r.fs.fail_nth(FaultOp::Write, "MARK", 0, io::ErrorKind::Other);
    r.q.push(Call::new(vec![fact(0)], r.cfg.call_limit()).unwrap())
        .unwrap();
    r.step();
    assert!(r.w.as_ref().unwrap().fault().is_some());
    r.w = None;
    r.fs.restart();
    r.open();
    assert!(
        r.w.as_ref().unwrap().start_report().truncated_bytes > 0,
        "recovery cut the segment short"
    );
    assert!(
        r.sealed_flags().is_empty(),
        "nothing sealed before the start"
    );
    r.seal_in_use();
    assert_eq!(r.sealed_flags(), vec![BOTH]);
}

#[test]
fn a_label_change_only_in_the_batch_recovery_cuts_leaves_bit_1_clear() {
    let mut r = Rig::new();
    r.commit(vec![fact(0)]);
    r.fs.fail_nth(FaultOp::Write, "MARK", 0, io::ErrorKind::Other);
    r.q.push(Call::new(vec![label(1)], r.cfg.call_limit()).unwrap())
        .unwrap();
    r.step();
    assert!(r.w.as_ref().unwrap().fault().is_some());
    r.w = None;
    r.fs.restart();
    r.open();
    assert!(r.w.as_ref().unwrap().start_report().truncated_bytes > 0);
    r.seal_in_use();
    assert_eq!(r.sealed_flags().len(), 1);
    assert_eq!(r.sealed_flags()[0] & INDEX_HAS_LABELS, 0);
}

#[test]
fn an_index_with_bit_1_and_without_bit_0_is_invalid() {
    let enc = |flags| {
        SegmentIndex {
            flags,
            records: Vec::new(),
        }
        .encode()
    };
    assert!(SegmentIndex::decode(&enc(INDEX_HAS_LABELS)).is_err());
    assert!(SegmentIndex::decode(&enc(INDEX_HAS_LABELS | 0x100)).is_err());
    for ok in [0, INDEX_HAS_ENTRIES, BOTH, INDEX_HAS_ENTRIES | 0x100] {
        assert_eq!(SegmentIndex::decode(&enc(ok)).unwrap().flags, ok);
    }
}

/// Q-11536: A.8 bits 2 to 15 are reserved, written zero and ignored on read.
#[test]
fn a_reserved_index_flag_bit_is_ignored_on_read() {
    for bit in 2..16 {
        for flags in [0, INDEX_HAS_ENTRIES, BOTH] {
            let idx = SegmentIndex {
                flags: flags | 1 << bit,
                records: Vec::new(),
            };
            let read = SegmentIndex::decode(&idx.encode()).unwrap();
            assert_eq!(read.flags & BOTH, flags, "bit {bit}");
        }
    }
}

#[test]
fn a_segment_below_the_tail_that_recovery_seals_itself_carries_bit_1() {
    let mut r = Rig::new();
    r.commit(vec![label(1)]);
    // The writer moves on past `seal_interval`; the seal job is never run before the crash.
    r.now += SEAL + Duration::from_secs(1);
    r.step();
    r.q.push(Call::new(vec![fact(0)], r.cfg.call_limit()).unwrap())
        .unwrap();
    r.step();
    assert!(
        r.sealed_flags().is_empty(),
        "nothing sealed before the crash"
    );
    r.w = None;
    r.fs.restart();
    r.open();
    assert_eq!(r.w.as_ref().unwrap().start_report().to_seal.len(), 1);
    assert_eq!(r.sealed_flags(), vec![BOTH]);
}
