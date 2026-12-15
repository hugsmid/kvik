//! Release over a segment in which an ordinary start recorded a log-scoped loss (Q-7697, K-3).

use super::executor::{appender, drive, later, present, releaser};
use super::executor_loss::{compact, run_over};
use super::*;
use crate::durable::compact::{Cause, RunError};
use crate::durable::release_executor::Did;
use kvik_files::release::Held;

fn open_segment(r: &Rig) -> PathBuf {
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
fn crashed(name: &str, damage: impl FnOnce(&Rig, &Arc<Writer>, SeriesId)) -> Rig {
    super::super::super::super::LOG_ON_ENV_CLOCK.set(true);
    listing::LISTS.set(false);
    let r = rig(name, true);
    let w = Writer::open(&r.config).unwrap();
    let id = define(&w);
    emit(&w, id, 0, "A");
    emit(&w, id, 1, "B");
    damage(&r, &w, id);
    drop(w);
    r
}

type Lost = Vec<(RecordPosition, RecordPosition)>;

/// Starts again, writes on until two segments are sealed, compacts the lowest when `compact_it` and runs the release.
/// Returns the log-scoped lost ranges, the outcomes and the lowest sealed segment.
fn seal_and_release(r: &Rig, compact_it: bool) -> (Lost, Vec<Did>, FileDescription) {
    let w = Writer::open(&r.config).unwrap();
    let id = define(&w);
    // Two seals: the highest sealed segment is never released (`Held::Order`).
    for k in 0..2 {
        emit(&w, id, 100 + 10 * k, "AFTER");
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
        let mut d = s.drive().unwrap();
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
    (logged, did, descs[0].clone())
}

#[test]
fn a_power_loss_on_a_file_system_that_keeps_its_syncs_records_no_log_scoped_loss_and_releases() {
    for seed in 0..32 {
        let r = crashed(&format!("on17-unsynced-{seed}"), |r, w, id| {
            let c = Reading::new(id, Timestamp(2), Value::Text("C".into()));
            let _ = w.emit(&[c], Intent::Normal, true).unwrap();
            r.fs.power_loss_partial(seed);
        });
        let (logged, did, d) = seal_and_release(&r, true);
        assert!(logged.is_empty(), "seed {seed}: {logged:?}");
        assert_eq!(
            did[1],
            Did::Unlinked((d.generation, d.file_id)),
            "seed {seed}: {did:?}"
        );
    }
}

/// A batch below the mark damaged before a start: the start's log-scoped loss lies inside the segment it resumed in,
/// which then seals with the loss inside it. Its compaction stalls, so the release holds it, and through
/// `Held::Order` every segment above it, before the lost-names check is reached (Q-7697).
#[test]
fn a_loss_below_the_mark_lands_inside_the_segment_sealed_after_it_and_holds_the_release() {
    let r = crashed("on17-damaged", |r, w, _| {
        until("the mark past B", || {
            r.clock.advance(Duration::from_millis(100));
            synced(w) >= (0, 2)
        });
        let p = open_segment(r);
        let b = r.fs.read_durable(&p).unwrap();
        let last = b.iter().rposition(|&x| x != 0).unwrap();
        r.fs.poke(&p, last - 8, &[!b[last - 8]]);
        r.fs.power_loss();
    });
    let (logged, did, d) = seal_and_release(&r, false);
    let (lo, hi) = d.range.unwrap();
    assert_eq!(logged.len(), 1, "{logged:?}");
    assert!(lo <= logged[0].0 && logged[0].1 <= hi, "{logged:?} {d:?}");
    assert_eq!(did, vec![Did::Held(Held::NotCompacted)]);
    assert!(present(&r, &d));
}

/// K-3 premise: on the real path, a segment sealed with a start's log-scoped loss inside it stalls compaction.
#[test]
fn a_segment_whose_only_damage_is_a_recorded_loss_is_compacted_over_its_kept_batches() {
    let r = crashed("on17-premise", |r, w, _| {
        until("the mark past B", || {
            r.clock.advance(Duration::from_millis(100));
            synced(w) >= (0, 2)
        });
        let p = open_segment(r);
        let b = r.fs.read_durable(&p).unwrap();
        let last = b.iter().rposition(|&x| x != 0).unwrap();
        r.fs.poke(&p, last - 8, &[!b[last - 8]]);
        r.fs.power_loss();
    });
    let (_, _, d) = seal_and_release(&r, false);
    let outputs = run_over(&r, &d, 0).unwrap();
    let left: Vec<_> = outputs[0]
        .left_out
        .iter()
        .map(|l| (l.generation, l.file_id))
        .collect();
    assert_eq!(left, [(d.generation, d.file_id)]);
    assert!(outputs[0].left_out[0].positions > 0);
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
    let r = crashed("on17-case-b", |r, w, _| {
        until("the mark past B", || {
            r.clock.advance(Duration::from_millis(100));
            synced(w) >= (0, 2)
        });
        r.fs.power_loss();
    });
    let (_, _, d) = seal_and_release(&r, false);
    let p = r.dir.join(LOG_DIR).join(
        SegmentName {
            generation: d.generation,
            file_id: d.file_id,
            sealed: true,
        }
        .to_string(),
    );
    let b = r.fs.read_durable(&p).unwrap();
    r.fs.poke(&p, 200, &[!b[200]]);
    match run_over(&r, &d, 0) {
        Err(RunError::Stalled(s)) => assert_eq!(s.cause, Cause::Unreadable("not sealed whole")),
        other => panic!("{other:?}"),
    }
}
