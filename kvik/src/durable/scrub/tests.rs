use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kvik_files::desc::kind;
use kvik_log::fs::{Fs, OpenMode};
use kvik_log::writer::share::Next;
use sha2::{Digest, Sha256};

use super::state::{self, State};
use super::*;
use crate::env::{ManualClock, MemFs};
use crate::health::Reason;

#[cfg(unix)]
mod measure;
mod schedule;
mod store;

const T0: i64 = 1_767_614_400_000_000_000;
const DAY: Duration = Duration::from_secs(86_400);

fn sha(b: &[u8]) -> [u8; 32] {
    Sha256::digest(b).into()
}

/// The catalogue as a test sets it: live files with their hashes, and the quarantined ones.
#[derive(Clone, Default)]
struct Fake(Arc<Mutex<FakeCat>>);

#[derive(Default)]
struct FakeCat {
    live: BTreeMap<Key, [u8; 32]>,
    quarantined: Vec<Key>,
    busy: bool,
}

impl Source for Fake {
    fn live(&mut self) -> Option<Vec<Item>> {
        let c = self.0.lock().unwrap();
        (!c.busy).then(|| {
            c.live
                .iter()
                .filter(|(k, _)| !c.quarantined.contains(k))
                .map(|(&key, &hash)| Item { key, hash })
                .collect()
        })
    }

    fn look(&mut self, key: Key) -> Option<Look> {
        let c = self.0.lock().unwrap();
        if c.busy {
            return None;
        }
        Some(if c.quarantined.contains(&key) {
            Look::Quarantined
        } else {
            c.live.get(&key).map_or(Look::Gone, |h| Look::Live(*h))
        })
    }

    fn named_segments(&mut self) -> Option<std::collections::BTreeSet<(u32, u64)>> {
        let c = self.0.lock().unwrap();
        Some(
            c.live
                .keys()
                .filter(|k| k.kind == kind::LOG_SEGMENT)
                .map(|k| (k.generation, k.file_id))
                .collect(),
        )
    }
}

pub(crate) struct Rig {
    fs: MemFs,
    clock: ManualClock,
    dir: PathBuf,
    cat: Fake,
    latch: Arc<Latch>,
    handle: Arc<Handle>,
    period: Duration,
    /// Read starts seen, in order, with the wall time of each.
    reads: Vec<(Key, i64)>,
    drops: BTreeMap<Key, u64>,
}

pub(crate) fn seg(file_id: u64) -> Key {
    Key {
        kind: kind::LOG_SEGMENT,
        generation: 1,
        file_id,
    }
}

fn compacted(file_id: u64) -> Key {
    Key {
        kind: kind::COMPACTED,
        generation: 1,
        file_id,
    }
}

impl Rig {
    pub(crate) fn new(name: &str) -> Self {
        let fs = MemFs::new();
        let dir = PathBuf::from(format!("scrub-unit/{name}"));
        fs.create_dir_all(&dir).unwrap();
        Self {
            fs,
            clock: ManualClock::new(Timestamp(T0)),
            dir,
            cat: Fake::default(),
            latch: Arc::new(Latch::default()),
            handle: Arc::new(Handle::default()),
            period: DAY,
            reads: Vec::new(),
            drops: BTreeMap::new(),
        }
    }

    fn path(&self, key: Key) -> PathBuf {
        if key.kind == kind::COMPACTED {
            crate::durable::compact::publish::final_path(&self.dir, key.generation, key.file_id)
        } else {
            crate::durable::release_executor::segment_path(&self.dir, key.generation, key.file_id)
        }
    }

    /// Lists a file of `len` bytes with its true hash.
    pub(crate) fn add(&self, key: Key, len: usize) {
        let bytes: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        let p = self.path(key);
        self.fs.create_dir_all(p.parent().unwrap()).unwrap();
        let f = self.fs.open(&p, OpenMode::CreateNew).unwrap();
        f.write_at(&bytes, 0).unwrap();
        f.sync_all().unwrap();
        self.cat.0.lock().unwrap().live.insert(key, sha(&bytes));
    }

    fn damage(&self, key: Key) {
        self.fs.poke(&self.path(key), 0, b"\xff\xfe");
    }

    fn repair(&self, key: Key) {
        self.fs.poke(&self.path(key), 0, &[0, 1]);
    }

    pub(crate) fn scrub(&self) -> Scrub {
        Scrub::new(Parts {
            fs: Arc::new(self.fs.clone()),
            dir: self.dir.clone(),
            clock: Arc::new(self.clock.clone()),
            period: self.period,
            source: Box::new(self.cat.clone()),
            latch: self.latch.clone(),
            handle: self.handle.clone(),
        })
    }

    fn note_reads(&mut self) {
        let keys: Vec<Key> = self.cat.0.lock().unwrap().live.keys().copied().collect();
        for k in keys {
            let n = self.fs.cache_drops(&self.path(k));
            let seen = self.drops.entry(k).or_default();
            for _ in *seen..n {
                self.reads.push((k, self.clock.wall().0));
            }
            *seen = n;
        }
    }

    /// Steps until the check reports `Idle`, at most `max` steps; every step of a read announces a device piece.
    fn run(&mut self, s: &mut Scrub, max: usize) -> usize {
        for n in 0..max {
            if s.next() == Next::Idle {
                return n;
            }
            s.step();
            self.note_reads();
            if matches!(s.work, Work::Read(_)) {
                assert_eq!(s.next(), Next::Device(PIECE as u64));
            }
        }
        panic!("the check did not go idle in {max} steps");
    }

    /// The state as stored, read past any injected read fault.
    fn stored(&self) -> Option<State> {
        State::decode(&self.fs.read(&self.dir.join(state::FILE))?)
    }

    fn read_count(&self, key: Key) -> usize {
        self.reads.iter().filter(|(k, _)| *k == key).count()
    }
}

#[test]
fn state_round_trips_and_a_golden_file_decodes() {
    let s = State {
        pass_start: T0,
        total: 3 << 20,
        done: 1 << 20,
        next: compacted(7),
        last_complete: Some(T0 - 1),
        pending: vec![seg(3), compacted(9)],
    };
    let b = s.encode();
    assert_eq!(b.len(), state::LEN + 2 * 13);
    assert_eq!(State::decode(&b), Some(s.clone()));
    let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
    assert_eq!(hex, GOLDEN);
}

const GOLDEN: &str = "4b5653435255420001000080dd7beed387180000300000000000000010000000000002010000000700000000000000ff7fdd7beed387180201010000000300000000000000020100000009000000000000007c4fe6ea";

#[test]
fn an_unknown_version_or_torn_state_is_refused() {
    let s = State {
        pass_start: T0,
        total: 10,
        done: 0,
        next: seg(1),
        last_complete: None,
        pending: Vec::new(),
    };
    let mut b = s.encode();
    b[8] = 2;
    assert_eq!(State::decode(&b), None, "unknown version");
    let b = s.encode();
    assert_eq!(State::decode(&b[..state::LEN - 1]), None, "short");
    let mut b = s.encode();
    b[20] ^= 1;
    assert_eq!(State::decode(&b), None, "checksum");
    assert_eq!(State::decode(&[0; state::LEN]), None, "zeros");
    let mut b = s.encode();
    b[55] = 1;
    assert_eq!(State::decode(&b), None, "a count the length does not hold");
}

#[test]
fn a_torn_state_file_starts_a_new_pass_from_now() {
    let mut r = Rig::new("torn");
    r.add(seg(1), 3_000);
    r.add(seg(2), 3_000);
    let mut s = r.scrub();
    r.run(&mut s, 100);
    assert_eq!(r.read_count(seg(1)), 1);
    drop(s);
    r.clock.advance(DAY / 4);
    r.fs.poke(&r.dir.join(state::FILE), 3, b"zz");
    let mut s = r.scrub();
    r.run(&mut s, 100);
    let st = r.stored().unwrap();
    assert_eq!(st.pass_start, r.clock.wall().0, "a new pass begins now");
    assert_eq!(
        r.read_count(seg(1)),
        2,
        "the new pass reads its first file at once"
    );
    assert_eq!(r.read_count(seg(2)), 0, "and the second at its due time");
}

#[test]
fn one_mismatch_followed_by_a_clean_read_marks_nothing() {
    let mut r = Rig::new("one-mismatch");
    r.add(compacted(1), 3 * PIECE + 10);
    r.damage(compacted(1));
    let mut s = r.scrub();
    while r.fs.cache_drops(&r.path(compacted(1))) < 2 {
        assert_ne!(s.next(), Next::Idle);
        s.step();
    }
    r.repair(compacted(1));
    r.run(&mut s, 100);
    assert!(r.latch.damaged().is_empty());
    let st = r.handle.stats(r.clock.wall());
    assert_eq!((st.findings, st.files_checked), (0, 1));
    assert!(r.handle.reasons().is_empty());
    assert_eq!(
        r.stored().unwrap().next,
        Key::END,
        "the cursor passes the file"
    );
}

#[test]
fn two_mismatching_reads_mark_a_compacted_file() {
    let mut r = Rig::new("two-mismatches");
    r.add(compacted(1), 5_000);
    r.damage(compacted(1));
    let mut s = r.scrub();
    r.run(&mut s, 100);
    assert_eq!(
        r.fs.cache_drops(&r.path(compacted(1))),
        2,
        "the confirming read drops the cache again"
    );
    assert_eq!(r.latch.damaged().len(), 1);
    assert_eq!(r.handle.stats(r.clock.wall()).findings, 1);
}

#[test]
fn two_mismatching_reads_hold_a_segment_in_the_checks_set() {
    let mut r = Rig::new("segment");
    r.add(seg(4), 5_000);
    r.damage(seg(4));
    let mut s = r.scrub();
    r.run(&mut s, 100);
    assert!(
        r.latch.damaged().is_empty(),
        "the latch marks compacted files only"
    );
    assert_eq!(
        r.handle.reasons(),
        vec![Reason::SegmentDamaged { file_id: 4 }]
    );
    r.cat.0.lock().unwrap().quarantined.push(seg(4));
    r.clock.advance(DAY);
    r.run(&mut s, 100);
    assert!(
        r.handle.reasons().is_empty(),
        "a quarantine record ends the hold"
    );
}

#[test]
fn an_unreadable_file_is_retried_with_doubling_waits_and_never_marked() {
    let mut r = Rig::new("unreadable");
    r.add(seg(3), 5_000);
    r.add(compacted(9), 5_000);
    r.fs.fail_reads(Some("scrub-unit/unreadable/"));
    let mut s = r.scrub();
    r.run(&mut s, 100);
    r.clock.advance(DAY / 2);
    r.run(&mut s, 100);
    assert_eq!(r.stored().unwrap().next, Key::END, "the pass moves on");
    let mut waits = Vec::new();
    for _ in 0..8 {
        let st = r.handle.stats(r.clock.wall());
        assert_eq!((st.unreadable, st.findings, st.files_checked), (2, 0, 0));
        waits.push(lock(&r.handle.0).unreadable[&seg(3)].wait.as_secs());
        let named = r
            .handle
            .reasons()
            .contains(&Reason::SegmentUnreadable { file_id: 3 });
        assert_eq!(
            named,
            *waits.last().unwrap() == 600,
            "health names the segment at the cap"
        );
        r.clock.advance(RETRY_MAX);
        r.run(&mut s, 100);
    }
    assert_eq!(
        waits,
        [20, 40, 80, 160, 320, 600, 600, 600],
        "10 s after the first failure, doubling"
    );
    assert!(r.latch.damaged().is_empty());
    assert!(
        !r.handle
            .reasons()
            .contains(&Reason::SegmentUnreadable { file_id: 9 }),
        "a compacted file is counted"
    );
    r.fs.fail_reads(None);
    r.clock.advance(RETRY_MAX);
    r.run(&mut s, 100);
    let st = r.handle.stats(r.clock.wall());
    assert_eq!((st.unreadable, st.files_checked), (0, 2));
    assert!(r.handle.reasons().is_empty());
}

#[test]
fn a_retired_unreadable_segment_leaves_health() {
    let mut r = Rig::new("unreadable-retired");
    r.add(seg(3), 5_000);
    r.fs.fail_reads(Some("scrub-unit/unreadable-retired/"));
    let mut s = r.scrub();
    for _ in 0..8 {
        r.run(&mut s, 100);
        r.clock.advance(RETRY_MAX);
    }
    assert_eq!(
        r.handle.reasons(),
        vec![Reason::SegmentUnreadable { file_id: 3 }]
    );
    r.cat.0.lock().unwrap().live.remove(&seg(3));
    r.run(&mut s, 100);
    assert!(r.handle.reasons().is_empty());
    assert_eq!(r.handle.stats(r.clock.wall()).unreadable, 0);
}

#[test]
fn a_finding_made_while_read_only_is_made_again_after_a_restart() {
    let mut r = Rig::new("read-only");
    r.add(seg(1), 2_000);
    r.add(compacted(2), 2_000);
    r.add(compacted(3), 2_000);
    r.damage(compacted(2));
    let mut s = r.scrub();
    r.run(&mut s, 100);
    r.clock.advance(DAY * 9 / 10);
    r.run(&mut s, 100);
    assert_eq!(r.latch.damaged().len(), 1);
    let st = r.stored().unwrap();
    assert_eq!(
        st.pending,
        vec![compacted(2)],
        "the finding is pending in the synced state"
    );
    assert_eq!(st.next, Key::END, "so the cursor passes it");
    drop(s);
    r.latch = Arc::new(Latch::default());
    let mut s = r.scrub();
    r.run(&mut s, 100);
    assert_eq!(
        r.latch.damaged().len(),
        1,
        "read again first after the restart and found again"
    );
    assert_eq!(
        r.read_count(compacted(2)),
        3,
        "two reads in the pass, one at the restart: one mismatch suffices"
    );
    assert_eq!(r.read_count(seg(1)), 1, "nothing else is read again");
}

#[test]
fn a_finding_leaves_the_synced_state_only_by_a_record_a_retirement_or_a_clean_read() {
    let mut r = Rig::new("pending");
    for i in 1..=4 {
        r.add(compacted(i), 1_000);
        r.damage(compacted(i));
    }
    let mut s = r.scrub();
    r.run(&mut s, 200);
    r.clock.advance(DAY - Duration::from_secs(1));
    r.run(&mut s, 200);
    let all: Vec<Key> = (1..=4).map(compacted).collect();
    assert_eq!(r.stored().unwrap().pending, all);
    for _ in 0..2 {
        drop(s);
        s = r.scrub();
        r.run(&mut s, 200);
        assert_eq!(
            r.stored().unwrap().pending,
            all,
            "restarts keep every pending finding"
        );
    }
    r.cat.0.lock().unwrap().quarantined.push(compacted(1));
    r.cat.0.lock().unwrap().live.remove(&compacted(2));
    r.repair(compacted(3));
    r.handle.suspect(kind::COMPACTED, 3);
    r.run(&mut s, 200);
    assert_eq!(r.stored().unwrap().pending, vec![compacted(4)]);
}

#[test]
fn a_full_pending_list_pins_the_cursor() {
    let mut r = Rig::new("pending-full");
    let n = state::PENDING_CAP as u64 + 2;
    for i in 1..=n {
        r.add(compacted(i), 100);
        r.damage(compacted(i));
    }
    let mut s = r.scrub();
    r.run(&mut s, 2_000);
    r.clock.advance(DAY - Duration::from_secs(1));
    r.run(&mut s, 2_000);
    let st = r.stored().unwrap();
    assert_eq!(st.pending.len(), state::PENDING_CAP);
    assert_eq!(
        st.next,
        compacted(state::PENDING_CAP as u64 + 1),
        "the first finding past the cap holds it"
    );
    assert_eq!(
        r.latch.damaged().len() as u64,
        n,
        "every finding is marked in memory"
    );
}

#[test]
fn a_full_disk_idles_the_check_and_marks_nothing() {
    let mut r = Rig::new("full");
    r.add(compacted(1), 2_000);
    r.damage(compacted(1));
    r.fs.fail_syncs(true);
    let mut s = r.scrub();
    r.run(&mut s, 100);
    let st = r.handle.stats(r.clock.wall());
    assert!(st.error.is_some());
    assert!(r.latch.damaged().is_empty());
    assert_eq!(st.findings, 0);
    r.fs.fail_syncs(false);
    r.run(&mut s, 100);
    assert!(r.latch.damaged().is_empty(), "idle until the retry");
    r.clock.advance(RETRY);
    r.run(&mut s, 100);
    assert_eq!(r.latch.damaged().len(), 1);
    assert!(r.handle.stats(r.clock.wall()).error.is_none());
}

#[test]
fn a_file_retired_while_it_is_read_is_not_marked() {
    let mut r = Rig::new("retired");
    r.add(compacted(1), 3 * PIECE);
    r.damage(compacted(1));
    let mut s = r.scrub();
    while r.fs.cache_drops(&r.path(compacted(1))) < 2 {
        s.step();
    }
    r.cat.0.lock().unwrap().live.remove(&compacted(1));
    r.run(&mut s, 100);
    assert!(r.latch.damaged().is_empty());
    assert_eq!(r.handle.stats(r.clock.wall()).findings, 0);
}

#[test]
fn a_crash_while_a_file_is_read_reads_it_again_from_its_start() {
    let mut r = Rig::new("crash-read");
    r.add(seg(1), 4 * PIECE);
    let mut s = r.scrub();
    for _ in 0..4 {
        s.step();
    }
    assert!(matches!(s.work, Work::Read(_)));
    r.note_reads();
    drop(s);
    let mut s = r.scrub();
    r.run(&mut s, 100);
    assert_eq!(r.read_count(seg(1)), 2);
    let st = r.handle.stats(r.clock.wall());
    assert_eq!((st.files_checked, st.bytes_checked), (1, 4 * PIECE as u64));
}

#[test]
fn a_busy_catalogue_defers_the_finding_without_losing_it() {
    let mut r = Rig::new("busy");
    r.add(compacted(1), 2_000);
    r.damage(compacted(1));
    let mut s = r.scrub();
    while !matches!(s.work, Work::Record { .. }) {
        s.step();
    }
    r.cat.0.lock().unwrap().busy = true;
    for _ in 0..3 {
        s.next();
        s.step();
    }
    assert!(r.latch.damaged().is_empty());
    r.cat.0.lock().unwrap().busy = false;
    assert_eq!(
        s.next(),
        Next::Idle,
        "a busy catalogue idles the check once"
    );
    r.run(&mut s, 100);
    assert_eq!(r.latch.damaged().len(), 1);
}

#[test]
fn a_suspect_file_is_marked_on_one_mismatching_read() {
    let mut r = Rig::new("suspect");
    r.add(seg(1), 2_000);
    r.add(compacted(5), 2_000);
    let mut s = r.scrub();
    r.run(&mut s, 100);
    r.damage(compacted(5));
    r.handle.suspect(kind::COMPACTED, 5);
    r.run(&mut s, 100);
    assert_eq!(
        r.read_count(compacted(5)),
        1,
        "read before its due time, once"
    );
    assert_eq!(r.latch.damaged().len(), 1);
}

#[test]
fn a_clean_suspect_marks_nothing() {
    let mut r = Rig::new("suspect-clean");
    r.add(compacted(5), 2_000);
    let mut s = r.scrub();
    r.run(&mut s, 100);
    r.handle.suspect(kind::COMPACTED, 5);
    r.handle.suspect(kind::COMPACTED, 5);
    r.run(&mut s, 100);
    assert_eq!(
        r.read_count(compacted(5)),
        2,
        "one queued read, however often named"
    );
    assert!(r.latch.damaged().is_empty());
}

#[test]
fn a_clean_read_with_the_cache_kept_counts_unverified() {
    let mut r = Rig::new("unverified");
    r.add(seg(1), 2_000);
    r.fs.without_cache_drop(true);
    let mut s = r.scrub();
    r.run(&mut s, 100);
    let st = r.handle.stats(r.clock.wall());
    assert_eq!((st.files_checked, st.unverified), (1, 1));
}

#[test]
fn a_mismatch_with_the_cache_kept_is_still_a_finding() {
    let mut r = Rig::new("kept-mismatch");
    r.add(compacted(1), 2_000);
    r.damage(compacted(1));
    r.fs.without_cache_drop(true);
    let mut s = r.scrub();
    r.run(&mut s, 100);
    assert_eq!(r.latch.damaged().len(), 1, "Q-10256");
}

#[test]
fn a_clock_behind_the_pass_start_idles_for_an_hour_then_restarts_the_pass() {
    let mut r = Rig::new("jump-back");
    r.add(seg(1), 1_000);
    r.add(seg(2), 1_000);
    let mut s = r.scrub();
    r.run(&mut s, 100);
    let before = r.fs.read(&r.dir.join(state::FILE));
    r.clock.jump_wall(crate::time::Span::from_secs(-7_200));
    r.run(&mut s, 100);
    r.clock.advance(BEHIND_RESET - Duration::from_secs(1));
    r.run(&mut s, 100);
    assert_eq!(
        r.fs.read(&r.dir.join(state::FILE)),
        before,
        "idle, the state unchanged"
    );
    r.clock.advance(Duration::from_secs(1));
    r.run(&mut s, 100);
    assert_eq!(r.stored().unwrap().pass_start, r.clock.wall().0);
    assert_eq!(r.read_count(seg(2)), 0, "the cursor is kept");
    r.clock.advance(DAY / 2);
    r.run(&mut s, 100);
    assert_eq!(r.read_count(seg(2)), 1);
}

#[test]
fn a_clock_behind_at_boot_then_set_reads_nothing_early() {
    let mut r = Rig::new("behind-boot");
    r.add(seg(1), 1_000);
    r.add(seg(2), 1_000);
    let st = State {
        pass_start: T0 + DAY.as_nanos() as i64,
        total: 2_000,
        done: 0,
        next: seg(1),
        last_complete: None,
        pending: Vec::new(),
    };
    state::write(&r.fs, &r.dir, &st).unwrap();
    let mut s = r.scrub();
    r.clock.advance(Duration::from_secs(600));
    r.run(&mut s, 100);
    assert!(
        r.reads.is_empty(),
        "nothing is read while the clock is behind"
    );
    assert_eq!(r.stored().unwrap(), st);
    r.clock
        .jump_wall(crate::time::Span::from_secs(86_400 - 600));
    r.run(&mut s, 100);
    assert_eq!(
        r.read_count(seg(1)),
        1,
        "the first file is due at the pass start"
    );
    assert_eq!(r.read_count(seg(2)), 0, "the second at its own due time");
}

#[test]
fn an_empty_pass_completes_without_reading() {
    let mut r = Rig::new("empty");
    let mut s = r.scrub();
    r.run(&mut s, 100);
    let st = r.stored().unwrap();
    assert_eq!((st.next, st.total, st.pass_start), (Key::END, 0, T0));
    assert_eq!(
        r.handle.stats(r.clock.wall()).last_pass_completed,
        Some(Timestamp(T0))
    );
    r.add(seg(1), 100);
    r.clock.advance(DAY - Duration::from_secs(1));
    r.run(&mut s, 100);
    assert!(r.reads.is_empty(), "the next pass begins one period later");
    r.clock.advance(Duration::from_secs(1));
    r.run(&mut s, 100);
    assert_eq!(r.read_count(seg(1)), 1);
}

#[test]
fn unlisted_counts_sealed_segments_no_record_names() {
    let mut r = Rig::new("unlisted");
    r.add(seg(1), 100);
    let stray = r.path(seg(7));
    r.fs.open(&stray, OpenMode::CreateNew).unwrap();
    let mut s = r.scrub();
    r.run(&mut s, 100);
    assert_eq!(r.handle.stats(r.clock.wall()).unlisted, 1);
    assert_eq!(r.read_count(seg(7)), 0);
}

#[test]
fn behind_is_how_far_the_next_due_time_is_past_now() {
    let mut r = Rig::new("behind");
    r.add(seg(1), 1_000);
    r.add(seg(2), 1_000);
    let mut s = r.scrub();
    r.run(&mut s, 100);
    r.clock.advance(DAY);
    assert_eq!(s.next(), Next::Device(PIECE as u64));
    assert_eq!(r.handle.stats(r.clock.wall()).behind, DAY / 2);
}
