//! The swap beside the reference model's stages of a damaged file with a copy (restore-83 7: `LossState::Copying`,
//! Found, then Copying, then no loss): a hand-built twin of the same shape, compared stage by stage. The model records
//! a loss before it copies (spec §8 Self-repair stage 1) where the engine quarantines only (restore-83 2.4), so whether
//! the positions are held is compared at the end only.

use super::*;
use kvik_model::engine::{Alert as ModelAlert, Config, Level, Model};
use kvik_model::recovery::{LossKind, LossState};
use kvik_model::types::{
    HOUR, Kind as ModelKind, MINUTE, Reading as ModelReading, SECOND as MODEL_SECOND, ValueType,
};

const T0: i64 = 1_774_742_400 * MODEL_SECOND;

/// One side's view at a stage: whether a copy is awaited, whether health is clear of the file, and the alerts naming
/// a corruption.
#[derive(Debug, PartialEq, Eq)]
struct Stage {
    copying: bool,
    clear: bool,
    alerts: usize,
}

fn model_stage(m: &Model) -> Stage {
    Stage {
        copying: m
            .losses()
            .iter()
            .any(|l| l.kind == LossKind::DataLost && l.state == Some(LossState::Copying)),
        clear: m.health().level == Level::Ok,
        alerts: m
            .attention()
            .iter()
            .filter(|a| matches!(a, ModelAlert::Corruption(_)))
            .count(),
    }
}

fn engine_stage(w: &Writer, f: &FileDescription) -> Stage {
    let copying = {
        let s = slot(w);
        let d = s.wait().unwrap();
        let c = d.appender().catalogue();
        kvik_files::damage::Damaged::of(w.marks(c), c).contains(&f.file_ref())
            && w.copy_shared().candidate(c, f.file_ref())
    };
    Stage {
        copying,
        clear: !matches!(
            w.health(),
            Health::Degraded { reasons } if reasons.iter().any(
                |x| matches!(x, HealthReason::CompactedFileDamaged { file_id, .. } if *file_id == f.file_id)
            )
        ),
        alerts: w.attention().len(),
    }
}

#[test]
fn the_swap_follows_the_models_stages_found_copying_and_repaired() {
    let mut m = Model::new(Config::default(), vec![], T0 + HOUR);
    let s = m
        .define(
            "a/b/c",
            ModelKind::Gauge,
            ValueType::Number,
            "kW",
            10 * MODEL_SECOND,
        )
        .unwrap();
    m.disk.bucket.reachable = true;
    m.seal_active();
    m.advance(MINUTE);
    let now = m.wall;
    let p = m
        .ingest(
            (0..3)
                .map(|i| ModelReading::num(s, now + i * MODEL_SECOND, 1.0))
                .collect(),
        )
        .unwrap()
        .positions;
    m.seal_active();
    let mf = *m
        .disk
        .hot
        .iter()
        .find(|x| m.disk.files[x].entries().any(|e| e.position == p[0]))
        .unwrap();
    assert!(m.upload() > 0);
    let held = |m: &Model| {
        let all = m.disk.all_entries();
        p.iter().all(|x| all.contains_key(x))
    };
    m.crash();
    m.corrupt_hot(mf);
    assert_eq!(m.scrub(), vec![mf]);
    let model_found = model_stage(&m);
    m.restart();
    let model_copying = model_stage(&m);
    assert!(m.restore_file(mf));
    let model_repaired = model_stage(&m);

    let (r, f, plain) = copy_store("copy-model-twin");
    let source = Fake::new(plain.clone());
    let w = Writer::open(&r.config).unwrap();
    assert_eq!(step(&w), CopyStep::Idle);
    w.latch
        .mark_damaged((f.generation, f.file_id), "found".into());
    let engine_found = engine_stage(&w, &f);
    w.set_copy_source(source, COPY_WAIT);
    let engine_copying = engine_stage(&w, &f);
    assert!(matches!(swap(&w), CopyStep::Swapped { .. }));
    let engine_repaired = engine_stage(&w, &f);

    assert_eq!(
        (engine_found, engine_copying, engine_repaired),
        (model_found, model_copying, model_repaired)
    );
    assert!(held(&m));
    assert_eq!(r.fs.read(&n_path(&r, &f)), Some(plain));
    w.shutdown().unwrap();
}
