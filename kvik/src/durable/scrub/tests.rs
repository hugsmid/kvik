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
}

struct Rig {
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

fn seg(file_id: u64) -> Key {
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
    fn new(name: &str) -> Self {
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
    fn add(&self, key: Key, len: usize) {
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

    fn scrub(&self) -> Scrub {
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

    fn stored(&self) -> Option<State> {
        state::read(&self.fs, &self.dir)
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
    };
    let b = s.encode();
    assert_eq!(b.len(), state::LEN);
    assert_eq!(State::decode(&b), Some(s));
    let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
    assert_eq!(hex, GOLDEN);
}

const GOLDEN: &str = "4b5653435255420001000080dd7beed387180000300000000000000010000000000002010000000700000000000000ff7fdd7beed38718d4f72705";

#[test]
fn an_unknown_version_or_torn_state_is_refused() {
    let s = State {
        pass_start: T0,
        total: 10,
        done: 0,
        next: seg(1),
        last_complete: None,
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
fn an_unreadable_file_is_counted_and_never_marked() {
    let mut r = Rig::new("unreadable");
    r.add(seg(3), 5_000);
    r.add(compacted(9), 5_000);
    r.fs.fail_reads(Some("scrub-unit/unreadable/"));
    let mut s = r.scrub();
    for pass in 1..=3 {
        r.run(&mut s, 100);
        r.clock.advance(DAY / 2);
        r.run(&mut s, 100);
        let st = r.handle.stats(r.clock.wall());
        assert_eq!((st.unreadable, st.findings, st.files_checked), (2, 0, 0));
        let named = r
            .handle
            .reasons()
            .contains(&Reason::SegmentUnreadable { file_id: 3 });
        assert_eq!(
            named,
            pass == 3,
            "health names the segment after three passes in a row"
        );
        r.clock.advance(DAY / 2);
    }
    assert!(r.latch.damaged().is_empty());
    r.fs.fail_reads(None);
    r.run(&mut s, 100);
    r.clock.advance(DAY / 2);
    r.run(&mut s, 100);
    assert_eq!(r.handle.stats(r.clock.wall()).unreadable, 0);
    assert!(r.handle.reasons().is_empty());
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
        st.next,
        compacted(2),
        "no quarantine record names it: the stored cursor stays on it"
    );
    assert_eq!(st.done, 2_000);
    assert_eq!(r.read_count(compacted(3)), 1, "the pass goes on in memory");
    drop(s);
    r.latch = Arc::new(Latch::default());
    let mut s = r.scrub();
    r.run(&mut s, 100);
    assert_eq!(r.latch.damaged().len(), 1, "found again after the restart");
    assert_eq!(
        r.read_count(seg(1)),
        1,
        "files before the finding are not read again"
    );
    r.cat.0.lock().unwrap().quarantined.push(compacted(2));
    r.add(seg(9), 10);
    s.handle.suspect(kind::LOG_SEGMENT, 9);
    r.run(&mut s, 100);
    assert_eq!(
        r.stored().unwrap().next,
        Key::END,
        "a synced record lets the cursor pass"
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
fn a_clock_jump_back_moves_the_pass_start_to_now() {
    let mut r = Rig::new("jump-back");
    r.add(seg(1), 1_000);
    r.add(seg(2), 1_000);
    let mut s = r.scrub();
    r.run(&mut s, 100);
    r.clock.jump_wall(crate::time::Span::from_secs(-3_600));
    r.run(&mut s, 100);
    assert_eq!(s.pass.as_ref().unwrap().start, r.clock.wall().0);
    assert_eq!(r.read_count(seg(2)), 0, "the cursor is kept");
    r.clock.advance(DAY / 2);
    r.run(&mut s, 100);
    assert_eq!(r.read_count(seg(2)), 1);
}

#[test]
fn a_store_with_no_files_completes_its_pass_at_once() {
    let mut r = Rig::new("empty");
    let mut s = r.scrub();
    r.run(&mut s, 100);
    let st = r.stored().unwrap();
    assert_eq!((st.next, st.total), (Key::END, 0));
    assert!(r.handle.stats(r.clock.wall()).last_pass_completed.is_some());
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
