//! The repair statistics in the maintenance statistics (Q-7639, Q-7711; K-1a, K-1b).

use kvik_files::quarantine::{CopyTried, Quarantine, Reason as QReason};
use kvik_files::record::{Body, Record};

use super::*;
use crate::durable::compact::job::repair;

fn records(r: &Rig, id: &[u8; 16]) -> Vec<Record> {
    let bytes = r.fs.read(&r.dir.join(MANIFEST)).unwrap();
    read_image(&bytes, id)
        .unwrap()
        .records
        .into_iter()
        .map(|p| p.record)
        .collect()
}

/// The catalogue of `records` with `holder` quarantined by one more record.
fn quarantined(records: Vec<Record>, holder: FileRef) -> Catalogue {
    quarantined_for(records, holder, QReason::DamagedOnHot)
}

fn quarantined_for(mut records: Vec<Record>, holder: FileRef, reason: QReason) -> Catalogue {
    let c = Catalogue::replay(records.iter()).unwrap();
    let last = records.last().unwrap().clone();
    let q = Quarantine {
        file: c.file(holder).unwrap().description.clone(),
        reason,
        copy_tried: CopyTried::None,
    };
    records.push(Record {
        epoch: last.epoch + 1,
        body: q.to_body(),
        ..last
    });
    Catalogue::replay(records.iter()).unwrap()
}

#[test]
fn a_quarantined_file_with_no_formable_repair_is_counted_unavailable() {
    let (r, w, _job) = side_job("repair-unavailable");
    let id = w.store_id;
    let (g, file_id) = merged_holder(&r, &id);
    let holder = FileRef {
        kind: kind::COMPACTED,
        file_id,
    };
    let recs = records(&r, &id);
    let formable = quarantined(recs.clone(), holder);
    assert!(formable.quarantined().contains_key(&holder));
    assert_eq!(
        repair::unavailable(&formable),
        0,
        "a layout and every input: formable"
    );
    let no_layout: Vec<Record> = recs
        .into_iter()
        .map(|mut x| {
            if let Body::Publish(p) = &mut x.body
                && p.published.iter().any(|d| d.file_ref() == holder)
            {
                p.layouts.clear();
            }
            x
        })
        .collect();
    let lost = quarantined_for(no_layout.clone(), holder, QReason::LostInBucket);
    assert_eq!(
        repair::unavailable(&lost),
        0,
        "Q-10751: no repair is due for a bucket loss"
    );
    let c = quarantined(no_layout, holder);
    assert!(c.layout(holder).is_none());
    assert_eq!(repair::unavailable(&c), 1, "Q-7711: counted unavailable");
    assert_eq!(c.file(holder).unwrap().description.generation, g);
    w.shutdown().unwrap();
}

#[test]
fn a_failed_repair_is_counted_and_its_error_reported() {
    let (r, w, mut job) = side_job("repair-stats-failed");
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
    let g = c.file(input).unwrap().description.generation;
    r.fs.remove_file(&crate::durable::compact::final_path(
        &r.dir,
        g,
        input.file_id,
    ))
    .unwrap();
    job.latch
        .mark_damaged(holder, "a block failed its checksum".into());
    drive(&r, &mut job, 90);
    let rep = lock(&job.report()).clone();
    assert_eq!(rep.repairs_unavailable, 0, "formable, tried and failed");
    *lock(w.job.as_ref().unwrap()) = rep;
    let m = w.stats().maintenance;
    assert_eq!(m.repairs_failed, 1);
    assert!(
        m.repair_error.is_some_and(|e| !e.is_empty()),
        "the error reported"
    );
    w.shutdown().unwrap();
}

#[test]
fn the_unavailable_count_reaches_the_maintenance_statistics() {
    let (_r, w, _job) = side_job("repair-stats-unavailable");
    lock(w.job.as_ref().unwrap()).repairs_unavailable = 2;
    assert_eq!(w.stats().maintenance.repairs_unavailable, 2);
    w.shutdown().unwrap();
}

#[test]
fn a_real_job_reports_a_quarantined_file_without_a_layout_through_the_statistics() {
    use kvik_log::fs::OpenMode;
    let r = three_runs("repair-unavailable-store");
    let w = open_on_clock(&r).unwrap();
    let job = w.job.clone().unwrap();
    r.until("merged", || {
        tick(&r);
        lock(&job).merges >= 1
    });
    let id = w.store_id;
    w.shutdown().unwrap();
    drop(w);
    let (_, file_id) = merged_holder(&r, &id);
    let holder = FileRef {
        kind: kind::COMPACTED,
        file_id,
    };
    let names = |b: &Body| matches!(b, Body::Publish(x) if x.published.iter().any(|d| d.file_ref() == holder));
    let path = r.dir.join(MANIFEST);
    let bytes = r.fs.read(&path).unwrap();
    let image = read_image(&bytes, &id).unwrap();
    let at = image
        .records
        .iter()
        .position(|p| names(&p.record.body))
        .unwrap();
    let mut out = bytes[..image.records[at].offset as usize].to_vec();
    let mut last = None;
    for p in &image.records[at..] {
        let mut rec = p.record.clone();
        if names(&rec.body)
            && let Body::Publish(x) = &mut rec.body
        {
            x.layouts.clear();
        }
        out.extend(rec.encode().unwrap());
        last = Some(rec);
    }
    let last = last.unwrap();
    let q = Quarantine {
        file: r.catalogue(&id).file(holder).unwrap().description.clone(),
        reason: QReason::DamagedOnHot,
        copy_tried: CopyTried::None,
    };
    out.extend(
        Record {
            epoch: last.epoch + 1,
            body: q.to_body(),
            ..last
        }
        .encode()
        .unwrap(),
    );
    let f = r.fs.open(&path, OpenMode::ReadWrite).unwrap();
    f.set_len(0).unwrap();
    f.write_at(&out, 0).unwrap();
    f.sync_all().unwrap();
    drop(f);
    let c = r.catalogue(&id);
    assert!(c.quarantined().contains_key(&holder) && c.layout(holder).is_none());
    let w = open_on_clock(&r).unwrap();
    r.until("counted unavailable", || {
        tick(&r);
        w.stats().maintenance.repairs_unavailable == 1
    });
    let _ = w.shutdown();
}
