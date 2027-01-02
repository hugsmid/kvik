//! One damaged sealed segment that no record lists, in a store that starts to list, compact and back up: everything
//! above it is listed and uploaded, and a restore reads past it (`docs/spec.md` §8 Corrupt block; Q-221).

use std::collections::BTreeSet;

use super::*;
use crate::durable::restore::open_tests::history;
use crate::health::{LossKind, LossReport};
use crate::{SeriesId, Timestamp, View};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Harm {
    /// One byte in the middle.
    Middle,
    /// One byte of the end marker: every batch stays sound.
    Trailer,
    /// Everything after the header.
    Zeroed,
}

const ROUNDS: i64 = 8;
const STARTS: i64 = 3;
/// Facts emitted in each start.
const MORE: i64 = 6;

/// The listing is off while the store is filled, so that its first start with compaction finds every segment unlisted.
fn config(on: bool, scrub: bool) -> impl Fn(StoreConfig) -> StoreConfig {
    move |mut c| {
        c.chunk_job = false;
        if !scrub {
            c.scrub.period = None;
        }
        c.compaction(CompactionConfig::default().enabled(on))
    }
}

/// On the log's own clock: long enough that a round's batches go into one segment.
const FILL: Duration = Duration::from_millis(300);

fn seal_now(r: &Rig, s: &Store, interval: Duration) {
    r.clock.advance(Duration::from_secs(1));
    s.tick().unwrap();
    std::thread::sleep(interval + Duration::from_millis(40));
    s.tick().unwrap();
}

fn sealed(r: &Rig) -> BTreeSet<u64> {
    let names = r.fs.read_dir(&Path::new(SRC).join(LOG_DIR)).unwrap();
    names
        .into_iter()
        .filter_map(|e| SegmentName::parse(&e.name))
        .filter(|n| n.sealed)
        .map(|n| n.file_id)
        .collect()
}

/// A closed store of at least [`ROUNDS`] sealed segments, filled `per` batches of one fact at a time, one of them
/// harmed: the one with the most batches among those with others on both sides.
fn harmed(per: i64, harm: Option<Harm>) -> (Rig, SeriesId, u64) {
    let r = Rig::new();
    let s = open_with(&r, |c| {
        let mut c = config(false, false)(c);
        c.log.seal_interval = FILL;
        c
    });
    let id = block_on(s.define_series(gauge("site/a/power"))).unwrap();
    for i in 0..ROUNDS * per {
        emit(&s, id, i, i as f64);
        if (i + 1) % per == 0 {
            seal_now(&r, &s, FILL);
        }
    }
    shut(s);
    let path_of = |f| crate::durable::release_executor::segment_path(Path::new(SRC), 0, f);
    let all: Vec<u64> = sealed(&r).into_iter().collect();
    let inner = all[2..all.len() - 1].iter().rev();
    let f = *inner
        .max_by_key(|f| r.fs.read(&path_of(**f)).unwrap().len())
        .unwrap();
    let path = path_of(f);
    let bytes = r.fs.read(&path).unwrap();
    let len = bytes.len();
    match harm {
        None => {}
        Some(Harm::Middle) => r.fs.poke(&path, len / 2, &[bytes[len / 2] ^ 1]),
        Some(Harm::Trailer) => r.fs.poke(&path, len - 1, &[bytes[len - 1] ^ 1]),
        Some(Harm::Zeroed) => {
            let header = kvik_log::header::HEADER_LEN;
            r.fs.poke(&path, header, &vec![0; len - header]);
        }
    }
    (r, id, f)
}

/// Moves the store on until every sealed segment is listed and has its copy.
fn until_listed_and_copied(r: &Rig, s: &Store) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        r.clock.advance(Duration::from_secs(5));
        s.tick().unwrap();
        let listed: BTreeSet<u64> = segments(&catalogue(s))
            .iter()
            .map(|e| e.description.file_id)
            .collect();
        let sealed = sealed(r);
        if listed == sealed && all_copied(s) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "listed {listed:?} of the sealed {sealed:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn data_lost(s: &Store) -> Vec<LossReport> {
    let lost = s.losses().into_iter();
    lost.filter(|l| l.kind == LossKind::DataLost).collect()
}

fn ranges(lost: &[LossReport]) -> Vec<(u64, u64)> {
    let of = |l: &LossReport| (l.first.unwrap().sequence, l.last.unwrap().sequence);
    lost.iter().map(of).collect()
}

fn width(lost: &[LossReport]) -> usize {
    let of = |(a, z): (u64, u64)| (z - a + 1) as usize;
    ranges(lost).into_iter().map(of).sum()
}

fn later(s: &Store, r: &Rig, id: SeriesId, start: i64) {
    for i in 0..MORE {
        emit(s, id, 10_000 + 10 * start + i, i as f64);
        seal_now(r, s, Duration::from_millis(20));
    }
}

#[test]
fn a_damaged_unlisted_segment_does_not_stop_listing() {
    for (harm, per) in [(None, 1), (Some(Harm::Middle), 1), (Some(Harm::Middle), 20)] {
        for scrub in [true, false] {
            let (r, id, _) = harmed(per, harm);
            let sink = Arc::new(MemSink::new());
            for start in 0..STARTS {
                let s = open_with(&r, config(true, scrub));
                attach(&s, sink.clone()).unwrap();
                later(&s, &r, id, start);
                until_listed_and_copied(&r, &s);
                let lost = data_lost(&s);
                assert!(lost.iter().all(|l| l.recorded), "{lost:?}");
                assert_eq!(width(&lost), usize::from(harm.is_some()), "{lost:?}");
                let all = (ROUNDS * per + MORE * (start + 1)) as usize;
                assert_eq!(history(&s, id).len(), all - width(&lost), "start {start}");
                shut(s);
            }
        }
    }
}

#[test]
fn the_reported_loss_does_not_grow_from_start_to_start() {
    for scrub in [true, false] {
        let (r, id, _) = harmed(1, Some(Harm::Middle));
        let sink = Arc::new(MemSink::new());
        let mut first = None;
        for start in 0..STARTS {
            let s = open_with(&r, config(true, scrub));
            attach(&s, sink.clone()).unwrap();
            later(&s, &r, id, start);
            until_listed_and_copied(&r, &s);
            let lost = data_lost(&s);
            assert_eq!(lost.len(), 1);
            assert_eq!(lost[0].acknowledged, start > 0, "{lost:?}");
            assert_eq!(*first.get_or_insert(ranges(&lost)), ranges(&lost));
            block_on(s.acknowledge_losses(&[lost[0].identity])).unwrap();
            shut(s);
        }
    }
}

/// The facts with their times, whatever generation serves them.
fn facts(s: &Store, id: SeriesId) -> Vec<Timestamp> {
    let all = Timestamp(0)..Timestamp(i64::MAX / 2);
    let facts = s.reader().facts(id, all, View::History).unwrap();
    facts.map(|f| f.unwrap().t).collect()
}

#[test]
fn a_restore_over_a_segment_described_as_it_stands_ends_at_the_mark() {
    for harm in [Harm::Middle, Harm::Trailer, Harm::Zeroed] {
        for scrub in [true, false] {
            let (r, id, f) = harmed(5, Some(harm));
            let sink = Arc::new(MemSink::new());
            let s = open_with(&r, config(true, scrub));
            attach(&s, sink.clone()).unwrap();
            later(&s, &r, id, 0);
            until_listed_and_copied(&r, &s);
            let c = catalogue(&s);
            let listed = segments(&c);
            assert!(listed.iter().any(|e| e.description.file_id == f));
            let end = listed.iter().filter_map(|e| e.description.range).max();
            let (_, end) = end.unwrap();
            let (want, reported) = (facts(&s, id), ranges(&data_lost(&s)));
            let lost = width(&data_lost(&s));
            match harm {
                Harm::Middle => assert_eq!(lost, 1),
                Harm::Trailer => assert_eq!(lost, 0),
                // More than one, so that one bad batch leaves others.
                Harm::Zeroed => assert!(lost > 1, "{reported:?}"),
            }
            assert_eq!(want.len(), (5 * ROUNDS + MORE) as usize - lost, "{harm:?}");
            shut(s);
            let got = r.restore("restored", sink).unwrap();
            assert_eq!((got.generation, got.sequence), end, "{harm:?}");
            let s = r.open("restored").unwrap();
            assert_eq!(facts(&s, id), want, "{harm:?}");
            assert_eq!(ranges(&data_lost(&s)), reported, "{harm:?}");
            shut(s);
        }
    }
}
