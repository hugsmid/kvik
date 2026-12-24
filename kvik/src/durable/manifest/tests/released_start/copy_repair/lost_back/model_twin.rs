//! A recorded lost file restored from its copy, beside the reference model stage by stage. The model reads the bucket
//! as answering whenever it holds the object, so states are compared with it reachable only (Q-12877).

use super::*;
use kvik_model::engine::{
    Alert as ModelAlert, Config, FileClass as ModelClass, FileId, Model, RecordLost as ModelLost,
};
use kvik_model::recovery::{
    Loss as ModelLoss, LossKind as ModelKind, LossState as ModelState, Outcome,
};
use kvik_model::types::{
    HOUR, Kind as SeriesKind, MINUTE, Position as ModelPosition, Reading as ModelReading,
    SECOND as MODEL_SECOND, ValueType,
};

const T0: i64 = 1_774_742_400 * MODEL_SECOND;

/// A loss's state, `until` counted from now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Copying,
    AwaitingResend { left: i64 },
    AwaitingOperator,
    Restored(u64),
    Other,
}

/// One side at a stage.
#[derive(Debug, PartialEq, Eq)]
struct Stage {
    state: State,
    /// Whether the lost positions are read.
    read: bool,
    alerts: usize,
    /// Whether health names the loss.
    degraded: bool,
    requests: usize,
}

/// An uploaded segment of three facts, as the engine's file holds three positions.
struct Twin {
    m: Model,
    f: FileId,
    p: Vec<ModelPosition>,
}

impl Twin {
    fn new() -> Self {
        let mut m = Model::new(Config::default(), vec![], T0 + HOUR);
        let s = m
            .define(
                "a/b/c",
                SeriesKind::Gauge,
                ValueType::Number,
                "kW",
                10 * MODEL_SECOND,
            )
            .unwrap();
        m.disk.bucket.reachable = true;
        m.seal_active();
        m.advance(MINUTE);
        let now = m.wall;
        let readings = (0..3)
            .map(|i| ModelReading::num(s, now + i * MODEL_SECOND, 1.0))
            .collect();
        let p = m.ingest(readings).unwrap().positions;
        m.seal_active();
        let f = *m
            .disk
            .hot
            .iter()
            .find(|x| {
                m.disk.files[x].class == ModelClass::Segment
                    && m.disk.files[x].entries().any(|e| e.position == p[0])
            })
            .unwrap();
        assert!(m.upload() > 0);
        Self { m, f, p }
    }

    /// Damages the hot copy and records it lost with the bucket away.
    fn lose(&mut self) {
        self.m.disk.bucket.reachable = false;
        self.m.corrupt_hot(self.f);
        self.m.scrub();
        let call = ModelLost {
            file: self.f,
            abandon_sources: false,
        };
        self.m.record_file_lost(call).unwrap();
        self.m.disk.bucket.reachable = true;
    }

    fn loss(&self) -> ModelLoss {
        let mut v = self.m.losses();
        v.retain(|l| l.kind == ModelKind::DataLost);
        assert_eq!(v.len(), 1, "{v:?}");
        v.remove(0)
    }

    fn stage(&self) -> Stage {
        let l = self.loss();
        let all = self.m.disk.all_entries();
        Stage {
            state: match l.state.unwrap() {
                ModelState::Copying => State::Copying,
                ModelState::AwaitingResend { until } => State::AwaitingResend {
                    left: until - self.m.wall,
                },
                ModelState::AwaitingOperator => State::AwaitingOperator,
                ModelState::Closed(Outcome::Restored(n)) => State::Restored(n),
                _ => State::Other,
            },
            read: self.p.iter().all(|x| all.contains_key(x)),
            alerts: self
                .m
                .attention()
                .iter()
                .filter(|a| matches!(a, ModelAlert::Corruption(_)))
                .count(),
            degraded: !l.acknowledged,
            requests: self.m.resend_requests().len(),
        }
    }
}

fn engine_stage(l: &Lost, whole: &[String]) -> Stage {
    let left = |until: Timestamp| until.0 - l.r.clock.wall().0;
    Stage {
        state: match l.state().unwrap() {
            LossState::Copying => State::Copying,
            LossState::AwaitingResend { until } => State::AwaitingResend { left: left(until) },
            LossState::AwaitingOperator => State::AwaitingOperator,
            LossState::Closed(Closed::Restored { positions }) => State::Restored(positions),
            _ => State::Other,
        },
        read: facts(&open_reader(&l.r)).unwrap() == whole,
        alerts: l.w.attention().len(),
        degraded: has_data_lost(&l.w),
        requests: l.w.resend_requests().len(),
    }
}

/// The bucket answers, but not with the copy yet.
fn answers(l: &Lost) {
    l.source.set(Answer::Retry);
    assert!(matches!(step(&l.w), CopyStep::Waiting { .. }));
}

#[test]
fn a_lost_file_restored_from_its_copy_follows_the_models_states() {
    let mut t = Twin::new();
    let l = lost("back-model-twin");
    // What a reader gives once the file is back, from a store in which its records are written by hand.
    let whole = {
        let run = on(&l.r, l.r.fs.snapshot());
        run.fs.poke(&n_path(&run, &l.f), 0, &l.plain);
        let mut a = appender(&run);
        let epoch = quarantine_epoch(&l.w, &l.f).unwrap();
        for b in back_records(&l.f, epoch) {
            a.append(b, 20).unwrap();
        }
        drop(a);
        facts(&open_reader(&run)).unwrap()
    };

    t.lose();
    answers(&l);
    let copying = engine_stage(&l, &whole);
    assert_eq!(copying.state, State::Copying);
    assert_eq!(copying, t.stage(), "lost, the bucket answering");

    assert!(t.m.restore_file(t.f));
    l.source.set(Answer::Copy);
    assert!(matches!(swap(&l.w), CopyStep::Swapped { .. }));
    let restored = engine_stage(&l, &whole);
    assert_eq!(restored.state, State::Restored(3));
    assert_eq!(restored, t.stage(), "restored");

    t.lose();
    damage(&l.r, &l.f);
    l.w.latch
        .mark_damaged((l.f.generation, l.f.file_id), "a read failed".into());
    l.source.set(Answer::Unreachable);
    give_up(&l.r, &l.w, &l.f);
    answers(&l);
    let again = engine_stage(&l, &whole);
    assert_eq!((again.state, again.alerts), (State::Copying, 2));
    assert_eq!(again, t.stage(), "lost again");

    assert!(t.m.restore_file(t.f));
    l.source.set(Answer::Copy);
    assert!(matches!(swap(&l.w), CopyStep::Swapped { .. }));
    assert_eq!(engine_stage(&l, &whole), t.stage(), "restored again");
    l.w.shutdown().unwrap();
}

/// Q-10377: both count the wait from the judgement. The model records it, the store holds it for this run.
#[test]
fn the_wait_after_the_copy_is_judged_lost_runs_from_the_time_the_model_gives() {
    let mut t = Twin::new();
    let l = lost("back-model-until");
    t.lose();
    // Its damaged local file gone too, the model's loss waits on the object alone.
    t.m.disk.quarantined.remove(&t.f);
    t.m.disk.hot.remove(&t.f);
    t.m.lose_object(t.f);
    let mut judged = Vec::new();
    for _ in 0..3 {
        t.m.advance(5 * MINUTE);
        judged = t.m.check_bucket().unwrap();
        l.r.clock.advance(Duration::from_secs(300));
    }
    assert_eq!(judged, vec![t.f]);
    l.source.set(Answer::Lost);
    assert!(matches!(step(&l.w), CopyStep::NoCopy { .. }));
    let state = |l: &Lost| engine_stage(l, &[]).state;
    let day = DAY.as_nanos() as i64;
    assert_eq!(state(&l), State::AwaitingResend { left: day });
    assert_eq!(state(&l), t.stage().state);
    t.m.advance(HOUR);
    l.r.clock.advance(Duration::from_secs(3_600));
    assert_eq!(state(&l), t.stage().state);
    l.w.shutdown().unwrap();
}
