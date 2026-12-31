//! A drill's read-only store (restore-83 A.6 R2b; spec §8 Restore drill).

use super::damage_tests::Kill;
use super::*;
use crate::consume::{Select, Start};
use crate::error::{ConsumerError, DefineError, EmitError, Fault, WriteError};
use crate::health::Health;
use crate::types::Intent;
use crate::{CompactedFile, RecordLost, RecordLostError};

impl Rig {
    pub(super) fn restore_as(
        &self,
        dir: &str,
        sink: Arc<MemSink>,
        mode: RestoreMode,
    ) -> Result<Position, BackupError> {
        self.restore_report(dir, sink, mode).map(|r| r.restored_end)
    }

    /// Opens `dir` without creating a store there.
    fn open_only(&self, dir: &str) -> Result<Store, OpenError> {
        block_on(Store::open(self.config(dir).create_if_missing(false)))
    }
}

/// A closed source of two series, its bucket, and its drill in `DST` with the restored end.
fn drilled() -> (Rig, Arc<MemSink>, [SeriesId; 2], Position) {
    let r = Rig::new();
    let (a, b) = source(&r, 12, 4);
    let sink = Arc::new(MemSink::new());
    r.upload(SRC, &sink);
    let end = r.restore_as(DST, sink.clone(), RestoreMode::Drill).unwrap();
    (r, sink, [a, b], end)
}

fn restored_facts(r: &Rig, ids: [SeriesId; 2], end: Position) -> Vec<Vec<Fact>> {
    let src = r.open(SRC).unwrap();
    let want = ids
        .iter()
        .map(|&id| {
            history(&src, id)
                .into_iter()
                .filter(|f| f.position <= end)
                .collect::<Vec<_>>()
        })
        .collect();
    shut(src);
    want
}

fn dst_files(r: &Rig) -> Vec<(PathBuf, Vec<u8>)> {
    r.fs.paths()
        .into_iter()
        .filter(|p| p.starts_with(DST) && !p.to_string_lossy().contains("leases"))
        .map(|p| {
            let b = r.fs.read(&p).unwrap_or_default();
            (p, b)
        })
        .collect()
}

fn manifest_of(r: &Rig) -> Vec<u8> {
    r.fs.read(&Path::new(DST).join(kvik_files::MANIFEST))
        .unwrap()
}

fn store_id(r: &Rig) -> [u8; 16] {
    read_descriptor(&r.fs, Path::new(DST)).unwrap().store_id
}

/// Appends two empty records after the drill's restore record and corrupts the first of them: the restore record
/// stays readable and a valid record follows the corrupt one.
fn corrupt_manifest(r: &Rig) {
    let id = store_id(r);
    let Opened::Ready(mut app) = Appender::open(&r.fs, Path::new(DST), id, 0).unwrap() else {
        panic!("the drill's manifest does not open");
    };
    app.append(kvik_files::record::Body::Empty, 1).unwrap();
    app.append(kvik_files::record::Body::Empty, 2).unwrap();
    drop(app);
    let img = kvik_files::image::read(&manifest_of(r), &id).unwrap();
    assert_eq!(img.records.len(), 3);
    let at = img.records[1].offset as usize + 20;
    r.fs.poke(&Path::new(DST).join(kvik_files::MANIFEST), at, b"\xff\xff");
    assert!(matches!(
        kvik_log::manifest::read_manifest(&manifest_of(r), &id),
        Err(kvik_log::manifest::ManifestError::Corrupt(_))
    ));
}

#[test]
fn a_drill_opens_and_serves_the_restored_log_up_to_its_restored_end() {
    let (r, _, ids, end) = drilled();
    let want = restored_facts(&r, ids, end);
    let d = r.open_only(DST).unwrap();
    assert!(d.is_durable() && d.writer().is_none());
    for (id, want) in ids.iter().zip(&want) {
        assert!(!want.is_empty());
        assert_eq!(&history(&d, *id), want);
        assert_eq!(d.series(*id).unwrap().id, *id);
    }
    let st = d.stats().restore;
    let report = st.report.unwrap();
    assert!(report.drill && report.generation >= 1, "{report:?}");
    assert_eq!(report.restored_end, end);
    assert!(matches!(d.health(), Health::Ok), "{:?}", d.health());
    assert!(d.losses().is_empty() && d.attention().is_empty());
    assert_eq!(d.export_set_aside(end..=end).unwrap(), Vec::new());
    assert_eq!(d.export_orphaned(end..=end).unwrap(), Vec::new());
}

#[test]
fn a_drill_serves_nothing_its_source_wrote_after_the_upload() {
    let (r, _, [a, _], end) = drilled();
    let src = r.open(SRC).unwrap();
    emit(&src, a, 500, 5.0);
    let all = history(&src, a);
    shut(src);
    assert!(all.last().unwrap().position > end);
    let d = r.open_only(DST).unwrap();
    assert!(history(&d, a).iter().all(|f| f.position <= end));
    assert_eq!(history(&d, a).len() + 1, all.len());
}

#[test]
fn open_refuses_a_drill_directory_without_its_first_mark() {
    let (r, ..) = drilled();
    r.fs.remove_file(
        &Path::new(DST)
            .join(kvik_log::store::LOG_DIR)
            .join(kvik_log::store::MARK),
    )
    .unwrap();
    assert!(matches!(
        r.open_only(DST),
        Err(OpenError::RestoreUnfinished { files_left: 0 })
    ));
}

#[test]
fn open_refuses_a_drill_directory_missing_a_fetched_segment() {
    let (r, ..) = drilled();
    let log = Path::new(DST).join(kvik_log::store::LOG_DIR);
    let seg =
        r.fs.paths()
            .into_iter()
            .find(|p| {
                p.parent() == Some(&log)
                    && p.file_name()
                        .and_then(|n| n.to_str())
                        .and_then(kvik_log::name::SegmentName::parse)
                        .is_some()
            })
            .unwrap();
    r.fs.remove_file(&seg).unwrap();
    assert!(matches!(
        r.open_only(DST),
        Err(OpenError::RestoreUnfinished { files_left: 1 })
    ));
}

fn is_drill_write(e: &WriteError) -> bool {
    matches!(e, WriteError::ReadOnly(Fault::Drill))
}

fn is_drill_define(e: DefineError) -> bool {
    matches!(e, DefineError::Write(w) if is_drill_write(&w))
}

/// Calls every public write of `d` and checks each is refused as a drill's.
fn every_write_refused(d: &Store, id: SeriesId) {
    let t = Timestamp(1_767_225_600_000_000_000);
    let reading = [Reading::new(id, t, crate::types::Value::F64(1.0))];
    assert!(matches!(
        block_on(d.emit(&reading)),
        Err(EmitError::ReadOnly(Fault::Drill))
    ));
    assert!(matches!(
        block_on(d.emit_with(&reading, Intent::default())),
        Err(EmitError::ReadOnly(Fault::Drill))
    ));
    assert!(matches!(
        d.try_emit(&reading),
        Err(EmitError::ReadOnly(Fault::Drill))
    ));
    assert!(is_drill_define(
        block_on(d.define_series(gauge("site/z/power"))).unwrap_err()
    ));
    assert!(is_drill_define(
        block_on(d.set_parameters(id, t, crate::series::ParameterChange::default())).unwrap_err()
    ));
    assert!(is_drill_define(block_on(d.raise_scale(id, 3)).unwrap_err()));
    assert!(is_drill_define(
        block_on(d.set_excess_precision(id, crate::series::ExcessPrecision::default()))
            .unwrap_err()
    ));
    let zone = crate::time::ZoneName::new("Etc/UTC");
    assert!(is_drill_define(
        block_on(d.set_site_zone(&zone, t)).unwrap_err()
    ));
    assert!(is_drill_define(
        block_on(d.alias(id, "site/y/power")).unwrap_err()
    ));
    assert!(is_drill_define(block_on(d.retire(id, t)).unwrap_err()));
    assert!(is_drill_write(&d.tick().unwrap_err()));
    assert!(matches!(
        block_on(d.consumer("c", Start::Now, Select::None)),
        Err(ConsumerError::Write(w)) if is_drill_write(&w)
    ));
    let p = Position {
        generation: 1,
        sequence: 1,
    };
    assert!(is_drill_write(
        &block_on(d.acknowledge_losses(&[p])).unwrap_err()
    ));
    assert!(is_drill_write(&block_on(d.repair_done(p)).unwrap_err()));
    assert!(is_drill_write(
        &block_on(d.acknowledge_corruptions(&[])).unwrap_err()
    ));
    assert!(is_drill_write(
        &block_on(d.acknowledge_manifest_rebuild(1)).unwrap_err()
    ));
    let call = RecordLost {
        file: CompactedFile {
            generation: 1,
            file_id: 1,
        },
        accept_unreadable: false,
        abandon_sources: false,
    };
    assert!(matches!(
        block_on(d.record_file_lost(call)),
        Err(RecordLostError::Write(w)) if is_drill_write(&w)
    ));
    assert!(matches!(
        block_on(d.attach_backup(MemSink::new(), Encryption::Key(KEY))),
        Err(BackupError::Drill)
    ));
    assert!(matches!(
        block_on(d.rebuild(crate::backup::Rebuild::Derived)),
        Err(BackupError::Drill)
    ));
    assert!(matches!(
        d.provisional(crate::provisional::ProvisionalOptions::default()),
        Err(crate::error::QueryError::NotAvailable { .. })
    ));
}

#[test]
fn every_public_write_of_a_drill_is_refused_as_a_drills() {
    let (r, _, [a, _], _) = drilled();
    let d = r.open_only(DST).unwrap();
    every_write_refused(&d, a);
}

#[test]
fn the_refused_writes_of_a_drill_change_no_file() {
    let (r, _, [a, _], _) = drilled();
    let d = r.open_only(DST).unwrap();
    let before = dst_files(&r);
    every_write_refused(&d, a);
    crate::settle_retry::settle_retrying(|| d.settle());
    block_on(d.shutdown()).unwrap();
    drop(d);
    assert_eq!(dst_files(&r), before);
}

#[test]
fn a_drill_holds_its_lock_until_shut_down_then_reopens() {
    let (r, ..) = drilled();
    let d = r.open_only(DST).unwrap();
    assert!(matches!(r.open_only(DST), Err(OpenError::Locked)));
    assert!(matches!(
        r.restore_as(DST, Arc::new(MemSink::new()), RestoreMode::Drill),
        Err(BackupError::Locked)
    ));
    block_on(d.shutdown()).unwrap();
    assert!(matches!(d.health(), Health::Closed));
    let again = r.open_only(DST).unwrap();
    assert!(again.stats().restore.report.unwrap().drill);
}

#[test]
fn a_drill_with_a_corrupt_manifest_record_ends_and_does_not_rebuild() {
    let (r, ..) = drilled();
    corrupt_manifest(&r);
    let before = dst_files(&r);
    assert!(matches!(
        r.open_only(DST),
        Err(OpenError::Corrupt { file }) if file.ends_with(kvik_files::MANIFEST)
    ));
    assert_eq!(dst_files(&r), before);
}

#[test]
fn a_writer_open_of_a_drill_directory_is_refused_before_any_rebuild() {
    let (r, ..) = drilled();
    corrupt_manifest(&r);
    let before = dst_files(&r);
    let config = r.config(DST).create_if_missing(false);
    assert!(matches!(
        crate::durable::Writer::open(&config),
        Err(OpenError::Io { source, .. }) if source.kind() == std::io::ErrorKind::Unsupported
    ));
    assert_eq!(dst_files(&r), before);
}

#[test]
fn state_after_a_manifest_rebuild_still_reports_drill() {
    let (r, ..) = drilled();
    corrupt_manifest(&r);
    let fs: Arc<dyn Fs> = Arc::new(r.fs.clone());
    let rebuilt = crate::durable::manifest::rebuild_if_corrupt(
        &*fs,
        Path::new(DST),
        store_id(&r),
        r.clock.wall().0,
    )
    .unwrap();
    assert!(rebuilt.is_some());
    assert!(
        kvik_log::manifest::read_manifest(&manifest_of(&r), &store_id(&r)).is_ok(),
        "the rebuild left a corrupt manifest"
    );
    let st = state(&fs, Path::new(DST)).unwrap().unwrap();
    assert!(st.drill && st.mark && st.unfinished.is_empty(), "{st:?}");
}

/// A drill's directory is a restore of the other mode for a full restore (Q-8175), and the reverse.
#[test]
fn a_full_restore_of_a_drilled_directory_is_refused_and_the_drill_still_opens() {
    let (r, sink, ids, end) = drilled();
    assert!(matches!(
        r.restore_as(DST, sink, RestoreMode::Full),
        Err(BackupError::RestoreFailed { file_id: 0, .. })
    ));
    let want = restored_facts(&r, ids, end);
    let d = r.open_only(DST).unwrap();
    assert_eq!(history(&d, ids[0]), want[0]);
}

fn copy_of(sink: &MemSink) -> Arc<MemSink> {
    let c = MemSink::new();
    for (k, v) in sink.objects() {
        c.set(&k, &v);
    }
    Arc::new(c)
}

/// A crash at each write of a restore leaves either no openable store or one serving every restored fact; calling
/// the restore again then finishes it (`spec.md` §8 Restore, Failures and end), unless a full one's store has opened.
fn crash_at_each_write(mode: RestoreMode, kill: Kill) {
    let base = Rig::new();
    let ids = {
        let (a, b) = source(&base, 8, 4);
        [a, b]
    };
    let bucket = Arc::new(MemSink::new());
    base.upload(SRC, &bucket);
    let mut n = 0;
    loop {
        let mut opened_end = None;
        let r = base.copy();
        let sink = copy_of(&bucket);
        r.fs.crash_after(n);
        let first = r.restore_as(DST, sink.clone(), mode.clone());
        let crashed = r.fs.crashed();
        r.fs.power_loss();
        r.fs.restart();
        if let Kill::Reboot = kill {
            r.boot.reboot();
        }
        if !crashed {
            first.unwrap();
            assert!(n > 0);
            return;
        }
        match r.open_only(DST) {
            Ok(s) => {
                let end = s.stats().restore.report.unwrap().restored_end;
                opened_end = Some(end);
                let want = restored_facts(&r, ids, end);
                assert_eq!(history(&s, ids[0]), want[0], "crash after {n}");
                assert_eq!(history(&s, ids[1]), want[1], "crash after {n}");
                shut(s);
            }
            // Q-11532: a restore record in the directory is never opened over as an unfinished creation.
            Err(OpenError::RestoreUnfinished { .. }) => assert!(
                matches!(
                    block_on(Store::open(r.config(DST).create_if_missing(true))),
                    Err(OpenError::RestoreUnfinished { .. })
                ),
                "crash after {n}"
            ),
            Err(OpenError::NotAStore) => assert!(
                crate::durable::restore::state(&r.env().fs, Path::new(DST))
                    .unwrap()
                    .is_none(),
                "crash after {n}: a restore record opened as NotAStore"
            ),
            Err(e) => panic!("crash after {n}: {e:?}"),
        }
        let end = match (r.restore_as(DST, sink, mode.clone()), opened_end) {
            (Err(BackupError::InService { generation: 1 }), Some(end))
                if mode == RestoreMode::Full =>
            {
                end
            }
            (Ok(end), opened) if mode == RestoreMode::Drill || opened.is_none() => {
                assert!(opened.is_none_or(|e| e == end), "crash after {n}");
                end
            }
            other => panic!("resume after a crash after {n}: {other:?}"),
        };
        let s = r.open_only(DST).unwrap();
        let want = restored_facts(&r, ids, end);
        assert_eq!(history(&s, ids[0]), want[0], "resumed after {n}");
        assert_eq!(history(&s, ids[1]), want[1], "resumed after {n}");
        shut(s);
        n += 1;
    }
}

#[test]
fn a_drill_crashed_at_each_write_opens_whole_or_not_at_all_and_resumes() {
    crash_at_each_write(RestoreMode::Drill, Kill::Reboot);
}

#[test]
fn a_full_restore_crashed_at_each_write_opens_whole_or_not_at_all_and_resumes() {
    crash_at_each_write(RestoreMode::Full, Kill::Reboot);
}

/// A restored mark names no boot, so `spec.md` §3 Recovery rule 1 holds from the store's first start on, not before.
#[test]
fn a_full_restore_remounted_after_a_crash_at_each_write_opens_whole_or_not_at_all_and_resumes() {
    crash_at_each_write(RestoreMode::Full, Kill::Remount);
}

#[test]
fn a_full_restores_directory_is_not_opened_as_a_drill() {
    let r = Rig::new();
    source(&r, 8, 4);
    let sink = Arc::new(MemSink::new());
    r.upload(SRC, &sink);
    r.restore_as(DST, sink, RestoreMode::Full).unwrap();
    let config = r.config(DST).create_if_missing(false);
    assert!(matches!(
        crate::durable::Drill::open(&config),
        Err(OpenError::NotAStore)
    ));
}

/// Damages the restore record, the drill manifest's first record, after appending `after` valid records.
fn corrupt_restore_record(r: &Rig, after: usize) {
    let id = store_id(r);
    let Opened::Ready(mut app) = Appender::open(&r.fs, Path::new(DST), id, 0).unwrap() else {
        panic!("the drill's manifest does not open");
    };
    for i in 0..after {
        app.append(kvik_files::record::Body::Empty, i as i64)
            .unwrap();
    }
    drop(app);
    let img = kvik_files::image::read(&manifest_of(r), &id).unwrap();
    let at = img.records[0].offset as usize + 20;
    r.fs.poke(&Path::new(DST).join(kvik_files::MANIFEST), at, b"\xff\xff");
    assert!(!is_drill(
        &(Arc::new(r.fs.clone()) as Arc<dyn Fs>),
        Path::new(DST)
    ));
}

/// Q-10435: alone, the damaged record reads as a torn tail and the log's start refuses the generation it was not given.
#[test]
fn a_drill_whose_lone_restore_record_is_damaged_refuses_io_and_changes_no_file() {
    let (r, ..) = drilled();
    corrupt_restore_record(&r, 0);
    let before = dst_files(&r);
    for _ in 0..2 {
        assert!(matches!(r.open_only(DST), Err(OpenError::Io { .. })));
    }
    assert_eq!(dst_files(&r), before);
}

#[test]
fn a_drill_whose_restore_record_is_damaged_before_valid_records_refuses_corrupt_and_changes_no_file()
 {
    let (r, ..) = drilled();
    corrupt_restore_record(&r, 2);
    let before = dst_files(&r);
    assert!(matches!(
        r.open_only(DST),
        Err(OpenError::Corrupt { file }) if file.ends_with(kvik_files::MANIFEST)
    ));
    assert_eq!(dst_files(&r), before);
}

#[test]
fn a_drill_with_set_aside_positions_serves_none_and_reports_and_exports_them() {
    let (r, a, end, past) = set_aside_in(RestoreMode::Drill);
    assert!(!past.is_empty());
    let d = r.open_only(DST).unwrap();
    assert!(d.stats().restore.report.unwrap().drill);
    assert!(history(&d, a).iter().all(|f| f.position <= end));
    let reports = set_aside_reports(&d);
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert_eq!(
        (reports[0].first, reports[0].last),
        (past[0], *past.last().unwrap())
    );
    let range = past[0]..=*past.last().unwrap();
    let out: Vec<Position> = d
        .export_set_aside(range)
        .unwrap()
        .iter()
        .map(|(_, f)| f.position)
        .collect();
    assert_eq!(out, past);
}

/// Moves the manual clock on by each wait, so Q-82's absent-object thresholds pass without sleeping.
struct ClockPause(ManualClock);

impl Pause for ClockPause {
    fn pause(
        &self,
        d: Duration,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        self.0.advance(d);
        Box::pin(std::future::ready(()))
    }
}

/// A drill over a backup that lost a segment.
fn drilled_over_a_lost_segment() -> Rig {
    let r = Rig::new();
    source(&r, 12, 4);
    let sink = Arc::new(MemSink::new());
    r.upload(SRC, &sink);
    let mut segments: Vec<String> = sink
        .objects()
        .into_keys()
        .filter(|k| k.ends_with(".kvl"))
        .collect();
    segments.sort();
    assert!(segments.len() >= 3, "{segments:?}");
    sink.remove(&segments[segments.len() - 2]);
    block_on(restore(
        DST.into(),
        sink,
        &Encryption::Key(KEY),
        &RestoreMode::Drill.into(),
        &r.env(),
        &ClockPause(r.clock.clone()),
    ))
    .unwrap();
    r
}

/// The `data_lost` losses `d` lists.
fn data_lost(d: &Store) -> Vec<crate::health::LossReport> {
    let mut lost = d.losses();
    lost.retain(|l| l.kind == crate::health::LossKind::DataLost);
    lost
}

#[test]
fn row_15_repair_done_is_refused_in_a_drill_and_changes_no_file() {
    let r = drilled_over_a_lost_segment();
    let d = r.open_only(DST).unwrap();
    let lost = data_lost(&d)[0].identity;
    let before = dst_files(&r);
    assert!(is_drill_write(&block_on(d.repair_done(lost)).unwrap_err()));
    block_on(d.shutdown()).unwrap();
    drop(d);
    assert_eq!(dst_files(&r), before);
}

#[test]
fn a_drill_over_a_lost_segment_reports_the_loss_unacknowledged() {
    let r = drilled_over_a_lost_segment();
    let d = r.open_only(DST).unwrap();
    let lost = data_lost(&d);
    assert!(
        !lost.is_empty() && lost.iter().all(|l| !l.acknowledged),
        "{lost:?}"
    );
    let Health::Degraded { reasons } = d.health() else {
        panic!("a drill with a loss is not degraded");
    };
    assert!(
        reasons
            .iter()
            .any(|x| matches!(x, crate::health::Reason::DataLost(_))),
        "{reasons:?}"
    );
}
