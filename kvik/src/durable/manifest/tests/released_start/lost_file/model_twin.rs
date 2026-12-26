//! The store's file-lost call and release beside a hand-built model twin of the same shape
//! (`release-under-file-loss-2` 5.4): the same refusal or report, the same loss and the same release verdict.

use super::super::executor::{At, DAY, drive, later, present, releaser};
use super::*;
use crate::durable::compact::publish::final_path;
use crate::lost::RecordedLoss;
use kvik_chunk::file::block_type;
use kvik_chunk::file::reseal::{edit_blocks, reseal_segment};
use kvik_files::record::Publish;
use kvik_log::fs::OpenMode;
use kvik_model::engine::{
    Added, Config, ConsumerDecl, ConsumerId, Error as ModelError, FileId, LostRefusal as Refusal,
    ManifestOp, ManifestRecord, Model, RecordLost as ModelCall, Selection,
};
use kvik_model::registry::SeriesOptions;
use kvik_model::types::{
    HOUR, Kind as ModelKind, Reading as ModelReading, SECOND as MODEL_SECOND, ValueType,
};
use sha2::Digest;

const T0: i64 = 1_774_742_400 * MODEL_SECOND;

/// One side's answer, with file ids replaced by the role each plays in the scenario.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Refused(&'static str, &'static str),
    Recorded { segments: usize, kept: usize },
}

/// Whether the abandoned segment is released just before and at `lost_at + release_after`, and the count.
#[derive(Debug, PartialEq, Eq)]
struct Verdict {
    before: bool,
    at: bool,
    under_loss: u64,
}

/// Engine and model ids of each role a scenario names.
struct Roles(Vec<(&'static str, u64, FileId)>);

impl Roles {
    fn engine(&self, id: u64) -> &'static str {
        self.0.iter().find(|r| r.1 == id).map_or("?", |r| r.0)
    }

    fn model(&self, id: FileId) -> &'static str {
        self.0.iter().find(|r| r.2 == id).map_or("?", |r| r.0)
    }
}

fn engine_outcome(got: Result<RecordedLoss, RecordLostError>, roles: &Roles) -> Outcome {
    match got {
        Ok(d) => {
            assert!(d.report.recorded, "{d:?}");
            Outcome::Recorded {
                segments: d.abandoned.segments.len(),
                kept: d.abandoned.kept_inputs.len(),
            }
        }
        Err(RecordLostError::Refused(r)) => match r {
            LostRefusal::LogHolds { file_id } => {
                Outcome::Refused("LogHolds", roles.engine(file_id))
            }
            LostRefusal::FileHolds { file_id } => {
                Outcome::Refused("FileHolds", roles.engine(file_id))
            }
            LostRefusal::InputsHeld { file_id } => {
                Outcome::Refused("InputsHeld", roles.engine(file_id))
            }
            other => panic!("{other:?}"),
        },
        Err(e) => panic!("{e:?}"),
    }
}

fn model_outcome(m: &mut Model, f: FileId, abandon: bool, roles: &Roles) -> Outcome {
    m.disk.corrupt.insert(f);
    match m.record_file_lost(ModelCall {
        file: f,
        abandon_sources: abandon,
    }) {
        Ok(a) => Outcome::Recorded {
            segments: a.segments.len(),
            kept: a.kept_inputs.len(),
        },
        Err(ModelError::LostRefused(r)) => match r {
            Refusal::LogHolds(g) => Outcome::Refused("LogHolds", roles.model(g)),
            Refusal::FileHolds(g) => Outcome::Refused("FileHolds", roles.model(g)),
            Refusal::InputsHeld(g) => Outcome::Refused("InputsHeld", roles.model(g)),
            other => panic!("{other:?}"),
        },
        Err(e) => panic!("{e:?}"),
    }
}

/// The model twin of the engine rig: segments 0 and 1 compacted by one run into one file of one series, a third
/// segment sealed after it. Returns the model, the two input segments and the run's output.
fn twin() -> (Model, [FileId; 2], FileId) {
    let consumer = ConsumerDecl {
        id: ConsumerId(1),
        selection: Selection::All,
        capacity: 100,
    };
    let mut m = Model::new(Config::default(), vec![consumer], T0 + HOUR);
    let s = model_series(&mut m, "plant/line-1/a");
    m.clock_synchronised = true;
    let ingest = |m: &mut Model, k: i64| {
        m.ingest(vec![ModelReading::num(s, T0 + 10 * k, 1.0)])
            .unwrap();
        m.seal_active();
    };
    ingest(&mut m, 0);
    ingest(&mut m, 1);
    let segs = [FileId(0), FileId(1)];
    m.compact(None).unwrap();
    let out = m
        .disk
        .listed_at(m.disk.latest_epoch())
        .into_iter()
        .filter(|f| m.disk.inputs_of(*f).contains(&segs[0]))
        .max()
        .expect("the run's output");
    ingest(&mut m, 2);
    (m, segs, out)
}

fn model_series(m: &mut Model, name: &str) -> kvik_model::types::SeriesId {
    m.define_with(
        name,
        ModelKind::Gauge,
        ValueType::Number,
        "degC",
        10 * MODEL_SECOND,
        SeriesOptions::expected(MODEL_SECOND),
    )
    .unwrap()
}

/// Publishes a copy of `f` by hand as a merge output retiring `f`.
fn model_copy(m: &mut Model, f: FileId) -> FileId {
    let id = FileId(m.disk.files.keys().next_back().unwrap().0 + 1);
    let mut s = m.disk.files[&f].clone();
    s.id = id;
    m.disk.files.insert(id, s);
    m.disk.hot.insert(id);
    let epoch = m.disk.manifest.last().map_or(1, |r| r.epoch + 1);
    m.disk.manifest.push(ManifestRecord {
        epoch,
        at: m.wall,
        op: ManifestOp::Publish {
            added: vec![Added {
                file: id,
                hash: 0,
                from: Vec::new(),
            }],
            retired: vec![f],
            moved: Vec::new(),
        },
    });
    id
}

fn model_verdict(mut m: Model, lost: FileId, seg: FileId) -> Verdict {
    let bound = m.disk.lost_at(lost).expect("recorded") + m.config.release_after;
    m.advance(bound - 1 - m.wall);
    let before = m.release().contains(&seg);
    m.advance(1);
    let at = before || m.release().contains(&seg);
    Verdict {
        before,
        at,
        under_loss: m.counters.released_under_file_loss,
    }
}

/// Sets the run fields (5 and 6, format A.14) of a description block body in place.
fn set_run(body: &mut [u8], run_id: u64, run_count: u32) {
    let mut at = 0;
    while at + 4 <= body.len() {
        let id = u16::from_le_bytes([body[at], body[at + 1]]);
        let len = usize::from(u16::from_le_bytes([body[at + 2], body[at + 3]]));
        let v = at + 4;
        match id {
            5 => body[v..v + 8].copy_from_slice(&run_id.to_le_bytes()),
            6 => body[v..v + 4].copy_from_slice(&run_count.to_le_bytes()),
            _ => {}
        }
        at = (v + len).div_ceil(4) * 4;
    }
}

/// Writes a copy of `from` as `id` (header and description carrying the new file and run) and publishes it as a
/// merge output retiring `from`.
fn engine_copy(r: &Rig, from: &FileDescription, id: u64) -> FileDescription {
    let mut bytes =
        r.fs.read(&final_path(&r.dir, from.generation, from.file_id))
            .unwrap();
    let n = kvik_log::header::HEADER_LEN;
    let mut h = kvik_log::header::FileHeader::decode(&bytes[..n]).unwrap();
    h.file_id = id;
    bytes[..n].copy_from_slice(&h.encode());
    let mut a = appender(r);
    let mut layout = a.catalogue().layout(from.file_ref()).unwrap().clone();
    layout.file_id = id;
    layout.run_id = layout.run_id.wrapping_add(id);
    layout.run_count = 1;
    let bytes = edit_blocks(
        &bytes,
        block_type::DESCRIPTION,
        |_, _, body| set_run(body, layout.run_id, layout.run_count),
        reseal_segment,
    );
    let out =
        r.fs.open(
            &final_path(&r.dir, from.generation, id),
            OpenMode::CreateNew,
        )
        .unwrap();
    out.write_at(&bytes, 0).unwrap();
    out.sync_all().unwrap();
    r.fs.sync_dir(&r.dir.join("data")).unwrap();
    let d = FileDescription {
        file_id: id,
        inputs: vec![from.file_ref()],
        hash: sha2::Sha256::digest(&bytes).into(),
        ..from.clone()
    };
    let body = Body::Publish(Publish {
        left_out: Vec::new(),
        published: vec![d.clone()],
        retired: vec![from.clone()],
        layouts: vec![layout],
    });
    a.append(body, 14).unwrap();
    d
}

fn remove(r: &Rig, f: &FileDescription) {
    r.fs.remove_file(&final_path(&r.dir, f.generation, f.file_id))
        .unwrap();
}

fn engine_verdict(r: &Rig, called: i64, seg: &FileDescription) -> Verdict {
    let mut a = appender(r);
    let short = At {
        now: called + 7 * DAY - 1,
        ..later(r)
    };
    drive(&mut releaser(), &mut a, r, &short);
    let before = !present(r, seg);
    let mut rel = releaser();
    drive(
        &mut rel,
        &mut a,
        r,
        &At {
            now: called + 7 * DAY,
            ..short
        },
    );
    Verdict {
        before,
        at: !present(r, seg),
        under_loss: rel.stats().released_under_file_loss,
    }
}

/// The engine side of a scenario: opens the writer, damages `f`, calls without then with the flag, shuts down and,
/// when the second call recorded, reads the release verdict for `seg`.
fn engine_side(
    r: &Rig,
    f: &FileDescription,
    seg: &FileDescription,
    roles: &Roles,
) -> (Outcome, Outcome, Option<Verdict>) {
    let w = Writer::open(&r.config).unwrap();
    damage(r, f);
    let plain = engine_outcome(w.record_file_lost(call(f)), roles);
    let called = r.clock.wall().0;
    let flagged = engine_outcome(
        w.record_file_lost(RecordLost {
            abandon_sources: true,
            ..call(f)
        }),
        roles,
    );
    w.shutdown().unwrap();
    drop(w);
    let verdict =
        matches!(flagged, Outcome::Recorded { .. }).then(|| engine_verdict(r, called, seg));
    (plain, flagged, verdict)
}

fn model_side(
    mut m: Model,
    f: FileId,
    seg: FileId,
    roles: &Roles,
) -> (Outcome, Outcome, Option<Verdict>) {
    let plain = model_outcome(&mut m, f, false, roles);
    let flagged = model_outcome(&mut m, f, true, roles);
    let verdict = matches!(flagged, Outcome::Recorded { .. }).then(|| model_verdict(m, f, seg));
    (plain, flagged, verdict)
}

fn roles(e: &[&FileDescription], m: &[FileId], names: &[&'static str]) -> Roles {
    Roles(
        names
            .iter()
            .zip(e.iter().zip(m))
            .map(|(n, (e, m))| (*n, e.file_id, *m))
            .collect(),
    )
}

#[test]
fn s1_a_merge_output_over_a_released_low_part_with_its_input_gone_agrees_with_the_model() {
    let (r, released) = released_not_unlinked("twin-s1");
    unlink(&r, &released[..1]);
    let run = live_compacted(&Writer::open(&r.config).unwrap()).remove(0);
    let merged = engine_copy(&r, &run, run.file_id + 100);
    remove(&r, &run);
    let (mut m, segs, out) = twin();
    m.disk.hot.remove(&segs[0]);
    let mm = model_copy(&mut m, out);
    m.disk.hot.remove(&out);
    let roles = roles(&[&released[1]], &segs[1..], &["segment 1"]);
    let engine = engine_side(&r, &merged, &released[1], &roles);
    let model = model_side(m, mm, segs[1], &roles);
    assert_eq!(engine.0, Outcome::Refused("LogHolds", "segment 1"));
    assert_eq!(
        engine.1,
        Outcome::Recorded {
            segments: 1,
            kept: 0
        }
    );
    assert_eq!(engine, model);
}

#[test]
fn s2_a_run_output_with_its_first_input_released_agrees_with_the_model() {
    let (r, released) = released_not_unlinked("twin-s2");
    unlink(&r, &released[..1]);
    let run = live_compacted(&Writer::open(&r.config).unwrap()).remove(0);
    let (mut m, segs, out) = twin();
    m.disk.hot.remove(&segs[0]);
    let roles = roles(&[&released[1]], &segs[1..], &["segment 1"]);
    let engine = engine_side(&r, &run, &released[1], &roles);
    let model = model_side(m, out, segs[1], &roles);
    assert_eq!(engine.0, Outcome::Refused("LogHolds", "segment 1"));
    assert_eq!(
        engine.2,
        Some(Verdict {
            before: false,
            at: true,
            under_loss: 1
        })
    );
    assert_eq!(engine, model);
}

#[test]
fn s3_a_merge_output_with_a_retired_input_kept_agrees_with_the_model() {
    let (r, released) = released_not_unlinked("twin-s3");
    unlink(&r, &released[..1]);
    let run = live_compacted(&Writer::open(&r.config).unwrap()).remove(0);
    let middle = engine_copy(&r, &run, run.file_id + 100);
    let top = engine_copy(&r, &middle, run.file_id + 200);
    remove(&r, &middle);
    let (mut m, segs, out) = twin();
    m.disk.hot.remove(&segs[0]);
    let mid = model_copy(&mut m, out);
    let mtop = model_copy(&mut m, mid);
    m.disk.hot.remove(&mid);
    let roles = roles(&[&run], &[out], &["the run's output"]);
    let engine = engine_side(&r, &top, &released[1], &roles);
    let model = model_side(m, mtop, segs[1], &roles);
    assert_eq!(engine.0, Outcome::Refused("InputsHeld", "the run's output"));
    assert_eq!(
        engine.1,
        Outcome::Recorded {
            segments: 1,
            kept: 1
        }
    );
    assert_eq!(engine, model);
}

/// Q-9341: a reader lists the kept inputs as the writer does (the `InputsHeld` refusal and the flagged list).
#[test]
fn a_reader_lists_the_kept_inputs_as_the_writer_does() {
    let (r, released) = released_not_unlinked("twin-reader-kept");
    unlink(&r, &released[..1]);
    let w = Writer::open(&r.config).unwrap();
    let run = live_compacted(&w).remove(0);
    let middle = engine_copy(&r, &run, run.file_id + 100);
    let top = engine_copy(&r, &middle, run.file_id + 200);
    remove(&r, &middle);
    w.shutdown().unwrap();
    drop(w);
    let w = Writer::open(&r.config).unwrap();
    damage(&r, &top);
    let reader =
        crate::Reader::open(crate::ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap();
    let file = call(&top).file;
    let plain = reader.lost_check(file, false);
    assert!(
        matches!(plain, Err(LostRefusal::InputsHeld { .. })),
        "{plain:?}"
    );
    assert_eq!(plain, w.lost_check(file, false));
    let flagged = reader.lost_check(file, true);
    assert_eq!(flagged, w.lost_check(file, true));
    assert_eq!(flagged.unwrap().kept_inputs, vec![run.file_id]);
    w.shutdown().unwrap();
}

#[test]
fn every_segment_local_and_nothing_released_under_a_merge_agrees_with_the_model() {
    let (r, w, id) = sealed_store("twin-a12", 3);
    let segs_e = compact_and_release(&r, &w, 2, false);
    emit(&w, id, 1_000, "ABOVE");
    w.shutdown().unwrap();
    drop(w);
    let run = live_compacted(&Writer::open(&r.config).unwrap()).remove(0);
    let merged = engine_copy(&r, &run, run.file_id + 100);
    remove(&r, &run);
    let (mut m, segs, out) = twin();
    let mm = model_copy(&mut m, out);
    m.disk.hot.remove(&out);
    let roles = roles(&[&segs_e[0]], &segs[..1], &["segment 0"]);
    let engine = engine_side(&r, &merged, &segs_e[0], &roles);
    let model = model_side(m, mm, segs[0], &roles);
    assert_eq!(engine.0, Outcome::Refused("LogHolds", "segment 0"));
    assert_eq!(
        engine.1,
        Outcome::Recorded {
            segments: 2,
            kept: 0
        }
    );
    assert_eq!(engine, model);
}

#[test]
fn a_file_with_every_source_present_is_refused_with_and_without_the_flag_as_the_model_is() {
    let (r, released) = released_not_unlinked("twin-sources");
    let run = live_compacted(&Writer::open(&r.config).unwrap()).remove(0);
    let (m, segs, out) = twin();
    let roles = roles(&[&released[0]], &segs[..1], &["segment 0"]);
    let engine = engine_side(&r, &run, &released[0], &roles);
    let model = model_side(m, out, segs[0], &roles);
    let refused = Outcome::Refused("LogHolds", "segment 0");
    assert_eq!(
        engine,
        (refused, Outcome::Refused("LogHolds", "segment 0"), None)
    );
    assert_eq!(engine, model);
}

/// Series b is defined after segment 0 is sealed, so the run's definitions file D meets its data file X's range. Every
/// segment is unlinked and D is merged by hand into M: M is live, healthy, of another run and meets X's range.
fn healthy_file_over(name: &str) -> (Rig, FileDescription, FileDescription, FileDescription) {
    crate::durable::LOG_ON_ENV_CLOCK.set(true);
    listing::LISTS.set(false);
    let r = rig(name, true);
    let w = Writer::open(&r.config).unwrap();
    let a = define(&w);
    for k in 0..3 {
        if k == 1 {
            w.define(&SeriesSpec::new("a/b/other", Kind::Text, ""))
                .unwrap();
        }
        emit(&w, a, 10 * k as i64, &format!("SEG-{k}"));
        r.clock.advance(SEAL + Duration::from_secs(1));
        emit(&w, a, 10 * k as i64 + 1, &format!("NEXT-{k}"));
        until("a segment sealed", || {
            r.clock.advance(Duration::from_millis(100));
            w.log().as_ref().unwrap().stats().sealed_segments > k as u64
        });
    }
    let released = compact_and_release(&r, &w, 3, true);
    emit(&w, a, 1_000, "ABOVE");
    w.shutdown().unwrap();
    drop(w);
    unlink(&r, &released);
    let mut outs = live_compacted(&Writer::open(&r.config).unwrap());
    outs.sort_by_key(|d| d.range);
    let merged = engine_copy(&r, &outs[0], outs[0].file_id + 100);
    (r, outs.remove(1), merged, released[0].clone())
}

#[test]
fn a_healthy_file_of_another_run_over_the_range_holds_with_and_without_the_flag_as_in_the_model() {
    let (r, data, merged, released) = healthy_file_over("twin-file-holds");

    let consumer = ConsumerDecl {
        id: ConsumerId(1),
        selection: Selection::All,
        capacity: 100,
    };
    let mut m = Model::new(Config::default(), vec![consumer], T0 + HOUR);
    let ma = model_series(&mut m, "plant/line-1/a");
    m.clock_synchronised = true;
    for k in 0..3 {
        if k == 1 {
            model_series(&mut m, "plant/line-1/b");
        }
        m.ingest(vec![ModelReading::num(ma, T0 + 10 * k, 1.0)])
            .unwrap();
        m.seal_active();
    }
    m.compact(None).unwrap();
    let listed: Vec<FileId> = m
        .disk
        .listed_at(m.disk.latest_epoch())
        .into_iter()
        .filter(|f| m.disk.files[f].class != kvik_model::engine::FileClass::Segment)
        .collect();
    // The model has no definitions file; series b is defined for symmetry and the lower id stands in for D.
    let (mdefs, mdata) = (listed[0], listed[1]);
    for k in 0..3 {
        m.disk.hot.remove(&FileId(k));
    }
    let mmerged = model_copy(&mut m, mdefs);

    let roles = roles(&[&merged], &[mmerged], &["the merge output"]);
    let engine = engine_side(&r, &data, &released, &roles);
    let model = model_side(m, mdata, FileId(0), &roles);
    let holds = Outcome::Refused("FileHolds", "the merge output");
    assert_eq!(
        engine,
        (
            holds,
            Outcome::Refused("FileHolds", "the merge output"),
            None
        )
    );
    assert_eq!(engine, model);
}

/// M is whole on the local disk, whatever became of its copy in the bucket.
#[test]
fn a_file_of_another_run_with_only_a_bucket_finding_holds_the_range_too() {
    for (reason, holds) in [
        (Reason::LostInBucket, true),
        (Reason::DamagedInDeep, true),
        (Reason::DamagedOnCold, false),
    ] {
        let (r, data, merged, _) = healthy_file_over(&format!("bucket-holds-{reason:?}"));
        let q = Quarantine {
            file: merged.clone(),
            reason,
            copy_tried: CopyTried::Deep,
        };
        appender(&r).append(q.to_body(), 15).unwrap();
        let w = Writer::open(&r.config).unwrap();
        damage(&r, &data);
        let got = w.lost_check(call(&data).file, false);
        let held = Err(LostRefusal::FileHolds {
            file_id: merged.file_id,
        });
        assert_eq!(got == held, holds, "{reason:?}: {got:?}");
        w.shutdown().unwrap();
    }
}
