//! The queue kept from step to step against the one worked out from the whole catalogue at every step (Q-12793): two
//! stores and buckets given the same history and the same faults, in lockstep. The faults are also local segments that are
//! gone or damaged, losses that name them and copies judged in the bucket.

mod upload_support;

use std::time::Duration;

use kvik_backup::fake::{TestEnvelope, block_on};
use kvik_backup::keys::Keys;
use kvik_backup::upload::{BackupDriver, Step, Uploader};
use kvik_files::catalogue::{Catalogue, FileEntry, Tier};
use kvik_files::desc::{FileClass, FileDescription, kind};
use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
use kvik_files::record::{
    Acknowledgement, Body, OUTCOME_REBUILT_IN_PLACE, Publish, Record, Restated,
};
use kvik_files::residence::{RELEASED_DEEP, Residence};
use kvik_files::tier::CopyVerified;
use kvik_log::fs::{Fs, OpenMode};
use kvik_log::manifest::{LossCause, LostRange};
use kvik_log::name::SegmentName;
use kvik_sink_api::SinkError;
use proptest::prelude::*;
use proptest::sample::Index;
use upload_support::*;

#[derive(Clone, Copy, Debug)]
enum Kill {
    Restart,
    PowerLoss,
    Drop,
}

#[derive(Clone, Debug)]
enum Op {
    Seal(Vec<usize>),
    Publish(usize),
    Merge(usize),
    Restate(Index),
    Release(Index),
    CopyAgain(Index),
    /// A segment not yet copied is gone, or damaged, with a finding or none.
    Break(Index, Option<bool>),
    Mend,
    Lose(Index),
    Judge(Index, Reason),
    Steps(usize),
    Fail(u64, SinkError),
    LoseReply(u64),
    Kill(Kill),
    CrashManifest(usize, Kill),
    Detach,
    Attach,
}

fn kill() -> impl Strategy<Value = Kill> {
    prop_oneof![Just(Kill::Restart), Just(Kill::PowerLoss), Just(Kill::Drop)]
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => (1usize..300).prop_map(|n| Op::Seal(vec![n])),
        1 => prop::collection::vec(1usize..100, 2..5).prop_map(Op::Seal),
        2 => (1usize..300).prop_map(Op::Publish),
        1 => (1usize..300).prop_map(Op::Merge),
        2 => any::<Index>().prop_map(Op::Restate),
        1 => any::<Index>().prop_map(Op::Release),
        1 => any::<Index>().prop_map(Op::CopyAgain),
        3 => (any::<Index>(), any::<Option<bool>>()).prop_map(|(i, d)| Op::Break(i, d)),
        1 => Just(Op::Mend),
        2 => any::<Index>().prop_map(Op::Lose),
        1 => (any::<Index>(), prop_oneof![Just(Reason::LostInBucket), Just(Reason::DamagedInDeep)])
            .prop_map(|(i, r)| Op::Judge(i, r)),
        5 => (1usize..12).prop_map(Op::Steps),
        2 => (0u64..6, prop_oneof![
            Just(SinkError::Transient { reason: "t".into() }),
            Just(SinkError::Busy { queued: 1 }),
            Just(SinkError::HashMismatch { key: "k".into() }),
        ]).prop_map(|(o, e)| Op::Fail(o, e)),
        1 => (0u64..6).prop_map(Op::LoseReply),
        1 => kill().prop_map(Op::Kill),
        1 => (0usize..6, kill()).prop_map(|(n, k)| Op::CrashManifest(n, k)),
        1 => Just(Op::Detach),
        2 => Just(Op::Attach),
    ]
}

/// One store, its bucket and its driver; `recomputing` for the old queue.
struct Side {
    h: Harness,
    d: Option<Driver>,
    now: Duration,
    recomputing: bool,
    /// The segments broken, with their whole bytes.
    broken: Vec<(FileDescription, Vec<u8>)>,
}

impl Side {
    fn new(recomputing: bool) -> Self {
        let mut s = Self {
            h: Harness::new(),
            d: None,
            now: Duration::ZERO,
            recomputing,
            broken: Vec::new(),
        };
        s.attach();
        s
    }

    fn attach(&mut self) {
        if self.d.is_none() {
            let d = self.h.driver();
            self.d = Some(if self.recomputing { d.recomputing() } else { d });
        }
    }

    /// A step's outcome and the progress after it; `None` with no driver.
    fn step(&mut self) -> Option<(Step, String)> {
        let d = self.d.as_mut()?;
        let s = block_on(d.step(self.now));
        if let Step::Retry { after, .. } = &s {
            self.now += *after;
        }
        let said = format!("{s:?} {:?}", d.progress());
        Some((s, said))
    }

    fn catalogue(&self) -> Catalogue {
        lock(&self.h.app()).catalogue().clone()
    }

    fn append(&self, body: Body) {
        lock(&self.h.app()).append(body, T0).unwrap();
    }

    fn live(&self, k: u8) -> Vec<FileEntry> {
        let c = self.catalogue();
        let mut v: Vec<FileEntry> = c
            .live()
            .filter(|e| e.description.kind == k)
            .cloned()
            .collect();
        v.sort_by_key(|e| e.description.range);
        v
    }

    /// The live segments no compacted file counts and no record releases.
    fn free(&self) -> Vec<FileEntry> {
        let c = self.catalogue();
        let mut v = self.live(kind::LOG_SEGMENT);
        v.retain(|e| {
            let f = e.description.file_ref();
            c.naming(f).next().is_none() && !c.released().contains_key(&f)
        });
        v
    }

    fn seal(&mut self, lens: &[usize]) {
        let d = lens.iter().map(|n| self.h.write_segment(*n)).collect();
        self.append(Body::Sealed(d));
    }

    fn publish(&mut self, len: usize) {
        if let Some(e) = self.free().first() {
            self.h.publish(len, &e.description);
        }
    }

    /// Damages the local file of a segment with no verified copy, or takes it away for `None`.
    fn break_one(&mut self, i: Index, damaged: Option<bool>) {
        let mut owed = self.live(kind::LOG_SEGMENT);
        owed.retain(|e| {
            !e.verified.contains(&Tier::Deep)
                && self.broken.iter().all(|b| b.0 != e.description)
                && self
                    .h
                    .fs
                    .open(&self.segment_path(&e.description), OpenMode::Read)
                    .is_ok()
        });
        if owed.is_empty() {
            return;
        }
        let d = owed[i.index(owed.len())].description.clone();
        let f = self
            .h
            .fs
            .open(&self.segment_path(&d), OpenMode::Read)
            .unwrap();
        let whole = kvik_log::fs::read_exact(&*f, 0, f.len().unwrap()).unwrap();
        self.h.put_local(&d, damaged.map(|_| &b"damaged"[..]));
        if damaged == Some(true) {
            self.judge(&d, Reason::DamagedOnHot);
        }
        self.broken.push((d, whole));
    }

    fn mend(&mut self) {
        for (d, whole) in std::mem::take(&mut self.broken) {
            self.h.put_local(&d, Some(&whole));
        }
    }

    fn judge(&self, d: &FileDescription, reason: Reason) {
        let q = Quarantine {
            file: d.clone(),
            reason,
            copy_tried: CopyTried::None,
        };
        self.append(q.to_body());
    }

    fn judge_copy(&mut self, i: Index, reason: Reason) {
        let mut copied: Vec<FileEntry> = self.catalogue().live().cloned().collect();
        copied.retain(|e| e.verified.contains(&Tier::Deep));
        if !copied.is_empty() {
            self.judge(&copied[i.index(copied.len())].description, reason);
        }
    }

    /// The positions of a segment recorded lost.
    fn lose(&mut self, i: Index) {
        let live = self.live(kind::LOG_SEGMENT);
        if live.is_empty() {
            return;
        }
        let (first, last) = live[i.index(live.len())].description.range.unwrap();
        self.append(Body::LostRange(LostRange {
            positions: None,
            identity: first,
            first,
            last,
            file_id: 0,
            offset: 0,
            length: 0,
            cause: LossCause::Corruption,
            boot_id: [2; 16],
            id_floor: 0,
            time_before: None,
            time_after: None,
            extends: false,
            stamp: None,
        }));
    }

    /// Two neighbours merged into one; the inputs leave the device.
    fn merge(&mut self, len: usize) {
        let live = self.live(kind::COMPACTED);
        let Some(two) = live.windows(2).find(|p| {
            let (a, b) = (p[0].description.range, p[1].description.range);
            a.is_some_and(|a| b.is_some_and(|b| a.1.1 + 1 == b.0.1))
        }) else {
            return;
        };
        let mut inputs: Vec<FileDescription> = two.iter().map(|e| e.description.clone()).collect();
        let range = (inputs[0].range.unwrap().0, inputs[1].range.unwrap().1);
        inputs.sort_by_key(FileDescription::file_ref);
        let file_id = self.h.segments.len() as u64 + 1;
        let content: Vec<u8> = (0..len).map(|i| (i as u64 ^ file_id) as u8).collect();
        let d = FileDescription {
            kind: kind::COMPACTED,
            class: FileClass::Current,
            generation: 0,
            file_id,
            range: Some(range),
            hash: sha256(&content),
            inputs: inputs.iter().map(FileDescription::file_ref).collect(),
        };
        let data = self.h.dir.join(kvik_files::name::DATA_DIR);
        self.write(
            &data.join(kvik_files::name::compacted(0, file_id)),
            &content,
        );
        self.h.segments.push((d.clone(), content));
        let n = range.1.1 - range.0.1 + 1;
        let layout = kvik_files::layout::CompactedLayout {
            file_id,
            level: 1,
            period_start: 0,
            period_len: 86_400_000_000_000,
            run_id: file_id,
            run_count: 1,
            min_t: 0,
            max_reach: 0,
            first_commit_time: 1,
            last_commit_time: 2,
            fact_count: n,
            positions: vec![(0, n)],
            has_entries: false,
            has_set_aside: false,
            complete: true,
            name_range: None,
        };
        self.append(Body::Publish(Publish {
            left_out: Vec::new(),
            layouts: vec![layout],
            published: vec![d],
            retired: inputs.clone(),
        }));
        for i in &inputs {
            let path = data.join(kvik_files::name::compacted(0, i.file_id));
            self.h.fs.remove_file(&path).unwrap();
        }
        self.h.fs.sync_dir(&data).unwrap();
    }

    fn write(&self, path: &std::path::Path, bytes: &[u8]) {
        let f = self.h.fs.open(path, OpenMode::CreateNew).unwrap();
        f.write_at(bytes, 0).unwrap();
        f.sync_all().unwrap();
        self.h.fs.sync_dir(path.parent().unwrap()).unwrap();
    }

    fn segment_path(&self, d: &FileDescription) -> std::path::PathBuf {
        let name = SegmentName {
            generation: d.generation,
            file_id: d.file_id,
            sealed: true,
        };
        self.h.dir.join("log").join(name.to_string())
    }

    /// A segment rebuilt in place without its first position, so that its place in the queue changes.
    fn restate(&mut self, i: Index) {
        let mut free = self.free();
        free.retain(|e| e.description.range.is_some_and(|(a, z)| a.1 < z.1));
        if free.is_empty() {
            return;
        }
        let e = &free[i.index(free.len())];
        let old = &e.description;
        let content = vec![e.restatement as u8; 20 + e.restatement as usize];
        let d = FileDescription {
            hash: sha256(&content),
            range: old.range.map(|(a, z)| ((a.0, a.1 + 1), z)),
            ..old.clone()
        };
        let path = self.segment_path(old);
        self.h.fs.remove_file(&path).unwrap();
        self.write(&path, &content);
        self.append(Body::Acknowledgement(Acknowledgement {
            outcome: Some(OUTCOME_REBUILT_IN_PLACE),
            restated: Some(Restated {
                restatement: e.restatement + 1,
                description: d,
            }),
            ..Acknowledgement::default()
        }));
    }

    /// A compacted segment with a verified copy leaves the device.
    fn release(&mut self, i: Index) {
        let c = self.catalogue();
        let mut held = self.live(kind::LOG_SEGMENT);
        held.retain(|e| {
            let f = e.description.file_ref();
            e.verified.contains(&Tier::Deep)
                && c.naming(f).next().is_some()
                && !c.released().contains_key(&f)
        });
        if held.is_empty() {
            return;
        }
        let d = held[i.index(held.len())].description.clone();
        let path = self.segment_path(&d);
        self.append(
            Residence {
                segments: vec![d],
                residence: RELEASED_DEEP,
            }
            .to_body(),
        );
        self.h.fs.remove_file(&path).unwrap();
        self.h.fs.sync_dir(path.parent().unwrap()).unwrap();
    }

    fn copy_again(&mut self, i: Index) {
        let mut copied: Vec<FileEntry> = self.catalogue().files().cloned().collect();
        copied.retain(|e| e.verified.contains(&Tier::Deep));
        if !copied.is_empty() {
            self.append(copy_again(&copied[i.index(copied.len())]));
        }
    }

    fn kill(&mut self, k: Kill) {
        let attached = self.d.take().is_some();
        match k {
            Kill::Restart => self.h.fs.restart(),
            Kill::PowerLoss => {
                self.h.fs.restart();
                self.h.fs.power_loss();
            }
            Kill::Drop => {}
        }
        self.h.reopen();
        if attached {
            self.attach();
        }
    }
}

fn copy_again(e: &FileEntry) -> Body {
    CopyVerified {
        file: e.description.clone(),
        tier: Tier::Deep,
        copy: e.deep.clone().unwrap(),
    }
    .to_body()
}

struct Pair {
    kept: Side,
    old: Side,
    seen: usize,
    /// A copy was judged: its file may never go up again: uploads can end in its failure, and nothing above it count.
    judged: bool,
}

impl Pair {
    fn new() -> Self {
        Self {
            kept: Side::new(false),
            old: Side::new(true),
            seen: 0,
            judged: false,
        }
    }

    fn both(&mut self, mut f: impl FnMut(&mut Side)) {
        f(&mut self.kept);
        f(&mut self.old);
    }

    /// One step of each, held equal: the step, the progress, the sink calls and the puts and appends in order.
    fn step(&mut self) -> Option<Step> {
        let (kept, old) = (self.kept.step(), self.old.step());
        let said = |s: &Option<(Step, String)>| s.as_ref().map(|s| s.1.clone());
        assert_eq!(said(&kept), said(&old));
        self.same();
        kept.map(|s| s.0)
    }

    fn same(&mut self) {
        assert_eq!(self.kept.h.ops(), self.old.h.ops());
        let (a, b) = (lock(&self.kept.h.sink.log), lock(&self.old.h.sink.log));
        assert_eq!(a.events[self.seen..], b.events[self.seen..]);
        assert_eq!(a.violations, Vec::<String>::new());
        self.seen = a.events.len();
    }

    fn play(&mut self, op: &Op) {
        match op {
            Op::Seal(lens) => self.both(|s| s.seal(lens)),
            Op::Publish(n) => self.both(|s| s.publish(*n)),
            Op::Merge(n) => self.both(|s| s.merge(*n)),
            Op::Restate(i) => self.both(|s| {
                s.mend();
                s.restate(*i);
            }),
            Op::Release(i) => self.both(|s| {
                s.mend();
                s.release(*i);
            }),
            Op::Break(i, d) => self.both(|s| s.break_one(*i, *d)),
            Op::Mend => self.both(Side::mend),
            Op::Lose(i) => self.both(|s| s.lose(*i)),
            Op::Judge(i, r) => {
                self.judged = true;
                self.both(|s| s.judge_copy(*i, *r));
            }
            Op::CopyAgain(i) => self.both(|s| s.copy_again(*i)),
            Op::Steps(n) => {
                for _ in 0..*n {
                    self.step();
                }
            }
            Op::Fail(at, e) => {
                self.both(|s| s.h.fault_at(s.h.ops() + at, Fault::Fail(e.clone())));
            }
            Op::LoseReply(at) => self.both(|s| s.h.fault_at(s.h.ops() + at, Fault::LoseReply)),
            Op::Kill(k) => self.both(|s| s.kill(*k)),
            Op::CrashManifest(n, k) => {
                self.both(|s| s.h.fs.crash_after(*n));
                for _ in 0..20 {
                    if !matches!(self.step(), Some(Step::Progress | Step::Retry { .. })) {
                        break;
                    }
                }
                self.both(|s| {
                    s.h.fs.restart();
                    s.kill(*k);
                });
            }
            Op::Detach => self.both(|s| s.d = None),
            Op::Attach => self.both(Side::attach),
        }
    }

    fn finish(&mut self) {
        self.both(|s| {
            s.h.heal();
            s.mend();
            s.attach();
        });
        let (mut failures, mut idle) = (0, false);
        for _ in 0..10_000 {
            match self.step() {
                Some(Step::Progress | Step::Retry { .. }) => {}
                // The failure of a segment since mended is told once.
                Some(Step::Failed(_)) if failures < 3 => failures += 1,
                s => {
                    idle = matches!(s, Some(Step::Idle));
                    assert!(idle || self.judged, "{s:?}");
                    break;
                }
            }
        }
        let p = self.kept.d.as_ref().unwrap().progress();
        if idle {
            assert_eq!((p.queued_files, p.queued_bytes), (0, 0));
        }
        if !self.judged {
            let segments = self.kept.live(kind::LOG_SEGMENT);
            let last = segments.last().and_then(|e| e.description.range);
            assert_eq!(p.backed_up_through, last.map(|r| r.1));
        }
        assert_eq!(
            self.kept.h.sink.mem.objects(),
            self.old.h.sink.mem.objects()
        );
        assert_eq!(self.kept.h.records(), self.old.h.records());
        assert_eq!(self.kept.h.events(), self.old.h.events());
    }
}

proptest! {
    #[test]
    fn the_kept_queue_uploads_the_same_objects_in_the_same_order_as_the_old_queue_for_any_history(
        ops in prop::collection::vec(op(), 0..40)
    ) {
        let mut p = Pair::new();
        for op in &ops {
            p.play(op);
        }
        p.finish();
    }
}

#[test]
fn a_record_written_above_the_last_synced_epoch_is_not_taken() {
    let mut h = Harness::new();
    let d = h.seal(10);
    let never = FileDescription {
        file_id: 99,
        ..d.clone()
    };
    let mut port = h.port();
    port.phantom = Some(Record::new(1_000, 0, T0, Body::Sealed(vec![never])));
    let mut u = Uploader::new(
        h.sink.clone(),
        TestEnvelope::new(KEY),
        Keys::new(ID),
        h.local(),
        port,
        cfg(),
    );
    let mut now = Duration::ZERO;
    run_idle(&mut u, &mut now);
    h.seal(10);
    run_idle(&mut u, &mut now);
    assert_eq!(u.progress().queued_files, 0);
    assert_eq!(u.progress().backed_up_through, Some((0, 20)));
    drop(u);
    h.check_done();
}

#[test]
fn a_file_verified_again_later_holds_backed_up_through_back_until_that_record_is_up() {
    let mut h = Harness::new();
    h.seal(10);
    let mut d = h.driver();
    let mut now = Duration::ZERO;
    run_idle(&mut d, &mut now);
    assert_eq!(d.progress().backed_up_through, Some((0, 10)));
    let app = h.app();
    let again = {
        let mut app = lock(&app);
        let body = copy_again(app.catalogue().live().next().unwrap());
        app.append(body, T0).unwrap()
    };
    let key = Keys::new(ID).record(0, again);
    for _ in 0..20 {
        assert!(matches!(block_on(d.step(now)), Step::Progress));
        let up = h.puts_of(&key) == 1;
        let through = d.progress().backed_up_through;
        assert_eq!(through, up.then_some((0, 10)), "uploaded: {up}");
        if up {
            return;
        }
    }
    panic!("record {again} never went up");
}
