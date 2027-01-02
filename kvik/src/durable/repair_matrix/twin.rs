//! The model's side of the history: the same facts, seals and compactions, its files restated to the store's ranges.

use std::collections::{BTreeMap, BTreeSet};

use kvik_files::desc::FileDescription;
use kvik_model::engine::{
    Config, FileClass, FileId, ManifestOp, ManifestRecord, Model, QuarantineCause, RecordLost,
};
use kvik_model::recovery::{Loss, LossState};
use kvik_model::types::{Kind, Nanos, Position as P, Reading, SECOND, SeriesId, ValueType};

use super::seen::Hidden;
use crate::types::Position;

/// The compacted file of one role on both sides.
#[derive(Clone, Copy, Debug)]
pub(super) struct Twinned {
    pub(super) generation: u32,
    pub(super) file_id: u64,
    pub(super) twin: FileId,
}

/// A listed sealed segment on both sides.
#[derive(Clone, Copy, Debug)]
pub(super) struct TwinSegment {
    pub(super) generation: u32,
    pub(super) file_id: u64,
    pub(super) twin: FileId,
    /// Its first and last positions, as listed.
    pub(super) range: (Position, Position),
    /// A compacted run holds its facts.
    pub(super) covered: bool,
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
    /// The listed segments still on disk, lowest first; only a base whose cases damage one fills it in.
    pub(super) segments: Vec<TwinSegment>,
    /// The ranges recorded lost that the last start read in a live file and found damaged (Q-11334), and the damaged
    /// segments its scan met with no recorded range (Q-12742).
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

/// The epoch of a judgement no record of the store's holds.
const IN_MEMORY: u64 = 0;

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
            segments: Vec::new(),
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

    /// The model's positions of the first and last facts the store holds in `range`.
    pub(super) fn span(&self, range: Hidden) -> (P, P) {
        let mut held = self
            .positions
            .range(range.0.unwrap()..=range.1.unwrap())
            .map(|(_, p)| *p);
        let first = held.next().unwrap();
        (first, held.next_back().unwrap_or(first))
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

    /// Pairs each listed segment with the model's that starts at the same position.
    pub(super) fn pair_segments(&mut self, listed: &[FileDescription]) {
        let d = &self.model.disk;
        let compacted = d.compacted_segments();
        let sealed = |f: &&FileId| d.files[f].class == FileClass::Segment && d.files[f].sealed;
        let sealed: Vec<FileId> = d.hot.iter().filter(sealed).copied().collect();
        assert_eq!(listed.len(), sealed.len());
        for l in listed {
            let (a, z) = l.range.unwrap();
            let range = (Position::new(a.0, a.1), Position::new(z.0, z.1));
            let ends = (self.of(range.0), self.of(range.1));
            let twin = sealed.iter().find(|f| d.span(**f) == Some(ends));
            let twin = *twin.unwrap_or_else(|| panic!("no segment of the model holds {l:?}"));
            self.segments.push(TwinSegment {
                generation: l.generation,
                file_id: l.file_id,
                twin,
                range,
                covered: compacted.contains(&twin),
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

    /// The tries of a copy are kept in memory alone, so a start asks the bucket for every file again.
    pub(super) fn forget_the_run(&mut self) {
        self.answered.clear();
        self.done.clear();
        let d = &mut self.model.disk;
        d.manifest.retain(|r| r.epoch != IN_MEMORY);
        let asked_again = std::mem::take(&mut self.no_copy);
        for f in asked_again.difference(&self.judged) {
            d.judged_lost.remove(f);
        }
        let (kept, seen) = (self.found.iter()).partition(|f| self.judged.contains(f));
        self.found = kept;
        let seen: BTreeSet<FileId> = seen;
        d.bucket.missing.retain(|f| !seen.contains(f));
    }

    /// The model without the judgements only this run's memory holds: what its records show.
    pub(super) fn shown(&self) -> Model {
        let mut m = self.model.clone();
        m.disk.manifest.retain(|r| r.epoch != IN_MEMORY);
        m
    }

    /// The local file of `f` is no longer a clean one to upload again from: a copy a record judged lost is gone.
    pub(super) fn damaged(&mut self, f: FileId) {
        if self.judged.contains(&f) {
            self.model.disk.bucket.missing.insert(f);
            self.model.disk.judged_lost.insert(f);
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
        // A closing record ends a note of `repair_done` (Q-13714).
        let losses = self.model.losses();
        let closed = |l: &&Loss| matches!(l.state, Some(LossState::Closed(_)));
        for l in losses.iter().filter(closed) {
            self.done.remove(&l.identity);
        }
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

    /// This run's tries judged the copy of `f` lost. Of a file recorded lost, the wait runs from now (Q-10377): the
    /// model is given a finding for it, before every other record so that no loss names it.
    pub(super) fn no_copy(&mut self, f: FileId) {
        self.no_copy.insert(f);
        self.answered.remove(&f);
        let d = &mut self.model.disk;
        d.judged_lost.insert(f);
        if d.lost_files().iter().any(|(g, ..)| *g == f) {
            let judged = ManifestRecord {
                epoch: IN_MEMORY,
                at: self.model.wall,
                op: ManifestOp::Quarantine {
                    file: f,
                    cause: QuarantineCause::LostInBucket,
                },
            };
            d.manifest.insert(0, judged);
        }
        self.settle_done();
    }

    /// A `repair_done` made while a copy might still come ends the wait once none does.
    fn settle_done(&mut self) {
        let manual = std::mem::replace(&mut self.model.config.repair.manual, true);
        for id in self.done.clone() {
            // Under manual the model notes the call and closes nothing.
            self.model.repair_done(id).unwrap();
        }
        self.model.config.repair.manual = manual;
    }

    /// The object of `f` was taken out of the bucket.
    pub(super) fn lose(&mut self, f: FileId) {
        self.found.remove(&f);
        self.model.lose_object(f);
    }

    /// A lookup of the check saw the object of `f`.
    pub(super) fn looked_up_present(&mut self, f: FileId) {
        let missing = self.model.disk.bucket.missing.contains(&f);
        self.model.find_object(f);
        if missing && self.no_copy.contains(&f) {
            self.found.insert(f);
            self.model.disk.bucket.missing.insert(f);
        }
    }

    /// The check's pass ended, and with it every count of failed lookups.
    pub(super) fn pass_ended(&mut self) {
        let missing = self.model.disk.bucket.missing.clone();
        for f in self.files.clone() {
            self.model.find_object(f.twin);
        }
        self.model.disk.bucket.missing = missing;
    }

    /// The object of `f` is in the bucket again. The model takes a copy once its object is there; the store, where it
    /// judged the copy lost, once a lookup sees it.
    pub(super) fn find(&mut self, f: FileId) {
        if self.no_copy.contains(&f) || self.judged.contains(&f) {
            self.found.insert(f);
        } else {
            self.model.disk.bucket.missing.remove(&f);
        }
    }

    /// Swaps the copy of `f` in; whether the model did. Its object may be gone since the copy was fetched.
    pub(super) fn restore(&mut self, f: FileId) -> bool {
        let gone = self.model.disk.bucket.missing.remove(&f);
        let swapped = self.swap(f);
        if gone {
            self.model.disk.bucket.missing.insert(f);
        }
        swapped
    }

    fn swap(&mut self, f: FileId) -> bool {
        let of = |c: QuarantineCause| c == QuarantineCause::Damaged;
        let finding = self.findings(f, of).last();
        self.kept.extend(finding.map(|e| (f, e)));
        self.answered.remove(&f);
        if self.model.restore_file(f) {
            return true;
        }
        // A live file whose range, restated, meets a closed loss of its sibling: it holds none of its positions
        // (Q-13106).
        let d = &mut self.model.disk;
        let live = !d.lost_files().iter().any(|(g, ..)| *g == f);
        let swapped = live && d.verified_elsewhere(f) && d.quarantined.remove(&f);
        if swapped {
            d.corrupt.remove(&f);
        }
        swapped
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
        if self.judged.contains(&f) {
            return false;
        }
        let d = &mut self.model.disk;
        // The check judges by its own lookups, whatever the tries of the swap said.
        d.judged_lost.remove(&f);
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
        if self.no_copy.contains(&f) {
            d.judged_lost.insert(f);
        }
        self.judged.extend(judged.iter().copied());
        self.settle_done();
        judged == [f]
    }

    /// The check found the object of `f`, judged lost, in the bucket again.
    pub(super) fn answers_again(&mut self, f: FileId) {
        self.judged.remove(&f);
        self.model.disk.judged_lost.remove(&f);
        if !self.no_copy.contains(&f) {
            self.found.remove(&f);
            self.model.disk.bucket.missing.remove(&f);
        }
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
        let under = |f: &FileId| lost.iter().any(|(g, id, _)| g == f && named(*id));
        let judged = d.manifest.iter().filter_map(|r| match &r.op {
            ManifestOp::Quarantine {
                file,
                cause: QuarantineCause::LostInBucket,
            } if under(file) => Some(r.at),
            _ => None,
        });
        let repair = self.model.config.repair;
        let until = at.chain(judged).max().unwrap() + repair.resend_wait;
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

    /// The first position of `l` as the store reports it: [`Self::first_listed`], unless the file holding it is found
    /// damaged again.
    pub(super) fn first(&self, l: &Loss, state: Option<LossState>) -> Option<P> {
        let d = &self.model.disk;
        let lost = d.lost_files();
        let damaged = d.quarantined.iter().any(|f| {
            let live = !lost.iter().any(|(g, ..)| g == f);
            live && d.span(*f).is_some_and(|(a, _)| Some(a) == l.first)
        });
        if damaged {
            l.first
        } else {
            self.first_listed(l, state)
        }
    }

    /// The first position of `l` in no listed file: that of a file of run 4 swapped back in is left out while its
    /// sibling is lost (Q-11121, Q-12880), or found damaged again before its own copy is in (Q-13684).
    pub(super) fn first_listed(&self, l: &Loss, state: Option<LossState>) -> Option<P> {
        use kvik_model::recovery::Outcome::Restored;
        if let Some(LossState::Copying | LossState::Closed(Restored(_))) = state {
            return l.first;
        }
        let d = &self.model.disk;
        let ids: Vec<P> = l.identities().collect();
        let lost = d.lost_files();
        let still = lost.iter().filter(|(_, id, _)| ids.contains(id));
        let from = still.filter_map(|(f, ..)| Some(d.span(*f)?.0)).min();
        let of_loss = d.files_of_loss(&ids);
        let damaged = of_loss.intersection(&d.quarantined);
        let from = from.or_else(|| damaged.filter_map(|f| Some(d.span(*f)?.0)).min());
        from.max(l.first)
    }

    /// Which of the listed segments is the store's `file_id`.
    pub(super) fn segment(&self, file_id: u64) -> usize {
        let k = self.segments.iter().position(|s| s.file_id == file_id);
        k.unwrap_or_else(|| panic!("no case damages segment {file_id}"))
    }

    /// The segments no compacted run holds that a quarantine record names.
    pub(super) fn quarantined_bare(&self) -> impl Iterator<Item = usize> + '_ {
        let d = &self.model.disk;
        let named = |f: &FileId| d.quarantined.contains(f) && !d.unrecorded.contains(f);
        let bare = move |(_, s): &(usize, &TwinSegment)| !s.covered && named(&s.twin);
        self.segments
            .iter()
            .enumerate()
            .filter(bare)
            .map(|(k, _)| k)
    }

    /// Which of the listed segments is the model's `f`, if it is one.
    pub(super) fn segment_of(&self, f: FileId) -> Option<usize> {
        self.segments.iter().position(|s| s.twin == f)
    }
}
