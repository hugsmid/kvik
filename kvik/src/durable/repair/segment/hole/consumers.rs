//! What consumers get at a hole of an open store: one the compacted files serve, one owed until its loss is recorded or
//! the wait for a copy is over, and one recorded behind them (`docs/spec.md` §4 Resync, Overflow; Q-13016, Q-13017).

use super::*;
use crate::consume::{DeliveryKind, Funnel, ResyncCause, Select, Start};
use crate::durable::Writer;
use crate::durable::read::chunk_rig::{SEAL, acked};
use crate::durable::repair_copy::COPY_WAIT;
use crate::types::{Intent, Reading, SeriesId, Value};
use crate::{Timestamp, View};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Got {
    /// The sequence of a fact.
    Fact(u64),
    /// Its cause and the sequence its `forget_above` names.
    Resync(ResyncCause, Option<u64>),
}

const BEHIND_LOG: Got = Got::Resync(ResyncCause::CursorBehindLog, None);
const RESUME: Got = Got::Resync(ResyncCause::Resume, None);
/// A loss recorded while the store runs, to a consumer past it.
const PLAIN: Got = Got::Resync(ResyncCause::ResetPoint, None);

fn reset(above: u64) -> Got {
    Got::Resync(ResyncCause::ResetPoint, Some(above))
}

/// `"low"` confirms nothing before the store is shut; `"level"` everything.
pub(super) fn routed(name: &str, kept: Kept) -> Base {
    let b = base_with(name, kept, |rig| {
        for n in ["low", "level"] {
            rig.w.take_consumer(n, Start::Now, &Select::None).unwrap();
            rig.moving(|| rig.w.route(n, &Funnel::facts(Select::All)).unwrap());
            rig.w.release(n);
        }
    });
    let s = Run::open(&b, kept, true, false);
    s.take("level");
    s.until("level", |s| s.got("level").last() == Some(&RESUME));
    s.shut();
    b
}

/// As [`routed`], each consumer of `names` with a gate on the first series; the first confirms nothing, the second up
/// to position `mid`, the others everything.
pub(super) fn whole_base(
    name: &str,
    kept: Kept,
    names: [&'static str; 3],
    mid: u64,
    gate: fn(u32) -> crate::gate::Gate,
) -> Base {
    let b = base_with(name, kept, |rig| {
        for n in names {
            rig.w.take_consumer(n, Start::Now, &Select::None).unwrap();
            rig.moving(|| rig.w.route(n, &Funnel::facts(Select::All)).unwrap());
            rig.moving(|| rig.w.watch(n, "high", &gate(rig.ids[0].0)).unwrap());
            rig.w.release(n);
        }
    });
    let s = Run::open(&b, kept, true, false);
    for (n, to) in [(names[1], mid), (names[2], u64::MAX)] {
        s.w.take_consumer(n, Start::Now, &Select::None).unwrap();
        let mut done = false;
        s.until(n, |s| {
            while let Some(d) = s.w.poll_delivery(n, None).unwrap() {
                done |= d.position.sequence >= to
                    || matches!(&d.kind, DeliveryKind::Resync(r) if r.cause == ResyncCause::Resume);
                if d.position.sequence <= to {
                    s.w.confirm(n, d.id).unwrap();
                }
            }
            done
        });
    }
    s.shut();
    b
}

pub(super) struct Run {
    b: Base,
    pub(super) w: Arc<Writer>,
    got: Mutex<std::collections::BTreeMap<&'static str, Vec<Got>>>,
}

impl Run {
    fn open(b: &Base, kept: Kept, scrub: bool, attached: bool) -> Run {
        Run::try_open(b, kept, scrub, attached).unwrap()
    }

    pub(super) fn try_open(
        b: &Base,
        kept: Kept,
        scrub: bool,
        attached: bool,
    ) -> Result<Run, crate::OpenError> {
        crate::durable::LOG_ON_ENV_CLOCK.set(true);
        let mut c = b.config.clone().env(b.env.clone());
        c.chunk_job = matches!(kept, Kept::Listed | Kept::Compacted);
        c.compaction.enabled = false;
        if !scrub {
            c.scrub.period = None;
        }
        let w = Writer::open(&c)?;
        let gauge = &w.backup.gauge.attached;
        gauge.store(attached, std::sync::atomic::Ordering::SeqCst);
        Ok(Run {
            b: b.clone(),
            w,
            got: Default::default(),
        })
    }

    fn take(&self, name: &'static str) {
        self.w
            .take_consumer(name, Start::Now, &Select::None)
            .unwrap();
        self.got.lock().unwrap().insert(name, Vec::new());
    }

    /// Everything `name` was handed since it was taken, each delivery confirmed.
    fn got(&self, name: &'static str) -> Vec<Got> {
        let mut all = self.got.lock().unwrap();
        let got = all.get_mut(name).unwrap();
        while let Some(d) = self.w.poll_delivery(name, None).unwrap() {
            got.push(match &d.kind {
                DeliveryKind::Fact(_) => Got::Fact(d.position.sequence),
                DeliveryKind::Resync(r) => Got::Resync(r.cause, r.forget_above.map(|p| p.sequence)),
                k => panic!("{k:?}"),
            });
            self.w.confirm(name, d.id).unwrap();
            assert!(got.len() < 1_000, "{name} is handed without end: {got:?}");
        }
        got.clone()
    }

    /// Moves the store's time on, half a second at a turn of its threads, until `f`.
    pub(super) fn until(&self, what: &str, mut f: impl FnMut(&Run) -> bool) {
        for _ in 0..4_000 {
            if f(self) {
                return;
            }
            self.b.clock.advance(Duration::from_millis(500));
            std::thread::sleep(Duration::from_millis(2));
        }
        panic!("{what}: {:?}, {:?}", self.got, self.b.records());
    }

    /// As [`Run::until`], for `secs` of the store's time in steps the examination may act between.
    fn pass(&self, secs: u64) {
        let step = (secs / 100).max(1);
        for _ in 0..secs.div_ceil(step) {
            self.b.clock.advance(Duration::from_secs(step));
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Records one reading at `t` and returns its sequence.
    pub(super) fn emit(&self, t: i64) -> u64 {
        self.emit_at(t, t as f64)
    }

    /// As [`Run::emit`], of value `v`, now.
    pub(super) fn emit_value(&self, v: f64) -> u64 {
        self.emit_at(0, v)
    }

    fn emit_at(&self, t: i64, v: f64) -> u64 {
        let id = SeriesId(self.b.series[0]);
        let at = Timestamp(crate::env::Clock::wall(&self.b.clock).0 + t);
        let r = Reading::new(id, at, Value::F64(v));
        let e = self.w.emit(&[r], Intent::Normal, true).unwrap();
        let ack = acked(e, &self.b.clock, Duration::from_millis(1));
        assert!(ack.recorded() > 0, "{ack:?}");
        self.w.log().as_ref().unwrap().stats().durable.sequence
    }

    /// As [`Run::emit`], in a segment of its own above those before it, which seal.
    pub(super) fn seal_then(&self, t: i64) -> u64 {
        self.sealing(|| self.emit(t))
    }

    /// As [`Run::emit_value`], likewise.
    pub(super) fn seal_value(&self, v: f64) -> u64 {
        self.sealing(|| self.emit_value(v))
    }

    fn sealing(&self, emit: impl FnOnce() -> u64) -> u64 {
        let sealed = || self.w.log().as_ref().unwrap().stats().sealed_segments;
        let before = sealed();
        self.b.clock.advance(SEAL + Duration::from_secs(1));
        let at = emit();
        self.until("sealed", |_| sealed() > before);
        // The segment in use, due before the batch, may have sealed without it.
        let before = sealed();
        if self.b.newest_sealed_end() < Some(at) {
            self.b.clock.advance(SEAL + Duration::from_secs(1));
            self.until("its own sealed", |_| {
                // The writer looks at a manual clock only when it is woken.
                let _ = self.w.log().as_ref().unwrap().sync_mark();
                sealed() > before || self.b.newest_sealed_end() >= Some(at)
            });
        }
        at
    }

    /// A lookup that meets the hole, as a query does.
    pub(super) fn look(&self) {
        let all = crate::TimeRange {
            from: Timestamp(0),
            to: Timestamp(i64::MAX / 2),
        };
        for &id in &self.b.series {
            // A kill may have come before.
            let Ok(r) = self.w.reader() else { return };
            let facts = crate::durable::reader::facts::facts(r, SeriesId(id), all, View::History);
            if let Ok(facts) = facts {
                facts.for_each(drop);
            }
        }
    }

    pub(super) fn shut(self) {
        self.w.shutdown().unwrap();
    }
}

/// Below it are two definitions and two routes.
pub(super) const FIRST_FACT: u64 = 5;

/// The facts of the segments of `b` in `of`.
fn facts(b: &Base, of: std::ops::Range<usize>) -> Vec<Got> {
    let all = b.segments[of].iter();
    let each = all.flat_map(|&(_, (first, last))| first.max(FIRST_FACT)..=last);
    each.map(Got::Fact).collect()
}

/// Every setting of the chunk job and the scheduled check.
const SETTINGS: [(Kept, bool); 4] = [
    (Kept::Unlisted, true),
    (Kept::Unlisted, false),
    (Kept::Listed, true),
    (Kept::Listed, false),
];

const HARMS: [fn(&Base, u64); 2] = [Base::zero, |b, f| drop(b.remove(f))];

#[test]
fn a_consumer_that_meets_a_served_hole_gets_one_resync_and_live_facts() {
    for harm in HARMS {
        for scrub in [true, false] {
            let b = routed("served-consumer", Kept::Compacted);
            harm(&b, b.segments[2].0);
            let s = Run::open(&b, Kept::Compacted, scrub, false);
            s.take("low");
            let mut want = facts(&b, 0..2);
            want.push(BEHIND_LOG);
            s.until("the resync", |s| s.got("low") == want);
            want.push(Got::Fact(s.emit(1)));
            s.until("live", |s| s.got("low") == want);
            s.pass(60);
            assert_eq!(s.got("low"), want);
            assert_eq!(b.lost(), []);
            s.shut();
        }
    }
}

#[test]
fn a_consumer_waits_at_an_owed_hole_then_gets_its_reset_point() {
    for harm in HARMS {
        for (kept, scrub) in SETTINGS {
            let b = routed("owed-consumer", kept);
            let (f, (first, _)) = b.segments[2];
            harm(&b, f);
            let s = Run::open(&b, kept, scrub, false);
            s.take("low");
            let below = facts(&b, 0..2);
            for _ in 0..5 {
                assert_eq!(s.got("low"), below);
                std::thread::sleep(Duration::from_millis(5));
            }
            s.until("the reset point", |s| s.got("low").len() > below.len());
            let got = s.got("low");
            assert_eq!(b.lost(), [b.segments[2].1]);
            assert_eq!(got[below.len()], reset(first - 1));
            s.until("the resume", |s| s.got("low").last() == Some(&RESUME));
            let above: Vec<_> = facts(&b, 3..b.segments.len());
            let got = s.got("low");
            assert_eq!(got[below.len() + 1..][..above.len()], above);
            let live = Got::Fact(s.emit(1));
            s.until("live", |s| s.got("low").last() == Some(&live));
            assert_eq!(s.got("low").len(), got.len() + 1);
            s.shut();
        }
    }
}

/// No later batch shows that the log's end does not read, and nothing is recorded of the mark's segment.
#[test]
fn a_consumer_waits_at_an_end_of_the_log_that_does_not_read() {
    for (kept, scrub) in SETTINGS {
        let b = routed("unread-end", kept);
        let end = b.segments.len() - 1;
        let (f, (first, last)) = b.segments[end];
        let s = Run::open(&b, kept, scrub, false);
        b.zero(f);
        s.take("low");
        let below = facts(&b, 0..end);
        for _ in 0..5 {
            assert_eq!(s.got("low"), below);
            std::thread::sleep(Duration::from_millis(5));
        }
        let above = Got::Fact(s.emit(1));
        s.until("the reset point", |s| s.got("low").len() > below.len());
        assert_eq!(b.lost(), [(first, last)]);
        assert_eq!(s.got("low")[below.len()], reset(first - 1));
        let live = Got::Fact(s.emit(2));
        s.until("live", |s| s.got("low").last() == Some(&live));
        assert!(s.got("low").contains(&above));
        s.shut();
    }
}

#[test]
fn a_consumer_past_a_hole_recorded_while_the_store_runs_gets_one_plain_resync() {
    for harm in HARMS {
        for (kept, scrub) in SETTINGS {
            let b = routed("past-consumer", kept);
            let s = Run::open(&b, kept, scrub, false);
            s.take("level");
            s.until("level", |s| s.got("level") == [RESUME]);
            harm(&b, b.segments[2].0);
            s.until("recorded", |s| {
                s.look();
                !b.lost().is_empty()
            });
            s.until("the resync", |s| s.got("level") == [RESUME, PLAIN]);
            s.pass(60);
            let live = Got::Fact(s.emit(1));
            s.until("live", |s| s.got("level") == [RESUME, PLAIN, live]);
            s.shut();
        }
    }
}

/// The deliverer holds the lost range's facts, taken in this run.
#[test]
fn a_consumer_taken_behind_a_range_recorded_in_this_run_gets_its_reset_point_once() {
    for (kept, scrub) in SETTINGS {
        for alone in [false, true] {
            let b = routed("behind-recorded", kept);
            let s = Run::open(&b, kept, scrub, false);
            if !alone {
                s.take("level");
                s.until("level", |s| s.got("level") == [RESUME]);
            }
            let sent: Vec<_> = (1..=3).map(|t| s.seal_then(t)).collect();
            if !alone {
                s.until("taken", |s| s.got("level").contains(&Got::Fact(sent[2])));
            }
            let holds = |(_, (a, z)): &(u64, (u64, u64))| (*a..=*z).contains(&sent[1]);
            b.remove(b.sealed().into_iter().find(holds).unwrap().0);
            s.until("recorded", |s| {
                s.look();
                !b.lost().is_empty()
            });
            let [(first, last)] = b.lost()[..] else {
                panic!("{:?}", b.lost())
            };
            s.take("low");
            let live = s.emit(4);
            s.until("live", |s| s.got("low").contains(&Got::Fact(live)));
            s.pass(60);
            let got = s.got("low");
            // What is still held of the range comes before its reset point, but for the fact at its last position.
            let mut want: Vec<_> = (FIRST_FACT..last).map(Got::Fact).collect();
            want.push(reset(first - 1));
            want.extend((last + 1..=live).map(Got::Fact));
            let told: Vec<_> = got.iter().filter(|g| **g != RESUME).copied().collect();
            assert_eq!(told, want, "{kept:?} alone {alone}");
            assert_eq!(got.len(), want.len() + 1, "one resume: {got:?}");
            s.shut();
        }
    }
}

/// The start reads the range's facts again.
#[test]
fn a_consumer_behind_a_recorded_range_whose_file_is_back_gets_its_reset_point_once() {
    for (kept, scrub) in SETTINGS {
        let b = routed("behind-back", kept);
        let (f, (first, last)) = b.segments[2];
        let s = Run::open(&b, kept, scrub, false);
        s.take("level");
        s.until("level", |s| s.got("level") == [RESUME]);
        let bytes = b.remove(f);
        s.until("recorded", |s| {
            s.look();
            !b.lost().is_empty()
        });
        s.shut();
        assert_eq!(b.lost(), [(first, last)]);
        b.put(f, &bytes);
        let s = Run::open(&b, kept, scrub, false);
        s.take("low");
        let live = s.emit(1);
        s.until("live", |s| s.got("low").contains(&Got::Fact(live)));
        s.pass(60);
        let got = s.got("low");
        // What is still held of the range comes before its reset point, but for the fact at its last position.
        let mut want: Vec<_> = (FIRST_FACT..last).map(Got::Fact).collect();
        want.push(reset(first - 1));
        want.extend((last + 1..=live).map(Got::Fact));
        let told: Vec<_> = got.iter().filter(|g| **g != RESUME).copied().collect();
        assert_eq!(told, want, "{kept:?} {scrub}");
        assert_eq!(got.len(), want.len() + 1, "one resume: {got:?}");
        s.shut();
    }
}

#[test]
fn a_consumer_past_a_damaged_region_recorded_while_the_store_runs_gets_one_plain_resync() {
    let b = routed("past-region", Kept::Listed);
    let s = Run::open(&b, Kept::Listed, true, false);
    s.take("level");
    s.until("level", |s| s.got("level") == [RESUME]);
    let (f, lost) = b.segments[2];
    b.fs.poke(&b.path(f), HEADER_LEN + 20, &[0xff; 4]);
    s.until("recorded", |s| {
        s.look();
        !b.lost().is_empty()
    });
    assert_eq!(b.lost(), [lost]);
    s.until("the resync", |s| s.got("level") == [RESUME, PLAIN]);
    s.pass(60);
    assert_eq!(s.got("level"), [RESUME, PLAIN]);
    s.shut();
}

/// The deliverer reads nothing before the first consumer is taken, so its own read meets the segment that is gone.
#[test]
fn a_missing_segment_does_not_stop_live_delivery() {
    for (kept, scrub) in SETTINGS {
        let b = routed("live-goes-on", kept);
        let s = Run::open(&b, kept, scrub, false);
        b.remove(b.segments[2].0);
        s.take("low");
        s.take("level");
        let live = Got::Fact(s.emit(1));
        for n in ["low", "level"] {
            s.until(n, |s| s.got(n).contains(&live));
        }
        assert_eq!(b.lost(), [b.segments[2].1]);
        s.shut();
    }
}

#[test]
fn a_wait_for_a_copy_ends_after_copy_wait() {
    let b = routed("copy-wait", Kept::Listed);
    b.remove(b.segments[2].0);
    let s = Run::open(&b, Kept::Listed, true, true);
    s.take("low");
    let below = facts(&b, 0..2);
    s.until("the finding", |s| {
        s.got("low");
        b.quarantines() > 0
    });
    s.pass(COPY_WAIT.as_secs() - 60);
    assert_eq!(s.got("low"), below);
    s.pass(120);
    let mut want = below;
    want.push(BEHIND_LOG);
    s.until("the resync", |s| s.got("low") == want);
    want.push(Got::Fact(s.emit(1)));
    s.until("live", |s| s.got("low") == want);
    assert_eq!(b.lost(), [], "a copy may still come");
    s.shut();
}

#[test]
fn a_catch_up_whose_reads_fail_for_a_minute_names_the_segment_in_health() {
    let b = routed("named", Kept::Unlisted);
    let s = Run::open(&b, Kept::Unlisted, false, false);
    let f = b.segments[2].0;
    b.fs.fail_reads(Some(&format!("{f:016x}.kvl")));
    s.take("low");
    let named = |s: &Run| {
        let reason = crate::health::Reason::SegmentUnreadable { file_id: f };
        matches!(s.w.health(), crate::Health::Degraded { reasons } if reasons.contains(&reason))
    };
    for _ in 0..55 {
        assert_eq!(s.got("low"), []);
        assert!(!named(&s), "{:?}", s.w.health());
        s.pass(1);
    }
    s.until("named", |s| {
        s.got("low");
        named(s)
    });
    assert!(s.w.stats().delivery.refresh_errors > 0);
    b.fs.fail_reads(None);
    s.until("read", |s| s.got("low").last() == Some(&RESUME));
    s.until("not named", |s| !named(s));
    assert_eq!(b.lost(), []);
    s.shut();
}

#[test]
fn a_restart_does_not_start_copy_wait_again() {
    let b = routed("copy-wait-restart", Kept::Listed);
    b.remove(b.segments[2].0);
    let s = Run::open(&b, Kept::Listed, true, true);
    s.take("low");
    s.until("the finding", |s| {
        s.got("low");
        b.quarantines() > 0
    });
    s.pass(COPY_WAIT.as_secs() * 2 / 3);
    s.shut();
    let s = Run::open(&b, Kept::Listed, true, true);
    s.take("low");
    assert_eq!(s.got("low"), []);
    s.pass(COPY_WAIT.as_secs() / 3 - 120);
    assert_eq!(s.got("low"), []);
    s.pass(240);
    s.until("the resync", |s| s.got("low") == [BEHIND_LOG]);
    assert_eq!(b.lost(), []);
    s.shut();
}

#[test]
fn two_gone_neighbours_are_passed_as_one() {
    for kept in [Kept::Unlisted, Kept::Listed, Kept::Compacted] {
        let b = routed("neighbours", kept);
        let (one, two) = if kept == Kept::Compacted {
            (1, 2)
        } else {
            (2, 3)
        };
        b.remove(b.segments[one].0);
        b.remove(b.segments[two].0);
        let s = Run::open(&b, kept, true, false);
        s.take("low");
        let live = Got::Fact(s.emit(1));
        s.until("live", |s| {
            let got = s.got("low");
            got.last() == Some(&live) || got.last() == Some(&BEHIND_LOG)
        });
        let got = s.got("low");
        let resyncs = got.iter().filter(|g| matches!(g, Got::Resync(..)));
        let resyncs: Vec<_> = resyncs.copied().collect();
        let points = [one, two].map(|i| reset(b.segments[i].1.0 - 1));
        match kept {
            Kept::Compacted => assert_eq!(resyncs, [BEHIND_LOG]),
            Kept::Unlisted | Kept::Part => assert_eq!(resyncs, [points[0], RESUME], "{got:?}"),
            // Each is recorded by itself: the consumer may be told of the first before the second is.
            Kept::Listed => assert!(
                resyncs == [points[0], RESUME] || resyncs == [points[0], points[1], RESUME],
                "{got:?}"
            ),
        }
        s.shut();
    }
}

#[test]
fn a_reader_started_past_a_gone_segment_delivers_no_fact_twice() {
    for kept in [Kept::Unlisted, Kept::Listed] {
        let b = routed("twice", kept);
        let s = Run::open(&b, kept, true, false);
        s.take("level");
        s.until("level", |s| s.got("level") == [RESUME]);
        let mut want = vec![RESUME];
        // A segment of its own, sealed, below others that the deliverer has read.
        for t in 1..=3 {
            want.push(Got::Fact(s.seal_then(t)));
        }
        s.until("taken", |s| s.got("level") == want);
        let mut now = b.sealed_names();
        now.sort_unstable();
        b.remove(now[now.len() - 3]);
        want.push(Got::Fact(s.emit(4)));
        s.until("live", |s| s.got("level").contains(&want[4]));
        s.until("recorded", |s| {
            s.look();
            !b.lost().is_empty()
        });
        s.pass(30);
        want.push(Got::Fact(s.emit(5)));
        s.until("live again", |s| {
            s.got("level").contains(want.last().unwrap())
        });
        let got = s.got("level");
        let facts = |g: &[Got]| {
            let of = |g: &&Got| matches!(g, Got::Fact(_));
            g.iter().filter(of).copied().collect::<Vec<_>>()
        };
        assert_eq!(facts(&got), facts(&want), "{got:?}");
        let plain = got.iter().filter(|g| **g == PLAIN).count();
        assert_eq!(plain, 1, "{got:?}");
        s.shut();
    }
}
