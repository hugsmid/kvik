//! Power losses around a damaged compacted file and the call (Q-7750, A-12).

use super::*;

/// Q-7750: after a power loss a start over a damaged compacted file it can name opens degraded, not refused,
/// and the loss can then be recorded.
#[test]
fn a_power_loss_over_a_damaged_compacted_file_opens_degraded_and_the_loss_is_recordable() {
    let r = released_store("lost-power-open");
    let w = Writer::open(&r.config).unwrap();
    let f = live_compacted(&w).remove(0);
    damage(&r, &f);
    w.shutdown().unwrap();
    drop(w);
    r.fs.power_loss();
    let w = Writer::open(&r.config).unwrap_or_else(|e| panic!("refused: {e}"));
    assert!(
        matches!(w.health(), Health::Degraded { .. }),
        "{:?}",
        w.health()
    );
    let report = w.record_file_lost(call(&f)).unwrap().report;
    assert!(report.recorded, "{report:?}");
    assert_eq!(lost_and_retired(&w, &f), (true, true));
    w.shutdown().unwrap();
}

/// Q-7750: the fault loop's power-loss schedule. A stop at every file operation of the call, then a power loss (whole
/// on even schedules, partial on odd ones; up to 1,024 schedules, ending after [`QUIET`] with no crash): the next start
/// opens, and after its roll-forward the file is live and not lost, or lost and retired, with at most one loss naming
/// it; a kept file is named in health or recordable at once.
#[test]
fn a_power_loss_at_any_file_operation_of_recording_a_file_lost_opens_with_a_holder_or_a_loss() {
    let r = released_store("lost-power-faults");
    let w = Writer::open(&r.config).unwrap();
    let f = live_compacted(&w).remove(0);
    damage(&r, &f);
    w.shutdown().unwrap();
    drop(w);
    let clean = r.fs.snapshot();
    let (mut lost, mut kept) = (0, 0);
    let mut quiet = 0;
    for n in 0..1_024 {
        if quiet == QUIET {
            break;
        }
        let fs = clean.snapshot();
        let run = Rig {
            config: super::super::super::config_on(&fs, &r.clock, &r.dir, true),
            fs,
            clock: r.clock.clone(),
            dir: r.dir.clone(),
        };
        let w = Writer::open(&run.config).unwrap();
        run.fs.crash_after(n);
        let _ = w.record_file_lost(call(&f));
        drop(w);
        quiet = if run.fs.crashed() { 0 } else { quiet + 1 };
        if n % 2 == 0 {
            run.fs.power_loss();
        } else {
            run.fs.power_loss_partial(n as u64);
        }
        let w = Writer::open(&run.config).unwrap_or_else(|e| panic!("{n}: {e}"));
        sound(&w, &run);
        let (is_lost, retired) = lost_and_retired(&w, &f);
        assert_eq!(is_lost, retired, "{n}: lost {is_lost}, retired {retired}");
        let named = w
            .losses()
            .iter()
            .filter(|l| l.recorded && l.file_id == Some(f.file_id))
            .count();
        assert!(named <= 1, "{n}: {named} losses");
        if is_lost {
            lost += 1;
        } else {
            // Q-7950: a seeded start never reads the file, so health may be Ok; the gate is that the loss is recordable.
            if !damage_named(&w, &f) {
                let report = w
                    .record_file_lost(call(&f))
                    .unwrap_or_else(|e| panic!("{n}: {e}"));
                assert!(report.report.recorded, "{n}: {report:?}");
                assert_eq!(lost_and_retired(&w, &f), (true, true), "{n}");
            }
            kept += 1;
        }
        w.shutdown().unwrap();
    }
    assert!(lost > 0 && kept > 0, "lost {lost}, kept {kept}");
}

/// W4 order: recording a loss leaves the series directory's fold whole, so the shutdown after it writes a
/// series directory through the writes that followed the call.
#[test]
fn recording_a_file_lost_does_not_break_the_derived_fold() {
    let r = released_store("lost-fold");
    let store_id = descriptor_id(&r);
    let through = || {
        kvik_log::registry::read_latest(&r.fs, &r.dir, &store_id)
            .unwrap()
            .map(|(_, f)| f.through)
    };
    let w = Arc::new(Writer::open(&r.config).unwrap());
    let f = live_compacted(&w).remove(0);
    damage(&r, &f);
    assert!(w.record_file_lost(call(&f)).unwrap().report.recorded);
    let id = define(&w);
    emit(&w, id, 2_000, "AFTER");
    w.shutdown().unwrap();
    drop(w);
    let before = through();
    let w = Arc::new(Writer::open(&r.config).unwrap());
    emit(&w, id, 3_000, "LATER");
    w.shutdown().unwrap();
    assert!(through() > before, "{before:?} then {:?}", through());
}

fn damage_named(w: &Writer, f: &FileDescription) -> bool {
    matches!(w.health(), Health::Degraded { reasons } if reasons.iter().any(|x| matches!(
        x,
        crate::health::Reason::CompactedFileDamaged { file_id, .. } if *file_id == f.file_id
    )))
}

/// Design 5: a second call that completes W3 over a marked file drops its damage reason.
#[test]
fn a_second_call_completing_the_retire_stops_reporting_the_file_damaged() {
    let r = released_store("lost-mark-w3");
    let w = Writer::open(&r.config).unwrap();
    let f = live_compacted(&w).remove(0);
    {
        let s = slot(&w);
        let mut d = s.wait().unwrap();
        for b in w1_w2(d.appender().catalogue(), &f) {
            d.append(b, 13).unwrap();
        }
    }
    w.latch
        .mark_damaged((f.generation, f.file_id), "by hand".into());
    w.record_file_lost(call(&f)).unwrap();
    assert_eq!(lost_and_retired(&w, &f), (true, true));
    assert!(!damage_named(&w, &f), "{:?}", w.health());
    w.shutdown().unwrap();
}

/// Design 5: a mark made after the loss is recorded never degrades health for the lost file.
#[test]
fn a_mark_made_after_the_loss_is_recorded_does_not_report_the_file_damaged() {
    let r = released_store("lost-mark-late");
    let w = Writer::open(&r.config).unwrap();
    let f = live_compacted(&w).remove(0);
    damage(&r, &f);
    w.record_file_lost(call(&f)).unwrap();
    w.latch
        .mark_damaged((f.generation, f.file_id), "a late read".into());
    assert!(!damage_named(&w, &f), "{:?}", w.health());
    let _ = w.record_file_lost(call(&f));
    assert!(!damage_named(&w, &f), "{:?}", w.health());
    w.shutdown().unwrap();
}

/// Q-7800: an io error reading a compacted file at a start after a power loss is not damage: the start refuses.
#[test]
fn an_io_error_reading_a_compacted_file_at_the_start_still_refuses() {
    let r = released_store("lost-power-io");
    Writer::open(&r.config).unwrap().shutdown().unwrap();
    r.fs.power_loss();
    r.fs.fail_nth(FaultOp::Read, ".kvc", 0, std::io::ErrorKind::Other);
    let refused = Writer::open(&r.config).expect_err("an io error is not damage");
    assert!(
        refused.to_string().contains("could not be read"),
        "{refused}"
    );
}
