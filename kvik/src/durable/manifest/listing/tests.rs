use std::path::PathBuf;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use kvik_files::image::read as read_image;
use kvik_log::batch::SegmentIdentity;
use kvik_log::fs::{Fs, MemFs};
use kvik_log::store::{LOG_DIR, MANIFEST};
use kvik_log::writer::describe_sealed;
use proptest::prelude::*;
use sha2::{Digest, Sha256};

use super::super::super::{Emitted, Writer};
use super::*;
use crate::config::{LogConfig, ScrubConfig, StoreConfig};
use crate::env::{Env, ManualClock};
use crate::health::{Health, Reason};
use crate::series::{Kind, SeriesSpec};
use crate::time::Timestamp;
use crate::types::{Intent, Reading, SeriesId, Value};
use kvik_log::writer::Reason as LogReason;

mod blocks;
mod held_back;

/// On the log's own clock: a segment holding a batch is sealed this long after it came into use.
const SEAL: Duration = Duration::from_millis(200);

struct Rig {
    fs: MemFs,
    clock: ManualClock,
    dir: PathBuf,
    /// [`SEAL`], or longer for a store in which the timer is to seal nothing.
    seal: std::cell::Cell<Duration>,
}

fn rig(name: &str) -> Rig {
    Rig {
        fs: MemFs::new(),
        clock: ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap()),
        dir: PathBuf::from(format!("durable-unit/listing/{name}")),
        seal: std::cell::Cell::new(SEAL),
    }
}

impl Rig {
    fn open(&self, job: bool) -> Arc<Writer> {
        self.open_with(job, ScrubConfig::default())
    }

    fn open_with(&self, job: bool, scrub: ScrubConfig) -> Arc<Writer> {
        self.open_sealing(job, scrub, self.seal.get())
    }

    fn open_sealing(&self, job: bool, scrub: ScrubConfig, seal: Duration) -> Arc<Writer> {
        let mut config = self.config(job, scrub, Arc::new(self.fs.clone()));
        config.log.seal_interval = seal;
        Writer::open(&config).unwrap()
    }

    fn config(&self, job: bool, scrub: ScrubConfig, fs: Arc<dyn Fs>) -> StoreConfig {
        let mut env = Env::test(self.clock.clone());
        env.fs = fs;
        let log = LogConfig {
            seal_interval: self.seal.get(),
            ..LogConfig::default()
        };
        let mut config = StoreConfig::new(&self.dir, "Etc/UTC")
            .create_if_missing(true)
            .env(env)
            .log(log)
            .scrub(scrub);
        config.chunk_job = job;
        config
    }

    fn kill(&self, w: Arc<Writer>) {
        self.fs.crash_after(0);
        drop(w);
        self.fs.restart();
    }

    fn sealed_count(w: &Writer) -> u64 {
        w.log().as_ref().unwrap().stats().sealed_segments
    }

    /// Seals the open segment: the reading at `t` goes into the next.
    fn seal(&self, w: &Arc<Writer>, id: SeriesId, t: i64) {
        let before = Self::sealed_count(w);
        emit(w, id, t, &format!("R-{t:04}"));
        self.until("a segment sealed", || Self::sealed_count(w) > before);
    }

    fn until(&self, what: &str, mut f: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !f() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn manifest(&self) -> Vec<u8> {
        self.fs.read(&self.dir.join(MANIFEST)).unwrap()
    }

    /// The descriptions of each sealed-segment record, in record order.
    fn records(&self, store_id: &[u8; 16]) -> Vec<Vec<FileDescription>> {
        read_image(&self.manifest(), store_id)
            .unwrap()
            .records
            .into_iter()
            .filter_map(|p| match p.record.body {
                Body::Sealed(d) => Some(d),
                _ => None,
            })
            .collect()
    }

    fn listed(&self, store_id: &[u8; 16]) -> Vec<u64> {
        self.records(store_id)
            .iter()
            .flatten()
            .map(|d| d.file_id)
            .collect()
    }

    /// Every sealed segment on disk, ascending by id.
    fn sealed_files(&self) -> Vec<(u32, u64)> {
        let mut v: Vec<_> = self
            .fs
            .read_dir(&self.dir.join(LOG_DIR))
            .unwrap()
            .into_iter()
            .filter_map(|e| SegmentName::parse(&e.name).filter(|n| n.sealed))
            .map(|n| (n.generation, n.file_id))
            .collect();
        v.sort_by_key(|s| s.1);
        v
    }

    fn segment_path(&self, generation: u32, file_id: u64) -> PathBuf {
        let name = SegmentName {
            generation,
            file_id,
            sealed: true,
        };
        self.dir.join(LOG_DIR).join(name.to_string())
    }

    /// L-1 against the files: listed once each, in order, a prefix of the sealed segments, hashes and ranges as the
    /// files' own.
    fn check_l1(&self, store_id: &[u8; 16]) {
        let records = self.records(store_id);
        for r in &records {
            assert!(r.windows(2).all(|p| p[0].file_id < p[1].file_id), "{r:?}");
        }
        let listed = self.listed(store_id);
        let sealed: Vec<u64> = self.sealed_files().iter().map(|s| s.1).collect();
        assert_eq!(listed[..], sealed[..listed.len()], "a prefix, once each");
        for d in records.iter().flatten() {
            let path = self.segment_path(d.generation, d.file_id);
            let bytes = self.fs.read(&path).unwrap();
            assert_eq!(d.hash, <[u8; 32]>::from(Sha256::digest(&bytes)));
            let f = describe_sealed(
                &self.fs,
                &self.dir.join(LOG_DIR),
                &SegmentIdentity {
                    store_id: *store_id,
                    generation: d.generation,
                    file_id: d.file_id,
                },
            )
            .unwrap();
            let g = d.generation;
            assert_eq!(d.range, f.sequences.map(|(a, b)| ((g, a), (g, b))));
            assert!(d.range.is_some());
            assert_eq!(*d, description(&f));
        }
    }

    /// Waits until at least `n` segments are listed and every sealed segment is.
    fn wait_listed(&self, w: &Writer, n: usize) {
        self.until("every sealed segment listed", || {
            let listed = self.listed(&w.store_id).len();
            listed >= n && listed >= self.sealed_files().len()
        });
        assert_eq!(self.listed(&w.store_id).len(), self.sealed_files().len());
    }
}

fn wait(e: Emitted) {
    if let Emitted::Queued(mut q) = e {
        let mut cx = Context::from_waker(Waker::noop());
        loop {
            if let Poll::Ready(r) = q.poll(&mut cx) {
                q.finish(r).unwrap();
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

fn emit(w: &Arc<Writer>, id: SeriesId, t: i64, text: &str) {
    let r = Reading::new(id, Timestamp(t), Value::Text(text.into()));
    wait(w.emit(&[r], Intent::Normal, true).unwrap());
}

fn define(w: &Writer) -> SeriesId {
    w.define(&SeriesSpec::new("a/b/note", Kind::Text, ""))
        .unwrap()
}

fn slot(w: &Writer) -> Arc<Slot> {
    w.manifest
        .as_ref()
        .and_then(|m| m.slot.clone())
        .expect("an appender")
}

fn damaged(w: &Writer, file_id: u64) -> bool {
    matches!(w.health(), Health::Degraded { reasons }
        if reasons.contains(&Reason::SegmentDamaged { file_id }))
}

/// Damages a byte in the middle of a sealed segment: its checks fail.
fn damage(r: &Rig, generation: u32, file_id: u64) {
    let path = r.segment_path(generation, file_id);
    let len = r.fs.read(&path).unwrap().len();
    let at = len / 2;
    let b = r.fs.read(&path).unwrap()[at];
    r.fs.poke(&path, at, &[!b]);
}

#[test]
fn each_sealed_segment_is_listed_once_in_order_with_the_files_hash_and_range() {
    let r = rig("in-order");
    let w = r.open(true);
    let id = define(&w);
    emit(&w, id, 0, "R-0000");
    for t in 1..=3 {
        r.seal(&w, id, t);
    }
    let n = r.sealed_files().len();
    assert!(n >= 3);
    r.wait_listed(&w, n);
    r.check_l1(&w.store_id);
    w.shutdown().unwrap();
}

#[test]
fn a_store_with_the_chunk_job_off_writes_no_sealed_segment_record() {
    let r = rig("off");
    let w = r.open(false);
    let id = define(&w);
    emit(&w, id, 0, "R-0000");
    r.seal(&w, id, 1);
    r.seal(&w, id, 2);
    w.shutdown().unwrap();
    assert!(r.listed(&w.store_id).is_empty());
}

#[test]
fn a_store_whose_sealed_segments_are_unlisted_lists_them_oldest_first_once_the_job_is_on() {
    let r = rig("catch-up");
    let w = r.open(false);
    let id = define(&w);
    emit(&w, id, 0, "R-0000");
    for t in 1..=4 {
        r.seal(&w, id, t);
    }
    w.shutdown().unwrap();
    drop(w);
    let n = r.sealed_files().len();
    let w = r.open(true);
    r.wait_listed(&w, n);
    r.check_l1(&w.store_id);
    let id = define(&w);
    r.seal(&w, id, 5);
    r.wait_listed(&w, n + 1);
    r.check_l1(&w.store_id);
    w.shutdown().unwrap();
}

#[test]
fn a_seal_whose_record_was_not_written_before_a_kill_is_listed_at_the_next_start() {
    let r = rig("kill-before-record");
    let w = r.open(true);
    let id = define(&w);
    emit(&w, id, 0, "R-0000");
    let held = slot(&w).wait().unwrap();
    r.seal(&w, id, 1);
    r.seal(&w, id, 2);
    let n = r.sealed_files().len();
    r.fs.crash_after(0);
    drop(held);
    r.kill(w);
    let w = r.open(false);
    w.shutdown().unwrap();
    assert!(r.listed(&w.store_id).is_empty());
    drop(w);
    let w = r.open(true);
    r.wait_listed(&w, n);
    r.check_l1(&w.store_id);
    w.shutdown().unwrap();
}

#[test]
fn a_torn_sealed_segment_record_is_dropped_and_its_segments_listed_again_once() {
    let r = rig("torn");
    let w = r.open(true);
    let id = define(&w);
    emit(&w, id, 0, "R-0000");
    r.seal(&w, id, 1);
    r.wait_listed(&w, 1);
    r.seal(&w, id, 2);
    r.wait_listed(&w, 2);
    w.shutdown().unwrap();
    let store_id = w.store_id;
    drop(w);
    let image = read_image(&r.manifest(), &store_id).unwrap();
    let last = image.records.last().unwrap();
    assert!(matches!(last.record.body, Body::Sealed(_)));
    let len = r.manifest().len();
    let off = last.offset as usize;
    r.fs.poke(&r.dir.join(MANIFEST), off, &vec![0xee; len - off]);
    assert_eq!(r.listed(&store_id).len(), 1);
    let w = r.open(true);
    r.wait_listed(&w, 2);
    r.check_l1(&w.store_id);
    w.shutdown().unwrap();
}

#[test]
fn a_start_describes_no_listed_segment_so_damage_to_one_is_not_raised_while_an_unlisted_one_is() {
    let r = rig("start-report");
    let w = r.open(true);
    let id = define(&w);
    emit(&w, id, 0, "R-0000");
    r.seal(&w, id, 1);
    r.wait_listed(&w, 1);
    w.shutdown().unwrap();
    drop(w);
    let (g, listed) = r.sealed_files()[0];
    damage(&r, g, listed);
    // The scrub's first read is due at open and would rightly find the damage; this pins the start alone, whose
    // description raises the log's own reason. A reader's find may quarantine the segment meanwhile, and health then
    // names it from the catalogue (Q-12736).
    let w = r.open_with(true, ScrubConfig { period: None });
    let id = define(&w);
    r.seal(&w, id, 2);
    r.wait_listed(&w, 2);
    let raised = kvik_log::writer::Reason::SegmentDamaged { file_id: listed };
    assert!(!w.log().as_ref().unwrap().reasons().contains(&raised));
    let shown = damaged(&w, listed);
    let named = slot(&w)
        .wait()
        .unwrap()
        .appender()
        .catalogue()
        .damaged_on_hot(kvik_files::desc::FileRef {
            kind: kind::LOG_SEGMENT,
            file_id: listed,
        });
    assert!(named || !shown, "raised by a record only");
    w.shutdown().unwrap();
    drop(w);

    let r = rig("start-report-unlisted");
    let w = r.open(false);
    let id = define(&w);
    emit(&w, id, 0, "R-0000");
    r.seal(&w, id, 1);
    w.shutdown().unwrap();
    drop(w);
    let (g, unlisted) = r.sealed_files()[0];
    damage(&r, g, unlisted);
    let w = r.open(true);
    r.until("the start's description fails", || damaged(&w, unlisted));
    w.shutdown().unwrap();
    assert!(r.listed(&w.store_id).is_empty());
}

/// A lister stepped by the test on a store whose own lister is off.
fn by_hand(r: &Rig, w: &Writer) -> Lister {
    let ctx = Handle::default();
    let watch = w.log().as_ref().unwrap().watch();
    let _ = ctx.set(Ctx {
        slot: slot(w),
        watch,
    });
    Lister::new(
        ctx,
        Arc::new(r.fs.clone()),
        r.dir.join(LOG_DIR),
        Arc::new(kvik_log::writer::SystemClock::default()),
    )
}

#[test]
fn a_held_slot_or_a_record_above_the_mark_is_tried_again_and_a_new_description_ends_a_wait() {
    LISTS.set(false);
    let r = rig("by-hand");
    let w = r.open(true);
    let id = define(&w);
    emit(&w, id, 0, "R-0000");
    r.seal(&w, id, 1);
    let mut l = by_hand(&r, &w);
    r.until("a description", || l.next() == Next::Device(0));

    let held = slot(&w).wait().unwrap();
    l.step();
    assert_eq!((l.wait, l.stopped), (Some(Wait::Retry), false));
    drop(held);
    assert_eq!(l.next(), Next::Idle);
    assert_eq!(l.next(), Next::Device(0));

    let (&first, real) = l.pending.iter().next().unwrap();
    let real = real.clone();
    let g = real.generation;
    l.pending.get_mut(&first).unwrap().range = Some(((g, 1), (g, u64::MAX - 1)));
    l.step();
    assert_eq!((l.wait, l.stopped), (Some(Wait::Retry), false));
    assert!(r.listed(&w.store_id).is_empty());
    l.pending.insert(first, real);
    assert_eq!(l.next(), Next::Idle);
    assert_eq!(l.next(), Next::Device(0));
    r.until("the mark past the segment", || {
        l.step();
        !r.listed(&w.store_id).is_empty()
    });
    assert!(l.pending.is_empty());
    assert_eq!(l.next(), Next::Idle);

    l.wait = Some(Wait::Description);
    r.seal(&w, id, 2);
    r.until("the new description ends the wait", || {
        l.next() == Next::Device(0)
    });
    l.step();
    assert_eq!(r.listed(&w.store_id).len(), r.sealed_files().len());
    r.check_l1(&w.store_id);
    w.shutdown().unwrap();
    LISTS.set(true);
}

#[test]
fn a_failed_append_stops_listing_for_the_process_and_is_the_stores_write_failure() {
    LISTS.set(false);
    let r = rig("by-hand-append-fault");
    let w = r.open(true);
    let id = define(&w);
    emit(&w, id, 0, "R-0000");
    r.seal(&w, id, 1);
    let mut l = by_hand(&r, &w);
    r.until("a description", || l.next() == Next::Device(0));
    r.fs.fail_nth(
        kvik_log::fs::FaultOp::Sync,
        MANIFEST,
        0,
        std::io::ErrorKind::Other,
    );
    r.until("the append reaches the manifest", || {
        l.step();
        l.wait != Some(Wait::Retry)
    });
    assert_eq!((l.wait, l.stopped), (None, true));
    assert_eq!(l.next(), Next::Idle);
    assert!(matches!(w.health(), Health::ReadOnly { .. }));
    let _ = w.shutdown();
    LISTS.set(true);
}

#[test]
fn a_closed_slot_stops_listing_for_the_process() {
    LISTS.set(false);
    let r = rig("by-hand-closed");
    let w = r.open(true);
    let id = define(&w);
    emit(&w, id, 0, "R-0000");
    r.seal(&w, id, 1);
    let mut l = by_hand(&r, &w);
    r.until("a description", || l.next() == Next::Device(0));
    slot(&w).close();
    l.step();
    assert_eq!((l.wait, l.stopped), (None, true));
    assert_eq!(l.next(), Next::Idle);
    assert_eq!(l.next(), Next::Idle);
    w.shutdown().unwrap();
    LISTS.set(true);
}

fn desc(generation: u32, file_id: u64) -> FileDescription {
    FileDescription {
        kind: kind::LOG_SEGMENT,
        class: FileClass::None,
        generation,
        file_id,
        range: Some(((generation, file_id * 10), (generation, file_id * 10 + 9))),
        hash: [file_id as u8; 32],
        inputs: Vec::new(),
    }
}

fn ids(v: &[FileDescription]) -> Vec<u64> {
    v.iter().map(|d| d.file_id).collect()
}

#[test]
fn a_segment_without_a_description_holds_back_the_later_ones_of_its_generation_only() {
    let sealed: BTreeSet<(u32, u64)> = [(0, 1), (0, 2), (0, 3), (1, 4), (1, 5)].into();
    let pending: BTreeMap<u64, FileDescription> = [desc(0, 1), desc(0, 3), desc(1, 4), desc(1, 5)]
        .into_iter()
        .map(|d| (d.file_id, d))
        .collect();
    assert_eq!(ids(&appendable(&pending, &sealed, |_| false)), [1, 4, 5]);
    assert_eq!(
        ids(&appendable(&pending, &sealed, |id| id == 2)),
        [1, 3, 4, 5]
    );
    assert_eq!(ids(&appendable(&pending, &sealed, |id| id <= 3)), [4, 5]);
}

#[test]
fn a_description_from_another_generation_does_not_stand_in_for_a_sealed_segment() {
    let sealed: BTreeSet<(u32, u64)> = [(0, 1), (0, 2)].into();
    let pending: BTreeMap<u64, FileDescription> = [desc(1, 1), desc(0, 2)]
        .into_iter()
        .map(|d| (d.file_id, d))
        .collect();
    assert!(appendable(&pending, &sealed, |_| false).is_empty());
}

#[test]
fn a_catch_up_is_listed_in_records_of_at_most_the_cap() {
    let n = PER_RECORD as u64 + 5;
    let sealed: BTreeSet<(u32, u64)> = (1..=n).map(|i| (0, i)).collect();
    let pending: BTreeMap<u64, FileDescription> = (1..=n).map(|i| (i, desc(0, i))).collect();
    let first = appendable(&pending, &sealed, |_| false);
    assert_eq!(ids(&first), (1..=PER_RECORD as u64).collect::<Vec<_>>());
    let rest = appendable(&pending, &sealed, |id| id <= PER_RECORD as u64);
    assert_eq!(ids(&rest), (PER_RECORD as u64 + 1..=n).collect::<Vec<_>>());
}

proptest! {
    /// L-1 for the choice alone: listed and chosen together are a prefix of each generation, ascending, none twice,
    /// and nothing that could be listed is left out.
    #[test]
    fn the_chosen_descriptions_keep_each_generations_listed_segments_a_prefix(
        segs in proptest::collection::vec((0u32..3, any::<bool>(), any::<bool>()), 0..40),
    ) {
        let mut sealed = BTreeSet::new();
        let mut pending = BTreeMap::new();
        let mut listed = BTreeSet::new();
        for (i, (g, has, is_listed)) in segs.iter().enumerate() {
            let id = i as u64 + 1;
            sealed.insert((*g, id));
            if *is_listed {
                listed.insert(id);
            } else if *has {
                pending.insert(id, desc(*g, id));
            }
        }
        let out = appendable(&pending, &sealed, |id| listed.contains(&id));
        let out_ids = ids(&out);
        prop_assert!(out_ids.windows(2).all(|p| p[0] < p[1]));
        prop_assert!(out_ids.iter().all(|id| !listed.contains(id) && pending.contains_key(id)));
        for g in 0..3 {
            let mut gap = false;
            for &(sg, id) in sealed.iter().filter(|s| s.0 == g) {
                let now_listed = listed.contains(&id) || out_ids.contains(&id);
                let held = !listed.contains(&id) && !out_ids.contains(&id);
                if held && !pending.contains_key(&id) {
                    gap = true;
                }
                if gap && out_ids.contains(&id) {
                    prop_assert!(false, "{id} in generation {sg} chosen above a gap");
                }
                if !gap && !now_listed {
                    prop_assert!(false, "{id} could be listed and was not");
                }
            }
        }
    }
}

#[test]
fn a_lister_is_stuck_only_when_stopped_unset_empty_or_waiting_for_a_description() {
    LISTS.set(false);
    let r = rig("stuck");
    let w = r.open(true);
    let id = define(&w);
    emit(&w, id, 0, "R-0000");
    r.seal(&w, id, 1);
    let mut l = by_hand(&r, &w);
    r.until("a description", || l.next() == Next::Device(0));
    assert!(!l.stuck(), "pending, running, no wait");
    l.wait = Some(Wait::Retry);
    assert!(!l.stuck(), "a retry is asked again");
    l.wait = Some(Wait::Description);
    assert!(l.stuck());
    l.wait = None;
    l.stopped = true;
    assert!(l.stuck());
    l.stopped = false;
    let pending = std::mem::take(&mut l.pending);
    assert!(l.stuck());
    let mut unset = Lister::new(
        Handle::default(),
        Arc::new(r.fs.clone()),
        r.dir.join(LOG_DIR),
        Arc::new(kvik_log::writer::SystemClock::default()),
    );
    unset.pending = pending;
    assert!(unset.stuck());
    w.shutdown().unwrap();
}

fn blocked(w: &Writer) -> Vec<(u64, u64)> {
    match w.health() {
        Health::Degraded { reasons } => reasons
            .iter()
            .filter_map(|r| match r {
                Reason::ListingBlocked { file_id, waiting } => Some((*file_id, *waiting)),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

#[test]
fn a_segment_still_to_be_described_holds_back_others_but_is_not_named_as_stopping_the_listing() {
    let sealed = BTreeSet::from([(0, 1), (0, 2), (0, 3), (0, 4)]);
    let u = Unlisted::of(&sealed, |id| id == 1, |_, id| id != 2);
    assert_eq!(u.first, BTreeMap::from([(0, (2, 2))]));
    assert_eq!(u.blocked(&[]), []);
    let other = LogReason::SealBlocked { file_id: 2 };
    assert_eq!(u.blocked(&[other]), []);
    let lens = || (1..=4).map(|id| (id, id * 10)).collect();
    let waiting = u.waiting(&[], lens);
    assert_eq!((waiting.files, waiting.bytes), (3, 90));
    for r in [
        LogReason::SegmentDamaged { file_id: 2 },
        LogReason::SegmentUnreadable { file_id: 2 },
    ] {
        let named = Reason::ListingBlocked {
            file_id: 2,
            waiting: 2,
        };
        assert_eq!(u.blocked(std::slice::from_ref(&r)), [named]);
        assert_eq!(u.count(std::slice::from_ref(&r)), 3, "counted once");
        assert_eq!(u.waiting(&[r], lens), waiting, "counted once");
    }
}

#[test]
fn two_generations_that_stop_give_a_reason_each() {
    let sealed = BTreeSet::from([(0, 1), (0, 2), (1, 3), (1, 4), (1, 5)]);
    let u = Unlisted::of(&sealed, |_| false, |_, id| id != 1 && id != 4);
    let log = [1, 4].map(|file_id| LogReason::SegmentDamaged { file_id });
    let named = [1, 4].map(|file_id| Reason::ListingBlocked {
        file_id,
        waiting: 1,
    });
    assert_eq!(u.blocked(&log), named);
}

#[test]
fn a_damaged_last_segment_is_counted_as_waiting_and_not_named_as_stopping_the_listing() {
    let r = rig("damaged-last");
    let w = r.open(false);
    let id = define(&w);
    emit(&w, id, 0, "R-0000");
    r.seal(&w, id, 1);
    w.shutdown().unwrap();
    drop(w);
    let (g, last) = *r.sealed_files().last().unwrap();
    damage(&r, g, last);
    let len = r.fs.read(&r.segment_path(g, last)).unwrap().len() as u64;
    let w = r.open_with(true, ScrubConfig { period: None });
    r.until("the start's description fails", || damaged(&w, last));
    r.until("the segments below never listed", || {
        r.listed(&w.store_id).len() + 1 == r.sealed_files().len()
    });
    assert_eq!(blocked(&w), []);
    let waiting = w.sources.waiting();
    assert_eq!((waiting.files, waiting.bytes), (1, len));
    w.shutdown().unwrap();
}

/// Writes `bytes` into the log as sealed segment 1000 of the generation of the first sealed segment.
fn put_sealed_1000(r: &Rig, bytes: &[u8]) -> (kvik_log::name::SegmentName, Vec<u8>) {
    let log = r.dir.join(LOG_DIR);
    let first =
        r.fs.read_dir(&log)
            .unwrap()
            .into_iter()
            .filter_map(|e| SegmentName::parse(&e.name).filter(|n| n.sealed))
            .min()
            .unwrap();
    let orig = r.fs.read(&log.join(first.to_string())).unwrap();
    let name = SegmentName {
        file_id: 1_000,
        ..first
    };
    let p = log.join(name.to_string());
    let _ = r.fs.remove_file(&p);
    let f = r.fs.open(&p, kvik_log::fs::OpenMode::CreateNew).unwrap();
    f.write_at(if bytes.is_empty() { &orig } else { bytes }, 0)
        .unwrap();
    f.sync_data().unwrap();
    (name, orig)
}

#[test]
fn a_lister_is_failing_after_exactly_the_bound_of_failed_reads_in_a_row() {
    LISTS.set(false);
    let r = rig("failing");
    let w = r.open(true);
    let id = define(&w);
    emit(&w, id, 0, "R-0000");
    r.seal(&w, id, 1);
    let mut l = by_hand(&r, &w);
    r.until("a description", || l.next() == Next::Device(0));
    let (name, mut orig) = put_sealed_1000(&r, &[]);
    let last = orig.len() - 1;
    orig[last] ^= 0xff;
    put_sealed_1000(&r, &orig);
    for _ in 1..READ_FAILURES {
        l.step();
    }
    assert_eq!(l.failing(), None);
    let p = r.dir.join(LOG_DIR).join(name.to_string());
    r.fs.remove_file(&p).unwrap();
    l.step();
    put_sealed_1000(&r, &orig);
    for _ in 1..READ_FAILURES {
        l.step();
    }
    assert_eq!(l.failing(), None, "a good read starts the count again");
    l.step();
    assert!(l.failing().is_some_and(|e| e.contains("1000 in the name")));
    w.shutdown().unwrap();
}

#[test]
fn the_duplicate_check_is_redone_when_a_sealed_file_changes_length() {
    LISTS.set(false);
    let r = rig("memo-len");
    let w = r.open(true);
    let id = define(&w);
    emit(&w, id, 0, "R-0000");
    r.seal(&w, id, 1);
    let store_id = w.store_id;
    w.shutdown().unwrap();
    let (name, mut orig) = put_sealed_1000(&r, &[]);
    let got = sealed_in_log(&r.fs, &r.dir, store_id).unwrap();
    assert!(
        !got.kept.contains(&(name.generation, 1_000)),
        "an identical copy is set aside"
    );
    orig.push(0);
    put_sealed_1000(&r, &orig);
    assert!(sealed_in_log(&r.fs, &r.dir, store_id).is_err());
}

/// Q-13691. Each file has one length, as a segment may have that of the file it displaced.
#[test]
fn a_remembered_stray_is_judged_again_once_the_name_is_a_segments_and_the_kept_file_is_listed() {
    const STORE: [u8; 16] = [3; 16];
    let fs = MemFs::new();
    let dir = PathBuf::from("durable-unit/listing/displaced");
    let name = |file_id, sealed| {
        let n = SegmentName {
            generation: 0,
            file_id,
            sealed,
        };
        n.to_string()
    };
    let log = dir.join(LOG_DIR);
    let put = |name: &str, header: u64| {
        let k = kvik_log::header::kind::LOG_SEGMENT;
        let h = kvik_log::header::FileHeader::new(k, 0, header, 0, STORE);
        let f = fs.open(&log.join(name), kvik_log::fs::OpenMode::CreateNew);
        f.unwrap().write_at(&h.encode(), 0).unwrap();
    };
    let look = || super::sealed_in_log_listed(&fs, &dir, STORE, &Default::default()).unwrap();
    let ids = |s: &BTreeSet<(u32, u64)>| s.iter().map(|n| n.1).collect::<Vec<_>>();
    put(&name(1, true), 1);
    put(&name(5, true), 1);
    let sealed = look();
    assert_eq!(
        (ids(&sealed.kept), ids(&sealed.strays.named)),
        (vec![1], vec![5])
    );
    // The seal between two looks.
    let kept = kvik_log::fs::aside_name(&name(5, true), 0);
    fs.rename(&log.join(name(5, true)), &log.join(&kept))
        .unwrap();
    put(&name(5, true), 5);
    let sealed = look();
    assert_eq!(
        (ids(&sealed.kept), ids(&sealed.strays.named)),
        (vec![1, 5], vec![])
    );
    assert_eq!(sealed.strays.aside, BTreeSet::from([kept]));
    // A file without a header counts as a segment only while no unsealed one is there.
    let f = fs.open(&log.join(name(7, true)), kvik_log::fs::OpenMode::CreateNew);
    f.unwrap().write_at(&[0xEE; 900], 0).unwrap();
    assert_eq!(ids(&look().kept), [1, 5, 7]);
    put(&name(7, false), 7);
    let sealed = look();
    assert_eq!(
        (ids(&sealed.kept), ids(&sealed.strays.named)),
        (vec![1, 5], vec![7])
    );
}

#[test]
fn a_segment_sealed_shorter_in_place_is_listed_the_same_from_the_memo() {
    LISTS.set(false);
    let r = rig("memo-shorter");
    let w = r.open(true);
    let id = define(&w);
    emit(&w, id, 0, "R-0000");
    r.seal(&w, id, 1);
    let store_id = w.store_id;
    w.shutdown().unwrap();
    // No timed seal comes between these, however slowly they are written.
    let w = r.open_sealing(true, ScrubConfig::default(), Duration::from_secs(3_600));
    for t in 2..6 {
        emit(&w, id, t, &format!("R-{t:04}"));
    }
    w.shutdown().unwrap();
    let w = r.open(true);
    r.seal(&w, id, 6);
    w.shutdown().unwrap();
    // An identical copy of the first segment, which the memo sets aside.
    let (copy, _) = put_sealed_1000(&r, &[]);
    let plan = |f: (u32, u64), b: &[u8]| {
        let ident = SegmentIdentity {
            store_id,
            file_id: f.1,
            generation: f.0,
        };
        kvik_log::reseal::plan(b, &ident, &Default::default()).unwrap()
    };
    let batches = |f: &(u32, u64)| {
        let bytes = r.fs.read(&r.segment_path(f.0, f.1)).unwrap();
        plan(*f, &bytes).batches.len()
    };
    let mut files = r.sealed_files().into_iter().filter(|f| f.1 != copy.file_id);
    let (generation, file_id) = files.find(|f| batches(f) > 3).unwrap();
    // The memo is of the unlisted segments: the one replaced is among them, then is not.
    for listed in [vec![], vec![(generation, file_id)]] {
        let listed = Recorded {
            listed: listed.into_iter().collect(),
            ..Recorded::default()
        };
        let list = || sealed_in_log_listed(&r.fs, &r.dir, store_id, &listed).unwrap();
        let before = list();
        assert!(before.kept.contains(&(generation, file_id)));
        assert!(!before.kept.contains(&(copy.generation, copy.file_id)));
        let p = r.segment_path(generation, file_id);
        let mut bytes = r.fs.read(&p).unwrap();
        let plan = |b: &[u8]| plan((generation, file_id), b);
        let last = *plan(&bytes).batches.last().unwrap();
        bytes[last.offset as usize + 20] ^= 0xff;
        let new = plan(&bytes).bytes(&bytes);
        assert!(new.len() < bytes.len());
        let side = p.with_extension("copy.tmp");
        let f = r.fs.open(&side, kvik_log::fs::OpenMode::CreateNew).unwrap();
        f.write_at(&new, 0).unwrap();
        f.sync_all().unwrap();
        r.fs.rename(&side, &p).unwrap();
        assert_eq!(list(), before, "{listed:?}");
        assert_eq!(list(), before, "{listed:?}");
    }
}

#[test]
fn a_sealed_name_listed_with_length_zero_is_not_a_sealed_segment() {
    let fs = MemFs::new();
    let dir = PathBuf::from("/q-7096");
    fs.open(
        &dir.join(LOG_DIR).join("00000000-0000000000000001.kvl"),
        kvik_log::fs::OpenMode::CreateNew,
    )
    .unwrap();
    let sealed = super::sealed_in_log_listed(&fs, &dir, [1; 16], &Default::default()).unwrap();
    assert!(sealed.kept.is_empty(), "{sealed:?}");
}

#[test]
fn a_start_beside_kept_damaged_files_and_copies_lists_each_sealed_segment_once() {
    let r = rig("side-names");
    let w = r.open(false);
    let id = define(&w);
    emit(&w, id, 0, "R-0000");
    for t in 1..=3 {
        r.seal(&w, id, t);
    }
    w.shutdown().unwrap();
    drop(w);
    let sealed = r.sealed_files();
    let (g, f) = sealed[0];
    let seg = r.segment_path(g, f);
    let side = |s: &str| PathBuf::from(format!("{}{s}", seg.display()));
    r.fs.hard_link(&seg, &side(".damaged-7")).unwrap();
    let tmp =
        r.fs.open(&side(".copy.tmp"), kvik_log::fs::OpenMode::CreateNew)
            .unwrap();
    tmp.write_at(&r.fs.read(&seg).unwrap(), 0).unwrap();
    tmp.sync_all().unwrap();
    drop(tmp);
    r.fs.sync_dir(&r.dir.join(LOG_DIR)).unwrap();
    let w = r.open(true);
    r.wait_listed(&w, sealed.len());
    r.check_l1(&w.store_id);
    assert_eq!(r.listed(&w.store_id).len(), sealed.len());
    assert_eq!(
        sealed_in_log(&r.fs, &r.dir, w.store_id).unwrap().kept.len(),
        sealed.len()
    );
    w.shutdown().unwrap();
}

mod once;
