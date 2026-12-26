//! What a running reader answers once its latest state is broken and the series' definitions are only in the compacted
//! files (Q-1006, Q-13289).

use super::super::replay::await_series_directory;
use super::super::rounds::drop_series_dirs;
use super::windows::{open, reader, width};
use super::*;
use crate::durable::read::latest;
use crate::durable::reader::DurableReader;
use crate::durable::tree::loss_tests::found::{damage_at, damage_batch, fact_batches, read_all};
use crate::durable::windows as live_windows;
use crate::read::{Live, View};
use crate::series::{SeriesKey, ValueType};
use crate::time::TimeRange;
use crate::types::Quality;

const WEEK: i64 = 7 * 86_400 * 1_000_000_000;

/// A series' live time, `latest_t` and fact count.
type Known = (Option<i64>, Option<i64>, u64);

fn known(r: &Arc<DurableReader>, id: SeriesId) -> Result<Known, String> {
    let live = match live_windows::live(r, id).map_err(|e| e.to_string())? {
        Live::Value(v) => Some(v.fact.t.0),
        Live::None => None,
        other => return Err(format!("{other:?}")),
    };
    let v = r.snapshot().map_err(|e| e.to_string())?;
    let info = latest::series(&v, &SeriesKey::Id(id)).map_err(|e| e.to_string())?;
    let n = latest::fact_count(r, &v, id).map_err(|e| e.to_string())?;
    r.end(v).map_err(|e| e.to_string())?;
    Ok((live, info.latest_t.map(|t| t.0), n))
}

/// [`known`] as the facts `r` reads give it: a new reader's own state may lack released facts (Q-13299).
fn of_facts(r: &Arc<DurableReader>, id: SeriesId) -> Known {
    let all = TimeRange::new(Timestamp(i64::MIN), Timestamp(i64::MAX));
    let read = |view| {
        crate::durable::facts(r.clone(), id, all, view)
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    let (current, history) = (read(View::Current), read(View::History));
    let live = current.iter().rev().find(|f| f.quality != Quality::Bad);
    let last = history.iter().map(|f| f.t.0).max();
    (live.map(|f| f.t.0), last, history.len() as u64)
}

fn emit_as(w: &Arc<Writer>, id: SeriesId, t: i64, quality: Quality, intent: Intent) {
    let mut x = Reading::new(id, Timestamp(t), Value::F64(1.0));
    x.quality = quality;
    wait(w.emit(&[x], intent, true).unwrap());
}

/// Two compacted, released and removed segments over which a running reader read before: series 0 has its newest fact
/// in the file of the second week, series 1 all of its facts in that of the first, series 2 a live value the reader
/// searched for in the second.
fn read_then_released(name: &str, indexed: bool) -> (Rig, Arc<Writer>, [SeriesId; 3]) {
    crate::durable::LOG_ON_ENV_CLOCK.set(true);
    listing::LISTS.set(false);
    let r = rig(name, true);
    let w = open(&r);
    let kind = Kind::Gauge {
        value: ValueType::F64,
    };
    let ids = ["a/b/c", "a/b/d", "a/b/e"]
        .map(|n| w.define(&SeriesSpec::new(n, kind.clone(), "W")).unwrap());
    let [a, b, c] = ids;
    let put = |id, t| {
        r.clock.advance(Duration::from_secs(1));
        emit_as(&w, id, t, Quality::Good, Intent::Normal)
    };
    let sealed = |k: u64| {
        r.clock.advance(SEAL + Duration::from_secs(1));
        put(a, 10 + k as i64);
        until("a segment sealed", || {
            r.clock.advance(Duration::from_millis(100));
            w.log().as_ref().unwrap().stats().sealed_segments > k
        });
    };
    put(a, 2 * WEEK);
    for (id, t) in [(a, 1), (b, 1), (b, 2), (c, 1), (c, 2 * WEEK)] {
        put(id, t);
    }
    sealed(0);
    put(c, 2 * WEEK + 5);
    put(a, 2 * WEEK + 1);
    sealed(1);
    r.clock.advance(Duration::from_secs(1));
    emit_as(&w, c, 2 * WEEK + 5, Quality::Bad, Intent::Revise);
    let own = w.reader().unwrap();
    for id in ids {
        assert_eq!(known(&own, id).unwrap(), of_facts(&own, id), "all held");
    }
    if indexed {
        own.find_losses().unwrap();
    }
    let gone = compact_and_release(&r, &w, 2, true);
    unlink(&r, &gone);
    let searches = own.searches();
    assert_eq!(known(&own, c).unwrap().0, Some(2 * WEEK));
    assert!(searches > 0, "the value is one searched for");
    (r, w, ids)
}

#[test]
fn a_running_readers_live_value_series_and_fact_count_after_a_recorded_file_loss_are_those_of_the_facts()
 {
    for indexed in [false, true] {
        let (r, w, ids) = read_then_released(&format!("lost-running-{indexed}"), indexed);
        let own = w.reader().unwrap();
        let before = ids.map(|id| known(&own, id).unwrap());
        let f = live_compacted(&w).into_iter().max_by_key(width).unwrap();
        damage(&r, &f);
        assert!(w.record_file_lost(call(&f)).unwrap().report.recorded);
        let new = reader(&r);
        for _ in 0..2 {
            for (id, before) in ids.into_iter().zip(before) {
                let got = known(&own, id).unwrap();
                assert_eq!(got, of_facts(&new, id), "{id:?}, indexed {indexed}");
                assert_eq!(got == before, id == ids[1], "{id:?}: {before:?}");
            }
        }
        let names = |r: &DurableReader| {
            r.with_latest(|v| {
                Ok(latest::registry(v)
                    .iter()
                    .map(|s| s.names.clone())
                    .collect())
            })
            .unwrap()
        };
        let known: Vec<Vec<String>> = names(&own);
        assert_eq!(known, names(&new));
        w.shutdown().unwrap();
    }
}

#[test]
fn a_running_reader_names_a_damaged_compacted_file_over_a_released_prefix_until_it_is_recorded_lost()
 {
    let (r, w, [_, b, _]) = read_then_released("lost-running-damaged", false);
    let own = w.reader().unwrap();
    let files = files_of_facts(&w);
    let [other, lost] = &files[..] else {
        panic!("{files:?}")
    };
    damage(&r, lost);
    damage(&r, other);
    w.record_file_lost(call(lost)).unwrap();
    let path = final_path(&r.dir, other.generation, other.file_id);
    let name = path.file_name().unwrap().to_string_lossy().into_owned();
    for _ in 0..2 {
        let got = known(&own, b).unwrap_err();
        assert!(got.contains(&name), "{got}");
    }
    w.record_file_lost(call(other)).unwrap();
    assert_eq!(known(&own, b), Ok((None, None, 0)));
    w.shutdown().unwrap();
}

/// The state is broken by damage a scan found in the kept log, which the compacted copy serves; the segment removed
/// has no residence record (Q-11661).
#[test]
fn a_broken_state_over_a_removed_served_segment_still_knows_every_series() {
    let (r, w, id) = sealed_store("broken-over-removed", 3);
    let gone = compact_and_release(&r, &w, 3, false);
    emit(&w, id, 1_000, "ABOVE");
    let own = reader(&r);
    let before = known(&own, id).unwrap();
    assert_eq!(before, of_facts(&own, id));
    damage_batch(&r.fs, &r.dir, 3);
    assert_eq!(read_all(&r.fs, &r.dir, own.latch()), 1);
    unlink(&r, &gone[1..2]);
    for _ in 0..2 {
        assert_eq!(known(&own, id), Ok(before));
    }
    w.shutdown().unwrap();
}

#[test]
fn a_reader_whose_fact_index_is_behind_a_release_reads_on() {
    let (r, w, id) = sealed_store("index-behind-release", 1);
    w.log().as_ref().unwrap().sync_mark().unwrap();
    let paused = reader(&r);
    paused.find_losses().unwrap();
    for k in 1..3 {
        emit(&w, id, 10 * k as i64, "NEXT");
        r.clock.advance(SEAL + Duration::from_secs(1));
        emit(&w, id, 10 * k as i64 + 1, "OPEN");
        until("a segment sealed", || {
            r.clock.advance(Duration::from_millis(100));
            w.log().as_ref().unwrap().stats().sealed_segments > k
        });
    }
    let gone = compact_and_release(&r, &w, 3, true);
    unlink(&r, &gone);
    for _ in 0..2 {
        assert_eq!(of_facts(&paused, id), (Some(21), Some(21), 6));
        paused.find_losses().unwrap();
    }
    w.shutdown().unwrap();
}

/// Nothing is released: the whole log is kept, with one damaged batch that the compacted copy serves (Q-13598). The
/// newest fact of the first series lies in a compacted file, that of the others in the log alone.
#[test]
fn a_broken_state_refuses_a_fact_count_and_a_live_value_a_damaged_compacted_file_may_hold() {
    let (r, w, id) = sealed_store("broken-kept-damaged", 0);
    let spec = SeriesSpec::new("a/b/filed", Kind::Text, "");
    let filed = w.define(&spec).unwrap();
    emit(&w, filed, 5, "FILED");
    for k in 0..3 {
        seal_one(&r, &w, id, k);
    }
    compact_and_release(&r, &w, 3, false);
    let kind = Kind::Gauge {
        value: ValueType::F64,
    };
    let in_log = w.define(&SeriesSpec::new("a/b/log", kind, "W")).unwrap();
    emit_as(&w, in_log, 5, Quality::Good, Intent::Normal);
    // A reader that continues a directory from above the damage has a whole state; one from below it passes over it.
    let durable = w.log().as_ref().unwrap().stats().durable;
    await_series_directory(&r, &w, durable);
    let (own, whole) = (reader(&r), reader(&r));
    let ids = [filed, id, in_log];
    let before = ids.map(|id| known(&whole, id).unwrap());
    let open = [id, in_log];
    assert_eq!(open.map(|id| known(&own, id).unwrap()), before[1..]);
    damage_batch(&r.fs, &r.dir, 4);
    assert_eq!(read_all(&r.fs, &r.dir, own.latch()), 1);
    assert_eq!(open.map(|id| known(&own, id).unwrap()), before[1..]);
    let files = live_compacted(&w);
    for f in &files {
        damage(&r, f);
    }
    let corrupt = |e| matches!(e, Err(crate::QueryError::Corrupt { .. }));
    let facts = |r: &Arc<DurableReader>, id| {
        let all = TimeRange::new(Timestamp(i64::MIN), Timestamp(i64::MAX));
        crate::durable::facts(r.clone(), id, all, View::Current)
            .and_then(|mut f| f.try_for_each(|f| f.map(drop)))
    };
    for (id, before) in ids.into_iter().zip(before) {
        if id == filed {
            assert!(corrupt(live_windows::live(&own, id).map(drop)));
        } else {
            let live = live_windows::live(&own, id).unwrap();
            assert!(matches!(live, Live::Value(v) if Some(v.fact.t.0) == before.0));
        }
        let v = own.snapshot().unwrap();
        assert!(corrupt(latest::fact_count(&own, &v, id).map(drop)));
        let info = latest::series(&v, &SeriesKey::Id(id)).unwrap();
        assert_eq!(info.latest_t.map(|t| t.0), before.1);
        own.end(v).unwrap();
        assert_eq!(known(&whole, id).unwrap(), before);
    }
    for id in ids {
        assert!(corrupt(facts(&own, id)) && corrupt(facts(&whole, id)));
    }
    let refused = w.record_file_lost(call(&files[0])).unwrap_err();
    assert!(
        matches!(
            refused,
            RecordLostError::Refused(LostRefusal::LogHolds { .. })
        ),
        "{refused:?}"
    );
    let reopened = reader(&r);
    assert_eq!(open.map(|id| known(&reopened, id).unwrap()), before[1..]);
    assert!(reopened.seeded());
    assert!(corrupt(live_windows::live(&reopened, filed).map(drop)));
    w.shutdown().unwrap();
    // Q-13608: with no directory the damaged batch is passed over, and its facts may lie in the file as late as the
    // file reaches: later than the one fact of the third series, not than the newest of the second.
    drop_series_dirs(&r);
    let unseeded = reader(&r);
    let live = |id| live_windows::live(&unseeded, id);
    assert!(matches!(live(id), Ok(Live::Value(v)) if Some(v.fact.t.0) == before[1].0));
    assert!(!unseeded.seeded());
    assert!(corrupt(live(in_log).map(drop)) && corrupt(live(filed).map(drop)));
}

#[test]
fn a_broken_state_reads_the_definitions_of_the_compacted_files_once() {
    let (r, w, [a, b, _]) = read_then_released("lost-running-once", false);
    let own = w.reader().unwrap();
    let lost = files_of_facts(&w).pop().unwrap();
    damage(&r, &lost);
    w.record_file_lost(call(&lost)).unwrap();
    known(&own, b).unwrap();
    for f in live_compacted(&w) {
        let path = final_path(&r.dir, f.generation, f.file_id);
        let trailer = r.fs.read(&path).unwrap().len() - 40;
        r.fs.poke(&path, trailer, b"XXXXXXXX");
    }
    emit_as(&w, a, 3 * WEEK, Quality::Good, Intent::Normal);
    let names = own.with_latest(|v| Ok(latest::registry(v).iter().count()));
    assert_eq!(names.unwrap(), 3);
    w.shutdown().unwrap();
}

#[test]
fn an_index_takes_no_definition_above_the_durable_position_and_is_dropped_if_the_mark_moved() {
    let (_r, w, _) = read_then_released("index-completed-at", false);
    let own = w.reader().unwrap();
    let series = |change: fn(&mut kvik_log::reader::ReaderState)| {
        own.completed_index(change)
            .map(|registry| registry.iter().count())
    };
    assert_eq!(series(|_| {}), Some(3));
    assert_eq!(series(|st| st.durable.sequence = 2), Some(2));
    assert_eq!(series(|st| st.generation += 1), None);
    w.shutdown().unwrap();
}

/// Q-13290, Q-200: a batch in both files is found damaged in the log before its segment goes, so the file's recorded
/// loss grows by a position no record names.
#[test]
fn a_file_lost_beside_an_unrecorded_loss_returns_the_loss_that_holds_both() {
    crate::durable::LOG_ON_ENV_CLOCK.set(true);
    listing::LISTS.set(false);
    let r = rig("lost-beside-found", true);
    let w = open(&r);
    let id = define(&w);
    let reading = |t| Reading::new(id, Timestamp(t), Value::Text("BOTH".into()));
    emit(&w, id, 1, "FIRST");
    wait(
        w.emit(&[reading(2), reading(2 * WEEK)], Intent::Normal, true)
            .unwrap(),
    );
    r.clock.advance(SEAL + Duration::from_secs(1));
    emit(&w, id, 2 * WEEK + 1, "NEXT");
    until("a segment sealed", || {
        r.clock.advance(Duration::from_millis(100));
        w.log().as_ref().unwrap().stats().sealed_segments > 0
    });
    let gone = compact_and_release(&r, &w, 1, true);
    // The loss watch reads on: its lease would hold the job's release back.
    w.losses();
    let both = fact_batches(&r.fs, &r.dir).remove(1);
    damage_at(&r.fs, &r.dir, &both);
    assert_eq!(read_all(&r.fs, &r.dir, &w.latch), 1);
    unlink(&r, &gone);
    let found = w.latch.found().remove(0);
    let f = live_compacted(&w)
        .into_iter()
        .find(|f| {
            let last = f.range.unwrap().1;
            Some(crate::types::Position::new(last.0, last.1)) == found.first
        })
        .expect("a file that ends inside the batch");
    damage(&r, &f);
    let report = w.record_file_lost(call(&f)).unwrap().report;
    let first = f.range.unwrap().0;
    assert_eq!(
        report.identity,
        crate::types::Position::new(first.0, first.1)
    );
    assert!(
        found.last > found.first
            && report.last > f.range.map(|(_, z)| crate::types::Position::new(z.0, z.1))
    );
    assert_eq!((report.last, report.recorded), (found.last, false));
    assert_eq!(w.record_file_lost(call(&f)).unwrap().report, report);
    w.shutdown().unwrap();
}
