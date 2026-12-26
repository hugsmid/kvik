//! The series directory after a start from the log over a released prefix holds the released facts' state (`format.md`
//! A.18, `spec.md` §3 Seeded start).

use super::executor::appender;
use super::executor_loss::log_loss;
use super::resync::block_on;
use super::*;
use crate::config::ReaderConfig;
use crate::consume::{Condition, ConditionState, DeliveryKind, Funnel, Select, Start};
use crate::durable::completion::Emitted;
use crate::durable::read::chunks::Chunks;
use crate::health::Alert;
use crate::read::{LiveOptions, ReadAnswer, View};
use crate::series::{ChangedAtKind, Timing, ValueType};
use crate::store::{Reader, Store};
use crate::types::{Position, Quality};
use crate::{Query, QueryError, Selection};
use kvik_log::directory::Family;
use kvik_log::directory::series::{SeriesDirectory, SeriesEntry, StartCounts};
use kvik_log::writer::Position as LogPos;

const HOUR_NS: i64 = 3_600_000_000_000;
/// The rig's clock at its start.
const NOW: i64 = 1_767_614_400_000_000_000;

/// Emits `row` on a clock moved on by a second, and further while its commit is paced; returns what became of it.
fn send(r: &Rig, w: &Arc<Writer>, row: Reading) -> String {
    r.clock.advance(Duration::from_secs(1));
    match w.emit(&[row], Intent::Normal, true).unwrap() {
        Emitted::Queued(mut q) => {
            let mut cx = Context::from_waker(Waker::noop());
            loop {
                if let Poll::Ready(x) = q.poll(&mut cx) {
                    return format!("{:?}", q.finish(x).unwrap());
                }
                std::thread::sleep(Duration::from_millis(1));
                r.clock.advance(Duration::from_millis(10));
            }
        }
        Emitted::Ready(a) => format!("{a:?}"),
    }
}

fn text(id: SeriesId, t: i64, v: &str) -> Reading {
    Reading::new(id, Timestamp(t), Value::Text(v.into()))
}

fn bad(id: SeriesId, t: i64) -> Reading {
    text(id, t, "BAD").with_quality(Quality::Bad)
}

type Rows<'a> = &'a dyn Fn(SeriesId) -> Vec<Reading>;

/// An open store of three sealed segments with one series of `kind` and `timing` per element of `quiet` (versioned,
/// its rows in the first segment, its rows in the third after that one's first batch).
fn three_sealed(
    name: &str,
    kind: Kind,
    timing: Timing,
    quiet: &[(bool, Rows<'_>, Rows<'_>)],
) -> (Rig, Arc<Writer>, Vec<SeriesId>) {
    super::super::super::super::LOG_ON_ENV_CLOCK.set(true);
    listing::LISTS.set(false);
    let r = rig(name, true);
    let w = Writer::open(&r.config).unwrap();
    let busy = define(&w);
    let ids: Vec<SeriesId> = quiet
        .iter()
        .enumerate()
        .map(|(k, (versioned, _, _))| {
            r.clock.advance(Duration::from_secs(1));
            let spec = SeriesSpec::new(format!("a/b/q{k}"), kind.clone(), "")
                .timing(timing)
                .staleness(Duration::from_secs(3_600));
            w.define(&if *versioned {
                spec.versioned(ChangedAtKind::Version)
            } else {
                spec
            })
            .unwrap()
        })
        .collect();
    for (id, (_, low, _)) in ids.iter().zip(quiet) {
        for row in low(*id) {
            send(&r, &w, row);
        }
    }
    for k in 0..3 {
        emit(&w, busy, 10 * k as i64, &format!("SEG-{k}"));
        if k == 2 {
            for (id, (_, _, third)) in ids.iter().zip(quiet) {
                for row in third(*id) {
                    send(&r, &w, row);
                }
            }
        }
        r.clock.advance(SEAL + Duration::from_secs(1));
        emit(&w, busy, 10 * k as i64 + 1, &format!("NEXT-{k}"));
        until("a segment sealed", || {
            r.clock.advance(Duration::from_millis(100));
            w.log().as_ref().unwrap().stats().sealed_segments > k as u64
        });
    }
    (r, w, ids)
}

/// A closed store with one series per element of `quiet` (versioned, its rows in the first segment, its rows after
/// the last sealed one); the lower two of three sealed segments are released and unlinked. The series directory is
/// the one a start from the whole log wrote before that.
fn released(name: &str, quiet: &[(bool, Rows<'_>, Rows<'_>)]) -> (Rig, Vec<SeriesId>) {
    released_of(name, Timing::Observed, quiet)
}

fn released_of(
    name: &str,
    timing: Timing,
    quiet: &[(bool, Rows<'_>, Rows<'_>)],
) -> (Rig, Vec<SeriesId>) {
    let low: Vec<_> = quiet.iter().map(|(v, low, _)| (*v, *low, NONE)).collect();
    let (r, w, ids) = three_sealed(name, Kind::Text, timing, &low);
    let gone = compact_and_release(&r, &w, 2, true);
    for (id, (_, _, kept)) in ids.iter().zip(quiet) {
        for row in kept(*id) {
            send(&r, &w, row);
        }
    }
    w.shutdown().unwrap();
    drop(w);
    unseeded_start(&r);
    unlink(&r, &gone);
    (r, ids)
}

const NONE: Rows<'static> = &|_| Vec::new();

/// Removes the series directories, as a power loss may (`format.md` A.18), and starts and stops the store once.
fn unseeded_start(r: &Rig) {
    drop_directory(r);
    start_and_stop(r);
}

/// Starts and stops the store, once its start wrote the derived files it would write: the status file is the last.
/// Returns whether the start was seeded.
fn start_and_stop(r: &Rig) -> bool {
    for (_, p) in kvik_log::directory::generations(&r.fs, &r.dir, Family::Status) {
        r.fs.remove_file(&p).unwrap();
    }
    let w = Writer::open(&r.config).unwrap();
    until("the start's derived files", || {
        r.clock.advance(Duration::from_millis(100));
        !kvik_log::directory::generations(&r.fs, &r.dir, Family::Status).is_empty()
    });
    let seeded = lock(&w.counters).start_seeded;
    w.shutdown().unwrap();
    seeded
}

fn drop_directory(r: &Rig) {
    for (_, p) in kvik_log::directory::generations(&r.fs, &r.dir, Family::Series) {
        r.fs.remove_file(&p).unwrap();
    }
}

fn entry(r: &Rig, id: SeriesId) -> Option<SeriesEntry> {
    let store_id = kvik_log::store::read_descriptor(&r.fs, &r.dir)
        .unwrap()
        .store_id;
    let read = kvik_log::directory::read_latest(&r.fs, &r.dir, Family::Series, |b| {
        SeriesDirectory::decode(b, &store_id)
    });
    let (_, d) = read.unwrap()?;
    d.entries.into_iter().find(|e| e.series_id == id.0)
}

/// `e` with the counts of a kept log that holds no fact of the series (Q-13620).
fn uncounted(e: SeriesEntry) -> SeriesEntry {
    SeriesEntry {
        fact_count: 0,
        counts: e.counts.map(|c| StartCounts {
            late: 0,
            future: 0,
            ..c
        }),
        ..e
    }
}

#[test]
fn the_directory_written_after_an_unseeded_start_names_a_series_only_the_compacted_files_hold() {
    let t = NOW - 1_000 * HOUR_NS;
    let (r, ids) = released(
        "below-names",
        &[
            // The last fact by position is not the latest by `t`.
            (
                false,
                &|q| vec![text(q, t, "HIGH"), text(q, t - 9 * HOUR_NS, "LATE")],
                NONE,
            ),
            // The good fact and the lateness reference lie far apart.
            (
                false,
                &|q| {
                    let mut rows = vec![text(q, t - 700 * HOUR_NS, "GOOD")];
                    rows.extend((0..40).map(|k| bad(q, t + k)));
                    rows
                },
                NONE,
            ),
            (
                false,
                &|q| vec![text(q, t, "GOOD"), text(q, NOW + 900 * HOUR_NS, "AHEAD")],
                NONE,
            ),
            (false, &|q| vec![bad(q, t), bad(q, t + 1)], NONE),
            (
                true,
                &|q| {
                    vec![
                        text(q, t, "HIGH").changed_at(9),
                        text(q, t, "LOW").changed_at(7),
                    ]
                },
                NONE,
            ),
        ],
    );
    let whole: Vec<_> = ids.iter().map(|id| entry(&r, *id).unwrap()).collect();
    assert_eq!(whole[0].latest_t, Some(t));
    assert_eq!(whole[1].candidate.unwrap().t, t - 700 * HOUR_NS);
    assert_eq!(
        whole[2].lateness_reference,
        Some(t),
        "the fact ahead is not it"
    );
    unseeded_start(&r);
    for (id, whole) in ids.iter().zip(whole) {
        assert_eq!(entry(&r, *id), Some(uncounted(whole)));
    }
}

#[test]
fn a_seeded_start_after_it_gives_what_the_start_from_the_whole_log_gives() {
    let t = NOW - 1_000 * HOUR_NS;
    let run = |whole: bool| {
        let (r, ids) = released(
            &format!("below-seeded-{whole}"),
            &[(
                false,
                &|q| vec![text(q, t - 5, "LOW"), text(q, t, "HIGH")],
                NONE,
            )],
        );
        let q = ids[0];
        unseeded_start(&r);
        if whole {
            drop_directory(&r);
        }
        crate::durable::seed::WHOLE.set(whole);
        let w = Writer::open(&r.config);
        crate::durable::seed::WHOLE.set(false);
        let w = w.unwrap();
        let met = crate::durable::seed::PROBE.get();
        assert_eq!(lock(&w.counters).start_seeded, !whole, "{met:?}");
        let told: Vec<String> = [
            text(q, t, "HIGH"),
            text(q, t - 5, "LOW"),
            text(q, t, "OTHER"),
            text(q, t - 1, "LATE"),
            text(q, t + 1, "NEXT"),
        ]
        .into_iter()
        .map(|row| send(&r, &w, row))
        .collect();
        w.shutdown().unwrap();
        let reader = reader(&r);
        let all = Timestamp(i64::MIN)..Timestamp(i64::MAX);
        let held: Vec<_> = reader
            .facts(q, all, View::History)
            .unwrap()
            .map(|f| f.map(|f| (f.t, f.position, f.value, f.flags)).unwrap())
            .collect();
        (told, held)
    };
    let (seeded, whole) = (run(false), run(true));
    assert_eq!(seeded, whole);
    assert_eq!(seeded.1.len(), 5, "the replays are duplicates: {seeded:?}");
}

#[test]
fn a_series_whose_kept_facts_are_all_bad_or_future_is_marked_unsure_and_found_in_the_compacted_files()
 {
    let t = NOW - 1_000 * HOUR_NS;
    let good: Rows<'_> = &|q| vec![text(q, t, "HIGH")];
    let (r, ids) = released(
        "below-unsure",
        &[
            (false, good, &|q| vec![bad(q, t + 1), bad(q, t + 2)]),
            (false, good, &|q| {
                vec![text(q, NOW + 900 * HOUR_NS, "AHEAD")]
            }),
            (false, good, &|q| vec![bad(q, t + 1), text(q, t + 2, "NEW")]),
        ],
    );
    let whole: Vec<_> = ids.iter().map(|id| entry(&r, *id).unwrap()).collect();
    unseeded_start(&r);
    let got: Vec<_> = ids.iter().map(|id| entry(&r, *id).unwrap()).collect();
    assert_eq!((got[0].candidate, got[0].candidate_unsure), (None, true));
    assert_eq!(got[0].latest_t, whole[0].latest_t);
    assert_eq!(got[0].lateness_reference, whole[0].lateness_reference);
    let live = format!("{:?}", reader(&r).live(ids[0]).unwrap());
    assert!(live.contains("HIGH"), "{live}");
    // No kept fact gives a lateness reference: the released facts are read, and nothing is unsure.
    assert_eq!(got[1].candidate, whole[1].candidate);
    assert_eq!(got[1].pending, whole[1].pending);
    assert_eq!(got[1].lateness_reference, Some(t));
    assert!(!got[1].candidate_unsure);
    // A later good fact clears it.
    assert_eq!(got[2].candidate, whole[2].candidate);
    assert!(!got[2].candidate_unsure);
}

#[test]
fn an_unseeded_start_knows_the_last_arrival_of_a_series_only_the_compacted_files_hold() {
    let t = NOW - 1_000 * HOUR_NS;
    let (r, ids) = released(
        "below-arrival",
        &[
            (
                false,
                &|q| vec![text(q, t, "HIGH"), text(q, t - 9 * HOUR_NS, "LATE")],
                NONE,
            ),
            (true, &|q| vec![text(q, t, "ONE").changed_at(7)], NONE),
            (
                true,
                &|q| {
                    vec![
                        text(q, t, "HIGH").changed_at(9),
                        text(q, t, "LOW").changed_at(7),
                    ]
                },
                NONE,
            ),
        ],
    );
    let last = |k: usize| entry(&r, ids[k]).unwrap().counts.unwrap().last_received_at;
    let want = [Some(last(0)), Some(last(1)), None];
    let arrivals = || {
        crate::durable::seed::WHOLE.set(true);
        let w = Writer::open(&r.config);
        crate::durable::seed::WHOLE.set(false);
        let w = w.unwrap();
        let got = w
            .hub
            .as_ref()
            .unwrap()
            .run_quiet(|d, _| [0, 1, 2].map(|k: usize| d.arrival_taken(ids[k].0)));
        w.shutdown().unwrap();
        got
    };
    // A continued directory does not say whether a versioned series' last fact was outranked.
    assert_eq!(arrivals(), [want[0], None, None]);
    drop_directory(&r);
    assert_eq!(arrivals(), want);
}

/// The rows held are bounded; the next start takes the lateness reference as exact, so it is looked for all the same.
#[test]
fn a_good_fact_under_more_released_rows_than_are_held_is_unsure_and_the_lateness_reference_exact() {
    let t = NOW - 1_000 * HOUR_NS;
    let (r, ids) = released(
        "below-budget",
        &[
            (
                false,
                &|q| {
                    let mut rows = vec![text(q, t - 700 * HOUR_NS, "GOOD")];
                    rows.extend((0..200).map(|k| bad(q, t + k)));
                    rows
                },
                NONE,
            ),
            (
                false,
                &|q| {
                    let mut rows = vec![text(q, t, "GOOD")];
                    rows.extend((0..200).map(|k| text(q, NOW + 900 * HOUR_NS + k, "AHEAD")));
                    rows
                },
                NONE,
            ),
        ],
    );
    let whole: Vec<_> = ids.iter().map(|id| entry(&r, *id).unwrap()).collect();
    assert_eq!(whole[1].lateness_reference, Some(t));
    unseeded_start(&r);
    for (id, whole) in ids.iter().zip(whole) {
        let got = entry(&r, *id).unwrap();
        assert!(got.candidate_unsure, "{got:?}");
        assert_eq!(got.latest_t, whole.latest_t);
        assert_eq!(got.lateness_reference, whole.lateness_reference);
        assert_eq!(got.pending_more, whole.pending_more);
        assert_eq!(
            got.counts.unwrap().last_received_at,
            whole.counts.unwrap().last_received_at
        );
    }
}

#[test]
fn a_versioned_key_split_by_the_release_keeps_the_higher_ranked_released_fact() {
    let t = NOW - 1_000 * HOUR_NS;
    let (r, ids) = released(
        "below-split",
        &[(true, &|q| vec![text(q, t, "HIGH").changed_at(9)], &|q| {
            vec![text(q, t, "MID").changed_at(7)]
        })],
    );
    let whole = entry(&r, ids[0]).unwrap();
    unseeded_start(&r);
    let got = entry(&r, ids[0]).unwrap();
    assert_eq!(got.candidate, whole.candidate);
    assert!(!got.candidate_unsure);
    assert_eq!((got.fact_count, got.orphan_count), (1, 0));
}

#[test]
fn an_unreadable_compacted_file_leaves_no_series_directory() {
    let t = NOW - 1_000 * HOUR_NS;
    let (r, ids) = released(
        "below-unreadable",
        &[(false, &|q| vec![text(q, t, "UNREADABLE-ROW")], NONE)],
    );
    let whole = entry(&r, ids[0]).unwrap();
    let data = r.dir.join(crate::durable::compact::run::DATA_DIR);
    let (file, at) =
        r.fs.paths()
            .into_iter()
            .filter(|p| p.starts_with(&data))
            .find_map(|p| {
                let bytes = r.fs.read(&p).unwrap();
                let at = bytes.windows(14).position(|w| w == b"UNREADABLE-ROW")?;
                Some((p, at))
            })
            .expect("the row's text in a compacted file");
    r.fs.poke(&file, at, b"X");
    unseeded_start(&r);
    assert!(kvik_log::directory::generations(&r.fs, &r.dir, Family::Series).is_empty());
    start_and_stop(&r);
    assert!(kvik_log::directory::generations(&r.fs, &r.dir, Family::Series).is_empty());
    r.fs.poke(&file, at, b"U");
    start_and_stop(&r);
    assert_eq!(entry(&r, ids[0]), Some(uncounted(whole)));
}

/// Its index cannot say which series it holds, so no entry can be marked unsure.
#[test]
fn a_damaged_compacted_file_that_begins_below_the_kept_log_leaves_no_series_directory() {
    for straddles in [false, true] {
        let (r, gone) = if straddles {
            let (r, w, _, gone) = kept_segment_compacted("below-damaged-straddles");
            w.shutdown().unwrap();
            (r, gone)
        } else {
            let (r, w, _) = three_sealed("below-damaged", Kind::Text, Timing::Observed, &[]);
            let gone = compact_and_release(&r, &w, 2, true);
            w.shutdown().unwrap();
            (r, gone)
        };
        unlink(&r, &gone);
        unseeded_start(&r);
        assert!(directories(&r) > 0, "undamaged");
        let store_id = kvik_log::store::read_descriptor(&r.fs, &r.dir)
            .unwrap()
            .store_id;
        let through = gone[1].range.unwrap().1.1;
        let chunks = Chunks::try_read(&r.fs, &r.dir, &store_id, u64::MAX).unwrap();
        let files: Vec<_> = chunks
            .files()
            .iter()
            .filter(|f| {
                f.range.0.sequence <= through && (f.range.1.sequence > through) == straddles
            })
            .collect();
        let mut damaged = 0;
        for f in files {
            let path = final_path(&r.dir, f.generation, f.file_id);
            let bytes = r.fs.read(&path).unwrap();
            let id = kvik_chunk::file::Identity {
                store_id,
                generation: f.generation,
                file_id: f.file_id,
            };
            let file = kvik_chunk::file::CompactedFile::open(&bytes[..], &id, None).unwrap();
            let index = file.trailer().index_offset as usize;
            // 0 in a file of registry entries alone.
            if index > 0 {
                r.fs.poke(&path, index, b"XXXXXXXX");
                damaged += 1;
            }
        }
        assert!(damaged > 0, "straddles {straddles}: {chunks:?}");
        unseeded_start(&r);
        assert_eq!(directories(&r), 0, "straddles: {straddles}");
    }
}

/// `by` ahead of `inner` at its first reading of the wall clock, the one the open judges at.
#[derive(Debug)]
struct AheadOnce {
    inner: crate::env::ManualClock,
    by: Duration,
    read: std::sync::atomic::AtomicBool,
}

impl crate::env::Clock for AheadOnce {
    fn wall(&self) -> Timestamp {
        let first = !self.read.swap(true, std::sync::atomic::Ordering::SeqCst);
        self.inner.wall() + if first { self.by } else { Duration::ZERO }
    }
    fn monotonic(&self) -> crate::env::Monotonic {
        self.inner.monotonic()
    }
    fn synchronised(&self) -> bool {
        self.inner.synchronised()
    }
}

#[test]
fn a_directory_written_once_a_clock_ahead_at_the_start_stepped_back_is_judged_at_that_start() {
    let t = NOW - 1_000 * HOUR_NS;
    let ahead = NOW + 50 * HOUR_NS;
    let (mut r, ids) = released_of(
        "below-stepped",
        Timing::Scheduled,
        &[(
            false,
            &|q| vec![text(q, t, "IN-FORCE"), text(q, ahead, "AHEAD")],
            NONE,
        )],
    );
    let whole = entry(&r, ids[0]).unwrap();
    assert_eq!(whole.candidate.unwrap().t, t);
    r.config.env.clock = Arc::new(AheadOnce {
        inner: r.clock.clone(),
        by: Duration::from_secs(100 * 3_600),
        read: false.into(),
    });
    unseeded_start(&r);
    let got = entry(&r, ids[0]).unwrap();
    assert_eq!(got.candidate.map(|c| c.t), Some(ahead), "{got:?}");
    let live = reader(&r).live(ids[0]).map(|v| format!("{v:?}"));
    assert!(
        live.as_ref().is_ok_and(|v| v.contains("IN-FORCE")),
        "{live:?}"
    );
}

fn reader(r: &Rig) -> Reader {
    Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap()
}

/// The answers for `id` of `live`, a static `Latest` and a session's first batch, each by a reader of its own.
fn latest_answers(r: &Rig, id: SeriesId) -> [Result<String, QueryError>; 3] {
    let all = || Query::Latest(Selection::all());
    let mut s = reader(r).session();
    s.open(all(), LiveOptions::default()).unwrap();
    [
        reader(r).live(id).map(|v| format!("{v:?}")),
        reader(r).read(&all()).map(|a| match a {
            ReadAnswer::Latest(v) => format!("{v:?}"),
            _ => panic!("another answer"),
        }),
        s.next(Duration::ZERO).map(|b| format!("{b:?}")),
    ]
}

/// `answer` without the times the rig's clock gave its batches and its reads.
fn untimed(answer: &impl std::fmt::Debug) -> String {
    let mut s = format!("{answer:?}");
    for time in ["received_at: Timestamp(", "now: Timestamp("] {
        let parts = s.split(time).enumerate();
        let after = |(i, p): (usize, &str)| match i {
            0 => p.to_owned(),
            _ => p.split_once(')').unwrap().1.to_owned(),
        };
        s = parts.map(after).collect();
    }
    s
}

/// The answers hold the released row, from its compacted file.
#[test]
fn live_and_latest_two_starts_after_a_power_loss_answer_as_after_a_clean_release_never_none() {
    let t = NOW - 1_000 * HOUR_NS;
    let good: Rows<'_> = &|q| vec![text(q, t, "HIGH")];
    let (clean, ids) = released("below-live-clean", &[(false, good, NONE)]);
    let want = latest_answers(&clean, ids[0]);
    let (r, ids) = released("below-live", &[(false, good, NONE)]);
    unseeded_start(&r);
    assert!(start_and_stop(&r), "the further start is seeded");
    assert_eq!(entry(&r, ids[0]).unwrap().candidate.unwrap().t, t);
    let got = latest_answers(&r, ids[0]);
    for (got, want) in got.iter().zip(&want) {
        assert!(got.as_ref().is_ok_and(|v| v.contains("HIGH")), "{got:?}");
        assert_eq!(untimed(got), untimed(want));
    }
}

/// An open store of three sealed segments compacted in one run, the lower two released, with a quiet series' 20 in
/// the first and 70 in the third. Returns the segments released with it.
fn kept_segment_compacted(name: &str) -> (Rig, Arc<Writer>, SeriesId, Vec<FileDescription>) {
    let gauge = Kind::Gauge {
        value: ValueType::F64,
    };
    let (r, w, ids) = three_sealed(
        name,
        gauge,
        Timing::Observed,
        &[
            (false, &|q| vec![real(q, 0, 20.0)], &|q| {
                vec![real(q, 1, 70.0)]
            }),
            (false, NONE, &|q| vec![real(q, 0, 1.0)]),
        ],
    );
    let mut descs = compact_and_release(&r, &w, 3, false);
    descs.truncate(2);
    let residence = Residence {
        segments: descs.clone(),
        residence: RELEASED_NO_COPY,
    };
    slot(&w)
        .wait()
        .unwrap()
        .append(residence.to_body(), 12)
        .unwrap();
    (r, w, ids[0], descs)
}

/// The store of [`kept_segment_compacted`], closed and the released segments unlinked. The batch of the 70, or every
/// one of the kept segment up to it, is then corrupted and recorded lost, from position `from` when given. Returns
/// the rig, the series and the range lost.
fn kept_row_lost(
    name: &str,
    to_the_head: bool,
    from: Option<u64>,
) -> (Rig, SeriesId, (LogPos, LogPos)) {
    let (r, w, id, gone) = kept_segment_compacted(name);
    let store_id = w.store_id;
    w.shutdown().unwrap();
    drop(w);
    let row = history(&r, id).last().unwrap().0.sequence;
    unlink(&r, &gone);
    let kept = sealed_names(&r).remove(0);
    let path = r.dir.join(LOG_DIR).join(kept.to_string());
    let bytes = r.fs.read(&path).unwrap();
    let segment = SegmentIdentity {
        store_id,
        file_id: kept.file_id,
        generation: kept.generation,
    };
    let scanned = kvik_log::scan::scan(&bytes, &segment, kvik_log::scan::ScanLimit::End).unwrap();
    let at = scanned
        .batches
        .iter()
        .position(|b| (b.commit.first_sequence..=b.commit.last_sequence).contains(&row))
        .unwrap();
    assert!(at > 0 && at + 1 < scanned.batches.len(), "{at}");
    let lost = &scanned.batches[if to_the_head { 0 } else { at }..=at];
    for b in lost {
        let end = b.end() as usize;
        r.fs.poke(&path, end - 8, &[!bytes[end - 8]]);
    }
    let g = kept.generation;
    let (first, last) = (
        lost[0].commit.first_sequence,
        lost.last().unwrap().commit.last_sequence,
    );
    let recorded = ((g, from.unwrap_or(first)), (g, last));
    log_loss(&mut appender(&r), kept.file_id, recorded);
    let pos = |sequence| LogPos {
        generation: g,
        sequence,
    };
    (r, id, (pos(first), pos(last)))
}

/// A reading `after` nanoseconds past a time all of the quiet series' rows lie near.
fn real(id: SeriesId, after: i64, v: f64) -> Reading {
    Reading::new(id, Timestamp(NOW - 1_000 * HOUR_NS + after), Value::F64(v))
}

fn history(r: &Rig, id: SeriesId) -> Vec<(Position, Value)> {
    let all = Timestamp(i64::MIN)..Timestamp(i64::MAX);
    let facts = reader(r).facts(id, all, View::History).unwrap();
    facts
        .map(|f| f.map(|f| (f.position, f.value)).unwrap())
        .collect()
}

fn directories(r: &Rig) -> usize {
    kvik_log::directory::generations(&r.fs, &r.dir, Family::Series).len()
}

/// The state of the first trigger of a condition above 50 routed now, once the store's attention names the loss.
fn first_trigger(r: &Rig, id: SeriesId, lost: LogPos) -> ConditionState {
    let s = block_on(Store::open(r.config.clone())).unwrap();
    let told = s.attention();
    assert!(
        told.iter().any(|a| matches!(a, Alert::Corruption(c)
            if c.loss.is_some_and(|p| p.sequence == lost.sequence))),
        "{told:?}"
    );
    let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    let above = Funnel {
        condition: Some(Condition::above(50.0)),
        ..Funnel::facts(Select::Ids(vec![id]))
    };
    block_on(c.route(above)).unwrap();
    let mut state = None;
    until("a trigger", || {
        r.clock.advance(Duration::from_millis(100));
        if let Some(d) = c.try_next().unwrap()
            && let DeliveryKind::Trigger(t) = d.kind
        {
            state = Some(t.state);
        }
        state.is_some()
    });
    drop(c);
    block_on(s.shutdown()).unwrap();
    state.unwrap()
}

/// Q-13622. The compacted chunk holds the fact the kept log lost, above the bound the released facts end at.
#[test]
fn a_compacted_chunk_that_reaches_a_lost_part_of_the_kept_log_leaves_no_series_directory() {
    let (r, id, (first, last)) = kept_row_lost("below-reaches", false, None);
    let store_id = kvik_log::store::read_descriptor(&r.fs, &r.dir)
        .unwrap()
        .store_id;
    let below =
        crate::durable::open::released::compacted_latest(&r.fs, &r.dir, store_id, first).unwrap();
    assert_eq!(below.below[&id.0].last, last, "the chunk reaches the loss");
    let held = history(&r, id);
    let values: Vec<_> = held.iter().map(|(_, v)| v.clone()).collect();
    assert_eq!(values, [Value::F64(20.0), Value::F64(70.0)]);
    unseeded_start(&r);
    assert_eq!(directories(&r), 0);
    assert!(!start_and_stop(&r));
    assert_eq!(directories(&r), 0);
    assert_eq!(lost_count(&r, &store_id), 1);
    assert_eq!(
        history(&r, id),
        held,
        "the compacted copy serves the lost row"
    );
    assert_eq!(first_trigger(&r, id, first), ConditionState::True);
}

/// Without a kept batch below it a start finds such a loss from the first position on, so only a record that begins
/// there holds it; the released facts then end above the loss.
#[test]
fn a_loss_at_the_head_of_the_kept_log_leaves_the_compacted_state_whole() {
    let (r, id, (_, last)) = kept_row_lost("below-head", true, Some(1));
    unseeded_start(&r);
    let got = entry(&r, id).unwrap();
    let at = got.candidate.unwrap().position;
    assert_eq!(
        (at.generation, at.sequence),
        (last.generation, last.sequence)
    );
    assert!(!got.candidate_unsure);
    assert!(start_and_stop(&r));
    let (r, _, _) = kept_row_lost("below-head-short", true, None);
    unseeded_start(&r);
    assert_eq!(directories(&r), 0, "a loss no record holds whole");
}

mod heal;
