//! The series directory after a start from the log over a released prefix holds the released facts' state (`format.md`
//! A.18, `spec.md` §3 Seeded start).

use super::*;
use crate::config::ReaderConfig;
use crate::durable::completion::Emitted;
use crate::read::{LiveOptions, ReadAnswer, View};
use crate::series::ChangedAtKind;
use crate::store::Reader;
use crate::types::Quality;
use crate::{Query, QueryError, Selection};
use kvik_log::directory::Family;
use kvik_log::directory::series::{SeriesDirectory, SeriesEntry, StartCounts};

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

/// A closed store with one series per element of `quiet` (versioned, its rows in the first segment, its rows after
/// the last sealed one); the lower two of three sealed segments are released and unlinked. The series directory is
/// the one a start from the whole log wrote before that.
fn released(name: &str, quiet: &[(bool, Rows<'_>, Rows<'_>)]) -> (Rig, Vec<SeriesId>) {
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
            let spec = SeriesSpec::new(format!("a/b/q{k}"), Kind::Text, "");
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
        r.clock.advance(SEAL + Duration::from_secs(1));
        emit(&w, busy, 10 * k as i64 + 1, &format!("NEXT-{k}"));
        until("a segment sealed", || {
            r.clock.advance(Duration::from_millis(100));
            w.log().as_ref().unwrap().stats().sealed_segments > k as u64
        });
    }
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

/// The answers say the released row cannot be read: loud, not the value.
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
        assert!(
            matches!(got, Err(QueryError::NotAvailable { .. })),
            "{got:?}"
        );
        assert_eq!(format!("{got:?}"), format!("{want:?}"));
    }
}
