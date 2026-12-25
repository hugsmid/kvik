//! Damage to a listed sealed segment, whole as the model's is: every batch, so that the store loses what the model
//! loses with a file. The store writes the finding and the loss in two steps and the model in one, so the two are
//! compared after the examination; a row asserts by hand what stands between (Q-13118).

use kvik_files::image::read as read_image;
use kvik_files::quarantine::Quarantine;
use kvik_files::record::Body;
use kvik_log::batch::SegmentIdentity;
use kvik_log::directory::series::SeriesDirectory;
use kvik_log::fs::{FaultOp, Fs as _, OpenMode};
use kvik_log::manifest::LostRange;
use kvik_log::scan::{ScanLimit, scan};
use kvik_log::store::MANIFEST;
use std::path::PathBuf;

use super::base::{BARE, COVERED, NEXT_BARE, ONE};
use super::rows::power;
use super::seen::Raised;
use super::twin::TwinSegment;
use super::*;
use crate::durable::cached_fs::{Cached, Spoiled};
use crate::durable::release_executor::segment_path;
use crate::error::QueryError;
use crate::types::Fact;

/// What finds the damage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum By {
    /// The scheduled check.
    Check,
    /// A read of the store's process.
    Reader,
}

impl Pair {
    pub(super) fn segment(&self, k: usize) -> TwinSegment {
        self.twin.segments[k]
    }

    pub(super) fn segment_file(&self, k: usize) -> PathBuf {
        let s = self.segment(k);
        segment_path(Path::new(DIR), s.generation, s.file_id)
    }

    /// The offset of each batch of segment `k` that scans on the device.
    pub(super) fn batches(&self, k: usize) -> Vec<usize> {
        let s = self.segment(k);
        let id = SegmentIdentity {
            store_id: self.w.store_id,
            file_id: s.file_id,
            generation: s.generation,
        };
        let bytes = self.fs.read(&self.segment_file(k)).unwrap();
        let found = scan(&bytes, &id, ScanLimit::End).unwrap().batches;
        found.iter().map(|b| b.offset as usize).collect()
    }

    /// Damages every batch of segment `k`; nothing has read them yet. The store may be stopped.
    pub(super) fn damage_segment(&mut self, k: usize) {
        let path = self.segment_file(k);
        for at in self.batches(k) {
            self.fs.poke(&path, at, &[0; 16]);
        }
        assert!(self.batches(k).is_empty());
        self.hurt.insert(k);
        self.unfound.insert(k);
    }

    /// The damage of segment `k` is found and nothing is written of it yet.
    pub(super) fn find_segment(&mut self, k: usize, by: By) {
        match by {
            By::Check => self
                .tasks
                .suspect(kind::LOG_SEGMENT, self.segment(k).file_id),
            By::Reader => drop(self.read_beside()),
        }
    }

    /// The examination decides what is found, and the model finds segment `k`.
    pub(super) fn examine_segment(&mut self, k: usize) {
        self.tasks.examine_turn();
        self.segment_in_twin(k);
        self.compare();
    }

    /// The model finds segment `k` damaged, unless it has.
    pub(super) fn segment_in_twin(&mut self, k: usize) {
        let twin = self.segment(k).twin;
        self.unfound.remove(&k);
        let m = &mut self.twin.model;
        if !m.disk.quarantined.contains(&twin) {
            m.corrupt_hot(twin);
            assert_eq!(m.scrub(), [twin]);
        }
    }

    /// After a start: a find is not kept over one, so each damaged segment with no record is found again (Q-13118); one
    /// with its quarantine alone the examination takes up by itself (Q-12738). Returns how many regions the start's
    /// scan met that no recorded range held (Q-12742).
    pub(super) fn segments_opened(&mut self) -> u64 {
        let owed = |k: &usize| {
            let lost = self.segment(*k).covered || !self.lost_ranges(*k).is_empty();
            self.quarantines(*k) == 0 || !lost
        };
        let owed: Vec<usize> = self.hurt.iter().copied().filter(owed).collect();
        let met = self.w.latch.found_segments();
        let unread = |k: &&usize| {
            met.contains(&self.segment(**k).file_id) && self.lost_ranges(**k).is_empty()
        };
        let unread = self.hurt.iter().filter(unread).count() as u64;
        for &k in &owed {
            if self.tasks.writes {
                if self.quarantines(k) == 0 {
                    self.find_segment(k, By::Check);
                }
                self.tasks.examine_turn();
                self.segment_in_twin(k);
            } else if met.contains(&self.segment(k).file_id) {
                self.segment_in_twin(k);
            }
        }
        unread
    }

    /// Stops the store and starts it with recovery's first sync failing, so that it is up and read-only.
    pub(super) fn start_read_only(&mut self) {
        self.stop();
        let other = std::io::ErrorKind::Other;
        self.fs.fail_nth(FaultOp::SyncDir, "/log", 0, other);
        self.start();
        assert!(!self.tasks.writes);
    }

    /// Stops the read-only store and starts it with no sync failing.
    pub(super) fn start_writable(&mut self) {
        self.stop();
        self.start();
        assert!(self.tasks.writes);
    }

    /// Whether a read of the store's process has met the damage of segment `k`: one that starts from a series
    /// directory reads nothing below its end.
    pub(super) fn met(&self, k: usize) -> bool {
        let id = self.segment(k).file_id;
        self.w.latch.found_segments().contains(&id)
    }

    fn stop(&mut self) {
        let stopped = self.w.shutdown();
        assert!(stopped.is_ok() || !self.tasks.writes, "{stopped:?}");
        self.twin.model.crash();
    }

    pub(super) fn acknowledge_segment(&mut self, k: usize) {
        let s = self.segment(k);
        self.acknowledge_file(kind::LOG_SEGMENT, s.file_id, s.twin);
    }

    pub(super) fn manifest(&self) -> Vec<u8> {
        self.fs.read(&Path::new(DIR).join(MANIFEST)).unwrap()
    }

    pub(super) fn records_a_finding(&self) -> bool {
        !self.records(Quarantine::from_body).is_empty()
    }

    fn records<T>(&self, of: impl Fn(&Body) -> Option<T>) -> Vec<T> {
        let image = read_image(&self.manifest(), &self.w.store_id).unwrap();
        let bodies = image.records.iter().map(|p| &p.record.body);
        bodies.filter_map(of).collect()
    }

    /// How many quarantine records name segment `k`.
    pub(super) fn quarantines(&self, k: usize) -> usize {
        let id = self.segment(k).file_id;
        let names = |q: &Quarantine| {
            let f = q.file.file_ref();
            (f.kind, f.file_id) == (kind::LOG_SEGMENT, id)
        };
        let of = |b: &Body| Quarantine::from_body(b).map(Result::unwrap).filter(names);
        self.records(of).len()
    }

    /// Every lost range recorded, with its first and last positions: the reports may show one as found (Q-13122).
    pub(super) fn recorded_lost(&self) -> Vec<(LostRange, Position, Position)> {
        let at = |(g, s)| Position::new(g, s);
        self.records(|b| match b {
            Body::LostRange(l) => Some((l.clone(), at(l.first), at(l.last))),
            _ => None,
        })
    }

    /// The lost ranges recorded of segment `k`.
    pub(super) fn lost_ranges(&self, k: usize) -> Vec<LostRange> {
        let id = self.segment(k).file_id;
        self.records(|b| match b {
            Body::LostRange(l) if l.file_id == id => Some(l.clone()),
            _ => None,
        })
    }
}

/// The facts of `all` whose positions segment `s` does not hold.
fn outside(all: &[Fact], s: TwinSegment) -> Vec<Fact> {
    let held = |f: &&Fact| !(s.range.0..=s.range.1).contains(&f.position);
    all.iter().filter(held).cloned().collect()
}

/// A reader of the store's process that has read every fact.
fn follower(p: &Pair) -> (Arc<DurableReader>, Vec<Fact>) {
    let r = Arc::new(p.beside().unwrap());
    let whole = power(&r).unwrap();
    assert!(!whole.is_empty());
    (r, whole)
}

/// Segment `k` is recorded lost whole, once, and its loss runs to the end of the wait.
fn recorded_then_closed(p: &mut Pair, k: usize) {
    let s = p.segment(k);
    let at = |q: Position| (q.generation, q.sequence);
    let once = |p: &Pair| {
        assert_eq!(p.quarantines(k), 1);
        let l = p.lost_ranges(k);
        assert_eq!(l.len(), 1, "{l:?}");
        assert_eq!((l[0].first, l[0].last), (at(s.range.0), at(s.range.1)));
    };
    once(p);
    let until = Timestamp(p.clock.wall().0 + DAY.as_nanos() as i64);
    assert_eq!(p.state(), LossState::AwaitingResend { until });
    let requests = p.w.resend_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!((requests[0].first, requests[0].last), s.range);
    let series: Vec<_> = requests[0].series.iter().flatten().map(|s| s.0).collect();
    assert_eq!(series, [Built::get().power]);
    assert_eq!(p.alerting(), 1);
    p.advance(DAY.saturating_sub(TICK));
    p.repair_turn();
    p.tick();
    assert_eq!(p.state(), LossState::AwaitingResend { until });
    p.advance(TICK);
    p.repair_turn();
    assert_eq!(p.state(), LossState::Closed(Closed::ResendEnded));
    assert!(p.w.resend_requests().is_empty());
    assert_eq!(p.alerting(), 1);
    let mut left = p.seen().reasons;
    left.retain(|r| !matches!(r, Raised::Unread(_)));
    assert_eq!(left, BTreeSet::from([Raised::SegmentDamaged(k)]));
    once(p);
}

fn series_directories(fs: &MemFs) -> Vec<PathBuf> {
    let directory = |x: &PathBuf| x.extension().is_some_and(|e| e == "sdir");
    fs.paths().into_iter().filter(directory).collect()
}

fn remove_series_directories(p: &mut Pair) {
    for path in series_directories(&p.fs) {
        p.fs.remove_file(&path).unwrap();
    }
}

fn unknown(r: Result<Vec<Fact>, QueryError>) -> bool {
    matches!(r, Err(QueryError::UnknownSeries))
}

#[test]
fn row_7_a_sealed_segment_damaged_whole_is_recorded_lost_and_closes_at_the_wait() {
    for by in [By::Check, By::Reader] {
        let mut p = Pair::new(Base::Sealed, quiet());
        let (reader, whole) = follower(&p);
        p.damage_segment(BARE);
        p.find_segment(BARE, by);
        if by == By::Reader {
            assert_eq!(p.state(), LossState::Found);
        } else {
            assert!(p.w.losses().is_empty());
        }
        assert_eq!((p.quarantines(BARE), p.lost_ranges(BARE).len()), (0, 0));
        p.examine_segment(BARE);
        recorded_then_closed(&mut p, BARE);
        assert_eq!(settled(|| reader.losses()), p.w.losses());
        let left = outside(&whole, p.segment(BARE));
        assert_eq!(left.len(), whole.len() - 4);
        // One that had read the segment knows no series (Q-13119).
        assert_eq!(follower(&p).1, left, "{by:?}");
        p.acknowledge_segment(BARE);
        assert_eq!(p.alerting(), 0);
        p.restart_after(quiet(), |_| ());
        assert_eq!((p.quarantines(BARE), p.lost_ranges(BARE).len()), (1, 1));
    }
}

#[test]
fn row_7_the_highest_sealed_segment_damaged_whole_is_recorded_lost_and_closes_at_the_wait() {
    for by in [By::Check, By::Reader] {
        let mut p = Pair::new(Base::Sealed, quiet());
        p.damage_segment(NEXT_BARE);
        p.find_segment(NEXT_BARE, by);
        p.examine_segment(NEXT_BARE);
        recorded_then_closed(&mut p, NEXT_BARE);
    }
}

/// Pins Q-13119 (a).
#[test]
fn a_reader_that_read_a_segment_recorded_lost_since_knows_no_series_of_the_released_log() {
    let mut p = Pair::new(Base::Sealed, quiet());
    let (reader, whole) = follower(&p);
    let own = p.w.reader().unwrap();
    assert_eq!(power(&own).unwrap(), whole);
    p.damage_segment(BARE);
    p.find_segment(BARE, By::Check);
    p.examine_segment(BARE);
    for _ in 0..3 {
        assert!(unknown(power(&reader)) && unknown(power(&own)));
        p.advance(DAY);
    }
    assert_eq!(follower(&p).1, outside(&whole, p.segment(BARE)));
}

/// Pins Q-13119 (b).
#[test]
fn a_new_reader_seeded_right_below_a_recorded_loss_knows_no_series_of_the_released_log() {
    let mut p = Pair::new(Base::Sealed, quiet());
    p.damage_segment(NEXT_BARE);
    p.find_segment(NEXT_BARE, By::Check);
    p.examine_segment(NEXT_BARE);
    p.w.shutdown().unwrap();
    let read = |p: &Pair| power(&Arc::new(p.reader().unwrap()));
    remove_series_directories(&mut p);
    assert!(!read(&p).unwrap().is_empty());
    // Where the store's own directories end is a matter of when they were written, so one is made to end there.
    let stopped = Built::get().copy(Base::Sealed).0;
    let decode = |x: PathBuf| {
        let (frame, d) =
            SeriesDirectory::decode(&stopped.read(&x).unwrap(), &p.w.store_id).unwrap();
        (d.through, x, frame, d)
    };
    let written = series_directories(&stopped).into_iter().map(decode);
    let (_, path, frame, mut d) = written.min_by_key(|x| x.0).unwrap();
    d.through.sequence = p.segment(NEXT_BARE).range.0.sequence - 1;
    let file = p.fs.open(&path, OpenMode::CreateNew).unwrap();
    let bytes = d.encode(frame, p.w.store_id).unwrap();
    file.write_at(&bytes, 0).unwrap();
    assert!(unknown(read(&p)));
}

#[test]
fn row_8_a_damaged_segment_under_a_compacted_run_is_quarantined_with_no_loss() {
    let mut p = Pair::new(Base::Sealed, quiet());
    let (reader, whole) = follower(&p);
    p.damage_segment(COVERED);
    p.find_segment(COVERED, By::Check);
    p.examine_segment(COVERED);
    let quarantined_only = |p: &Pair, alerts: usize| {
        assert_eq!(p.quarantines(COVERED), 1);
        assert!(p.lost_ranges(COVERED).is_empty() && p.seen().losses.is_empty());
        assert!(p.w.resend_requests().is_empty());
        assert_eq!(p.alerting(), alerts);
    };
    let healthy = |p: &Pair| {
        assert!(p.w.losses().is_empty());
        assert!(matches!(p.w.health(), Health::Ok), "{:?}", p.w.health());
    };
    quarantined_only(&p, 1);
    healthy(&p);
    // The loss is asked for again after a back-off, and answered the same.
    for d in [kvik_log::writer::DESCRIBE_RETRY_MAX, DAY] {
        p.pass(d);
        assert_ne!(p.tasks.examine.next(), Next::Idle);
        p.examine_segment(COVERED);
        p.repair_turn();
        p.tick();
        quarantined_only(&p, 1);
        healthy(&p);
    }
    let apart = |p: &Pair| power(&Arc::new(p.reader().unwrap())).unwrap();
    assert!(settled(|| reader.losses()).is_empty());
    assert_eq!(reader.attention(), p.w.attention());
    assert!(power(&reader).unwrap() == whole && apart(&p) == whole);
    // That read, and then the start's scan, met the segment: Q-13119 (c) and Q-13120 say what the process shows.
    p.restart_after(quiet(), |_| ());
    p.examine_segment(COVERED);
    quarantined_only(&p, 1);
    assert_eq!(apart(&p), whole);
    p.acknowledge_segment(COVERED);
    quarantined_only(&p, 0);
}

/// Pins Q-13120.
#[test]
fn a_read_of_a_damaged_segment_a_compacted_run_holds_reports_the_sound_positions_above_it_lost() {
    for restart in [false, true] {
        let mut p = Pair::new(Base::Sealed, quiet());
        p.damage_segment(COVERED);
        p.find_segment(COVERED, if restart { By::Check } else { By::Reader });
        p.examine_segment(COVERED);
        if restart {
            assert!(p.w.losses().is_empty());
            p.restart_after(quiet(), |_| ());
        }
        p.advance(DAY);
        p.tasks.examine_turn();
        assert_eq!(p.state(), LossState::Found);
        let l = p.w.losses().remove(0);
        assert_eq!(l.first, Some(p.segment(BARE).range.0));
        assert!(!l.recorded && l.last > Some(p.segment(NEXT_BARE).range.1));
        assert!(matches!(p.w.health(), Health::Degraded { .. }));
        assert!(p.lost_ranges(COVERED).is_empty());
    }
}

/// The loss of a text in the open segment between two whole ones, recorded by a start.
fn tail_lost(p: &mut Pair) -> LossReport {
    p.tail(&["TAIL-0", "TAIL-1", "TAIL-2"]);
    p.restart_after(quiet(), |p| p.damage_tail(1));
    let mut losses = p.w.losses();
    assert_eq!(losses.len(), 1);
    assert!(losses[0].recorded && p.w.resend_requests().len() == 1);
    losses.remove(0)
}

/// Pins Q-13122.
#[test]
fn a_find_that_runs_on_over_a_recorded_loss_hides_it_and_keeps_it_open() {
    let mut p = Pair::new(Base::Sealed, quiet());
    let tail = tail_lost(&mut p);
    p.damage_segment(COVERED);
    p.find_segment(COVERED, By::Check);
    p.examine_segment(COVERED);
    // A start with no seed meets the two in the order of the log; Q-13123 is of the other order.
    p.restart_after(quiet(), remove_series_directories);
    p.advance(DAY);
    p.repair_turn();
    p.tick();
    let l = p.w.losses().remove(0);
    assert_eq!((l.identity, l.recorded), (tail.identity, false));
    assert!(l.first < tail.first && tail.last < l.last);
    assert_eq!(p.state(), LossState::Found);
    assert!(p.w.resend_requests().is_empty());
    // The file is recorded lost under the find, and the call does not say so.
    let call = p.call(ONE);
    p.poke(ONE);
    assert!(p.w.record_file_lost(call).is_err());
    let one = p.file(ONE).file_id;
    assert!(p.recorded_lost().iter().any(|(l, ..)| l.file_id == one));
}

/// Pins Q-13123.
#[test]
fn a_segment_found_damaged_below_a_recorded_loss_met_by_the_same_process_is_not_reported() {
    let mut p = Pair::new(Base::Sealed, quiet());
    let tail = tail_lost(&mut p);
    p.start_read_only();
    p.damage_segment(BARE);
    p.find_segment(BARE, By::Reader);
    assert!(p.met(BARE) && p.lost_ranges(BARE).is_empty());
    let losses = p.w.losses();
    assert_eq!(losses.len(), 1);
    assert_eq!((losses[0].first, losses[0].last), (tail.first, tail.last));
    p.start_writable();
    assert_eq!(p.w.losses().len(), 2);
}

/// Pins Q-13121.
#[test]
fn a_read_only_store_asks_again_for_a_loss_that_closed_and_names_no_corruption() {
    let mut p = Pair::new(Base::Sealed, quiet());
    p.damage_segment(BARE);
    p.find_segment(BARE, By::Check);
    p.examine_segment(BARE);
    p.advance(DAY);
    p.repair_turn();
    let closed = LossState::Closed(Closed::ResendEnded);
    assert_eq!((p.state(), p.alerting()), (closed, 1));
    p.start_read_only();
    let until = Timestamp(p.clock.wall().0 + DAY.as_nanos() as i64);
    assert_eq!(p.state(), LossState::AwaitingResend { until });
    assert_eq!((p.w.resend_requests().len(), p.alerting()), (1, 0));
    let read = p.reader().unwrap().losses().unwrap();
    assert_eq!(read[0].state, Some(closed));
    p.start_writable();
    assert_eq!((p.state(), p.alerting()), (closed, 1));
}

#[test]
fn row_9_damage_found_while_read_only_is_found_then_recorded_by_the_next_start_that_writes() {
    let mut p = Pair::new(Base::Sealed, quiet());
    p.start_read_only();
    let before = p.manifest();
    p.damage_segment(BARE);
    p.find_segment(BARE, By::Reader);
    p.examine_segment(BARE);
    let found = |p: &Pair| {
        assert_eq!(p.state(), LossState::Found);
        assert!(p.w.losses().iter().all(|l| !l.recorded));
        assert!(p.w.resend_requests().is_empty());
        assert_eq!(p.alerting(), 0);
        assert!(matches!(p.w.health(), Health::ReadOnly { .. }));
        assert!(p.manifest() == before, "a read-only store wrote");
    };
    found(&p);
    p.advance(2 * DAY);
    p.w.tick();
    p.w.drive_repair();
    p.tasks.repair_turn();
    p.tasks.examine_turn();
    p.compare();
    found(&p);
    p.start_writable();
    recorded_then_closed(&mut p, BARE);
}

/// Pins Q-13119 (c): the segment is quarantined under its compacted run, or found whole on the device.
#[test]
fn once_a_read_met_a_region_no_reader_of_the_process_knows_a_series_of_the_released_log() {
    for clean in [false, true] {
        let spoiled = Spoiled::default();
        let wrap = |fs| Arc::new(Cached::new(fs, spoiled.clone())) as Arc<dyn Fs>;
        let mut p = Pair::over(Base::Sealed, quiet(), wrap);
        let (reader, whole) = follower(&p);
        let own = p.w.reader().unwrap();
        assert_eq!(power(&own).unwrap(), whole);
        if clean {
            let page = (p.batches(BARE)[1] as u64, vec![0; 64]);
            lock(&spoiled).insert(p.segment_file(BARE), page);
        } else {
            p.damage_segment(COVERED);
        }
        assert!(p.read_beside());
        p.tasks.examine_turn();
        assert_eq!(p.w.latch.found_segments().is_empty(), clean);
        for r in [reader, own] {
            assert!(unknown(power(&r)), "clean {clean}");
        }
        let new = Arc::new(p.beside().unwrap());
        let refused = unknown(power(&new));
        // One that no series directory seeds meets the region in its own read, which breaks nothing.
        assert_eq!(refused, clean || new.seeded(), "clean {clean}");
        assert_eq!(power(&Arc::new(p.reader().unwrap())).unwrap(), whole);
    }
}

#[test]
fn row_28_a_cached_page_that_fails_with_a_clean_device_records_nothing() {
    let spoiled = Spoiled::default();
    let wrap = |fs| Arc::new(Cached::new(fs, spoiled.clone())) as Arc<dyn Fs>;
    let mut p = Pair::over(Base::Sealed, quiet(), wrap);
    let reader = Arc::new(p.beside().unwrap());
    let (before, whole) = (p.manifest(), power(&Arc::new(p.reader().unwrap())).unwrap());
    let page = (p.batches(BARE)[1] as u64, vec![0; 64]);
    lock(&spoiled).insert(p.segment_file(BARE), page);
    let read = |r: &DurableReader| {
        settled(|| r.with(|_, _| Ok(())));
        settled(|| r.losses())
    };
    let met = read(&reader);
    assert_eq!(met.len(), 1, "{met:?}");
    assert_eq!(p.state(), LossState::Found);
    let id = p.segment(BARE).file_id;
    assert_eq!(p.w.latch.found_segments(), [id]);
    p.tasks.examine_turn();
    assert!(p.w.latch.found_segments().is_empty());
    assert!(p.manifest() == before, "a clean segment was written of");
    assert_eq!(p.tasks.handle.stats(p.clock.wall()).transient, 1);
    assert!(p.w.losses().is_empty() && p.w.attention().is_empty());
    assert!(matches!(p.w.health(), Health::Ok));
    p.compare();
    assert!(read(&reader).is_empty());
    assert!(read(&p.beside().unwrap()).is_empty());
    // The process's own readers: Q-13119 (c).
    assert_eq!(power(&Arc::new(p.reader().unwrap())).unwrap(), whole);
}

#[test]
fn a_find_runs_on_only_past_the_end_of_its_damaged_segment() {
    let mut p = Pair::new(Base::Sealed, quiet());
    p.damage_segment(BARE);
    p.find_segment(BARE, By::Check);
    p.examine_segment(BARE);
    let mut l = p.w.losses().remove(0);
    l.recorded = false;
    assert_eq!(l.last, Some(p.segment(BARE).range.1));
    assert!(!p.runs_on(&l));
    l.last.as_mut().unwrap().sequence += 1;
    assert!(p.runs_on(&l));
}

#[test]
fn an_examination_that_found_the_manifest_driven_once_records_in_the_same_turn() {
    let mut p = Pair::new(Base::Sealed, quiet());
    p.damage_segment(BARE);
    p.find_segment(BARE, By::Check);
    let slot = p.w.manifest.as_ref().and_then(|m| m.slot.clone()).unwrap();
    let driven = slot.wait().unwrap();
    assert_ne!(p.tasks.examine.next(), Next::Idle);
    p.tasks.examine.step();
    drop(driven);
    p.examine_segment(BARE);
    assert_eq!((p.quarantines(BARE), p.lost_ranges(BARE).len()), (1, 1));
}

#[test]
#[should_panic(expected = "no case damages segment")]
fn a_finding_of_a_segment_with_no_twin_fails_the_compare() {
    let mut p = Pair::new(Base::Sealed, quiet());
    p.damage_segment(BARE);
    p.find_segment(BARE, By::Check);
    p.twin.segments.truncate(BARE);
    p.tasks.examine_turn();
    p.compare();
}

#[test]
#[should_panic(expected = "the store on the left")]
fn a_finding_paired_with_another_segment_fails_the_compare() {
    let mut p = Pair::new(Base::Sealed, quiet());
    p.damage_segment(BARE);
    p.find_segment(BARE, By::Check);
    p.tasks.examine_turn();
    p.segment_in_twin(NEXT_BARE);
    p.unfound.clear();
    p.compare();
}
