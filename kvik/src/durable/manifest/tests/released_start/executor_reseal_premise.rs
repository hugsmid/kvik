//! Premise P-1 of the re-seal (self-repair design, Amendment 2, A2.7): the job compacts a segment a start sealed
//! over a recorded loss at its head, between two batches and at its tail, and its publish record names the
//! positions the seal's span leaves out.

use super::executor::appender;
use super::executor_loss::run_over;
use super::executor_recovery_loss::{crashed, open_segment, seal_and_release_from};
use super::*;
use crate::durable::compact::{Cause, RunError};
use kvik_log::batch::SegmentIdentity;
use kvik_log::scan::{ScanLimit, scan};
use sha2::Digest;

#[derive(Clone, Copy, Debug)]
enum At {
    Head,
    Middle,
    /// The last batch, with nothing written after the start but its recovery entry (`spec.md` §3 Recovery rule 3).
    BeforeEntry,
    /// The last batch, with nothing after it: only a start on the same boot, which writes no entry (rule 1), leaves
    /// this, so the file system is remounted and the machine not booted again.
    Tail,
}

impl At {
    /// Whether a fact follows the start in the segment.
    fn written_after(self) -> bool {
        matches!(self, At::Head | At::Middle)
    }
}

/// A store whose writer wrote `A` and `B` durably, then lost one batch of the segment in use at a power loss: the
/// first (`Head`) or the last, zero-filled (`zero`) or with a byte of its commit block flipped.
/// Returns the lost batch's positions.
fn lost_batch(name: &str, at: At, zero: bool) -> (Rig, (u64, u64)) {
    let mut lost = (0, 0);
    let r = crashed(
        name,
        |r, w, _| {
            until("the mark past B", || {
                r.clock.advance(Duration::from_millis(100));
                synced(w) >= (0, 3)
            });
            let p = open_segment(r);
            let n = SegmentName::parse(&p.file_name().unwrap().to_string_lossy()).unwrap();
            let id = SegmentIdentity {
                store_id: w.store_id,
                file_id: n.file_id,
                generation: n.generation,
            };
            let b = r.fs.read_durable(&p).unwrap();
            let report = scan(&b, &id, ScanLimit::End).unwrap();
            assert!(report.batches.len() >= 2, "{:?}", report.batches.len());
            let victim = match at {
                At::Head => &report.batches[0],
                At::Middle | At::BeforeEntry | At::Tail => report.batches.last().unwrap(),
            };
            lost = (victim.commit.first_sequence, victim.commit.last_sequence);
            if zero {
                let n = (victim.end() - victim.offset) as usize;
                r.fs.poke(&p, victim.offset as usize, &vec![0; n]);
            } else {
                let at = victim.commit_offset() as usize + 16;
                r.fs.poke(&p, at, &[!b[at]]);
            }
        },
        |r| match at {
            At::Tail => r.fs.power_loss(),
            _ => r.power_loss(),
        },
    );
    (r, lost)
}

fn compacts_over_the_recorded_loss(at: At) {
    for zero in [false, true] {
        compacts_over(at, zero);
    }
}

fn compacts_over(at: At, zero: bool) {
    let (r, (a, z)) = lost_batch(&format!("reseal-p1-{at:?}-{zero}"), at, zero);
    let (logged, _, d, _) = seal_and_release_from(&r, false, at.written_after());
    assert!(
        logged.iter().any(|(f, l)| f.1 <= a && z <= l.1),
        "{at:?} {zero}: the lost batch {a}..={z} is recorded: {logged:?}"
    );
    let store_id = kvik_log::store::read_descriptor(&r.fs, &r.dir)
        .unwrap()
        .store_id;
    let (_, t) = candidates(&*r.config.env.fs, &r.dir, &store_id)
        .unwrap()
        .into_iter()
        .find(|c| c.file_id == d.file_id)
        .and_then(|c| c.seal)
        .unwrap();
    match at {
        At::Head => assert!(z < t.first_sequence, "{at:?} {zero}: {t:?}"),
        At::Middle => assert!(
            t.first_sequence < a && z < t.last_sequence,
            "{at:?} {zero}: {t:?}"
        ),
        At::BeforeEntry => assert!(
            t.first_sequence < a && t.last_sequence == z + 1,
            "{at:?} {zero}: {t:?}"
        ),
        At::Tail => assert!(t.last_sequence < a, "{at:?} {zero}: {t:?}"),
    }
    let outputs = run_over(&r, &d, 0).unwrap_or_else(|e| panic!("{at:?} {zero}: {e:?}"));
    let span = t.last_sequence - t.first_sequence + 1;
    for o in &outputs {
        let left: u64 = o
            .left_out
            .iter()
            .filter(|l| (l.generation, l.file_id) == (d.generation, d.file_id))
            .map(|l| l.positions)
            .sum();
        assert_eq!(left, span - t.entry_count, "{at:?} {zero}: I-1");
    }
    let Body::Publish(p) = crate::durable::compact::record(&outputs) else {
        unreachable!()
    };
    let named: u64 = p
        .left_out
        .iter()
        .filter(|l| (l.generation, l.file_id) == (d.generation, d.file_id))
        .map(|l| l.positions)
        .sum();
    assert_eq!(
        named,
        span - t.entry_count,
        "{at:?} {zero}: the publish record"
    );
}

#[test]
fn the_job_compacts_a_segment_a_start_sealed_over_a_recorded_loss_at_its_head() {
    compacts_over_the_recorded_loss(At::Head);
}

#[test]
fn the_job_compacts_a_segment_a_start_sealed_over_a_recorded_loss_between_two_batches() {
    compacts_over_the_recorded_loss(At::Middle);
}

#[test]
fn the_job_compacts_a_segment_a_start_sealed_over_a_recorded_loss_at_its_tail() {
    compacts_over_the_recorded_loss(At::Tail);
}

#[test]
fn the_job_compacts_a_segment_a_start_sealed_over_a_recorded_loss_below_its_recovery_entry_alone() {
    compacts_over_the_recorded_loss(At::BeforeEntry);
}

/// The job compacts a start-sealed segment re-sealed by the plan to the same outputs, with the same positions left out.
fn takes_the_rebuilt_file(at: At, zero: bool) -> bool {
    let (r, _) = lost_batch(&format!("reseal-job-{at:?}-{zero}"), at, zero);
    let (_, _, d, _) = seal_and_release_from(&r, false, at.written_after());
    let before = run_over(&r, &d, 0).unwrap();
    for o in &before {
        r.fs.remove_file(&o.path).unwrap();
    }
    let p = r.dir.join(LOG_DIR).join(
        SegmentName {
            generation: d.generation,
            file_id: d.file_id,
            sealed: true,
        }
        .to_string(),
    );
    let old = r.fs.read_durable(&p).unwrap();
    let id = SegmentIdentity {
        store_id: kvik_log::store::read_descriptor(&r.fs, &r.dir)
            .unwrap()
            .store_id,
        file_id: d.file_id,
        generation: d.generation,
    };
    let plan = kvik_log::reseal::plan(&old, &id, &std::collections::HashMap::new()).unwrap();
    let rebuilt = plan.bytes(&old);
    r.fs.remove_file(&p).unwrap();
    let f = r.fs.open(&p, OpenMode::CreateNew).unwrap();
    f.write_at(&rebuilt, 0).unwrap();
    f.sync_all().unwrap();
    // C6: rebuilt bytes under the name, their record not yet appended; J-2 keeps the job off them (IG-9). A file
    // that is its own plan already has nothing to restate (A2.4 R2 case (a)).
    let restated = if rebuilt == old {
        d.clone()
    } else {
        match run_over(&r, &d, 0) {
            Err(RunError::Stalled(s)) => assert_eq!(
                s.cause,
                Cause::Unreadable("not the file the catalogue describes"),
                "{at:?} {zero}"
            ),
            other => panic!("{at:?} {zero}: {other:?}"),
        }
        let t = scan(&rebuilt, &id, ScanLimit::End)
            .unwrap()
            .seal
            .unwrap()
            .trailer;
        let mut n = d.clone();
        n.hash = sha2::Sha256::digest(&rebuilt).into();
        n.range = Some((
            (d.generation, t.first_sequence),
            (d.generation, t.last_sequence),
        ));
        appender(&r).restate(n.clone(), None, 20).unwrap();
        n
    };
    let after = run_over(&r, &restated, 0).unwrap_or_else(|e| panic!("{at:?} {zero}: {e:?}"));
    let digest = |v: &[crate::durable::compact::Output]| -> Vec<_> {
        v.iter().map(|o| (o.sha256, o.left_out.clone())).collect()
    };
    assert_eq!(digest(&after), digest(&before), "{at:?} {zero}");
    rebuilt != old
}

#[test]
fn the_job_compacts_a_re_sealed_segment_as_it_compacts_the_start_sealed_one() {
    let mut restated = 0;
    for at in [At::Head, At::Middle, At::Tail] {
        for zero in [false, true] {
            restated += usize::from(takes_the_rebuilt_file(at, zero));
        }
    }
    assert!(restated >= 3, "{restated} shapes changed bytes");
    for zero in [false, true] {
        // The plan zeroes what no batch holds, so a zeroed batch is its own plan.
        assert_eq!(takes_the_rebuilt_file(At::BeforeEntry, zero), !zero);
    }
}
