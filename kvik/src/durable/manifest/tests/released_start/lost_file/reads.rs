//! What readers and health report around a recorded file loss (corruption-ack design 4 W4 and 5, A-5; step 2b).

use super::*;
use crate::config::ReaderConfig;
use crate::health::Reason as HealthReason;
use crate::read::View;
use crate::store::Reader;
use crate::time::TimeRange;

/// The facts of every known series through a fresh reader, or the first other error.
fn read_all(r: &Rig) -> Result<usize, String> {
    let reader = Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone()))
        .map_err(|e| e.to_string())?;
    let all = TimeRange {
        from: Timestamp(i64::MIN),
        to: Timestamp(i64::MAX),
    };
    let mut n = 0;
    for id in 0..8 {
        match reader.facts(SeriesId(id), all, View::Current) {
            Ok(it) => {
                for f in it {
                    f.map_err(|e| e.to_string())?;
                    n += 1;
                }
            }
            Err(e) if e.to_string() == "unknown series" => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(n)
}

fn positions(w: &Writer, f: &FileDescription) -> usize {
    let s = slot(w);
    let d = s.wait().unwrap();
    d.appender()
        .catalogue()
        .layout(f.file_ref())
        .unwrap()
        .positions
        .iter()
        .map(|(_, n)| *n as usize)
        .sum()
}

fn reasons(w: &Writer) -> Vec<HealthReason> {
    match w.health() {
        Health::Degraded { reasons } => reasons,
        _ => Vec::new(),
    }
}

#[test]
fn a_row_of_a_lost_file_reads_as_lost_not_corrupt() {
    let r = released_store("lost-reads-lost");
    let whole = read_all(&r).unwrap();
    let w = Writer::open(&r.config).unwrap();
    let f = live_compacted(&w).remove(0);
    damage(&r, &f);
    w.record_file_lost(call(&f)).unwrap();
    w.shutdown().unwrap();
    drop(w);
    let after = read_all(&r).expect("no Corrupt over a recorded loss");
    assert!(after < whole, "{after} of {whole}");
}

#[test]
fn a_sibling_of_a_lost_file_reads_as_before() {
    let r = released_store("lost-reads-sibling");
    let whole = read_all(&r).unwrap();
    let w = Writer::open(&r.config).unwrap();
    let f = live_compacted(&w).remove(0);
    let held = positions(&w, &f);
    damage(&r, &f);
    w.record_file_lost(call(&f)).unwrap();
    w.shutdown().unwrap();
    drop(w);
    assert_eq!(
        read_all(&r).unwrap(),
        whole - held,
        "a row the lost file did not hold went missing"
    );
}

#[test]
fn reads_are_equal_between_the_lost_record_and_the_retire() {
    let r = released_store("lost-reads-w2");
    let f = {
        let mut a = appender(&r);
        let f = a
            .catalogue()
            .live()
            .find(|e| e.description.kind == kind::COMPACTED)
            .unwrap()
            .description
            .clone();
        record_without_retire(&mut a, &f);
        f
    };
    damage(&r, &f);
    let between = read_all(&r).expect("the lost file is left out before W3");
    let w = Writer::open(&r.config).unwrap();
    assert_eq!(lost_and_retired(&w, &f), (true, true));
    w.shutdown().unwrap();
    drop(w);
    assert_eq!(read_all(&r).unwrap(), between);
}

#[test]
fn a_recorded_file_loss_degrades_health_in_the_same_process_run() {
    let r = released_store("lost-health");
    let w = Writer::open(&r.config).unwrap();
    let f = live_compacted(&w).remove(0);
    damage(&r, &f);
    w.record_file_lost(call(&f)).unwrap();
    assert!(
        reasons(&w)
            .iter()
            .any(|x| matches!(x, HealthReason::DataLost(l) if l.file_id == Some(f.file_id))),
        "{:?}",
        w.health()
    );
    w.shutdown().unwrap();
}

#[test]
fn a_lost_file_stops_reporting_compacted_file_damaged_without_a_restart() {
    let r = released_store("lost-health-mark");
    let w = Writer::open(&r.config).unwrap();
    let f = live_compacted(&w).remove(0);
    damage(&r, &f);
    w.latch
        .mark_damaged((f.generation, f.file_id), "found by a read".into());
    w.record_file_lost(call(&f)).unwrap();
    assert!(
        !reasons(&w).iter().any(
            |x| matches!(x, HealthReason::CompactedFileDamaged { file_id, .. } if *file_id == f.file_id)
        ),
        "{:?}",
        w.health()
    );
    w.shutdown().unwrap();
}

#[test]
fn the_loss_watch_lists_a_file_loss_recorded_at_run_time() {
    let r = released_store("lost-watch");
    let w = Writer::open(&r.config).unwrap();
    let f = live_compacted(&w).remove(0);
    assert!(!w.losses().iter().any(|l| l.file_id == Some(f.file_id)));
    damage(&r, &f);
    w.record_file_lost(call(&f)).unwrap();
    assert!(
        w.losses()
            .iter()
            .any(|l| l.recorded && l.file_id == Some(f.file_id)),
        "{:?}",
        w.losses()
    );
    w.shutdown().unwrap();
}

#[test]
fn a_start_with_compaction_off_retires_a_live_file_a_lost_range_names() {
    let r = released_store("lost-off-start");
    let f = {
        let mut a = appender(&r);
        let f = a
            .catalogue()
            .live()
            .find(|e| e.description.kind == kind::COMPACTED)
            .unwrap()
            .description
            .clone();
        record_without_retire(&mut a, &f);
        f
    };
    let mut config = r.config.clone();
    config.compaction.enabled = false;
    let w = Writer::open(&config).unwrap();
    assert_eq!(lost_and_retired(&w, &f), (true, true));
    w.shutdown().unwrap();
}

#[test]
fn a_reader_lost_check_judges_from_the_catalogue() {
    let r = released_store("lost-reader-check");
    let w = Writer::open(&r.config).unwrap();
    let f = live_compacted(&w).remove(0);
    let reader = Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap();
    let file = CompactedFile {
        generation: f.generation,
        file_id: f.file_id,
    };
    assert_eq!(
        reader.lost_check(file, false),
        Ok(crate::Abandoned::default())
    );
    let missing = CompactedFile {
        file_id: f.file_id + 999,
        ..file
    };
    assert_eq!(
        reader.lost_check(missing, false),
        Err(LostRefusal::NotCompacted)
    );
    damage(&r, &f);
    w.record_file_lost(call(&f)).unwrap();
    assert_eq!(
        reader.lost_check(file, false),
        Ok(crate::Abandoned::default()),
        "a file already lost"
    );
    w.shutdown().unwrap();
}

/// Q-7598: the reader's check refuses another generation, a spanning file and an unreadable manifest, and
/// answers as the writer's check does.
#[test]
fn a_reader_lost_check_refuses_as_the_writers_check_does() {
    let r = released_store("lost-reader-refusals");
    let w = Writer::open(&r.config).unwrap();
    let reader = Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap();
    let files: Vec<CompactedFile> = live_compacted(&w)
        .iter()
        .flat_map(|f| {
            [0, 1].map(|g| CompactedFile {
                generation: f.generation + g,
                file_id: f.file_id,
            })
        })
        .collect();
    let f = files[0];
    assert_eq!(
        reader.lost_check(files[1], false),
        Err(LostRefusal::NotCompacted),
        "another generation"
    );
    for x in &files {
        assert_eq!(
            reader.lost_check(*x, false),
            w.lost_check(*x, false),
            "{x:?}"
        );
    }
    crate::durable::lost_file::SPANS.set(true);
    let spans = (reader.lost_check(f, false), w.lost_check(f, false));
    crate::durable::lost_file::SPANS.set(false);
    assert_eq!(
        spans,
        (
            Err(LostRefusal::RangeUnsupported),
            Err(LostRefusal::RangeUnsupported)
        )
    );
    let m = r.dir.join(kvik_log::store::MANIFEST);
    r.fs.poke(&m, 0, b"XXXXXXXX");
    assert_eq!(
        reader.lost_check(f, false),
        Err(LostRefusal::ManifestHeld),
        "unreadable"
    );
    r.fs.remove_file(&m).unwrap();
    assert_eq!(
        reader.lost_check(f, false),
        Err(LostRefusal::NotCompacted),
        "no manifest (Q-7776)"
    );
    drop(w);
}
