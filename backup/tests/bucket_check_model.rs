//! Histories of objects lost, lagging in listings and healed, of a bucket that stops answering and of restarts, with
//! the check's judgements against the model's `check_bucket`. One model per file is told what each lookup of that file
//! met; the check must record exactly what the model judges, and no finding rests on a listing.

mod check_support;
mod upload_support;

use std::collections::VecDeque;
use std::time::Duration;

use check_support::*;
use kvik_backup::check::CheckStep;
use kvik_backup::fake::SinkFault;
use kvik_backup::keys::Keys;
use kvik_files::desc::FileRef;
use kvik_files::quarantine::Reason;
use kvik_model::engine::{Config, FileClass, FileId, Model};
use kvik_model::types::{HOUR, Kind, Reading, SECOND, ValueType};
use proptest::prelude::*;
use upload_support::{ID, T0};

const FILES: usize = 3;
/// The one on no local disk.
const EVICTED: usize = 1;

#[derive(Clone, Debug)]
enum Op {
    Lose(usize),
    Lag(usize),
    Heal(usize),
    Answers(bool),
    Descriptor(bool),
    Wait(u32),
    Restart,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (0..FILES).prop_map(Op::Lose),
        2 => (0..FILES).prop_map(Op::Lag),
        1 => (0..FILES).prop_map(Op::Heal),
        1 => proptest::bool::weighted(0.7).prop_map(Op::Answers),
        1 => proptest::bool::weighted(0.7).prop_map(Op::Descriptor),
        8 => (1u32..15).prop_map(Op::Wait),
        1 => Just(Op::Restart),
    ]
}

/// A model store with one uploaded segment.
fn modelled(local: bool) -> (Model, FileId) {
    let mut m = Model::new(Config::default(), vec![], T0 + HOUR);
    let s = m
        .define(
            "plant/line-1/power",
            Kind::Gauge,
            ValueType::Number,
            "kW",
            10 * SECOND,
        )
        .unwrap();
    m.disk.bucket.reachable = true;
    m.seal_active();
    let at = m.ingest(vec![Reading::num(s, m.wall, 1.0)]).unwrap();
    m.seal_active();
    let holds = |f: &&FileId| {
        let file = &m.disk.files[*f];
        file.class == FileClass::Segment && file.entries().any(|e| e.position == at.positions[0])
    };
    let f = *m.disk.hot.iter().find(holds).unwrap();
    assert!(m.upload() > 0);
    if !local {
        m.disk.hot.remove(&f);
    }
    (m, f)
}

struct History {
    r: Run,
    models: Vec<(Model, FileId)>,
    objects: Vec<Vec<u8>>,
    descriptor: Vec<u8>,
    answers: bool,
    noted: usize,
    /// Files the models judged and the check has not recorded yet.
    owed: VecDeque<FileRef>,
    judged: usize,
}

impl History {
    fn new(spacing: u32) -> Self {
        let mut r = Run::new(FILES, every(MIN * spacing));
        r.cfg.period = MIN;
        r.evict(EVICTED);
        r.restart();
        let all = r.h.sink.mem.objects();
        Self {
            models: (0..FILES).map(|i| modelled(i != EVICTED)).collect(),
            objects: (0..FILES).map(|i| all[&r.key(i)].clone()).collect(),
            descriptor: all[&Keys::new(ID).store()].clone(),
            answers: true,
            noted: 0,
            owed: VecDeque::new(),
            judged: 0,
            r,
        }
    }

    /// Tells each model what the lookups since the last call met.
    fn tell(&mut self) {
        let calls = self.r.sink.calls.lock().unwrap().clone();
        let there = self.r.h.sink.mem.objects();
        let answers = self.answers && there.contains_key(&Keys::new(ID).store());
        for (_, call, key) in calls.into_iter().skip(self.noted) {
            self.noted += 1;
            let Some(i) = (0..FILES).find(|i| self.r.key(*i) == key) else {
                continue;
            };
            let (m, f) = &mut self.models[i];
            let judged = i == EVICTED && !m.losses().is_empty();
            if call != Call::Stat || judged {
                continue;
            }
            let at = T0 + HOUR + self.r.now.as_nanos() as i64;
            m.advance(at - m.wall);
            m.disk.bucket.reachable = if there.contains_key(&key) {
                self.answers
            } else {
                answers
            };
            if there.contains_key(&key) && self.answers {
                m.find_object(*f);
            } else {
                m.lose_object(*f);
            }
            if !m.check_bucket().unwrap().is_empty() {
                self.owed.push_back(self.r.file(i).file_ref());
            }
        }
    }

    fn upload(&mut self) {
        let store = Keys::new(ID).store();
        if self.answers && self.r.h.sink.mem.objects().contains_key(&store) {
            self.r.upload();
        }
    }

    fn run(&mut self, end: Duration) -> Result<(), TestCaseError> {
        loop {
            let step = self.r.step();
            self.tell();
            let wait = match step {
                CheckStep::Judged { file, reason } => {
                    prop_assert_eq!(reason, Reason::LostInBucket);
                    prop_assert_eq!(self.owed.pop_front(), Some(file));
                    self.judged += 1;
                    self.upload();
                    continue;
                }
                CheckStep::Retry { after } => after,
                CheckStep::Idle { .. } => MIN,
                CheckStep::Failed(e) => return Err(TestCaseError::fail(e.to_string())),
                _ => continue,
            };
            prop_assert!(self.owed.is_empty(), "judged and not recorded");
            if self.r.now + wait > end {
                self.r.now = end;
                return Ok(());
            }
            self.r.now += wait;
        }
    }

    fn apply(&mut self, o: &Op) -> Result<(), TestCaseError> {
        let store = Keys::new(ID).store();
        let mem = self.r.h.sink.mem.clone();
        match o {
            Op::Lose(i) => mem.remove(&self.r.key(*i)),
            Op::Lag(i) => mem.fault(&self.r.key(*i), Some(SinkFault::Lagging)),
            Op::Heal(i) => {
                mem.fault(&self.r.key(*i), None);
                mem.set(&self.r.key(*i), &self.objects[*i]);
            }
            Op::Answers(on) => {
                self.answers = *on;
                self.r.h.kill_sink_from((!on).then_some(0));
            }
            Op::Descriptor(true) => mem.set(&store, &self.descriptor),
            Op::Descriptor(false) => mem.remove(&store),
            Op::Wait(n) => return self.run(self.r.now + MIN * *n),
            Op::Restart => {
                self.r.restart();
                for (m, _) in &mut self.models {
                    m.restart();
                }
            }
        }
        self.upload();
        Ok(())
    }
}

/// The history on both sides, then a healed bucket and enough time; how many files were judged.
fn play(spacing: u32, ops: &[Op]) -> Result<usize, TestCaseError> {
    let mut h = History::new(spacing);
    for o in ops {
        h.apply(o)?;
    }
    h.apply(&Op::Answers(true))?;
    h.apply(&Op::Descriptor(true))?;
    h.run(h.r.now + MIN * 120)?;
    prop_assert_eq!(h.r.findings().len(), h.judged);
    let range = !h.models[EVICTED].0.losses().is_empty();
    prop_assert_eq!(h.r.losses().len(), usize::from(range));
    for i in (0..FILES).filter(|i| *i != EVICTED || !range) {
        prop_assert!(h.r.verified(i), "file {} is copied in the end", i);
        prop_assert!(h.r.h.sink.mem.objects().contains_key(&h.r.key(i)));
    }
    Ok(h.judged)
}

proptest! {
    #[test]
    fn the_check_records_what_the_model_judges_for_any_history(
        spacing in 1u32..12,
        ops in proptest::collection::vec(op(), 1..40),
    ) {
        play(spacing, &ops)?;
    }
}

/// The histories reach a judgement of a local file and of the evicted one.
#[test]
fn a_history_with_two_objects_lost_judges_both() {
    let ops = [Op::Lose(0), Op::Lose(EVICTED), Op::Lag(2), Op::Wait(14)];
    assert_eq!(play(5, &ops).unwrap(), 2);
}
