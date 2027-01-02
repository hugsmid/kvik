//! The check in a running store with the chunk job absent: it reads listed segments and compacted files, marks a
//! damaged compacted file and records no loss.

use std::time::Instant;

use super::super::{SlotSource, Source};
use crate::durable::read::chunk_rig::ChunkRig;
use crate::health::{Health, Reason};

/// Waits for `f`, moving the store's clock 10 ms a step: the share's governor runs on it.
fn until(rig: &ChunkRig, what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + std::time::Duration::from_secs(60);
    while !f() {
        assert!(
            Instant::now() < deadline,
            "{what}: {:?} at {:?}; catalogue {}",
            rig.w.stats().scrub,
            rig.clock.wall(),
            catalogue(rig)
        );
        rig.clock.advance(std::time::Duration::from_millis(10));
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// The catalogue's files, for a timeout's message.
fn catalogue(rig: &ChunkRig) -> String {
    let slot = rig
        .w
        .manifest
        .as_ref()
        .and_then(|m| m.slot.clone())
        .unwrap();
    let d = slot.wait().unwrap();
    let c = d.appender().catalogue();
    let files: Vec<String> = c
        .files()
        .map(|e| {
            let f = e.description.file_ref();
            format!(
                "{}/{} live {} q {}",
                f.kind,
                f.file_id,
                e.is_live(),
                c.quarantined().contains_key(&f)
            )
        })
        .collect();
    format!("{files:?}")
}

/// Moves the wall clock to the next pass's start, then through it, and waits for a pass to complete after that start
/// with `done` holding. Only the wall clock jumps (the schedule's): a monotonic jump of a period landing inside a
/// maintenance step would make the share's governor rest the task for three periods.
fn pass(rig: &ChunkRig, what: &str, mut done: impl FnMut(&crate::health::ScrubStats) -> bool) {
    let period = rig.config.scrub.period.unwrap();
    let secs = |d: std::time::Duration| crate::time::Span::from_secs(d.as_secs() as i64);
    let before = rig.w.stats().scrub.pass_started;
    rig.clock.jump_wall(secs(period));
    until(rig, "a new pass", || {
        rig.w.stats().scrub.pass_started != before
    });
    let completed = rig.w.stats().scrub.last_pass_completed;
    rig.clock
        .jump_wall(secs(period - std::time::Duration::from_secs(1)));
    until(rig, what, || {
        let s = rig.w.stats().scrub;
        s.last_pass_completed != completed && done(&s)
    });
}

/// A rig whose maintenance share is a whole core: the governor rests a task for a step's length times
/// `(1 - share) / share`, and the rig's manual clock jumps an hour at a seal, which can land inside a step. The
/// shortest period keeps the passes within days of the data, which months of jumps would leave to retention.
fn rig(name: &str) -> ChunkRig {
    ChunkRig::with_config(name, 1, |c| {
        c.maintenance = crate::config::MaintenanceConfig::default().cpu_share(1.0);
        c.scrub.period = Some(crate::config::ScrubConfig::MIN_PERIOD);
    })
}

/// Retries `f` while the store's own maintenance thread holds the manifest slot.
fn retry<T>(mut f: impl FnMut() -> Option<T>) -> T {
    loop {
        if let Some(t) = f() {
            return t;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

#[test]
fn the_check_runs_with_compaction_off() {
    let mut rig = rig("scrub-on");
    rig.emit(&[(0, 1, 1.0)]);
    rig.seal_then(&[(0, 2, 2.0)]);
    rig.seal_then(&[(0, 3, 3.0)]);
    assert!(rig.compact() > 0);
    assert!(rig.w.job_task.is_none(), "no chunk job in this store");
    let files = rig.files();
    pass(&rig, "a pass over the listed files", |s| {
        s.files_checked > files.len() as u64
    });
    let mut src = SlotSource::default();
    let _ = src.0.set(
        rig.w
            .manifest
            .as_ref()
            .and_then(|m| m.slot.clone())
            .unwrap(),
    );
    let c = retry(|| src.live())
        .into_iter()
        .find(|i| i.key.kind == kvik_files::desc::kind::COMPACTED)
        .unwrap()
        .key;
    let (g, id) = (c.generation, c.file_id);
    rig.fs.poke(&files[&(g, id)], 40, b"\x00\x01\x02");
    // Waits on health, not `findings`: another reader of the live file may mark it first (Q-11220).
    let marked = || {
        let Health::Degraded { reasons } = rig.w.health() else {
            return false;
        };
        reasons.iter().any(|r| {
            matches!(r, Reason::CompactedFileDamaged { generation, file_id, .. }
                if (*generation, *file_id) == (g, id))
        })
    };
    pass(&rig, "the damaged file marked", |s| {
        s.findings <= 1 && marked()
    });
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

    use super::super::Look;

    let mut rig = rig("scrub-segment");
    // The examination may decide before health is read: with a backup its finding on a covered segment is named too.
    let attached = &rig.w.backup.gauge.attached;
    attached.store(true, std::sync::atomic::Ordering::SeqCst);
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
    let live = retry(|| src.live());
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
        let mut d = retry(|| slot.drive().ok());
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
    assert_eq!(retry(|| src.look(c)), Look::Quarantined);
    assert!(
        src.named_segments()
            .unwrap()
            .contains(&(seg.generation, seg.file_id))
    );
}
