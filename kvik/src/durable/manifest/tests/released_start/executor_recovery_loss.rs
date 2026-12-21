//! Release over a segment in which an ordinary start recorded a log-scoped loss (Q-7697, K-3).

use super::executor::{appender, drive, later, present, releaser};
use super::executor_loss::{compact, run_over};
use super::*;
use crate::durable::compact::{Cause, RunError};
use crate::durable::release_executor::Did;
use kvik_files::release::Held;
use std::sync::atomic::AtomicBool;

pub(super) fn open_segment(r: &Rig) -> PathBuf {
    let dir = r.dir.join(LOG_DIR);
    let e =
        r.fs.read_dir(&dir)
            .unwrap()
            .into_iter()
            .find(|e| SegmentName::parse(&e.name).is_some_and(|n| !n.sealed))
            .expect("an open segment");
    dir.join(e.name)
}

/// A store whose writer wrote `A` and `B` durably and then stopped at a power loss.
pub(super) fn crashed(
    name: &str,
    before: impl FnOnce(&Rig, &Arc<Writer>, SeriesId),
    power: impl FnOnce(&Rig),
) -> Rig {
    super::super::super::super::LOG_ON_ENV_CLOCK.set(true);
    listing::LISTS.set(false);
    let r = rig(name, true);
    let w = Writer::open(&r.config).unwrap();
    let id = define(&w);
    emit(&w, id, 0, "A");
    emit(&w, id, 1, "B");
    before(&r, &w, id);
    // `MemFs` handles outlive a power loss: a writer still running would sync a mark over what the loss took.
    r.fs.crash_after(0);
    drop(w);
    power(&r);
    r
}

pub(super) type Lost = Vec<(RecordPosition, RecordPosition)>;

/// Starts again, writes on until two segments are sealed, compacts the lowest when `compact_it` and runs the release.
/// Returns the log-scoped lost ranges, the outcomes and the lowest sealed segment.
fn seal_and_release(r: &Rig, compact_it: bool) -> (Lost, Vec<Did>, FileDescription) {
    let (lost, did, d, _) = seal_and_release_as(r, compact_it);
    (lost, did, d)
}

/// [`seal_and_release`], with the series written.
pub(super) fn seal_and_release_as(
    r: &Rig,
    compact_it: bool,
) -> (Lost, Vec<Did>, FileDescription, SeriesId) {
    seal_and_release_from(r, compact_it, true)
}

/// [`seal_and_release_as`]; without `write_first`, the segment in use at the start is sealed with nothing written to
/// it after the start.
pub(super) fn seal_and_release_from(
    r: &Rig,
    compact_it: bool,
    write_first: bool,
) -> (Lost, Vec<Did>, FileDescription, SeriesId) {
    let w = Writer::open(&r.config).unwrap();
    let id = define(&w);
    // Two seals: the highest sealed segment is never released (`Held::Order`).
    for k in 0..2 {
        if write_first || k > 0 {
            emit(&w, id, 100 + 10 * k, "AFTER");
        }
        r.clock.advance(SEAL + Duration::from_secs(1));
        emit(&w, id, 101 + 10 * k, "NEXT");
        until("a segment sealed", || {
            r.clock.advance(Duration::from_millis(100));
            w.log().as_ref().unwrap().stats().sealed_segments > k as u64
        });
    }
    let names = sealed_names(r);
    let descs: Vec<FileDescription> = names.iter().map(|n| describe(r, w.store_id, n)).collect();
    let top = descs.last().unwrap().range.unwrap().1;
    until("the mark past the sealed segments", || {
        r.clock.advance(Duration::from_millis(100));
        synced(&w) >= top
    });
    {
        let s = slot(&w);
        let mut d = s.wait().unwrap();
        d.append(Body::Sealed(descs.clone()), 10).unwrap();
    }
    w.shutdown().unwrap();
    drop(w);
    let mut a = appender(r);
    if compact_it {
        compact(r, &mut a, &descs[0], 0);
    }
    let logged = a
        .catalogue()
        .losses()
        .filter_map(|l| l.log.as_ref().map(|x| (x.first, x.last)))
        .collect();
    let did = drive(&mut releaser(), &mut a, r, &later(r));
    (logged, did, descs[0].clone(), id)
}

#[test]
fn a_power_loss_on_a_file_system_that_keeps_its_syncs_records_no_log_scoped_loss_and_releases() {
    for seed in 0..32 {
        let r = crashed(
            &format!("on17-unsynced-{seed}"),
            |_, w, id| {
                let c = Reading::new(id, Timestamp(2), Value::Text("C".into()));
                let _ = w.emit(&[c], Intent::Normal, true).unwrap();
            },
            |r| r.fs.power_loss_partial(seed),
        );
        let (logged, did, d) = seal_and_release(&r, true);
        assert!(logged.is_empty(), "seed {seed}: {logged:?}");
        assert_eq!(
            did[1],
            Did::Unlinked((d.generation, d.file_id)),
            "seed {seed}: {did:?}"
        );
    }
}

/// The writer waits in the sync of `C` when the power goes: that sync never succeeds, so no mark names `C`.
#[test]
fn a_power_loss_during_a_sync_records_no_log_scoped_loss() {
    let mut wrong = Vec::new();
    for seed in 0..32 {
        let (out, lost) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let r = crashed(
            &format!("on17-in-sync-{seed}"),
            |r, w, id| {
                let (p, fs) = (open_segment(r), r.fs.clone());
                let (seen, gone) = (out.clone(), lost.clone());
                r.fs.set_sync_hook(Some(Arc::new(move |at: &Path| {
                    if at == p && !seen.swap(true, Ordering::SeqCst) {
                        until("the power gone", || {
                            fs.crashed() || gone.load(Ordering::SeqCst)
                        });
                    }
                })));
                let c = Reading::new(id, Timestamp(2), Value::Text("C".into()));
                let _ = w.emit(&[c], Intent::Normal, true).unwrap();
                until("the sync of C", || out.load(Ordering::SeqCst));
            },
            |r| {
                r.fs.power_loss_partial(seed);
                lost.store(true, Ordering::SeqCst);
            },
        );
        r.fs.set_sync_hook(None);
        let (logged, _, _) = seal_and_release(&r, true);
        if !logged.is_empty() {
            wrong.push((seed, logged));
        }
    }
    assert!(wrong.is_empty(), "{wrong:?}");
}

/// The ON-17 crash: a loss below the mark lands inside the segment sealed after it.
pub(super) fn on17(name: &str) -> Rig {
    crashed(
        name,
        |r, w, _| {
            until("the mark past B", || {
                r.clock.advance(Duration::from_millis(100));
                synced(w) >= (0, 3)
            });
            let p = open_segment(r);
            let b = r.fs.read_durable(&p).unwrap();
            let last = b.iter().rposition(|&x| x != 0).unwrap();
            r.fs.poke(&p, last - 8, &[!b[last - 8]]);
        },
        |r| r.fs.power_loss(),
    )
}

/// Acknowledges the store's log-scoped loss whole.
pub(super) fn acknowledge(a: &mut kvik_files::appender::Appender) {
    let identity = identity_of(a);
    let (first, last) = a
        .catalogue()
        .losses()
        .find_map(|l| l.log.as_ref().map(|x| (x.first, x.last)))
        .unwrap();
    let ack = kvik_files::record::Acknowledgement {
        losses: vec![kvik_files::record::AckedLoss {
            identity,
            first,
            last,
        }],
        ..Default::default()
    };
    a.append(Body::Acknowledgement(ack), 14).unwrap();
}

fn identity_of(a: &kvik_files::appender::Appender) -> kvik_log::manifest::RecordPosition {
    let ids: Vec<_> = a
        .catalogue()
        .losses()
        .filter(|l| l.log.is_some())
        .map(|l| l.identity())
        .collect();
    assert_eq!(ids.len(), 1, "{ids:?}");
    ids[0]
}

#[test]
fn a_loss_inside_a_segment_sealed_after_it_holds_as_loss_open_until_acknowledged() {
    let r = on17("on17-loss-open");
    let (logged, did, d) = seal_and_release(&r, true);
    let (lo, hi) = d.range.unwrap();
    assert_eq!(logged.len(), 1, "{logged:?}");
    assert!(lo <= logged[0].0 && logged[0].1 <= hi, "{logged:?} {d:?}");
    let mut a = appender(&r);
    let id = identity_of(&a);
    assert_eq!(did, vec![Did::Held(Held::LossOpen(id))]);
    assert!(
        a.catalogue()
            .left_out_of(d.generation, d.file_id)
            .is_some_and(|n| n > 0)
    );
    let mut rel = releaser();
    drive(&mut rel, &mut a, &r, &later(&r));
    assert_eq!(
        rel.stats().awaiting_why,
        Some(format!("{:?}", Held::LossOpen(id)))
    );
    drop(a);
    let w = Writer::open(&r.config).unwrap();
    let health = w.health();
    w.shutdown().unwrap();
    assert!(
        matches!(&health, crate::health::Health::Degraded { reasons }
            if reasons.iter().any(|x| matches!(x, crate::health::Reason::DataLost(l)
                if l.identity == crate::types::Position { generation: id.0, sequence: id.1 }))),
        "{health:?}"
    );
    assert!(present(&r, &d));
}

#[test]
fn after_the_acknowledgement_and_the_hold_the_segment_is_released() {
    let r = on17("on17-acked");
    let (_, _, d) = seal_and_release(&r, true);
    let mut a = appender(&r);
    acknowledge(&mut a);
    let did = drive(&mut releaser(), &mut a, &r, &later(&r));
    assert!(!present(&r, &d), "{did:?}");
}

/// K-3 premise, now taken: the segment is compacted over its kept batches.
#[test]
fn a_segment_whose_only_damage_is_a_recorded_loss_is_compacted_over_its_kept_batches() {
    let r = crashed(
        "on17-premise",
        |r, w, _| {
            until("the mark past B", || {
                r.clock.advance(Duration::from_millis(100));
                synced(w) >= (0, 3)
            });
            let p = open_segment(r);
            let b = r.fs.read_durable(&p).unwrap();
            let last = b.iter().rposition(|&x| x != 0).unwrap();
            r.fs.poke(&p, last - 8, &[!b[last - 8]]);
        },
        |r| r.fs.power_loss(),
    );
    let (_, _, d) = seal_and_release(&r, false);
    let outputs = run_over(&r, &d, 0).unwrap();
    let left: Vec<_> = outputs[0]
        .left_out
        .iter()
        .map(|l| (l.generation, l.file_id))
        .collect();
    assert_eq!(left, [(d.generation, d.file_id)]);
    let store_id = kvik_log::store::read_descriptor(&r.fs, &r.dir)
        .unwrap()
        .store_id;
    let (_, t) = candidates(&*r.config.env.fs, &r.dir, &store_id)
        .unwrap()
        .into_iter()
        .find(|c| c.file_id == d.file_id)
        .and_then(|c| c.seal)
        .unwrap();
    let span = t.last_sequence - t.first_sequence + 1;
    assert!(t.entry_count < span, "the seal counts fewer than its span");
    assert_eq!(
        outputs[0].left_out[0].positions,
        span - t.entry_count,
        "I-1: what the seal does not count is what is left out"
    );
    let Body::Publish(p) = crate::durable::compact::record(&outputs) else {
        unreachable!()
    };
    assert_eq!(
        p.left_out, outputs[0].left_out,
        "the publish record names the positions left out"
    );
}

#[test]
fn a_segment_damaged_after_its_seal_still_stalls() {
    let r = on17("on17-case-b");
    let (_, _, d) = seal_and_release(&r, false);
    let p = r.dir.join(LOG_DIR).join(
        SegmentName {
            generation: d.generation,
            file_id: d.file_id,
            sealed: true,
        }
        .to_string(),
    );
    // Inside the recorded loss's bytes, so the scan admits the region: J-2 keeps it out, as the file checksum would
    // after it (case B; Q-10938).
    let at = appender(&r)
        .catalogue()
        .losses()
        .flat_map(|l| l.log_spans.clone())
        .find(|s| s.0 == d.file_id)
        .map(|(_, offset, length)| (offset + length / 2) as usize)
        .expect("a recorded loss names the segment");
    let b = r.fs.read_durable(&p).unwrap();
    r.fs.poke(&p, at, &[!b[at]]);
    match run_over(&r, &d, 0) {
        Err(RunError::Stalled(s)) => assert_eq!(
            s.cause,
            Cause::Unreadable("not the file the catalogue describes")
        ),
        other => panic!("{other:?}"),
    }
}

/// Q-9910: an acknowledgement does not free a gap segment damaged after its seal.
#[test]
fn a_segment_damaged_after_its_seal_stays_held_not_compacted_through_the_acknowledgement() {
    let r = on17("on17-case-b-release");
    let (logged, _, d) = seal_and_release(&r, false);
    assert_eq!(logged.len(), 1, "{logged:?}");
    let p = r.dir.join(LOG_DIR).join(
        SegmentName {
            generation: d.generation,
            file_id: d.file_id,
            sealed: true,
        }
        .to_string(),
    );
    let at = appender(&r)
        .catalogue()
        .losses()
        .flat_map(|l| l.log_spans.clone())
        .find(|s| s.0 == d.file_id)
        .map(|(_, offset, length)| (offset + length / 2) as usize)
        .expect("a recorded loss names the segment");
    let b = r.fs.read_durable(&p).unwrap();
    r.fs.poke(&p, at, &[!b[at]]);
    assert!(run_over(&r, &d, 0).is_err());
    let mut a = appender(&r);
    for acknowledged in [false, true] {
        if acknowledged {
            acknowledge(&mut a);
            assert!(run_over(&r, &d, 1).is_err());
        }
        let mut rel = releaser();
        let did = drive(&mut rel, &mut a, &r, &later(&r));
        assert_eq!(did, vec![Did::Held(Held::NotCompacted)], "{acknowledged}");
        assert_eq!(rel.stats().awaiting_why.as_deref(), Some("NotCompacted"));
        assert!(present(&r, &d));
    }
}

/// Q-9780: `Recompaction` takes a gap segment by the job's rule, given the catalogue's losses; the start's rebuild
/// builds `NoContext` instead (Q-8295), so this pins the verifier alone.
#[test]
fn recompaction_judges_a_gap_holder_against_its_segment_and_the_recorded_loss() {
    use crate::durable::compact::{Recompaction, description, final_path, layout};
    use kvik_files::rebuild::{LocalFile, Place, Verdict, Verifier};
    let r = on17("on17-verify");
    let (_, _, d) = seal_and_release(&r, false);
    let outputs = run_over(&r, &d, 0).unwrap();
    for o in &outputs {
        r.fs.rename(&o.path, &final_path(&r.dir, o.id.generation, o.id.file_id))
            .unwrap();
    }
    let files: Vec<LocalFile> = outputs
        .iter()
        .map(|o| LocalFile {
            description: description(o),
            place: Place::Hot,
            verified: true,
            layout: Some(layout(&o.layout)),
        })
        .collect();
    let found: Vec<&LocalFile> = files.iter().collect();
    let store_id = kvik_log::store::read_descriptor(&r.fs, &r.dir)
        .unwrap()
        .store_id;
    let losses = appender(&r).catalogue().clone();
    let none = kvik_files::catalogue::Catalogue::new();
    let sa = SetAside::new(vec![]);
    let weeks = BTreeSet::new();
    let judge = |losses| {
        Recompaction {
            fs: &*r.config.env.fs,
            dir: &r.dir,
            store_id,
            set_aside: &sa,
            weeks_merged: &weeks,
            registry: &|_| None,
            losses,
        }
        .verify(&found, &[])
    };
    assert_eq!(judge(&losses), Verdict::Holds);
    assert_eq!(
        judge(&none),
        Verdict::CannotSay,
        "without the loss it stalls"
    );
}

#[test]
fn a_quarantined_gap_holder_is_repaired_over_its_gap_segment() {
    use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
    let r = on17("on17-repair-gap-holder");
    let (logged, _, seg, _) = seal_and_release_as(&r, true);
    assert_eq!(logged.len(), 1, "{logged:?}");
    let (old, before) = {
        let mut a = appender(&r);
        let before: BTreeSet<u64> = a
            .catalogue()
            .live()
            .map(|e| e.description.file_id)
            .collect();
        let old = a
            .catalogue()
            .live()
            .find(|e| {
                e.description.kind == kind::COMPACTED
                    && e.description.inputs.contains(&seg.file_ref())
            })
            .expect("the gap holder")
            .description
            .clone();
        let q = Quarantine {
            file: old.clone(),
            reason: Reason::DamagedOnHot,
            copy_tried: CopyTried::None,
        };
        a.append(q.to_body(), 13).unwrap();
        (old, before)
    };
    listing::LISTS.set(true);
    let mut config = r.config.clone();
    config.compaction.enabled = true;
    let w = Writer::open(&config).unwrap();
    until("the gap holder retired", || {
        r.clock.advance(Duration::from_secs(60));
        !super::lost_file::live_compacted(&w)
            .iter()
            .any(|d| d.file_id == old.file_id)
    });
    w.shutdown().unwrap();
    drop(w);
    let a = appender(&r);
    // The job may already have merged the replacement onward; the catalogue keeps it as retired.
    let new = a
        .catalogue()
        .files()
        .find(|e| e.description.inputs == old.inputs && !before.contains(&e.description.file_id))
        .expect("a replacement over the gap segment")
        .description
        .clone();
    assert_eq!(new.range, old.range);
    assert_eq!(new.class, old.class);
}

/// C-1 through the job: `next_run` hands each candidate its recorded losses, so the job takes the ON-17 gap segment
/// and publishes a holder with its `0x8001` entry instead of stalling on it.
#[test]
fn the_compaction_job_publishes_a_gap_holder_over_the_on17_segment() {
    let r = on17("on17-job-gap-holder");
    let (logged, _, d) = seal_and_release(&r, false);
    assert_eq!(logged.len(), 1, "{logged:?}");
    listing::LISTS.set(true);
    let mut config = r.config.clone();
    config.compaction.enabled = true;
    let w = Writer::open(&config).unwrap();
    let seg = FileRef {
        kind: kvik_files::desc::kind::LOG_SEGMENT,
        file_id: d.file_id,
    };
    until("a holder over the gap segment", || {
        r.clock.advance(Duration::from_secs(60));
        super::lost_file::live_compacted(&w)
            .iter()
            .any(|h| h.inputs.contains(&seg))
    });
    w.shutdown().unwrap();
    drop(w);
    let a = appender(&r);
    assert!(
        a.catalogue().left_out_of(d.generation, d.file_id).is_some(),
        "the holder carries the gap entry"
    );
}

/// `spec.md` §7: a single corrupt `0x22` naming a still-local gap segment is rebuilt from the local file, though
/// a valid publish's `0x8001` entry names that segment.
#[test]
fn a_corrupt_sealed_record_of_a_local_gap_segment_is_rebuilt() {
    let r = on17("on17-corrupt-gap-seal");
    let (_, did, d) = seal_and_release(&r, true);
    assert!(present(&r, &d), "{did:?}");
    let store_id = kvik_log::store::read_descriptor(&r.fs, &r.dir)
        .unwrap()
        .store_id;
    assert!(
        appender(&r)
            .catalogue()
            .left_out_of(d.generation, d.file_id)
            .is_some()
    );
    let bytes = manifest_bytes(&r.fs, &r.dir);
    let image = read_image(&bytes, &store_id).unwrap();
    let naming: Vec<_> = image
        .records
        .iter()
        .filter(|p| matches!(&p.record.body, Body::Sealed(s) if s.iter().any(|x| x.file_ref() == d.file_ref())))
        .collect();
    assert_eq!(naming.len(), 1);
    r.fs.poke(
        &r.dir.join(MANIFEST),
        naming[0].offset as usize + 20,
        b"\xff\xff",
    );
    assert!(
        read_image(&manifest_bytes(&r.fs, &r.dir), &store_id).is_ok_and(|i| !i.corrupt.is_empty())
    );
    let w = Writer::open(&r.config).unwrap();
    w.shutdown().unwrap();
    drop(w);
    let a = appender(&r);
    let e = a
        .catalogue()
        .file(d.file_ref())
        .expect("the segment restated");
    assert_eq!(e.description.range, d.range);
}
