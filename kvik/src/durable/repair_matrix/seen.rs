//! What the store and the model show, in one form, and the projection: where the two may differ.

use kvik_model::engine::{CorruptionReport as ModelReport, Model, QuarantineCause};

use super::*;

/// Positions of the store a report hides.
pub(super) type Hidden = (Option<Position>, Option<Position>);

/// Whether `range` meets one of `hidden`.
pub(super) fn meets_any(hidden: &[Hidden], range: Hidden) -> bool {
    hidden.iter().any(|h| h.0 <= range.1 && range.0 <= h.1)
}

impl Pair {
    /// Whether `l` is a find that takes in more than its segment lost, with every loss it meets (Q-13122): of a damaged
    /// segment a compacted run holds, which a start with no seed begins at the first position, and of those damaged
    /// right above it; or of one damaged beside another whose loss is recorded.
    pub(super) fn runs_on(&self, l: &LossReport) -> bool {
        let of_a_run = |k: usize| {
            let s = self.segment(k);
            let above = (k..).take_while(|k| self.hurt.contains(k)).last();
            let end = self.segment(above.unwrap()).range.1;
            let over = l.first <= Some(end) && Some(s.range.0) <= l.last;
            s.covered && (over || l.file_id == Some(s.file_id))
        };
        let recorded = self.recorded_lost();
        let over = |(_, a, z): &(_, Position, Position)| l.first <= Some(*z) && Some(*a) <= l.last;
        let past = |k: usize| {
            let end = self.segment(k).range.1;
            l.first <= Some(end) && Some(end) < l.last && recorded.iter().any(over)
        };
        !l.recorded && self.hurt.iter().any(|k| of_a_run(*k) || past(*k))
    }

    /// The ranges of the `reports` that hide others.
    pub(super) fn hidden(&self, reports: &[LossReport]) -> Vec<Hidden> {
        let on = reports.iter().filter(|l| self.runs_on(l));
        on.map(|l| (l.first, l.last)).collect()
    }

    /// Whether a report shows find `l` of the store's process: it is taken for recorded once records name every
    /// region met from the segment it began in on (Q-12743).
    pub(super) fn stands(&self, l: &LossReport) -> bool {
        let recorded = self.recorded_lost();
        let listed = |id: u64| self.twin.segments.iter().any(|s| s.file_id == id);
        let whole = |id: u64| listed(id) || self.unrecorded_cuts() == 0;
        let named = |id: &u64| recorded.iter().any(|(r, ..)| r.file_id == *id) && whole(*id);
        let met = self.w.latch.found_segments();
        met.iter().any(|id| Some(*id) >= l.file_id && !named(id))
    }

    /// How many batches damaged in the open segment no record names.
    pub(super) fn unrecorded_cuts(&self) -> usize {
        let recorded = self.recorded_lost();
        let named = |c: &&Position| !recorded.iter().any(|(_, a, z)| a <= *c && *c <= z);
        self.cut.iter().filter(named).count()
    }

    /// Whether the store is read-only over a manifest that names a finding or a loss: it reads no closing,
    /// acknowledgement or finding of it (Q-13121).
    pub(super) fn unread_records(&self) -> bool {
        !self.tasks.writes && (!self.recorded_lost().is_empty() || self.records_a_finding())
    }

    /// What the store shows, in the model's positions and by role.
    pub(super) fn seen(&self) -> Seen {
        assert_eq!(self.clock.wall().0, self.twin.model.wall);
        let of = |p: Position| self.twin.of(p);
        let reports = settled(|| {
            let (losses, error) = self.w.loss_reports();
            error.map_or(Ok(losses), Err)
        });
        let shown = reports.iter().filter(|l| !self.runs_on(l));
        let mut losses: Vec<SeenLoss> = shown.map(|l| seen_loss(l, &self.twin)).collect();
        losses.sort_by(SeenLoss::order);
        for l in &mut losses {
            self.restate_restored(l);
        }
        let mut requests: Vec<_> = self
            .w
            .resend_requests()
            .iter()
            .map(|r| (self.twin.of(r.identity), of(r.first), of(r.last), r.until.0))
            .collect();
        requests.sort();
        let every = lock(&self.w.acks).every_corruption();
        let numbers = |c: &CorruptionReport| self.finding(c, &every);
        let mut corruptions: Vec<_> = every.iter().map(|(c, seen)| (numbers(c), *seen)).collect();
        corruptions.sort();
        let mut attention: Vec<_> = self
            .w
            .attention()
            .iter()
            .map(|a| match a {
                Alert::Corruption(c) => Asks::Corruption(numbers(c)),
                Alert::StorageSuspect { corruptions, .. } => Asks::StorageSuspect(*corruptions),
                Alert::Fault(_) => Asks::Fault,
                a => panic!("no case raises {a:?}"),
            })
            .collect();
        attention.sort();
        let (level, reasons) = self.projected(&self.w.health());
        Seen {
            losses,
            requests,
            corruptions,
            attention,
            level,
            reasons,
        }
    }

    /// Checks the positions of a loss closed as restored against the store's own files, and gives them as the model
    /// counts them: its two files of run 4 hold every position of their ranges, which overlap (Q-13129).
    fn restate_restored(&self, l: &mut SeenLoss) {
        let Some(ModelState::Closed(ModelOutcome::Restored(n))) = l.state else {
            return;
        };
        let ids: Vec<P> = std::iter::once(l.identity)
            .chain(l.absorbed.iter().copied())
            .collect();
        let d = &self.twin.model.disk;
        let lost = |r: &ManifestRecord| match r.op {
            ManifestOp::FileLost { file, identity, .. } if ids.contains(&identity) => Some(file),
            _ => None,
        };
        let files: BTreeSet<FileId> = d.manifest.iter().filter_map(lost).collect();
        let c = self.catalogue();
        let in_store = |f: &FileId| {
            let layout = c.layout(self.file_ref(self.twin.role_of(*f))).unwrap();
            layout.positions.iter().map(|(_, n)| *n).sum::<u64>()
        };
        assert_eq!(n, files.iter().map(in_store).sum::<u64>(), "{l:?}");
        let held = files.iter().flat_map(|f| d.files[f].entries());
        let held: BTreeSet<P> = held.map(|e| e.position).collect();
        l.state = Some(ModelState::Closed(
            ModelOutcome::Restored(held.len() as u64),
        ));
    }

    /// The store's corruption `c` by its file and its place among that file's findings.
    fn finding(&self, c: &CorruptionReport, every: &[(CorruptionReport, bool)]) -> Finding {
        let name = match &c.id {
            CorruptionId::File {
                kind: k,
                file_id,
                epoch,
            } => {
                let before = every.iter().filter(|(o, _)| match &o.id {
                    CorruptionId::File {
                        kind: j,
                        file_id: f,
                        epoch: e,
                    } => (j, f) == (k, file_id) && e < epoch,
                    _ => false,
                });
                if *k == kind::LOG_SEGMENT {
                    Name::Segment(self.twin.segment(*file_id), before.count())
                } else {
                    assert_eq!(*k, kind::COMPACTED);
                    Name::File(role(&self.twin, *file_id), before.count())
                }
            }
            CorruptionId::Range(p) => Name::Range(self.twin.of(*p)),
            id => panic!("no case makes {id:?}"),
        };
        if let Some(kept) = &c.kept {
            assert!(self.fs.read(&Path::new(DIR).join(kept)).is_some());
        }
        Finding {
            name,
            found_at: c.found_at.0,
            loss: c.loss.map(|p| self.twin.of(p)),
            repaired: c.repaired,
            kept: c.kept.is_some(),
        }
    }

    /// The store's level and reasons. A reason it does not list fails the case: it is either a fault or needs a rule here.
    pub(super) fn projected(&self, h: &Health) -> (Level, BTreeSet<Raised>) {
        let twin = &self.twin;
        let (level, reasons) = match h {
            Health::Ok => (Level::Ok, &[][..]),
            Health::Degraded { reasons } => (Level::Degraded, &reasons[..]),
            Health::ReadOnly { reasons, .. } => (Level::Fatal, &reasons[..]),
            h => panic!("the store is up: {h:?}"),
        };
        // The deliverer waits at a find that runs on, and names the released segment it begins at (Q-13122).
        let under = |f: u64| {
            let mut hurt = self.hurt.iter().map(|k| self.segment(*k));
            hurt.any(|s| s.covered && f < s.file_id)
        };
        let kept = reasons.iter().filter(|r| match r {
            Reason::DataLost(l) => !self.runs_on(l),
            Reason::SegmentUnreadable { file_id } => !under(*file_id),
            _ => true,
        });
        let raised: BTreeSet<Raised> = kept
            .map(|r| match r {
                Reason::DataLost(l) => {
                    Raised::DataLost(twin.of(l.first.unwrap()), twin.of(l.last.unwrap()))
                }
                Reason::StorageSuspect { corruptions, .. } => Raised::StorageSuspect(*corruptions),
                Reason::CompactedFileDamaged { file_id, .. } => {
                    Raised::Damaged(role(twin, *file_id))
                }
                Reason::SegmentDamaged { file_id } => {
                    Raised::SegmentDamaged(twin.segment(*file_id))
                }
                Reason::LocalDataUnreadable {
                    readings: 0,
                    deliveries: 0,
                    evaluations: 0,
                    regions,
                } => Raised::Unread(*regions),
                r => panic!("no rule for {r:?}"),
            })
            .collect();
        let excused = raised.is_empty() && !reasons.is_empty() && level == Level::Degraded;
        (if excused { Level::Ok } else { level }, raised)
    }

    /// What the model shows.
    pub(super) fn seen_twin(&self) -> Seen {
        let (m, shown) = (&self.twin.model, self.twin.shown());
        let all = m.losses();
        let mut requests: Vec<_> = m
            .resend_requests()
            .iter()
            .map(|r| (r.identity, r.last, r.until))
            .chain(all.iter().filter_map(|l| {
                let Some(ModelState::AwaitingResend { until }) = self.twin.guarded(l) else {
                    return None;
                };
                Some((l.identity, l.last?, until))
            }))
            .map(|(id, last, until)| {
                let l = all.iter().find(|l| l.identity == id).unwrap();
                (id, self.twin.first(l, None).unwrap(), last, until)
            })
            .collect();
        requests.sort();
        let (reports, found) = recorded(&shown);
        let finding = |id: Corruption| {
            let c = reports.iter().find(|c| c.id == id).unwrap();
            let name = match id {
                Corruption::File(f, epoch) => {
                    let earlier = |c: &&ModelReport| matches!(c.id, Corruption::File(g, e) if g == f && e < epoch);
                    let n = reports.iter().filter(earlier).count();
                    match self.twin.segment_of(f) {
                        Some(k) => Name::Segment(k, n),
                        None => Name::File(self.twin.role_of(f), n),
                    }
                }
                Corruption::Range(p) => Name::Range(p),
            };
            Finding {
                name,
                found_at: c.at.unwrap(),
                loss: c.loss,
                repaired: repaired(&self.twin, id),
                kept: !c.seen
                    && matches!(id, Corruption::File(f, Some(e)) if self.twin.kept.contains(&(f, e))),
            }
        };
        let mut corruptions: Vec<_> = reports.iter().map(|c| (finding(c.id), c.seen)).collect();
        corruptions.sort();
        let mut attention: Vec<_> = shown
            .attention()
            .iter()
            .filter_map(|a| match a {
                ModelAlert::Corruption(id) => {
                    let recorded = reports.iter().any(|c| c.id == *id);
                    recorded.then(|| Asks::Corruption(finding(*id)))
                }
                ModelAlert::StorageSuspect(n) => {
                    suspect(&shown, *n - found).map(Asks::StorageSuspect)
                }
                // The store's comes from the attached backup's thread (Q-13126).
                ModelAlert::BackupStalled => None,
                ModelAlert::Fault => Some(Asks::Fault),
            })
            .collect();
        attention.sort();
        let (losses, level, reasons) = projected_twin(&self.twin);
        Seen {
            losses,
            requests,
            corruptions,
            attention,
            level,
            reasons,
        }
    }
}

/// The role of the store's file `file_id`.
pub(super) fn role(twin: &Twin, file_id: u64) -> usize {
    let mut files = twin.files.iter();
    files.position(|f| f.file_id == file_id).unwrap()
}

/// What either side shows.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Seen {
    pub(super) losses: Vec<SeenLoss>,
    pub(super) requests: Vec<(P, P, P, i64)>,
    pub(super) corruptions: Vec<(Finding, bool)>,
    pub(super) attention: Vec<Asks>,
    pub(super) level: Level,
    pub(super) reasons: BTreeSet<Raised>,
}

impl Seen {
    /// Leaves out each loss that meets `span`: the store shows it as part of a find that runs on (Q-13122).
    pub(super) fn hide(&mut self, span: (P, P)) {
        let apart = |a: P, z: P| z < span.0 || span.1 < a;
        self.losses
            .retain(|l| apart(l.range.0.unwrap(), l.range.1.unwrap()));
        self.requests.retain(|(_, a, z, _)| apart(*a, *z));
        self.reasons
            .retain(|r| !matches!(r, Raised::DataLost(a, z) if !apart(*a, *z)));
        if self.reasons.is_empty() && self.level == Level::Degraded {
            self.level = Level::Ok;
        }
    }

    /// Leaves out what a read-only store does not read of its manifest (Q-13121): each loss keeps its range.
    pub(super) fn blind(&mut self) {
        for l in &mut self.losses {
            (l.state, l.acknowledged) = (None, false);
        }
        self.requests.clear();
        self.corruptions.clear();
        self.attention.clear();
        self.reasons.clear();
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct SeenLoss {
    pub(super) identity: P,
    pub(super) range: (Option<P>, Option<P>),
    pub(super) kind: String,
    pub(super) cause: String,
    pub(super) recorded: bool,
    pub(super) acknowledged: bool,
    pub(super) absorbed: Vec<P>,
    pub(super) state: Option<ModelState>,
}

impl SeenLoss {
    pub(super) fn order(&self, other: &Self) -> std::cmp::Ordering {
        (self.identity, &self.kind).cmp(&(other.identity, &other.kind))
    }
}

/// A corruption's name on either side: epochs differ, so a finding is known by its place among its file's.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Name {
    File(usize, usize),
    Segment(usize, usize),
    Range(P),
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Finding {
    pub(super) name: Name,
    pub(super) found_at: i64,
    pub(super) loss: Option<P>,
    pub(super) repaired: bool,
    /// The damaged file is kept beside its copy (Q-11113).
    pub(super) kept: bool,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Asks {
    Corruption(Finding),
    StorageSuspect(u32),
    Fault,
}

/// A health reason the two are compared by.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Raised {
    DataLost(P, P),
    StorageSuspect(u32),
    Damaged(usize),
    /// Kept while the damaged segment is listed, its loss closed or not (Q-12736).
    SegmentDamaged(usize),
    /// Regions the start could not read, recorded since or not; the model reads none (Q-11334, Q-12742).
    Unread(u64),
}

/// The model's losses, level and reasons as the store gives them. A quarantined compacted file is
/// `CompactedFileDamaged`, which only degrades, until it is recorded lost (Q-13107). A segment is `SegmentDamaged` from
/// its quarantine record on, unless a compacted run holds its facts; the model's `SyncFailed` is the level of
/// [`Health::ReadOnly`] and no reason (Q-13117).
pub(super) fn projected_twin(twin: &Twin) -> (Vec<SeenLoss>, Level, BTreeSet<Raised>) {
    let (m, shown) = (&twin.model, twin.shown());
    let all = m.losses();
    let mut losses: Vec<SeenLoss> = all
        .iter()
        .map(|l| {
            let mut seen = seen_model_loss(l);
            seen.state = twin.guarded(l).or(seen.state);
            seen.range.0 = twin.first(l, seen.state);
            seen
        })
        .collect();
    let from: BTreeMap<(P, P), P> = (all.iter().zip(&losses))
        .filter_map(|(l, seen)| Some(((l.first?, l.last?), seen.range.0?)))
        .collect();
    losses.sort_by(SeenLoss::order);
    let lost: BTreeSet<FileId> = m.disk.lost_files().iter().map(|l| l.0).collect();
    let raised: BTreeSet<Raised> = shown
        .health()
        .reasons
        .iter()
        .filter_map(|r| match r {
            ModelReason::DataLost(a, z) => Some(Raised::DataLost(from[&(*a, *z)], *z)),
            ModelReason::StorageSuspect(n) => {
                suspect(&shown, *n - recorded(&shown).1).map(Raised::StorageSuspect)
            }
            ModelReason::SyncFailed => None,
            ModelReason::Quarantined(f) if twin.segment_of(*f).is_some() => None,
            ModelReason::Quarantined(f) => {
                (!lost.contains(f)).then(|| Raised::Damaged(twin.role_of(*f)))
            }
            ModelReason::UploadStalled => None,
            r => panic!("no rule for {r:?}"),
        })
        .chain(twin.quarantined_bare().map(Raised::SegmentDamaged))
        .chain((twin.unread > 0).then_some(Raised::Unread(twin.unread)))
        .collect();
    let level = if m.is_read_only() {
        Level::Fatal
    } else if raised.is_empty() {
        Level::Ok
    } else {
        Level::Degraded
    };
    (losses, level, raised)
}

/// The model's corruptions a record names, and how many it lists besides: a damaged region of the open segment that
/// was only found is no corruption (`docs/spec.md` §8 Attention, Q-13108).
fn recorded(m: &Model) -> (Vec<ModelReport>, u32) {
    let (recorded, found): (Vec<_>, Vec<_>) =
        m.corruptions().into_iter().partition(|c| c.at.is_some());
    (recorded, u32::try_from(found.len()).unwrap())
}

/// `n` corruptions, if they make the model's storage suspect.
fn suspect(m: &Model, n: u32) -> Option<u32> {
    (n >= m.config.repair.suspect_after).then_some(n)
}

/// Whether the model's finding `id` no longer stands: a later one of the same cause took its place, or the file, or
/// its copy in the bucket, is whole again and not recorded lost by this finding.
pub(super) fn repaired(twin: &Twin, id: Corruption) -> bool {
    let Corruption::File(f, Some(epoch)) = id else {
        return false;
    };
    let m = &twin.model;
    let mut records = m.disk.manifest.iter().filter(|r| r.epoch == epoch);
    let cause = records.find_map(|r| match r.op {
        ManifestOp::Quarantine { cause, .. } => Some(cause),
        _ => None,
    });
    let open = match cause.unwrap() {
        QuarantineCause::Damaged => m.disk.quarantined.contains(&f),
        QuarantineCause::LostInBucket => twin.judged.contains(&f),
    };
    let stands = open && twin.findings(f, |c| Some(c) == cause).all(|e| e <= epoch);
    let lost = m.disk.lost_files();
    !stands && !lost.iter().any(|(g, _, e)| *g == f && *e == epoch)
}

pub(super) fn seen_loss(l: &LossReport, twin: &Twin) -> SeenLoss {
    let of = |p: Position| twin.of(p);
    let state = |s| match s {
        LossState::Found => ModelState::Found,
        LossState::Copying => ModelState::Copying,
        LossState::AwaitingResend { until } => ModelState::AwaitingResend { until: until.0 },
        LossState::AwaitingOperator => ModelState::AwaitingOperator,
        LossState::Closed(c) => ModelState::Closed(match c {
            Closed::Restored { positions } => ModelOutcome::Restored(positions),
            Closed::ResendEnded => ModelOutcome::ResendEnded,
            Closed::Operator => ModelOutcome::Operator,
        }),
    };
    let identity = twin.of(l.identity);
    let absorbed = l.absorbed.iter().map(|p| twin.of(*p));
    SeenLoss {
        identity,
        range: (l.first.map(of), l.last.map(of)),
        kind: format!("{:?}", l.kind),
        cause: format!("{:?}", l.cause),
        recorded: l.recorded,
        acknowledged: l.acknowledged,
        absorbed: absorbed.filter(|p| *p != identity).collect(),
        state: l.state.map(state),
    }
}

pub(super) fn seen_model_loss(l: &Loss) -> SeenLoss {
    SeenLoss {
        identity: l.identity,
        range: (l.first, l.last),
        kind: format!("{:?}", l.kind),
        cause: format!("{:?}", l.cause),
        recorded: l.recorded,
        acknowledged: l.acknowledged,
        absorbed: l.absorbed.clone(),
        state: l.state,
    }
}
