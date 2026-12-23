//! The model's side of the history: the same facts, seals and compactions, its files restated to the store's ranges.

use std::collections::{BTreeMap, BTreeSet};

use kvik_files::desc::FileDescription;
use kvik_model::engine::{
    Config, FileClass, FileId, ManifestOp, ManifestRecord, Model, QuarantineCause, RecordLost,
};
use kvik_model::recovery::{Loss, LossState};
use kvik_model::types::{Kind, Nanos, Position as P, Reading, SECOND, SeriesId, ValueType};

use crate::types::Position;

/// The compacted file of one role on both sides.
#[derive(Clone, Copy, Debug)]
pub(super) struct Twinned {
    pub(super) generation: u32,
    pub(super) file_id: u64,
    pub(super) twin: FileId,
}

#[derive(Clone)]
pub(super) struct Twin {
    pub(super) model: Model,
    /// The model writes a file a series, the store one a day: the second series holds the odd day of run 4.
    power: [SeriesId; 2],
    note: SeriesId,
    /// The model's position of each of the store's, from the acknowledgements.
    positions: BTreeMap<Position, P>,
    pub(super) files: Vec<Twinned>,
    /// The identities under which the store recorded a file whose range meets a recorded loss's, each with the
    /// identity of the model's loss, which takes the file in (Q-13109).
    pub(super) taken_in: BTreeMap<P, P>,
    /// Losses whose range the last start read in a live file and found damaged (Q-11334).
    pub(super) unread: u64,
    /// Files the bucket answered the last try of, in this run (Q-12877).
    answered: BTreeSet<FileId>,
    /// Files whose copy this run's tries judged lost, with no record: a restart asks again.
    no_copy: BTreeSet<FileId>,
    /// Those of them whose object is in the bucket again: the model learns it at the next start.
    found: BTreeSet<FileId>,
    /// Files whose copy a record says is lost in the bucket, with no copy recorded since.
    pub(super) judged: BTreeSet<FileId>,
    /// The findings a swap of the copy cleared, whose damaged file is kept.
    pub(super) kept: BTreeSet<(FileId, u64)>,
    /// Losses whose stage 2 `repair_done` ended while their copy may still answer, in this run.
    done: BTreeSet<P>,
}

/// The day of run 4 the model keeps in its second series.
const ODD_DAY: i64 = 4;

impl Twin {
    pub(super) fn new(wall: Nanos) -> Self {
        // Its open segment seals only when a case says so, as the store's does.
        let config = Config {
            seal_after_batches: usize::MAX,
            seal_interval: Nanos::MAX,
            ..Config::default()
        };
        let mut model = Model::new(config, Vec::new(), wall);
        let mut series = |name: &str| {
            let value = ValueType::Number;
            let gap = 10 * SECOND;
            model.define(name, Kind::Gauge, value, "kW", gap).unwrap()
        };
        let power = [series("plant/line-1/power"), series("plant/line-1/odd")];
        let note = series("plant/line-1/note");
        Self {
            model,
            power,
            note,
            positions: BTreeMap::new(),
            files: Vec::new(),
            taken_in: BTreeMap::new(),
            unread: 0,
            answered: BTreeSet::new(),
            no_copy: BTreeSet::new(),
            found: BTreeSet::new(),
            judged: BTreeSet::new(),
            kept: BTreeSet::new(),
            done: BTreeSet::new(),
        }
    }

    fn ingest(&mut self, rs: Vec<Reading>, got: &[Position]) {
        let positions = self.model.ingest(rs).unwrap().positions;
        assert_eq!(positions.len(), got.len());
        self.positions
            .extend(got.iter().copied().zip(positions.iter().copied()));
    }

    /// A batch of facts, each with its day and `t`, which the store acknowledged at `got`.
    pub(super) fn batch(&mut self, rows: &[(i64, i64)], got: &[Position]) {
        let rs = rows
            .iter()
            .map(|&(day, t)| Reading::num(self.power[usize::from(day == ODD_DAY)], t, 1.0))
            .collect();
        self.ingest(rs, got);
    }

    /// One text in its own batch.
    pub(super) fn note(&mut self, t: i64, got: &[Position]) {
        self.ingest(vec![Reading::num(self.note, t, 1.0)], got);
    }

    /// The model's position of the store's `p`.
    pub(super) fn of(&self, p: Position) -> P {
        *self
            .positions
            .get(&p)
            .unwrap_or_else(|| panic!("no fact was acknowledged at {p:?}"))
    }

    /// The model's identity of the store's loss `identity`.
    pub(super) fn loss(&self, identity: Position) -> P {
        let p = self.of(identity);
        self.taken_in.get(&p).copied().unwrap_or(p)
    }

    /// Pairs one run's files in the order of their ranges and restates each of the model's to hold every position of
    /// the store's range (Q-13106).
    pub(super) fn pair(&mut self, files: &[FileDescription], twins: &[FileId]) {
        let d = &mut self.model.disk;
        let mut twins = twins.to_vec();
        twins.sort_by_key(|f| d.span(*f));
        assert_eq!(files.len(), twins.len());
        for (file, &twin) in files.iter().zip(&twins) {
            let (a, z) = file.range.unwrap();
            let of = |(g, s): (u32, u64)| self.positions[&Position::new(g, s)];
            let range = of(a)..=of(z);
            let [segment] = d.inputs_of(twin)[..] else {
                panic!("a run of one segment");
            };
            let entries: Vec<_> = d.files[&segment]
                .entries()
                .filter(|e| range.contains(&e.position))
                .cloned()
                .collect();
            let stored = d.files.get_mut(&twin).unwrap();
            stored.batches = vec![entries];
            let hash = stored.hash();
            for r in &mut d.manifest {
                if let ManifestOp::Publish { added, .. } = &mut r.op {
                    for a in added.iter_mut().filter(|a| a.file == twin) {
                        a.hash = hash;
                    }
                }
            }
            self.files.push(Twinned {
                generation: file.generation,
                file_id: file.file_id,
                twin,
            });
        }
    }

    /// Releases the compacted segments below the highest by hand: the model's rule waits for ages a case does not live through.
    pub(super) fn release(&mut self) {
        let d = &mut self.model.disk;
        let mut files: Vec<FileId> = d.compacted_segments().into_iter().collect();
        files.sort_by_key(|f| d.span(*f));
        files.pop();
        assert_eq!(files.len(), 5);
        for f in &files {
            assert_eq!(d.files[f].class, FileClass::Segment);
            d.hot.remove(f);
        }
        let epoch = d.manifest.last().map_or(1, |r| r.epoch + 1);
        d.manifest.push(ManifestRecord {
            epoch,
            at: self.model.wall,
            op: ManifestOp::Residence { files },
        });
    }

    /// The batch of the open segment holding `p`.
    pub(super) fn batch_of(&self, p: P) -> usize {
        let d = &self.model.disk;
        let batches = &d.files[&d.active.unwrap()].batches;
        batches
            .iter()
            .position(|b| b.iter().any(|e| e.position == p))
            .unwrap()
    }

    /// Damages a batch of the open segment while the model runs: `corrupt_open_batch` takes a stopped one only.
    pub(super) fn damage_open(&mut self, batch: usize) {
        let d = &mut self.model.disk;
        let active = d.active.unwrap();
        let lost = std::mem::take(&mut d.files.get_mut(&active).unwrap().batches[batch]);
        let range = (
            lost.first().unwrap().position,
            lost.last().unwrap().position,
        );
        d.damaged.insert((active, batch), range);
    }

    /// The role of the model's file `f`.
    pub(super) fn role_of(&self, f: FileId) -> usize {
        self.files.iter().position(|x| x.twin == f).unwrap()
    }

    /// A start asks the bucket for every file again (Q-10422).
    pub(super) fn forget_the_run(&mut self) {
        self.answered.clear();
        self.done.clear();
        let asked_again = std::mem::take(&mut self.no_copy);
        for f in asked_again.difference(&self.judged) {
            self.model.disk.judged_lost.remove(f);
        }
        for f in std::mem::take(&mut self.found) {
            self.model.disk.bucket.missing.remove(&f);
        }
    }

    /// `f` on the model with no object in its bucket.
    fn without_objects<T>(&mut self, f: impl FnOnce(&mut Model) -> T) -> T {
        let objects = std::mem::take(&mut self.model.disk.bucket.objects);
        let out = f(&mut self.model);
        self.model.disk.bucket.objects = objects;
        out
    }

    /// As on a store with no backup (Q-13127).
    pub(super) fn record_file_lost(&mut self, call: RecordLost) {
        self.without_objects(|m| m.record_file_lost(call)).unwrap();
    }

    /// The bucket answered, or not, a try of `f`.
    pub(super) fn tried(&mut self, f: FileId, answered: bool) {
        if answered {
            self.answered.insert(f);
        } else {
            self.answered.remove(&f);
        }
    }

    /// This run's tries judged the copy of `f` lost.
    pub(super) fn no_copy(&mut self, f: FileId) {
        self.no_copy.insert(f);
        self.model.disk.judged_lost.insert(f);
    }

    /// The object of `f` is in the bucket again. The model forgets its failed lookups only once a lookup sees it.
    pub(super) fn find(&mut self, f: FileId) {
        if self.no_copy.contains(&f) {
            self.found.insert(f);
        } else {
            self.model.disk.bucket.missing.remove(&f);
        }
    }

    /// Swaps the copy of `f` in; whether the model did.
    pub(super) fn restore(&mut self, f: FileId) -> bool {
        let of = |c: QuarantineCause| c == QuarantineCause::Damaged;
        let finding = self.findings(f, of).last();
        self.kept.extend(finding.map(|e| (f, e)));
        self.answered.remove(&f);
        self.model.restore_file(f)
    }

    /// The epochs of the findings of `f` of a cause `of` takes, oldest first.
    pub(super) fn findings(
        &self,
        f: FileId,
        of: impl Fn(QuarantineCause) -> bool,
    ) -> impl Iterator<Item = u64> {
        let epoch = |r: &ManifestRecord| match r.op {
            ManifestOp::Quarantine { file, cause } if file == f && of(cause) => Some(r.epoch),
            _ => None,
        };
        let epochs: Vec<u64> = self.model.disk.manifest.iter().filter_map(epoch).collect();
        epochs.into_iter()
    }

    /// One lookup of the check of the bucket that found the object of `f` absent; whether it judged it lost. A
    /// damaged local file is the operator's to give up (Q-13128): the lost ranges the model adds are dropped.
    pub(super) fn looked_up_absent(&mut self, f: FileId) -> bool {
        let d = &mut self.model.disk;
        let before = d.manifest.len();
        let judged_lost = &d.judged_lost;
        let others: BTreeSet<FileId> = (d.bucket.missing.iter().copied())
            .filter(|g| *g != f && !judged_lost.contains(g))
            .collect();
        d.bucket.missing.retain(|g| !others.contains(g));
        let judged = self.model.check_bucket().unwrap();
        let d = &mut self.model.disk;
        d.bucket.missing.extend(others);
        let added = d.manifest.split_off(before);
        let kept = |r: &ManifestRecord| !matches!(r.op, ManifestOp::LostRange { .. });
        d.manifest.extend(added.into_iter().filter(kept));
        self.judged.extend(judged.iter().copied());
        judged == [f]
    }

    /// The check found the object of `f`, judged lost, in the bucket again.
    pub(super) fn answers_again(&mut self, f: FileId) {
        self.judged.remove(&f);
        self.model.disk.judged_lost.remove(&f);
    }

    /// The store's state of `l`, which the model calls `Copying`, unless the bucket answered the last try for a file
    /// still lost under it (Q-12877).
    pub(super) fn guarded(&self, l: &Loss) -> Option<LossState> {
        if l.state != Some(LossState::Copying) {
            return None;
        }
        let d = &self.model.disk;
        let named = |id: P| l.identities().any(|i| i == id);
        let lost = d.lost_files();
        if lost
            .iter()
            .any(|(f, id, _)| named(*id) && self.answered.contains(f))
        {
            return None;
        }
        let records = d.lost_records();
        let at = records.iter().filter(|r| named(r.identity)).map(|r| r.at);
        let repair = self.model.config.repair;
        let until = at.max().unwrap() + repair.resend_wait;
        let ended =
            repair.resend_wait == 0 || until <= self.model.wall || self.done.contains(&l.identity);
        Some(if ended {
            LossState::AwaitingOperator
        } else {
            LossState::AwaitingResend { until }
        })
    }

    pub(super) fn repair_done(&mut self, identity: P) {
        let losses = self.model.losses();
        let guarded = |l: &Loss| l.identity == identity && self.guarded(l).is_some();
        if losses.iter().any(guarded) {
            self.done.insert(identity);
        }
        self.model.repair_done(identity).unwrap();
    }

    /// A loss whose copy may come and whose bucket is silent is the operator's to close, which the model leaves open.
    pub(super) fn acknowledge_losses(&mut self, ids: &[P]) {
        let losses = self.model.losses();
        let guarded = |id: &P| {
            let of = |l: &&Loss| l.identities().any(|i| i == *id);
            losses.iter().filter(of).any(|l| self.guarded(l).is_some())
        };
        let (silent, other): (Vec<P>, Vec<P>) = ids.iter().partition(|id| guarded(id));
        self.model.acknowledge_losses(&other).unwrap();
        self.without_objects(|m| m.acknowledge_losses(&silent))
            .unwrap();
    }
}
