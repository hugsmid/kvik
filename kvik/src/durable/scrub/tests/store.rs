//! The check in a running store with the chunk job absent: it reads listed segments and compacted files, marks a
//! damaged compacted file and records no loss.

use std::time::Instant;

use crate::durable::read::chunk_rig::ChunkRig;
use crate::health::{Health, Reason};

/// Waits for `f`, moving the store's clock a millisecond at a time: the share's governor runs on it.
fn until(rig: &ChunkRig, what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + std::time::Duration::from_secs(60);
    while !f() {
        assert!(Instant::now() < deadline, "{what}");
        rig.clock.advance(std::time::Duration::from_millis(1));
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// Moves the clock to the next pass's start, then through it, and waits for `done`.
fn pass(rig: &ChunkRig, what: &str, mut done: impl FnMut(&crate::health::ScrubStats) -> bool) {
    let period = crate::config::ScrubConfig::default().period.unwrap();
    let before = rig.w.stats().scrub.pass_started;
    rig.clock.advance(period);
    until(rig, "a new pass", || {
        rig.w.stats().scrub.pass_started != before
    });
    rig.clock
        .advance(period - std::time::Duration::from_secs(1));
    until(rig, what, || {
        let s = rig.w.stats().scrub;
        s.last_pass_completed > s.pass_started && done(&s)
    });
}

#[test]
fn the_check_runs_with_compaction_off() {
    let mut rig = ChunkRig::new("scrub-on", 1);
    rig.emit(&[(0, 1, 1.0)]);
    rig.seal_then(&[(0, 2, 2.0)]);
    rig.seal_then(&[(0, 3, 3.0)]);
    assert!(rig.compact() > 0);
    assert!(rig.w.job_task.is_none(), "no chunk job in this store");
    let files = rig.files();
    pass(&rig, "a pass over the listed files", |s| {
        s.files_checked > files.len() as u64
    });
    let ((g, id), path) = files.iter().next().map(|(k, p)| (*k, p.clone())).unwrap();
    rig.fs.poke(&path, 40, b"\x00\x01\x02");
    pass(&rig, "the damaged file marked", |s| s.findings == 1);
    let Health::Degraded { reasons } = rig.w.health() else {
        panic!("degraded");
    };
    assert!(reasons.iter().any(
        |r| matches!(r, Reason::CompactedFileDamaged { generation, file_id, .. } if (*generation, *file_id) == (g, id))
    ));
    assert!(
        rig.w.losses().is_empty(),
        "a finder only: nothing is recorded"
    );
}

#[test]
fn the_check_is_off_with_no_period() {
    let mut rig = ChunkRig::with_config("scrub-off", 1, |c| c.scrub.period = None);
    rig.emit(&[(0, 1, 1.0)]);
    rig.seal_then(&[(0, 2, 2.0)]);
    rig.compact();
    rig.clock
        .advance(std::time::Duration::from_secs(40 * 86_400));
    rig.moving(|| std::thread::sleep(std::time::Duration::from_millis(1_500)));
    assert_eq!(rig.w.stats().scrub, crate::health::ScrubStats::default());
    assert!(
        !rig.fs
            .paths()
            .iter()
            .any(|p| p.ends_with(super::state::FILE))
    );
}

#[test]
fn a_period_under_a_day_is_refused() {
    let mut c = crate::config::StoreConfig::new("scrub-config", "Etc/UTC");
    c.scrub.period = Some(std::time::Duration::from_secs(3_600));
    assert!(matches!(
        c.validate(),
        Err(crate::error::OpenError::Config {
            key: "scrub.period",
            ..
        })
    ));
}

#[test]
fn a_damaged_listed_segment_degrades_health_and_a_quarantine_record_hides_a_file() {
    use kvik_files::desc::{FileRef, kind};
    use kvik_files::quarantine::{CopyTried, Quarantine, Reason as Why};

    use super::super::{Look, SlotSource, Source};

    let mut rig = ChunkRig::new("scrub-segment", 1);
    rig.emit(&[(0, 1, 1.0)]);
    rig.seal_then(&[(0, 2, 2.0)]);
    rig.seal_then(&[(0, 3, 3.0)]);
    assert!(rig.compact() > 0);
    let slot = rig
        .w
        .manifest
        .as_ref()
        .and_then(|m| m.slot.clone())
        .unwrap();
    let mut src = SlotSource::default();
    let _ = src.0.set(slot.clone());
    let live = src.live().unwrap();
    let seg = live
        .iter()
        .find(|i| i.key.kind == kind::LOG_SEGMENT)
        .unwrap()
        .key;
    let path =
        crate::durable::release_executor::segment_path(rig.path(), seg.generation, seg.file_id);
    rig.fs.poke(&path, 64, b"\x00\x01\x02");
    pass(&rig, "the damaged segment found", |s| s.findings == 1);
    let Health::Degraded { reasons } = rig.w.health() else {
        panic!("degraded");
    };
    assert!(reasons.contains(&Reason::SegmentDamaged {
        file_id: seg.file_id
    }));
    let c = live
        .iter()
        .find(|i| i.key.kind == kind::COMPACTED)
        .unwrap()
        .key;
    let f = FileRef {
        kind: kind::COMPACTED,
        file_id: c.file_id,
    };
    {
        let mut d = slot.drive().unwrap();
        let file = d
            .appender()
            .catalogue()
            .file(f)
            .unwrap()
            .description
            .clone();
        let q = Quarantine {
            file,
            reason: Why::DamagedOnHot,
            copy_tried: CopyTried::None,
        };
        d.append(q.to_body(), rig.clock.wall().0).unwrap();
    }
    assert!(
        !src.live().unwrap().iter().any(|i| i.key == c),
        "a quarantined file is not read"
    );
    assert_eq!(src.look(c), Some(Look::Quarantined));
    assert!(
        src.named_segments()
            .unwrap()
            .contains(&(seg.generation, seg.file_id))
    );
}
