//! The heap the search for the times left holds, counted by the allocator, where the other files list many series the
//! lost one never held (Q-13850).

use std::collections::BTreeMap;

use super::*;
use crate::durable::derived::lost::LostSeries;
use crate::durable::derived::lost::left::Left;
use crate::durable::read::chunks::Chunks;
use crate::series::ValueType;
use kvik_files::record::Body;

const ALLOC_CHILD: &str = "KVIK_LOST_ALLOC_CHILD";
const WEEKS: usize = 64;
const SERIES: usize = 400;

/// Runs `the_heap_of_a_search` alone in a process of its own, so the heap counts the search and nothing else.
#[test]
fn the_search_for_the_times_left_holds_nothing_of_the_series_the_lost_file_did_not() {
    let name = format!(
        "{}::the_heap_of_a_search",
        module_path!().split_once("::").expect("in a crate").1
    );
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "--ignored",
            "--test-threads=1",
            "--nocapture",
            &name,
        ])
        .env(ALLOC_CHILD, "1")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success() && text.contains("1 passed"), "{text}");
    eprintln!("{text}");
}

fn put_all(r: &Rig, w: &Arc<Writer>, all: &[Reading]) {
    for some in all.chunks(2_000) {
        if let Emitted::Queued(mut q) = w.emit(some, Intent::Normal, true).unwrap() {
            let mut cx = Context::from_waker(Waker::noop());
            until("the facts on disk", || {
                r.clock.advance(Duration::from_millis(1));
                q.poll(&mut cx).is_ready()
            });
        }
    }
}

/// The lost file holds one series with no other fact, which is searched back to the beginning: the index of every
/// other file, each of all the other series, is read.
#[test]
#[ignore = "run alone by the_search_for_the_times_left_holds_nothing_of_the_series_the_lost_file_did_not"]
fn the_heap_of_a_search() {
    if std::env::var_os(ALLOC_CHILD).is_none() {
        return;
    }
    crate::durable::LOG_ON_ENV_CLOCK.set(true);
    let r = rig("left-heap", true);
    let w = open(&r);
    let ids: Vec<SeriesId> = (0..=SERIES)
        .map(|k| {
            r.clock.advance(Duration::from_millis(100));
            let value = ValueType::F64;
            let spec = SeriesSpec::new(format!("a/b/n{k:04}"), Kind::Gauge { value }, "W");
            w.define(&spec).unwrap()
        })
        .collect();
    let at = |id, t: usize| Reading::new(id, Timestamp(t as i64 * WEEK), Value::F64(1.0));
    let mut all: Vec<Reading> = (0..WEEKS)
        .flat_map(|k| ids[1..].iter().map(move |&id| at(id, k)))
        .collect();
    all.push(at(ids[0], WEEKS));
    put_all(&r, &w, &all);
    let end = || {
        let last = sealed_names(&r).pop()?;
        describe(&r, w.store_id, &last).range.map(|(_, z)| z)
    };
    // The mark names no segment released.
    let mut t = 0;
    until("the facts sealed, and the mark past them", || {
        t += 1;
        // On this clock, as a commit may be due only after an interval of it.
        put_all(
            &r,
            &w,
            &[Reading::new(ids[1], Timestamp(t), Value::F64(1.0))],
        );
        r.clock.advance(Duration::from_secs(60));
        end().is_some_and(|z| z.1 as usize > all.len() && synced(&w) > z)
    });
    all_taken(&r, &w);
    let segments = compact_and_release(&r, &w, sealed_names(&r).len(), true);
    unlink(&r, &segments);
    directory_written(&r, &w);

    let s = slot(&w);
    let (record, chunks) = {
        let d = s.wait().unwrap();
        let c = d.appender().catalogue();
        let chunks = Chunks::of(c, c.last_epoch()).unwrap();
        let start = WEEKS as i64 * WEEK;
        let f = chunks
            .files()
            .iter()
            .find(|f| f.layout.period_start == start)
            .unwrap();
        let f = live_file(c, f.file_id);
        let [_, w2] = w1_w2(c, &f);
        let Body::LostRange(record) = w2 else {
            panic!("a loss");
        };
        let left = chunks.files().iter().filter(|x| x.file_id != f.file_id);
        (record, chunks.with_files(left.cloned().collect()))
    };
    let files = chunks.files().iter().count();
    assert!(files >= WEEKS, "{files}");
    let fold = &w.made.fold;
    let mut judged = fold
        .hold()
        .judge(&LostSeries::These([ids[0].0].into()), &record);
    let left = Left {
        env: &r.config.env,
        dir: &r.dir,
        store_id: w.store_id,
        latch: &w.latch,
        chunks,
        names: BTreeMap::new(),
    };
    let heap = crate::heap();
    let base = heap.current_usage();
    heap.reset_peak_usage();
    judged.times_left(&left);
    let peak = heap.peak_usage().saturating_sub(base);
    drop(judged);
    let all = fold.entries(
        w.log().as_ref().unwrap().sync_mark().unwrap(),
        r.clock.wall().0,
    );
    let e = all.unwrap().entries.into_iter();
    let latest = e.filter(|e| e.series_id == ids[0].0).map(|e| e.latest_t);
    assert_eq!(latest.collect::<Vec<_>>(), [None], "every file was read");
    // An id and two times of each series of each file.
    let every = files * SERIES * 20;
    eprintln!("{files} files of {SERIES} series: peak {peak}, their times {every}");
    assert!(peak < every / 2, "{peak} of {every}");
    w.shutdown().unwrap();
}

fn live_file(c: &kvik_files::catalogue::Catalogue, file_id: u64) -> FileDescription {
    let mut live = c.live().map(|e| &e.description);
    live.find(|d| d.kind == kind::COMPACTED && d.file_id == file_id)
        .unwrap()
        .clone()
}
