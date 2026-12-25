//! What a restore says it restored (Q-13038, Q-13170, Q-13171): the call's result, and `Stats.restore` of the store.

use std::future::Future;
use std::pin::Pin;

use kvik_backup::DriverFuture;
use kvik_backup::restore::{Prepared, RestoreProgress};
use kvik_log::directory::catalogue::read_trailer;

use super::*;
use crate::backup::MarkerFallback;
use crate::durable::restore::Pause;

const MODES: [RestoreMode; 2] = [RestoreMode::Drill, RestoreMode::Full];

fn keys(r: &Rig) -> Keys {
    Keys::new(read_descriptor(&r.fs, Path::new(SRC)).unwrap().store_id)
}

fn copy(objects: &std::collections::BTreeMap<String, Vec<u8>>) -> Arc<MemSink> {
    let sink = MemSink::new();
    for (k, v) in objects {
        sink.set(k, v);
    }
    Arc::new(sink)
}

/// `source`, its bucket, and the commit time of its last fact.
fn uploaded(r: &Rig) -> (SeriesId, Arc<MemSink>, Timestamp) {
    let (a, _) = source(r, 12, 4);
    let sink = Arc::new(MemSink::new());
    r.upload(SRC, &sink);
    (a, sink, *commits(r).last().unwrap())
}

/// The last commit time of each sealed segment of the source, in log order.
fn commits(r: &Rig) -> Vec<Timestamp> {
    let mut paths: Vec<_> =
        r.fs.paths()
            .into_iter()
            .filter(|p| p.starts_with(SRC) && p.extension().is_some_and(|e| e == "kvl"))
            .collect();
    paths.sort();
    paths
        .iter()
        .map(|p| Timestamp(read_trailer(&r.fs, p).unwrap().1.last_commit_time))
        .collect()
}

fn latest(sink: &MemSink, prefix: &str) -> String {
    let all = sink.objects();
    all.keys().rfind(|k| k.starts_with(prefix)).unwrap().clone()
}

fn stats_report(s: &Store) -> RestoreReport {
    s.stats().restore.report.unwrap()
}

#[test]
fn a_restore_reports_the_store_the_generations_the_end_and_its_last_commit() {
    let r = Rig::new();
    let (a, sink, last) = uploaded(&r);
    let src = r.open(SRC).unwrap();
    let end = history(&src, a).last().unwrap().position;
    shut(src);
    for mode in MODES {
        let got = r
            .restore_report(&format!("{mode:?}"), sink.clone(), mode.clone())
            .unwrap();
        assert!(got.restored_end >= end, "{got:?}");
        let want = RestoreReport {
            store_id: keys(&r).store_id(),
            drill: mode == RestoreMode::Drill,
            generation: 1,
            source_generation: 0,
            restored_end: got.restored_end,
            last_commit: Some(last),
            claims_passed_over: 0,
            marker_fallback: None,
            unnamed_files: 0,
            lost: Vec::new(),
        };
        assert_eq!(got, want);
    }
}

#[test]
fn a_bucket_put_back_to_an_earlier_state_restores_with_the_time_of_its_last_fact() {
    let r = Rig::new();
    let (a, sink, before) = uploaded(&r);
    let earlier = sink.objects();
    r.clock.advance(Duration::from_secs(3600));
    let s = r.open(SRC).unwrap();
    emit(&s, a, 100, 1.0);
    r.seal(&s, SRC);
    shut(s);
    r.upload(SRC, &sink);
    let now = r.restore_report("now", sink, RestoreMode::Drill).unwrap();
    let back = r
        .restore_report("back", copy(&earlier), RestoreMode::Drill)
        .unwrap();
    assert!(back.restored_end < now.restored_end);
    assert_eq!(back.last_commit, Some(before));
    assert!(now.last_commit.unwrap().0 >= before.0 + 3_600_000_000_000);
    let quiet = |x: &RestoreReport| (x.claims_passed_over, x.marker_fallback, x.unnamed_files);
    assert_eq!(quiet(&back), (0, None, 0));
}

#[test]
fn an_unreadable_latest_marker_is_in_the_report() {
    let r = Rig::new();
    let (_, sink, _) = uploaded(&r);
    let latest = latest(&sink, &keys(&r).markers_prefix(0));
    let sequence = u64::from_str_radix(latest.rsplit('/').next().unwrap(), 16).unwrap();
    sink.set(&latest, b"x");
    for mode in MODES {
        let got = r
            .restore_report(&format!("{mode:?}"), sink.clone(), mode)
            .unwrap();
        assert_eq!(
            got.marker_fallback,
            Some(MarkerFallback {
                generation: 0,
                used: sequence - 1,
                passed_over: 1,
            })
        );
    }
}

#[test]
fn a_claimed_generation_with_no_records_is_counted_as_passed_over() {
    let r = Rig::new();
    let (_, sink, _) = uploaded(&r);
    let keys = keys(&r);
    r.restore(DST, sink.clone()).unwrap();
    for k in sink.objects().keys() {
        if k.starts_with(&keys.records_prefix(1)) || k.starts_with(&keys.markers_prefix(1)) {
            sink.remove(k);
        }
    }
    for (mode, claimed) in MODES.into_iter().zip([1, 1]) {
        let got = r
            .restore_report(&format!("{mode:?}"), sink.clone(), mode)
            .unwrap();
        assert_eq!((got.source_generation, got.generation), (0, 2));
        assert_eq!(got.claims_passed_over, claimed);
    }
}

/// Puts a copy of the last segment under a file id no record names.
fn put_unnamed(r: &Rig, sink: &MemSink) {
    let prefix = keys(r).log_prefix(0);
    let object = sink.objects()[&latest(sink, &prefix)].clone();
    sink.set(&format!("{prefix}{:016x}.kvl", 0xffff), &object);
}

#[test]
fn unnamed_files_are_counted() {
    let r = Rig::new();
    let (_, sink, last) = uploaded(&r);
    put_unnamed(&r, &sink);
    let got = r.restore_report(DST, sink, RestoreMode::Drill).unwrap();
    assert_eq!((got.unnamed_files, got.last_commit), (1, Some(last)));
}

#[test]
fn the_report_after_an_open_is_the_one_the_restore_returned() {
    let r = Rig::new();
    let (_, sink, _) = uploaded(&r);
    put_unnamed(&r, &sink);
    let marker = latest(&sink, &keys(&r).markers_prefix(0));
    sink.set(&marker, b"x");
    for mode in MODES {
        let dir = format!("{mode:?}");
        let got = r.restore_report(&dir, sink.clone(), mode).unwrap();
        assert!(got.unnamed_files == 1 && got.marker_fallback.is_some());
        for _ in 0..2 {
            let s = r.open(&dir).unwrap();
            assert_eq!(stats_report(&s), got);
            shut(s);
        }
    }
    let s = r.open(SRC).unwrap();
    assert_eq!(s.stats().restore.report, None);
}

/// Fails its first step.
struct Cut(Box<dyn RestoreDriver>);

impl RestoreDriver for Cut {
    fn prepare<'a>(&'a mut self, wall: i64) -> DriverFuture<'a, Result<Prepared, RestoreError>> {
        self.0.prepare(wall)
    }
    fn step<'a>(&'a mut self, _: Duration) -> DriverFuture<'a, RestoreStep> {
        Box::pin(std::future::ready(RestoreStep::Failed(
            RestoreError::NotEmpty,
        )))
    }
    fn progress(&self) -> RestoreProgress {
        self.0.progress()
    }
}

#[test]
fn a_restore_cut_short_and_resumed_reports_the_same() {
    let r = Rig::new();
    let (_, sink, _) = uploaded(&r);
    put_unnamed(&r, &sink);
    let marker = latest(&sink, &keys(&r).markers_prefix(0));
    sink.set(&marker, b"x");
    for mode in MODES {
        let whole = r
            .restore_report(
                &format!("whole-{mode:?}"),
                copy(&sink.objects()),
                mode.clone(),
            )
            .unwrap();
        let bucket = copy(&sink.objects());
        let dir = format!("cut-{mode:?}");
        let d = restorer(
            dir.clone().into(),
            bucket.clone(),
            &Encryption::Key(KEY),
            &mode.clone().into(),
            &r.env(),
        )
        .unwrap();
        block_on(restore_with(
            Box::new(Cut(d)),
            dir.clone().into(),
            &r.env(),
            &ThreadPause,
        ))
        .unwrap_err();
        let resumed = r.restore_report(&dir, bucket, mode).unwrap();
        assert_eq!(resumed, whole);
        assert!(resumed.unnamed_files == 1 && resumed.marker_fallback.is_some());
    }
}

/// Moves the manual clock on by each wait.
struct ClockPause(ManualClock);

impl Pause for ClockPause {
    fn pause(&self, d: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        self.0.advance(d);
        Box::pin(std::future::ready(()))
    }
}

/// A restore into `dir` whose waits cost no time.
fn restore_paused(r: &Rig, dir: &str, sink: Arc<MemSink>, mode: RestoreMode) -> RestoreReport {
    block_on(restore(
        dir.into(),
        sink,
        &Encryption::Key(KEY),
        &mode.into(),
        &r.env(),
        &ClockPause(r.clock.clone()),
    ))
    .unwrap()
}

/// A drill into `DST` whose waits cost no time.
fn drill(r: &Rig, sink: Arc<MemSink>) -> RestoreReport {
    restore_paused(r, DST, sink, RestoreMode::Drill)
}

/// Q-13549: the same from the call, from the call made again and from the store.
#[test]
fn a_restore_returns_the_ranges_the_backup_lost() {
    let r = Rig::new();
    let (_, sink, _) = uploaded(&r);
    let fs: Arc<dyn Fs> = Arc::new(r.fs.clone());
    let id = keys(&r).store_id();
    let prefix = keys(&r).log_prefix(0);
    let log: Vec<String> = sink
        .objects()
        .into_keys()
        .filter(|k| k.starts_with(&prefix))
        .collect();
    let mut want = Vec::new();
    for k in [&log[0], log.last().unwrap()] {
        let name = k.strip_prefix(&prefix).unwrap();
        let file_id = u64::from_str_radix(name.strip_suffix(".kvl").unwrap(), 16).unwrap();
        let segment = kvik_log::batch::SegmentIdentity {
            store_id: id,
            file_id,
            generation: 0,
        };
        let dir = Path::new(SRC).join(kvik_log::store::LOG_DIR);
        let d = kvik_log::writer::describe_sealed(&*fs, &dir, &segment).unwrap();
        let (first, last) = d.sequences.unwrap();
        let at = |sequence| Position {
            generation: 0,
            sequence,
        };
        want.push(crate::RestoreLoss {
            file_id,
            first: at(first),
            last: at(last),
        });
        sink.remove(k);
    }
    for mode in MODES {
        let dir = format!("{mode:?}");
        let got = restore_paused(&r, &dir, sink.clone(), mode.clone());
        assert_eq!(got.lost, want, "{mode:?}");
        assert_eq!(restore_paused(&r, &dir, sink.clone(), mode), got);
        let s = r.open(&dir).unwrap();
        assert_eq!(stats_report(&s), got);
        shut(s);
    }
}

#[test]
fn the_last_commit_is_of_a_segment_that_is_there() {
    let r = Rig::new();
    let (_, sink, last) = uploaded(&r);
    // The seal timer may have split the last facts over several segments of one commit time.
    let commits = commits(&r);
    let kept = commits.iter().filter(|t| **t < last).count();
    for _ in kept..commits.len() {
        sink.remove(&latest(&sink, &keys(&r).log_prefix(0)));
    }
    assert_eq!(drill(&r, sink).last_commit, Some(commits[kept - 1]));
}

/// Q-13171.
#[test]
fn the_last_commit_is_none_when_no_restored_segment_is_there() {
    let r = Rig::new();
    let (_, sink, _) = uploaded(&r);
    for k in sink.objects().keys() {
        if k.starts_with(&keys(&r).log_prefix(0)) {
            sink.remove(k);
        }
    }
    let got = drill(&r, sink);
    assert_eq!(got.last_commit, None);
    assert!(got.restored_end.sequence > 0);
    assert_eq!(stats_report(&r.open(DST).unwrap()), got);
}
