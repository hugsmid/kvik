use super::*;
use crate::durable::manifest::tests::drive_soon;
use crate::durable::repair_copy::CopyStep;

pub(super) fn quarantines(r: &Rig, id: &[u8; 16]) -> Vec<kvik_files::quarantine::Quarantine> {
    use kvik_log::fs::OpenMode;
    let f = r.fs.open(&r.dir.join(MANIFEST), OpenMode::Read).unwrap();
    let bytes = kvik_log::fs::read_whole(&*f, kvik_log::fs::NO_LIMIT).unwrap();
    read_image(&bytes, id)
        .unwrap()
        .records
        .iter()
        .filter_map(|x| kvik_files::quarantine::Quarantine::from_body(&x.record.body))
        .map(Result::unwrap)
        .collect()
}

/// The live merged file that holds the retired inputs, as the latch keys it.
pub(super) fn merged_holder(r: &Rig, id: &[u8; 16]) -> (u32, u64) {
    let c = r.catalogue(id);
    let e = c
        .files()
        .find(|e| {
            e.description.kind == kind::COMPACTED
                && e.is_live()
                && e.description
                    .inputs
                    .iter()
                    .all(|i| i.kind == kind::COMPACTED)
        })
        .unwrap();
    (e.description.generation, e.description.file_id)
}

/// Takes `file`'s repair as tried, so that it stays quarantined.
fn no_repair(job: &mut Compactor, file: (u32, u64)) {
    job.repairs_tried.insert(FileRef {
        kind: kind::COMPACTED,
        file_id: file.1,
    });
}

#[test]
fn a_damaged_holder_keeps_its_inputs_and_gets_one_quarantine_record() {
    let (r, w, mut job) = side_job("side-damaged");
    let holder = merged_holder(&r, &w.store_id);
    no_repair(&mut job, holder);
    job.latch
        .mark_damaged(holder, "a block failed its checksum".into());
    drive(&r, &mut job, 90);
    assert_eq!(lock(&job.report()).removed, 0);
    assert!(retired_on_disk(&r, &w.store_id) > 0);
    let q = quarantines(&r, &w.store_id);
    assert_eq!(q.len(), 1);
    assert_eq!(q[0].file.file_id, holder.1);
    w.shutdown().unwrap();
}

#[test]
fn a_quarantine_record_survives_a_restart_and_keeps_the_inputs_and_the_mark_without_a_second_record()
 {
    let (r, w, mut job) = side_job("side-quarantine-restart");
    let holder = merged_holder(&r, &w.store_id);
    no_repair(&mut job, holder);
    job.latch
        .mark_damaged(holder, "a block failed its checksum".into());
    drive(&r, &mut job, 5);
    let id = w.store_id;
    drop(job);
    w.shutdown().unwrap();
    let w = r.open(Job::ListOnly);
    let (r, w, mut job) = job_on(r, w);
    no_repair(&mut job, holder);
    drive(&r, &mut job, 90);
    assert!(job.latch.damage(holder).is_some());
    assert_eq!(lock(&job.report()).removed, 0);
    assert!(retired_on_disk(&r, &id) > 0);
    assert_eq!(quarantines(&r, &id).len(), 1);
    w.shutdown().unwrap();
}

#[test]
fn a_quarantined_merged_file_is_replaced_by_one_holding_its_positions_and_its_inputs_then_leave() {
    let (r, w, mut job) = side_job("side-repair");
    let id = w.store_id;
    let holder = merged_holder(&r, &id);
    let before = r.catalogue(&id);
    let old = before
        .file(FileRef {
            kind: kind::COMPACTED,
            file_id: holder.1,
        })
        .unwrap()
        .clone();
    let old_layout = before.layout(old.description.file_ref()).unwrap().clone();
    job.latch
        .mark_damaged(holder, "a block failed its checksum".into());
    drive(&r, &mut job, 90);
    assert_eq!(lock(&job.report()).repaired, 1);
    let c = r.catalogue(&id);
    assert!(
        c.file(old.description.file_ref())
            .unwrap()
            .retired
            .is_some()
    );
    let new = c
        .live()
        .filter(|e| e.description.inputs == old.description.inputs)
        .max_by_key(|e| e.description.file_id)
        .unwrap();
    assert_ne!(new.description.file_id, old.description.file_id);
    assert_eq!(new.description.range, old.description.range);
    let mut l = c.layout(new.description.file_ref()).unwrap().clone();
    l.file_id = old_layout.file_id;
    assert_eq!(l, old_layout);
    assert_eq!(judge(&c), Judgement::Holds);
    // Q-4610: a lease the first writer left may name an epoch before the merge; it lapses an hour after the
    // job first scans it, past the grace hour.
    for _ in 0..12 {
        if lock(&job.report()).removed > 0 {
            break;
        }
        drive(&r, &mut job, 10);
    }
    assert!(
        lock(&job.report()).removed > 0,
        "the inputs leave under a sound holder"
    );
    assert_eq!(quarantines(&r, &id).len(), 1);
    w.shutdown().unwrap();
}

#[test]
fn a_quarantined_file_whose_input_is_gone_stays_quarantined_and_counts_a_failed_repair() {
    let (r, w, mut job) = side_job("side-repair-gone");
    let id = w.store_id;
    let holder = merged_holder(&r, &id);
    let c = r.catalogue(&id);
    let input = c
        .file(FileRef {
            kind: kind::COMPACTED,
            file_id: holder.1,
        })
        .unwrap()
        .description
        .inputs[0];
    let gen_of = c.file(input).unwrap().description.generation;
    r.fs.remove_file(&crate::durable::compact::final_path(
        &r.dir,
        gen_of,
        input.file_id,
    ))
    .unwrap();
    job.latch
        .mark_damaged(holder, "a block failed its checksum".into());
    drive(&r, &mut job, 90);
    let report = job.report();
    let rep = lock(&report);
    assert_eq!((rep.repaired, rep.repairs_failed), (0, 1));
    drop(rep);
    let c = r.catalogue(&id);
    let f = FileRef {
        kind: kind::COMPACTED,
        file_id: holder.1,
    };
    assert!(c.file(f).unwrap().is_live());
    assert!(c.quarantined().contains_key(&f));
    assert!(!r.data().iter().any(|n| n.ends_with(".tmp")));
    w.shutdown().unwrap();
}

#[test]
fn a_quarantined_run_file_is_replaced_from_its_log_segments() {
    let r = listed_store("side-repair-run");
    let w = r.open(Job::On);
    let id = w.store_id;
    r.until("caught up", || r.caught_up(&id));
    w.shutdown().unwrap();
    let w = r.open(Job::ListOnly);
    let (r, w, mut job) = job_on(r, w);
    let old = r
        .catalogue(&id)
        .live()
        .find(|e| e.description.kind == kind::COMPACTED)
        .unwrap()
        .clone();
    assert!(
        old.description
            .inputs
            .iter()
            .all(|i| i.kind == kind::LOG_SEGMENT)
    );
    let key = (old.description.generation, old.description.file_id);
    job.latch
        .mark_damaged(key, "a block failed its checksum".into());
    drive(&r, &mut job, 5);
    let report = job.report();
    let rep = lock(&report);
    assert_eq!(
        rep.repaired,
        1,
        "failed {} {:?} halt {:?} runs {} merges {} quarantined {:?}",
        rep.repairs_failed,
        rep.repair_error,
        rep.halt,
        rep.runs,
        rep.merges,
        r.catalogue(&id).quarantined()
    );
    drop(rep);
    let c = r.catalogue(&id);
    let new = c
        .live()
        .filter(|e| e.description.inputs == old.description.inputs)
        .max_by_key(|e| e.description.file_id)
        .unwrap();
    assert_eq!(new.description.class, old.description.class);
    assert_ne!(new.description.file_id, old.description.file_id);
    assert_eq!(new.description.range, old.description.range);
    assert_eq!(judge(&c), Judgement::Holds);
    w.shutdown().unwrap();
}

fn due_merge_over_a_marked_file(name: &str, corrupt: bool) {
    use kvik_log::fs::OpenMode;
    let r = three_runs(name);
    let w = r.open(Job::ListOnly);
    let id = w.store_id;
    let (r, w, mut job) = job_on(r, w);
    let x = r
        .catalogue(&id)
        .live()
        .find(|e| e.description.kind == kind::COMPACTED)
        .unwrap()
        .clone();
    let d = &x.description;
    if corrupt {
        let p = crate::durable::compact::final_path(&r.dir, d.generation, d.file_id);
        let f = r.fs.open(&p, OpenMode::ReadWrite).unwrap();
        let len = f.len().unwrap();
        f.write_at(&[0xa5; 48], len / 2).unwrap();
        f.sync_all().unwrap();
    }
    r.clock.advance(Duration::from_secs(36_000));
    job.latch.mark_damaged(
        (d.generation, d.file_id),
        "a block failed its checksum".into(),
    );
    drive(&r, &mut job, 600);
    let report = job.report();
    let rep = lock(&report);
    assert_eq!(rep.repaired, 1, "{name}: {:?}", rep.repair_error);
    assert_eq!(rep.failed_runs, 0, "{name}");
    assert_eq!(
        rep.merges, 1,
        "{name}: the merge runs once the repair is in"
    );
    drop(rep);
    let c = r.catalogue(&id);
    assert!(!c.file(d.file_ref()).unwrap().is_live());
    assert_eq!(quarantines(&r, &id).len(), 1);
    w.shutdown().unwrap();
}

#[test]
fn a_due_merge_over_a_corrupt_file_waits_for_its_repair() {
    due_merge_over_a_marked_file("due-merge-corrupt", true);
}

#[test]
fn a_due_merge_never_takes_a_marked_readable_file_as_input() {
    due_merge_over_a_marked_file("due-merge-marked", false);
}

fn live_holders_of(r: &Rig, id: &[u8; 16], inputs: &[FileRef]) -> Vec<(u32, u64)> {
    r.catalogue(id)
        .live()
        .filter(|e| e.description.inputs == inputs)
        .map(|e| (e.description.generation, e.description.file_id))
        .collect()
}

#[test]
fn a_kill_at_any_file_operation_of_a_replacement_leaves_exactly_one_readable_holder_after_restart()
{
    let (base, w, mut job) = side_job("repair-faults");
    let id = w.store_id;
    let holder = merged_holder(&base, &id);
    no_repair(&mut job, holder);
    job.latch
        .mark_damaged(holder, "a block failed its checksum".into());
    drive(&base, &mut job, 5);
    drop(job);
    w.shutdown().unwrap();
    assert_eq!(quarantines(&base, &id).len(), 1);
    let inputs = base
        .catalogue(&id)
        .file(FileRef {
            kind: kind::COMPACTED,
            file_id: holder.1,
        })
        .unwrap()
        .description
        .inputs
        .clone();
    let mut n = 0;
    let mut completed = false;
    while !completed {
        let r = Rig {
            fs: base.fs.snapshot(),
            clock: base.clock.clone(),
            dir: base.dir.clone(),
        };
        r.fs.crash_after(n);
        let r = match r.try_open(Job::ListOnly) {
            Ok(w) if w.manifest.as_ref().is_some_and(|m| m.slot.is_some()) => {
                let (r, w, mut job) = job_on(r, w);
                drive(&r, &mut job, 30);
                completed = !r.fs.crashed();
                drop(job);
                drop(w);
                r
            }
            _ => r,
        };
        r.fs.restart();
        let w = r.open(Job::ListOnly);
        let (r, w, mut job) = job_on(r, w);
        drive(&r, &mut job, 30);
        drop(job);
        w.shutdown().unwrap();
        let live = live_holders_of(&r, &id, &inputs);
        assert_eq!(live.len(), 1, "at {n}: {live:?}");
        let p = crate::durable::compact::final_path(&r.dir, live[0].0, live[0].1);
        assert!(r.fs.read(&p).is_some(), "at {n}: the holder is on disk");
        assert_eq!(quarantines(&r, &id).len(), 1, "at {n}");
        sound(&r, &id);
        n += 1;
    }
    assert!(n > 10, "the loop reached the replacement: {n}");
}

#[test]
fn bytes_damaged_on_disk_are_marked_by_a_read_then_repaired_and_the_range_reads_again() {
    use crate::QueryError;
    use crate::durable::read::source::{Pass, Read, Source};
    let r = three_runs("real-damage");
    let w = open_on_clock(&r).unwrap();
    let id = w.store_id;
    let job = w.job.clone().unwrap();
    r.until("merged", || {
        tick(&r);
        lock(&job).merges >= 1
    });
    w.shutdown().unwrap();
    // Readers' views name the epoch of the start (Q-4254): a restart lets the read meet the merged file.
    let w = open_on_clock(&r).unwrap();
    let job = w.job.clone().unwrap();
    let holder = merged_holder(&r, &id);
    let series: Vec<u32> = (0..64).collect();
    let rows = || {
        let reader = w.reader().unwrap();
        let v = reader.snapshot().unwrap();
        let pass = Pass {
            series: &series,
            from: i64::MIN,
            to: i64::MAX,
            above: None,
            upto: v.cut().durable,
            revisions: false,
        };
        let mut src = reader.chunk_source(&v, false);
        match src.read(&pass, u64::MAX / 4, 0)? {
            Read::Rows(rows) => Ok(rows.len()),
            Read::TooMany => panic!("within the budget"),
        }
    };
    let before: usize = rows().unwrap();
    assert!(before > 0);
    let p = crate::durable::compact::final_path(&r.dir, holder.0, holder.1);
    let bytes = r.fs.read(&p).unwrap();
    r.fs.poke(&p, 16, &vec![0xa5; bytes.len() - 32]);
    let damaged = rows();
    assert!(
        matches!(damaged, Err(QueryError::Corrupt { .. })),
        "{damaged:?} {holder:?} {before}"
    );
    r.until("repaired", || {
        tick(&r);
        lock(&job).repaired >= 1
    });
    w.shutdown().unwrap();
    let w = r.open(Job::ListOnly);
    let reader = w.reader().unwrap();
    let v = reader.snapshot().unwrap();
    let pass = Pass {
        series: &series,
        from: i64::MIN,
        to: i64::MAX,
        above: None,
        upto: v.cut().durable,
        revisions: false,
    };
    match reader.chunk_source(&v, false).read(&pass, u64::MAX / 4, 0) {
        Ok(Read::Rows(rows)) => assert_eq!(rows.len(), before),
        other => panic!("{other:?}"),
    }
    drop(reader);
    w.shutdown().unwrap();
    assert_eq!(quarantines(&r, &id).len(), 1);
    sound(&r, &id);
}

/// Restore-83 I-9: a kept `N.damaged-<e>` leaves once a record names finding `e` seen and the grace hour has passed.
#[test]
fn the_job_removes_a_kept_damaged_file_once_its_finding_is_seen_and_the_grace_hour_has_passed() {
    use kvik_files::corruption::Corruption;
    use kvik_files::record::{Acknowledgement, Body, OUTCOME_FROM_COPY};
    let (r, w, mut job) = side_job("side-kept-removal");
    let holder = merged_holder(&r, &w.store_id);
    let f = FileRef {
        kind: kind::COMPACTED,
        file_id: holder.1,
    };
    let n = crate::durable::compact::publish::final_path(&r.dir, holder.0, holder.1);
    let finding = {
        let ctx = job.ctx.get().unwrap();
        let mut d = drive_slot(&ctx.slot);
        let desc = d
            .appender()
            .catalogue()
            .file(f)
            .unwrap()
            .description
            .clone();
        let q = kvik_files::quarantine::Quarantine {
            file: desc,
            reason: kvik_files::quarantine::Reason::DamagedOnHot,
            copy_tried: kvik_files::quarantine::CopyTried::Deep,
        };
        let e = d.append(q.to_body(), 1).unwrap();
        let finding = Corruption::File { file: f, epoch: e };
        let clear = Body::Acknowledgement(Acknowledgement {
            restated: None,
            restored: None,
            losses: Vec::new(),
            rebuild: None,
            outcome: Some(OUTCOME_FROM_COPY),
            seen: vec![finding],
        });
        d.append(clear, 1).unwrap();
        finding
    };
    let Corruption::File { epoch, .. } = finding else {
        unreachable!()
    };
    let kept = crate::durable::side_names::kept(&n, epoch);
    r.fs.hard_link(&n, &kept).unwrap();
    r.fs.sync_dir(kept.parent().unwrap()).unwrap();
    drive(&r, &mut job, 90);
    assert!(r.fs.read(&kept).is_some(), "not seen");
    {
        let ctx = job.ctx.get().unwrap();
        let mut d = drive_slot(&ctx.slot);
        assert!(d.acknowledge(Vec::new(), vec![finding], 1).unwrap());
    }
    drive(&r, &mut job, 90);
    assert_eq!(r.fs.read(&kept), None);
    assert!(r.fs.read(&n).is_some());
    w.shutdown().unwrap();
}

/// I-11, spec §8 Corrupt block: a candidate for a repair from a copy is not compacted again; `NoCopy` hands it back.
#[test]
fn recompact_waits_while_a_copy_can_still_be_fetched() {
    let (r, w, mut job) = side_job("side-copy-first");
    let holder = merged_holder(&r, &w.store_id);
    let f = FileRef {
        kind: kind::COMPACTED,
        file_id: holder.1,
    };
    {
        let ctx = job.ctx.get().unwrap();
        let mut d = drive_slot(&ctx.slot);
        let desc = d
            .appender()
            .catalogue()
            .file(f)
            .unwrap()
            .description
            .clone();
        let cv = kvik_files::tier::CopyVerified {
            file: desc,
            tier: kvik_files::catalogue::Tier::Deep,
            copy: kvik_files::tier::DeepCopy {
                restatement: 0,
                size: 1,
                sha256: [3; 32],
            },
        };
        d.append(cv.to_body(), 1).unwrap();
    }
    w.set_copy_source(Arc::new(Never), crate::durable::repair_copy::COPY_WAIT);
    job.copy = w.copy_shared().clone();
    assert!(Arc::ptr_eq(
        &job.copy,
        &lock(w.job_task.as_ref().unwrap()).copy
    ));
    job.latch
        .mark_damaged(holder, "a block failed its checksum".into());
    drive(&r, &mut job, 90);
    let c = r.catalogue(&w.store_id);
    assert!(
        c.file(f).unwrap().is_live(),
        "not replaced while a candidate"
    );
    assert_eq!(lock(&job.report()).repaired, 0);
    job.copy.hand_back_for_test(f);
    drive(&r, &mut job, 90);
    assert_eq!(lock(&job.report()).repaired, 1, "handed back");
    w.shutdown().unwrap();
}

/// A source whose bucket never answers.
struct Never;

impl kvik_backup::repair::DeepSource for Never {
    fn look_up<'a>(
        &'a self,
        _: &'a kvik_files::restore::RestoredFile,
        _: &'a mut kvik_backup::fetch::FetchState,
        _: std::time::Duration,
    ) -> kvik_backup::DriverFuture<'a, kvik_backup::repair::Looked> {
        Box::pin(async {
            kvik_backup::repair::Looked::Unreachable {
                reason: "no answer".into(),
            }
        })
    }

    fn fetch<'a>(
        &'a self,
        _: &'a kvik_files::restore::RestoredFile,
        _: &'a mut kvik_backup::fetch::FetchState,
        _: std::time::Duration,
    ) -> kvik_backup::DriverFuture<'a, kvik_backup::repair::Fetched> {
        Box::pin(async {
            kvik_backup::repair::Fetched::Unreachable {
                reason: "no answer".into(),
            }
        })
    }

    fn bad_download(
        &self,
        _: &mut kvik_backup::fetch::FetchState,
        _: std::time::Duration,
        reason: String,
    ) -> kvik_backup::repair::Fetched {
        kvik_backup::repair::Fetched::Unreachable { reason }
    }
}

/// Q-13025: the job waits for the copy only while the bucket answers.
#[test]
fn an_unanswered_try_lets_the_job_compact_the_file_again() {
    let (r, w, mut job) = side_job("side-copy-unanswered");
    let holder = merged_holder(&r, &w.store_id);
    let f = FileRef {
        kind: kind::COMPACTED,
        file_id: holder.1,
    };
    let append = |body: kvik_files::record::Body| {
        let ctx = job.ctx.get().unwrap();
        drive_soon(&ctx.slot).append(body, 1).unwrap();
    };
    let entry = r.catalogue(&w.store_id).file(f).unwrap().clone();
    let copy = kvik_files::tier::CopyVerified {
        file: entry.description,
        tier: kvik_files::catalogue::Tier::Deep,
        copy: kvik_files::tier::DeepCopy {
            restatement: 0,
            size: 1,
            sha256: [3; 32],
        },
    };
    append(copy.to_body());
    w.set_copy_source(Arc::new(Never), crate::durable::repair_copy::COPY_WAIT);
    job.copy = w.copy_shared().clone();
    job.latch
        .mark_damaged(holder, "a block failed its checksum".into());
    drive(&r, &mut job, 90);
    assert!(r.catalogue(&w.store_id).file(f).unwrap().is_live());
    let tried = kvik_backup::fake::block_on(w.repair_step());
    assert!(matches!(tried, CopyStep::Waiting { file, .. } if file == f));
    drive(&r, &mut job, 90);
    assert_eq!(lock(&job.report()).repaired, 1);
    assert!(!r.catalogue(&w.store_id).file(f).unwrap().is_live());
    w.shutdown().unwrap();
}

/// Three runs whose merge is due, one file with a finding of `reason` that no repair is offered for: the merges done.
fn merges_with(name: &str, reason: kvik_files::quarantine::Reason) -> u64 {
    let r = three_runs(name);
    let w = r.open(Job::ListOnly);
    let id = w.store_id;
    let (r, w, mut job) = job_on(r, w);
    let c = r.catalogue(&id);
    let e = c.live().find(|e| e.description.kind == kind::COMPACTED);
    let d = e.unwrap().description.clone();
    let q = kvik_files::quarantine::Quarantine {
        file: d.clone(),
        reason,
        copy_tried: kvik_files::quarantine::CopyTried::None,
    };
    let slot = w.manifest.as_ref().and_then(|m| m.slot.clone()).unwrap();
    drive_slot(&slot).append(q.to_body(), 1).unwrap();
    no_repair(&mut job, (d.generation, d.file_id));
    r.clock.advance(Duration::from_secs(36_000));
    drive(&r, &mut job, 120);
    let done = lock(&job.report()).merges;
    let live = r.catalogue(&id).file(d.file_ref()).unwrap().is_live();
    assert_eq!(live, done == 0, "{reason:?}");
    w.shutdown().unwrap();
    done
}

#[test]
fn a_file_whose_bucket_copy_is_judged_lost_still_merges() {
    use kvik_files::quarantine::Reason;
    assert_eq!(merges_with("merge-lost", Reason::LostInBucket), 1);
    assert_eq!(merges_with("merge-other", Reason::DamagedInDeep), 1);
}

#[test]
fn a_file_with_a_finding_about_its_local_copy_is_no_merge_input() {
    use kvik_files::quarantine::Reason;
    assert_eq!(merges_with("merge-hot", Reason::DamagedOnHot), 0);
    assert_eq!(merges_with("merge-cold", Reason::DamagedOnCold), 0);
}
