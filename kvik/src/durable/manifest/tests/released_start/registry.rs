//! An unseeded start after a release and the registry file (chunk track design §6.2 C3c1, C3e2; Q-4340, Q-4375).

use super::*;
use crate::durable::seed::WHOLE;

/// A store whose lowest segment holds only the definition of a quiet series, then `note` defined and written over
/// two more; the lowest compacted, recorded released and unlinked; closed. Returns the quiet series' id.
fn quiet_released(name: &str) -> (Rig, SeriesId) {
    super::super::super::super::LOG_ON_ENV_CLOCK.set(true);
    listing::LISTS.set(false);
    let r = rig(name, true);
    let w = Writer::open(&r.config).unwrap();
    let quiet = w
        .define(&SeriesSpec::new("a/b/quiet", Kind::Text, ""))
        .unwrap();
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

fn registry_bytes(r: &Rig) -> Vec<(PathBuf, Vec<u8>)> {
    let reg = r.dir.join(kvik_log::registry::REGISTRY_DIR);
    let mut v: Vec<_> =
        r.fs.paths()
            .into_iter()
            .filter(|p| p.starts_with(&reg))
            .map(|p| {
                let b = r.fs.read(&p).unwrap();
                (p, b)
            })
            .collect();
    v.sort();
    v
}

#[test]
fn an_unseeded_start_after_a_release_refuses_rather_than_drop_a_quiet_series_held_only_in_the_registry_file()
 {
    let (r, quiet) = quiet_released("registry-quiet");
    let before = registry_bytes(&r);
    WHOLE.set(true);
    let refused = Writer::open(&r.config);
    WHOLE.set(false);
    let Err(refused) = refused else {
        panic!("a refusal, not a rewritten registry file");
    };
    assert!(
        matches!(&refused, crate::error::OpenError::RegistryMissing { series, .. } if *series == quiet.0),
        "{refused}"
    );
    assert_eq!(
        registry_bytes(&r),
        before,
        "the registry file is left as found"
    );
    let w = Writer::open(&r.config).expect("a seeded start opens");
    assert_eq!(
        w.define(&SeriesSpec::new("a/b/quiet", Kind::Text, ""))
            .unwrap(),
        quiet,
        "the quiet series keeps its id"
    );
    w.shutdown().unwrap();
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
