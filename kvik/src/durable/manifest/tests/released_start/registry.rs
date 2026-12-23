//! An unseeded start after a release and the registry file (chunk track design §6.2 C3c1, C3e2; Q-4340, Q-4375).

use super::*;
use crate::durable::seed::WHOLE;

/// A store whose lowest segment holds only the definition of a quiet series, then `note` defined and written over
/// two more; the lowest compacted, recorded released and unlinked; closed. Returns the quiet series' id.
fn quiet_released(name: &str) -> (Rig, SeriesId) {
    quiet_released_after(name, |_, _| {})
}

/// [`quiet_released`] with what `then` writes in the released segment, after the quiet series' definition.
fn quiet_released_after(name: &str, then: impl FnOnce(&Writer, SeriesId)) -> (Rig, SeriesId) {
    super::super::super::super::LOG_ON_ENV_CLOCK.set(true);
    listing::LISTS.set(false);
    let r = rig(name, true);
    let w = Writer::open(&r.config).unwrap();
    let quiet = w
        .define(&SeriesSpec::new("a/b/quiet", Kind::Text, ""))
        .unwrap();
    then(&w, quiet);
    r.clock.advance(SEAL + Duration::from_secs(1));
    w.define(&SeriesSpec::new("a/b/later", Kind::Text, ""))
        .unwrap();
    until("the definitions' segment sealed", || {
        r.clock.advance(Duration::from_millis(100));
        w.log().as_ref().unwrap().stats().sealed_segments > 0
    });
    let id = define(&w);
    for k in 1..3 {
        emit(&w, id, 10 * k as i64, &format!("SEG-{k}"));
        r.clock.advance(SEAL + Duration::from_secs(1));
        emit(&w, id, 10 * k as i64 + 1, &format!("NEXT-{k}"));
        until("a segment sealed", || {
            r.clock.advance(Duration::from_millis(100));
            w.log().as_ref().unwrap().stats().sealed_segments > k as u64
        });
    }
    let gone = compact_and_release(&r, &w, 1, true);
    w.shutdown().unwrap();
    drop(w);
    unlink(&r, &gone);
    (r, quiet)
}

#[test]
fn an_unseeded_start_after_a_release_keeps_a_quiet_series_from_the_compacted_files() {
    let (r, quiet) = quiet_released("registry-quiet");
    WHOLE.set(true);
    let w = Writer::open(&r.config);
    WHOLE.set(false);
    let w = w.expect("the compacted files hold the definition (Q-4401)");
    let spec = SeriesSpec::new("a/b/quiet", Kind::Text, "");
    assert_eq!(
        w.define(&spec).unwrap(),
        quiet,
        "the quiet series keeps its id"
    );
    w.shutdown().unwrap();
    drop(w);
    let w = Writer::open(&r.config).expect("a seeded start opens");
    assert_eq!(
        w.define(&spec).unwrap(),
        quiet,
        "and keeps it after the rewritten registry file"
    );
    w.shutdown().unwrap();
}

#[test]
fn a_changed_parameter_survives_the_release_of_its_segment() {
    use crate::series::{ParameterChange, SeriesKey};
    use crate::time::Timestamp;
    let mut shown = None;
    let (r, quiet) = quiet_released_after("registry-parameters", |w, id| {
        let every = ParameterChange::default().expected_interval(Duration::from_secs(120));
        w.set_parameters(id, Timestamp::MIN, &every).unwrap();
        let bound = ParameterChange::default().lateness_bound(Duration::from_secs(540));
        w.set_parameters(id, Timestamp(0), &bound).unwrap();
        shown = Some(w.series(&SeriesKey::Id(id)).unwrap());
    });
    for whole in [true, false] {
        WHOLE.set(whole);
        let w = Writer::open(&r.config);
        WHOLE.set(false);
        let w = w.unwrap();
        assert_eq!(
            w.series(&SeriesKey::Id(quiet)).ok(),
            shown,
            "unseeded {whole}"
        );
        let d = lock(&w.decider);
        let s = d.registry.get(quiet.0).unwrap();
        let dated = (s.lateness_bound_at(-1), s.lateness_bound_at(0));
        assert_eq!(dated, (300_000_000_000, 540_000_000_000));
        assert_eq!(s.def.staleness, Some(360_000_000_000));
        drop(d);
        w.shutdown().unwrap();
    }
}

#[test]
fn an_unseeded_start_with_nothing_released_and_a_compacted_file_unreadable_opens() {
    let (r, w, _) = sealed_store("registry-nothing-released", 3);
    compact_and_release(&r, &w, 2, true);
    w.shutdown().unwrap();
    drop(w);
    let reg = r.dir.join(kvik_log::registry::REGISTRY_DIR);
    let data = r.dir.join("data");
    for p in r.fs.paths() {
        if p.starts_with(&reg) {
            r.fs.remove_file(&p).unwrap();
        } else if p.starts_with(&data) && p.extension().is_some_and(|e| e == "kvc") {
            r.fs.poke(&p, 0, b"XXXXXXXX");
        }
    }
    WHOLE.set(true);
    let opened = Writer::open(&r.config);
    WHOLE.set(false);
    let Ok(w) = opened else {
        panic!("a start with every segment present reads the whole log and opens");
    };
    w.shutdown().unwrap();
}

#[test]
fn a_start_with_the_residence_record_synced_and_its_segments_present_records_no_loss_and_unlinks_nothing()
 {
    let (r, w, _) = sealed_store("registry-named-present", 3);
    compact_and_release(&r, &w, 2, true);
    let store_id = w.store_id;
    w.shutdown().unwrap();
    drop(w);
    let w = Writer::open(&r.config).unwrap();
    assert_eq!(lost_count(&r, &store_id), 0);
    assert_eq!(sealed_names(&r).len(), 3, "nothing unlinked");
    w.shutdown().unwrap();
}

#[test]
fn a_start_with_the_first_of_two_released_segments_unlinked_records_no_loss() {
    let (r, w, _) = sealed_store("registry-half-unlinked", 3);
    let gone = compact_and_release(&r, &w, 2, true);
    let store_id = w.store_id;
    w.shutdown().unwrap();
    drop(w);
    unlink(&r, &gone[..1]);
    let w = Writer::open(&r.config).unwrap();
    assert_eq!(lost_count(&r, &store_id), 0);
    assert_eq!(
        sealed_names(&r).len(),
        2,
        "the second named segment is left"
    );
    w.shutdown().unwrap();
}

#[test]
fn after_a_released_start_the_store_keeps_the_series_id_and_reads_above_the_prefix() {
    let r = released_store("registry-answers");
    let w = Writer::open(&r.config).unwrap();
    let id = define(&w);
    assert_eq!(id, SeriesId(1), "the old id");
    w.shutdown().unwrap();
    drop(w);
    let reader = crate::store::Reader::open(
        crate::config::ReaderConfig::new(&r.dir).env(r.config.env.clone()),
    )
    .unwrap();
    let all = crate::time::TimeRange {
        from: Timestamp(1_000),
        to: Timestamp(1_001),
    };
    let found: Vec<_> = reader
        .facts(id, all, crate::read::View::Current)
        .unwrap()
        .map(|f| f.unwrap().value)
        .collect();
    assert_eq!(found, vec![Value::Text("ABOVE".into())]);
}

#[test]
fn the_compacted_file_check_names_each_series_the_kept_log_does_not_define() {
    super::super::super::super::LOG_ON_ENV_CLOCK.set(true);
    listing::LISTS.set(false);
    let r = rig("registry-two-files", true);
    let w = Writer::open(&r.config).unwrap();
    let a = define(&w);
    let b = w
        .define(&SeriesSpec::new("a/b/diag", Kind::Text, "").retention(
            crate::series::RetentionClass::Diagnostic {
                period: Duration::from_secs(30 * 86_400),
            },
        ))
        .unwrap();
    for k in 0..3 {
        emit(&w, a, 10 * k as i64, &format!("A-{k}"));
        emit(&w, b, 10 * k as i64, &format!("B-{k}"));
        r.clock.advance(SEAL + Duration::from_secs(1));
        emit(&w, a, 10 * k as i64 + 1, &format!("NEXT-{k}"));
        until("a segment sealed", || {
            r.clock.advance(Duration::from_millis(100));
            w.log().as_ref().unwrap().stats().sealed_segments > k as u64
        });
    }
    compact_and_release(&r, &w, 2, true);
    let store_id = w.store_id;
    w.shutdown().unwrap();
    drop(w);
    let chunks = crate::durable::read::chunks::Chunks::try_read(
        &*r.config.env.fs,
        &r.dir,
        &store_id,
        u64::MAX,
    )
    .unwrap();
    assert!(
        chunks.files().len() >= 2,
        "{} live files",
        chunks.files().len()
    );
    for x in [a.0, b.0] {
        let found = crate::durable::read::chunk_source::undefined_series(
            &*r.config.env.fs,
            &r.dir,
            store_id,
            &chunks,
            |s| s != x,
        )
        .unwrap();
        assert_eq!(found.map(|f| f.1), Some(x));
    }
}

/// Q-9020, the first generation: a reader seeded after a release still knows a series whose only definition the
/// released prefix held, as the registry file of generation 0 keeps every entry of the compacted files.
#[test]
fn a_reader_seeded_after_a_release_knows_a_series_defined_only_in_the_released_prefix() {
    let (r, quiet) = quiet_released("registry-quiet-reader");
    let w = Writer::open(&r.config).expect("a start opens");
    let hour = Duration::from_secs(3_600);
    let reader = crate::durable::DurableReader::open(&r.dir, &r.config.env, hour, hour).unwrap();
    let key = crate::series::SeriesKey::from("a/b/quiet");
    let info = reader.with_latest(|v| v.latest().series(&key)).unwrap();
    assert!(reader.seeded(), "the reader took the seed files");
    assert_eq!(info.id, quiet);
    w.shutdown().unwrap();
}
