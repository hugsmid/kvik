//! Release over a segment in which an ordinary start recorded a log-scoped loss (Q-7697, K-3).

use super::executor::{appender, drive, later, present, releaser};
use super::executor_loss::try_compact;
use super::*;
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

/// What [`seal_and_release`] saw.
struct Released {
    logged: Lost,
    did: Vec<Did>,
    lowest: FileDescription,
    /// The compaction run's error over the lowest segment, if it stalled.
    stalled: Option<String>,
    awaiting_why: Option<String>,
}

/// Starts again, writes on until two segments are sealed, runs the real compaction over the lowest and the release.
fn seal_and_release(r: &Rig) -> Released {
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
    let stalled = try_compact(r, &mut a, &descs[0], 0).err();
    let logged = a
        .catalogue()
        .losses()
        .filter_map(|l| l.log.as_ref().map(|x| (x.first, x.last)))
        .collect();
    let mut rel = releaser();
    let did = drive(&mut rel, &mut a, r, &later(r));
    Released {
        logged,
        did,
        lowest: descs[0].clone(),
        stalled,
        awaiting_why: rel.stats().awaiting_why.clone(),
    }
}

#[test]
fn a_power_loss_on_a_file_system_that_keeps_its_syncs_records_no_log_scoped_loss_and_releases() {
    for seed in 0..32 {
        let r = crashed(&format!("on17-unsynced-{seed}"), |r, w, id| {
            let c = Reading::new(id, Timestamp(2), Value::Text("C".into()));
            let _ = w.emit(&[c], Intent::Normal, true).unwrap();
            r.fs.power_loss_partial(seed);
        });
        let x = seal_and_release(&r);
        assert!(x.logged.is_empty(), "seed {seed}: {:?}", x.logged);
        assert_eq!(x.stalled, None, "seed {seed}");
        let d = &x.lowest;
        assert_eq!(
            x.did[1],
            Did::Unlinked((d.generation, d.file_id)),
            "seed {seed}: {:?}",
            x.did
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
    let x = seal_and_release(&r);
    let d = &x.lowest;
    let (lo, hi) = d.range.unwrap();
    let logged = &x.logged;
    assert_eq!(logged.len(), 1, "{logged:?}");
    assert!(lo <= logged[0].0 && logged[0].1 <= hi, "{logged:?} {d:?}");
    let stall = x
        .stalled
        .expect("compaction over the lost range stalls (Q-9540)");
    assert!(stall.contains("not sealed whole"), "{stall}");
    assert_eq!(x.did, vec![Did::Held(Held::NotCompacted)]);
    assert_eq!(x.awaiting_why.as_deref(), Some("NotCompacted"));
    assert!(present(&r, d));
}
