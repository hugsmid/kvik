//! The engine's release check and file-lost check against the reference model on generated histories
//! (`release-under-file-loss-2` 5; Q-8012). The model drives; after every op its manifest is mirrored into a
//! catalogue (`common/model_mirror.rs`) and both sides are asked the same questions (5.3). Neither side is trusted:
//! a disagreement is read against `spec.md` §7 and §8, the wrong side fixed and the history pinned here.

#[path = "common/model_mirror.rs"]
mod model_mirror;

use std::cell::RefCell;
use std::collections::BTreeSet;

use kvik_files::damage::Damaged;
use kvik_files::desc::FileRef;
use kvik_files::lost::{Refused, lost_range_check_with};
use kvik_model::engine::{Config, FileClass, FileId, LostRefusal, Model, RecordLost};
use kvik_model::registry::SeriesOptions;
use kvik_model::types::{HOUR, Kind, Nanos, Reading, SECOND, SeriesId, ValueType};
use model_mirror::{Mirror, layout_positions, mirror, pair, verdict_class};
use proptest::prelude::*;
use proptest::test_runner::{Config as RunConfig, RngAlgorithm, RngSeed, TestRng, TestRunner};

const T0: Nanos = 1_774_742_400 * SECOND;
const DAY: Nanos = 24 * HOUR;

#[derive(Clone, Copy, Debug)]
enum Op {
    Ingest(u8, u8),
    Seal,
    Compact,
    Merge,
    RemoveRetired,
    Corrupt(u8),
    Scrub,
    LostCheck(u8, bool),
    RecordLost(u8, bool),
    FileBack(u8),
    Advance(Nanos),
    Synced(bool),
    Release,
    Restart,
    LogLoss(u8),
    AckLogLoss(u8),
    GapLoss(u8),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (0u8..2, 1u8..4).prop_map(|(s, n)| Op::Ingest(s, n)),
        4 => Just(Op::Seal),
        3 => Just(Op::Compact),
        2 => Just(Op::Merge),
        2 => Just(Op::RemoveRetired),
        1 => any::<u8>().prop_map(Op::Corrupt),
        1 => Just(Op::Scrub),
        1 => (any::<u8>(), any::<bool>()).prop_map(|(k, a)| Op::LostCheck(k, a)),
        3 => (any::<u8>(), any::<bool>()).prop_map(|(k, a)| Op::RecordLost(k, a)),
        1 => any::<u8>().prop_map(Op::FileBack),
        6 => prop_oneof![1 => Just(HOUR), 1 => Just(DAY), 3 => Just(8 * DAY)].prop_map(Op::Advance),
        1 => prop_oneof![4 => Just(true), 1 => Just(false)].prop_map(Op::Synced),
        6 => Just(Op::Release),
        1 => Just(Op::Restart),
        1 => (0u8..64).prop_map(Op::LogLoss),
        1 => any::<u8>().prop_map(Op::AckLogLoss),
        1 => any::<u8>().prop_map(Op::GapLoss),
    ]
}

/// What the run reached, so the property cannot pass empty (5.3's floors).
#[derive(Debug, Default)]
struct Cover {
    calls: u64,
    merges: u64,
    released: u64,
    abandoning_passed: u64,
    inputs_held: u64,
    log_holds: u64,
    file_holds: u64,
    flag_refused_for_source: u64,
    released_under_loss: u64,
    gap_losses: u64,
    gap_published: u64,
    gap_released: u64,
    held_only_by_loss: u64,
    restart_then_release: u64,
    released_over_log_loss: u64,
    d4: u64,
    log_scoped_over_lost_file: u64,
    whole_segment_losses: u64,
    files_back: u64,
}

struct Run {
    m: Model,
    series: [SeriesId; 2],
    t: Nanos,
    started: Nanos,
    abandoned: BTreeSet<FileId>,
    restarted_since_call: bool,
}

fn define(m: &mut Model, name: &str) -> SeriesId {
    m.define_with(
        name,
        Kind::Gauge,
        ValueType::Number,
        "degC",
        10 * SECOND,
        SeriesOptions::expected(SECOND),
    )
    .unwrap()
}

impl Run {
    fn new() -> Self {
        let cfg = Config {
            merge_threshold: 1,
            release_after: 7 * DAY,
            grace: HOUR,
            release: true,
            ..Config::default()
        };
        let mut m = Model::new(cfg, Vec::new(), T0);
        let series = [
            define(&mut m, "plant/line-1/a"),
            define(&mut m, "plant/line-1/b"),
        ];
        m.clock_synchronised = true;
        let started = m.mono;
        Self {
            m,
            series,
            t: T0,
            started,
            abandoned: BTreeSet::new(),
            restarted_since_call: false,
        }
    }

    fn compacted(&self, k: u8) -> Option<FileId> {
        let d = &self.m.disk;
        let listed: Vec<FileId> = d
            .listed_at(d.latest_epoch())
            .into_iter()
            .filter(|f| d.files[f].class != FileClass::Segment)
            .collect();
        (!listed.is_empty()).then(|| listed[k as usize % listed.len()])
    }

    /// A corrupt listed compacted file if there is one, so a call is mostly made on a file already found damaged.
    fn corrupt_or_any(&self, k: u8) -> Option<FileId> {
        let d = &self.m.disk;
        let corrupt: Vec<FileId> = d
            .listed_at(d.latest_epoch())
            .into_iter()
            .filter(|f| d.files[f].class != FileClass::Segment && d.corrupt.contains(f))
            .collect();
        if corrupt.is_empty() {
            self.compacted(k)
        } else {
            Some(corrupt[k as usize % corrupt.len()])
        }
    }

    fn sealed_local(&self) -> Vec<FileId> {
        let d = &self.m.disk;
        d.hot
            .iter()
            .copied()
            .filter(|f| d.files[f].class == FileClass::Segment && d.files[f].sealed)
            .collect()
    }

    /// A segment whose span holds fewer entries than positions: its compaction publishes a `left_out` entry.
    fn gapped(&self, f: FileId) -> bool {
        let d = &self.m.disk;
        d.files[&f].class == FileClass::Segment
            && d.span(f).is_some_and(|(a, b)| {
                a.generation == b.generation
                    && b.sequence - a.sequence + 1 > d.files[&f].entries().count() as u64
            })
    }

    fn view(&self) -> Mirror {
        mirror(&self.m, self.m.mono - self.started)
    }

    fn apply(&mut self, op: Op, cover: &mut Cover) {
        match op {
            Op::Ingest(s, n) => {
                for _ in 0..n {
                    self.t = (self.t + SECOND).max(self.m.wall);
                    let _ = self
                        .m
                        .ingest(vec![Reading::num(self.series[s as usize], self.t, 1.0)]);
                }
            }
            Op::Seal => self.m.seal_active(),
            Op::Compact => {
                let n = self.m.disk.manifest.len();
                let _ = self.m.compact(None);
                cover.gap_published += self.m.disk.manifest[n..]
                    .iter()
                    .filter(|r| match &r.op {
                        kvik_model::engine::ManifestOp::Publish { added, retired, .. } => added
                            .iter()
                            .flat_map(|a| a.from.iter())
                            .chain(retired)
                            .any(|f| self.gapped(*f)),
                        _ => false,
                    })
                    .count() as u64;
            }
            Op::Merge => {
                if self.m.merge_chunks(None).is_ok_and(|v| !v.is_empty()) {
                    cover.merges += 1;
                }
            }
            Op::RemoveRetired => {
                self.m.remove_retired();
            }
            Op::Corrupt(k) => {
                if let Some(f) = self.compacted(k) {
                    self.m.corrupt_hot(f);
                }
            }
            Op::Scrub => {
                self.m.scrub();
            }
            Op::LostCheck(k, abandon) => {
                if let Some(f) = self.compacted(k) {
                    self.compare_call(f, abandon, cover);
                }
            }
            Op::RecordLost(k, abandon) => {
                if let Some(f) = self.corrupt_or_any(k) {
                    self.m.disk.corrupt.insert(f);
                    let before = self.compare_call(f, abandon, cover);
                    let got = self.m.record_file_lost(RecordLost {
                        file: f,
                        abandon_sources: abandon,
                    });
                    if let (Ok(a), Some(Ok(_))) = (&got, before) {
                        self.abandoned.extend(a.segments.iter().copied());
                        self.restarted_since_call = false;
                        self.after_record(f);
                    }
                }
            }
            // The bucket holds the copy for the swap only: these histories have no backup. A lost file is swapped only
            // while its retired name is on disk, which the store always keeps and the model may remove.
            Op::FileBack(k) => {
                let d = &self.m.disk;
                let lost: Vec<FileId> = d
                    .lost_files()
                    .into_iter()
                    .map(|(f, ..)| f)
                    .filter(|f| d.hot.contains(f))
                    .collect();
                if lost.is_empty() {
                    return;
                }
                let f = lost[k as usize % lost.len()];
                let Some(hash) = self.m.disk.manifest_hash(f) else {
                    return;
                };
                let copy = self.m.disk.files[&f].clone();
                self.m.disk.bucket.objects.insert(f, (hash, copy));
                let back = self.m.restore_file(f);
                self.m.disk.bucket.objects.remove(&f);
                if back {
                    let v = self.view();
                    let r = pair(&self.m, f);
                    assert!(!v.c.is_lost_file(r) && v.c.file(r).unwrap().is_live());
                    cover.files_back += 1;
                }
            }
            Op::Advance(d) => self.m.advance(d),
            Op::Synced(b) => self.m.clock_synchronised = b,
            Op::Release => self.compare_release(cover),
            Op::Restart => {
                self.m.crash();
                self.m.restart();
                self.started = self.m.mono;
                self.restarted_since_call = true;
            }
            // Rare: a log-scoped loss holds its segment until acknowledged (K-3 R-2).
            Op::LogLoss(j) if j >= 8 => {}
            Op::LogLoss(j) => {
                let segs = self.sealed_local();
                if segs.is_empty() {
                    return;
                }
                let s = segs[j as usize % segs.len()];
                let Some((a, b)) = self.m.disk.span(s) else {
                    return;
                };
                push_log_loss(&mut self.m, a, b);
                cover.whole_segment_losses += 1;
            }
            // A sealed segment compacted with a gap (K-3 C-1): one inner entry lost and recorded, the rest kept.
            Op::GapLoss(j) => {
                let done = self.m.disk.compacted_segments();
                let segs: Vec<FileId> = self
                    .sealed_local()
                    .into_iter()
                    .filter(|f| !done.contains(f))
                    .filter(|f| {
                        let mut p: Vec<_> =
                            self.m.disk.files[f].entries().map(|e| e.position).collect();
                        p.sort();
                        p.len() >= 3 && p[0].generation == p[p.len() - 1].generation
                    })
                    .collect();
                if segs.is_empty() {
                    return;
                }
                let s = segs[j as usize % segs.len()];
                let file = self.m.disk.files.get_mut(&s).unwrap();
                let mut p: Vec<_> = file.entries().map(|e| e.position).collect();
                p.sort();
                let lost = p[1 + j as usize % (p.len() - 2)];
                for b in &mut file.batches {
                    b.retain(|e| e.position != lost);
                }
                file.batches.retain(|b| !b.is_empty());
                push_log_loss(&mut self.m, lost, lost);
                cover.gap_losses += 1;
            }
            Op::AckLogLoss(j) => {
                let open: Vec<_> = self
                    .m
                    .disk
                    .log_losses()
                    .into_iter()
                    .filter(|(_, l)| !l.acknowledged)
                    .collect();
                let Some((identity, l)) = open.get(usize::from(j / 4) % open.len().max(1)) else {
                    return;
                };
                let next = |p: kvik_model::types::Position| kvik_model::types::Position {
                    sequence: p.sequence + 1,
                    ..p
                };
                // Forms 2 and 3 must leave the loss open: another identity's range, or one clipped at its start. Only
                // acknowledgements `acknowledge_losses` can write: a recorded identity, with a range that starts at or
                // below it as every range reported under it does (spec §8 Acknowledging a loss; Q-12412).
                let recorded = self.m.disk.log_losses();
                let (identity, from, to) = match j % 4 {
                    2 if recorded.contains_key(&next(*identity)) => (next(*identity), l.from, l.to),
                    3 if next(l.from) <= *identity => {
                        (*identity, next(l.from), l.to.max(next(l.from)))
                    }
                    2 | 3 => return,
                    _ => (*identity, l.from, l.to),
                };
                push_ack(&mut self.m, identity, from, to);
            }
        }
    }

    /// 5.3's call comparison; returns the model's answer when both sides were asked.
    fn compare_call(
        &self,
        f: FileId,
        abandon: bool,
        cover: &mut Cover,
    ) -> Option<Result<(), LostRefusal>> {
        let d = &self.m.disk;
        let model = self.m.lost_check(f, abandon);
        if !d.corrupt.contains(&f) || d.span(f).is_none() {
            return None;
        }
        cover.calls += 1;
        let v = self.view();
        let (a, b) = d.span(f).unwrap();
        let damaged = Damaged::local(
            v.quarantined.iter().copied().chain([pair(&self.m, f)]),
            &v.c,
        );
        let engine = lost_range_check_with(
            &v.c,
            (a.generation, a.sequence),
            (b.generation, b.sequence),
            &v.local_refs,
            &damaged,
            &v.on_disk,
            abandon,
        );
        let ids = |r: &[FileRef]| r.iter().map(|x| FileId(x.file_id)).collect::<Vec<_>>();
        match (&model, &engine) {
            (Ok(m), Ok(e)) => {
                assert_eq!(m.segments, ids(&e.segments), "abandoned segments of {f:?}");
                assert_eq!(m.kept_inputs, ids(&e.inputs), "kept inputs of {f:?}");
                if abandon && !(m.segments.is_empty() && m.kept_inputs.is_empty()) {
                    cover.abandoning_passed += 1;
                }
            }
            (Err(r), Err(e)) => {
                let same = match (r, e) {
                    // Q-9263: the store names the first input its walk meets, the model the lowest.
                    (LostRefusal::InputsHeld(_), Refused::InputsHeld(_)) => true,
                    (LostRefusal::LogHolds(x), Refused::LogHolds(y))
                    | (LostRefusal::FileHolds(x), Refused::FileHolds(y)) => x.0 == y.file_id,
                    (LostRefusal::RangeUnsupported, Refused::Empty)
                    | (LostRefusal::NotCompacted, Refused::NotDamaged) => true,
                    _ => false,
                };
                assert!(same, "call on {f:?}: model {r:?}, engine {e:?}");
                match r {
                    LostRefusal::InputsHeld(_) => cover.inputs_held += 1,
                    LostRefusal::LogHolds(_) => cover.log_holds += 1,
                    LostRefusal::FileHolds(_) => cover.file_holds += 1,
                    _ => {}
                }
                if abandon && matches!(r, LostRefusal::InputsHeld(_) | LostRefusal::LogHolds(_)) {
                    cover.flag_refused_for_source += 1;
                }
            }
            _ => panic!("call on {f:?}: model {model:?}, engine {engine:?}"),
        }
        Some(model.map(|_| ()))
    }

    /// M-4 and the lost file's record: range = the file's span, positions = the model's lost positions in it.
    fn after_record(&self, f: FileId) {
        let v = self.view();
        let r = pair(&self.m, f);
        let l =
            v.c.lost_files()
                .find(|l| l.file == r)
                .expect("the call names the file lost");
        let (a, b) = self.m.disk.span(f).unwrap();
        assert_eq!(
            (l.record.first, l.record.last),
            ((a.generation, a.sequence), (b.generation, b.sequence))
        );
        let lost = self.m.disk.files[&f]
            .entries()
            .filter(|e| self.m.disk.is_lost(e.position))
            .count() as u64;
        assert_eq!(l.positions, lost, "positions of lost file {f:?}");
        assert_eq!(layout_positions(&self.m, f, a.generation), lost);
        assert_eq!(
            v.c.lost_file_positions(a.generation),
            self.lost_file_positions(a.generation)
        );
    }

    fn lost_file_positions(&self, g: u32) -> u64 {
        self.m
            .disk
            .lost_files()
            .iter()
            .map(|(f, ..)| layout_positions(&self.m, *f, g))
            .sum()
    }

    /// Q-9320's shape: the model holds by a log-scoped range though lost files name every lost position.
    fn log_scoped_over_lost_file(&mut self, s: FileId) -> bool {
        let d = &self.m.disk;
        d.files[&s]
            .entries()
            .all(|e| !d.is_lost(e.position) || d.file_scoped(e.position))
            && self
                .m
                .release_holds(s)
                .contains(&kvik_model::engine::Held::Lost)
    }

    /// 5.3 after every op: each local sealed segment's verdict.
    fn compare_checks(&mut self, cover: &mut Cover) {
        let v = self.view();
        for s in self.sealed_local() {
            let engine = v.check(&self.m, s, &v.local);
            let model = self.m.release_holds(s);
            match &engine {
                Ok(r) => {
                    assert!(
                        model.is_empty(),
                        "{s:?}: engine releases, model holds {model:?}"
                    );
                    let span = self.m.disk.span(s).unwrap();
                    let meets = self
                        .m
                        .disk
                        .lost_files()
                        .iter()
                        .any(|(l, ..)| self.m.disk.meets(*l, span));
                    assert_eq!(r.under_file_loss(), meets, "{s:?}: under file loss");
                }
                Err(h) => {
                    let allowed = verdict_class(h).unwrap_or_else(|| panic!("{s:?}: engine {h:?}"));
                    assert!(
                        allowed.iter().any(|a| model.contains(a)),
                        "{s:?}: engine {h:?}, model {model:?}"
                    );
                    if *h == kvik_files::release::Held::Hold && self.held_only_by_loss(s) {
                        cover.held_only_by_loss += 1;
                    }
                }
            }
            if self.d4(s) {
                cover.d4 += 1;
            }
            if self.log_scoped_over_lost_file(s) {
                cover.log_scoped_over_lost_file += 1;
            }
        }
    }

    fn held_only_by_loss(&self, s: FileId) -> bool {
        let d = &self.m.disk;
        let span = d.span(s).unwrap();
        let ra = self.m.config.release_after;
        d.lost_files()
            .iter()
            .filter(|(l, ..)| d.meets(*l, span))
            .filter_map(|(l, ..)| d.lost_at(*l))
            .any(|t| self.m.wall < t + ra)
            && d.files[&s].sealed_at.is_some_and(|t| self.m.wall >= t + ra)
            && d.listed_at(d.latest_epoch()).iter().all(|h| {
                d.files[h].class == FileClass::Segment
                    || !d.meets(*h, span)
                    || d.manifest.iter().rev().any(|r| {
                        matches!(&r.op, kvik_model::engine::ManifestOp::Publish { added, .. }
                            if added.iter().any(|a| a.file == *h))
                            && self.m.wall >= r.at + ra
                    })
            })
    }

    /// D-4: a live holder meets the segment's span and holds none of its positions.
    fn d4(&self, s: FileId) -> bool {
        let d = &self.m.disk;
        let span = d.span(s).unwrap();
        let mine: BTreeSet<_> = d.files[&s].entries().map(|e| e.position).collect();
        d.listed_at(d.latest_epoch()).iter().any(|h| {
            d.files[h].class != FileClass::Segment
                && d.meets(*h, span)
                && d.files[h].entries().all(|e| !mine.contains(&e.position))
        })
    }

    /// 5.3 at `Release`: the model's set equals the engine's, asked lowest first.
    fn compare_release(&mut self, cover: &mut Cover) {
        let v = self.view();
        let mut local = v.local.clone();
        let mut engine = Vec::new();
        let mut under = 0;
        for s in self.sealed_local() {
            if let Ok(r) = v.check(&self.m, s, &local) {
                local.remove(&s.0);
                engine.push(s);
                under += u64::from(r.under_file_loss());
                cover.released_over_log_loss += u64::from(r.over_log_loss());
            }
        }
        let left_out: BTreeSet<FileId> = engine
            .iter()
            .copied()
            .filter(|s| {
                self.m
                    .disk
                    .span(*s)
                    .is_some_and(|(a, _)| v.c.left_out_of(a.generation, s.0).is_some())
            })
            .collect();
        let before = self.m.counters.released_under_file_loss;
        let model = self.m.release();
        assert_eq!(model, engine, "released");
        assert_eq!(self.m.counters.released_under_file_loss - before, under);
        cover.released_under_loss += under;
        cover.released += model.len() as u64;
        cover.gap_released += model.iter().filter(|s| left_out.contains(s)).count() as u64;
        if self.restarted_since_call && model.iter().any(|s| self.abandoned.contains(s)) {
            cover.restart_then_release += 1;
        }
    }
}

/// Records `a..=b` lost as the writer does (spec §3 Order of a start step 4, Q-1102): nothing when the lowest
/// overlapping identity's records already hold it, else under that identity (Q-12410).
fn push_log_loss(m: &mut Model, a: kvik_model::types::Position, b: kvik_model::types::Position) {
    use kvik_model::engine::{ManifestOp, ManifestRecord};
    use kvik_model::recovery::LossCause;
    let ranges: Vec<_> = m
        .disk
        .manifest
        .iter()
        .filter_map(|r| match r.op {
            ManifestOp::LostRange {
                from, to, identity, ..
            } => Some((identity, from, to)),
            _ => None,
        })
        .collect();
    let lowest = ranges
        .iter()
        .filter(|(_, from, to)| *from <= b && a <= *to)
        .map(|(i, ..)| *i)
        .min();
    if let Some(id) = lowest {
        let named = ranges.iter().filter(|(i, ..)| *i == id);
        let lo = named.clone().map(|(_, f, _)| *f).min().unwrap();
        let hi = named.map(|(.., t)| *t).max().unwrap();
        if lo <= a && b <= hi {
            return;
        }
    }
    let epoch = m.disk.latest_epoch() + 1;
    m.disk.manifest.push(ManifestRecord {
        epoch,
        at: m.wall,
        op: ManifestOp::LostRange {
            from: a,
            to: b,
            identity: lowest.unwrap_or(a),
            cause: LossCause::Corruption,
            stamp: None,
        },
    });
}

fn push_ack(
    m: &mut Model,
    identity: kvik_model::types::Position,
    from: kvik_model::types::Position,
    to: kvik_model::types::Position,
) {
    use kvik_model::engine::{ManifestOp, ManifestRecord};
    use kvik_model::recovery::{Acknowledged, Outcome};
    let epoch = m.disk.latest_epoch() + 1;
    m.disk.manifest.push(ManifestRecord {
        epoch,
        at: m.wall,
        op: ManifestOp::Acknowledge {
            losses: vec![Acknowledged {
                identity,
                from,
                to,
                outcome: Outcome::Operator,
            }],
            seen: Vec::new(),
        },
    });
}

fn history(ops: &[Op], cover: &mut Cover) {
    let mut r = Run::new();
    for op in ops {
        r.apply(*op, cover);
        r.compare_checks(cover);
    }
}

/// Fixed so the floors guard one known history: FileHolds is too rare to reach in every unseeded run at the
/// default case count (Q-9521).
const SEED: [u8; 32] = *b"kvik release loss model floors 2";

/// At least 256: the seeded run's first 64 cases release no segment with a left-out entry, so a lower count runs the
/// 256-case history rather than scaling the floors to nothing.
fn cases() -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(256)
        .max(256)
}

/// The least floor of a common case: 1,024 histories reach it 200 times or more, so 256 of any seed do too.
const COMMON: u64 = 40;

#[test]
fn the_engine_and_the_model_agree_on_release_and_file_loss() {
    let cover = RefCell::new(Cover::default());
    let config = RunConfig {
        cases: cases(),
        failure_persistence: None,
        ..RunConfig::default()
    };
    // A seed from the environment is kept, so that the nightly deep run draws new histories (Q-11382).
    let mut runner = match config.rng_seed {
        RngSeed::Random => {
            TestRunner::new_with_rng(config, TestRng::from_seed(RngAlgorithm::ChaCha, &SEED))
        }
        RngSeed::Fixed(_) => TestRunner::new(config),
    };
    runner
        .run(&proptest::collection::vec(op(), 1..150), |ops| {
            history(&ops, &mut cover.borrow_mut());
            Ok(())
        })
        .unwrap();
    let c = cover.into_inner();
    eprintln!("{c:?}");
    // A fresh seed's histories can miss a rare case below 1,024; the fixed ones reach each at any count (Q-13885).
    let fresh = matches!(RunConfig::default().rng_seed, RngSeed::Fixed(_)) && cases() < 1024;
    // A fifth or less of what three runs at 1,024 measured, scaled to the case count.
    let floor = |at_1024: u64| (at_1024 * u64::from(cases()) / 1024).max(1);
    for (name, got, want) in [
        ("calls", c.calls, 1000),
        ("segments compacted with a gap", c.gap_losses, 100),
        ("publishes leaving positions out", c.gap_published, 80),
        ("segments released with a left-out entry", c.gap_released, 4),
        ("abandoning calls that passed", c.abandoning_passed, 15),
        ("InputsHeld", c.inputs_held, 7),
        ("LogHolds", c.log_holds, 1000),
        ("FileHolds", c.file_holds, 2),
        ("flag refused for a source", c.flag_refused_for_source, 500),
        ("released under file loss", c.released_under_loss, 9),
        ("held only by the loss record", c.held_only_by_loss, 120),
        (
            "restart between a call and its release",
            c.restart_then_release,
            2,
        ),
        ("D-4", c.d4, 1200),
        ("whole-segment log losses", c.whole_segment_losses, 40),
        ("lost files listed again", c.files_back, 7),
        (
            "released over a log-scoped loss",
            c.released_over_log_loss,
            3,
        ),
    ] {
        assert!(
            got >= floor(want) || fresh && want < COMMON,
            "{name}: {got} below {}; {c:?}",
            floor(want)
        );
    }
}

fn pinned(ops: &[Op]) -> Cover {
    let mut c = Cover::default();
    history(ops, &mut c);
    c
}

/// Fixed histories reach every rare case whose floor the property asks of a fresh seed only from 1,024 histories up,
/// but for two pinned elsewhere: `InputsHeld` by `an_inputs_held_refusal_is_compared_by_variant_as_q_9263_rules`, a
/// lost file listed again by `a_log_scoped_range_whose_positions_lost_files_name_holds_both_sides`.
#[test]
fn fixed_histories_reach_the_rare_cases_the_property_counts() {
    use Op::*;
    let c = pinned(&[
        Ingest(0, 3),
        Ingest(1, 3),
        Advance(HOUR),
        Compact,
        Ingest(0, 1),
        Ingest(0, 1),
        Seal,
        Ingest(1, 1),
        Compact,
        Ingest(0, 1),
        Seal,
        Ingest(1, 1),
        Compact,
        Seal,
        Compact,
        Merge,
        Corrupt(98),
        Advance(HOUR),
        RemoveRetired,
        RecordLost(0, true),
    ]);
    assert_eq!(c.file_holds, 1);
    let c = pinned(&[
        Seal,
        Ingest(0, 1),
        Seal,
        Compact,
        Ingest(0, 1),
        Corrupt(103),
        Ingest(0, 1),
        Advance(8 * DAY),
        Release,
        RecordLost(0, true),
        Ingest(0, 1),
        Ingest(0, 1),
        Restart,
        Advance(8 * DAY),
        Release,
    ]);
    assert_eq!((c.abandoning_passed, c.restart_then_release), (1, 1));
    assert!(c.released_under_loss > 0);
    let c = pinned(&[
        Seal,
        Ingest(0, 3),
        Seal,
        Ingest(0, 1),
        Merge,
        GapLoss(0),
        Compact,
        Advance(8 * DAY),
        AckLogLoss(132),
        Release,
        Ingest(0, 1),
        Ingest(0, 1),
        Release,
    ]);
    assert!(c.gap_released > 0 && c.released_over_log_loss > 0);
}

/// A gap inside an acknowledged loss is already held by its record, so the writer records nothing and both sides
/// release the segment (spec §3 Order of a start step 4; Q-12410).
#[test]
fn a_gap_inside_an_acknowledged_loss_records_nothing_and_releases() {
    use Op::*;
    let mut r = Run::new();
    let mut cover = Cover::default();
    for op in [
        Advance(HOUR),
        Ingest(0, 1),
        LogLoss(0),
        AckLogLoss(4),
        GapLoss(0),
        AckLogLoss(27),
        Ingest(0, 1),
        Compact,
        Advance(8 * DAY),
        Ingest(0, 1),
    ] {
        r.apply(op, &mut cover);
        r.compare_checks(&mut cover);
    }
    assert_eq!((cover.whole_segment_losses, cover.gap_losses), (1, 1));
    assert_eq!(r.m.disk.log_losses().len(), 1);
    let v = r.view();
    assert!(v.check(&r.m, FileId(0), &v.local).is_ok());
    assert!(r.m.release_holds(FileId(0)).is_empty());
}

/// An acknowledgement naming another identity, over a range that identity never reported, is not one
/// `acknowledge_losses` writes, so the generator writes none (spec §8 Acknowledging a loss; Q-12412).
#[test]
fn a_loss_acknowledged_only_past_its_start_stays_open_on_both_sides() {
    use Op::*;
    pinned(&[
        Advance(HOUR),
        Ingest(0, 2),
        GapLoss(0),
        AckLogLoss(27),
        Advance(HOUR),
        AckLogLoss(70),
        Ingest(0, 1),
        Compact,
        Advance(8 * DAY),
    ]);
}

/// Two recorded losses acknowledged each, then joined by a record under the lower identity: an entry of the higher over
/// the whole range closes the one loss they are (Q-1108, Q-11591).
#[test]
fn a_joined_loss_closed_under_the_identity_folded_in_releases_on_both_sides() {
    use Op::*;
    let c = pinned(&[
        Ingest(0, 2),
        Seal,
        GapLoss(0),
        Merge,
        GapLoss(0),
        AckLogLoss(192),
        AckLogLoss(72),
        Compact,
        LogLoss(0),
        Ingest(0, 1),
        Seal,
        AckLogLoss(146),
        Advance(8 * DAY),
        Release,
    ]);
    assert_eq!((c.released, c.released_over_log_loss), (1, 1));
}

#[test]
fn an_inputs_held_refusal_is_compared_by_variant_as_q_9263_rules() {
    use Op::*;
    let c = pinned(&[
        Ingest(0, 1),
        Seal,
        Compact,
        Corrupt(44),
        Corrupt(13),
        Ingest(0, 1),
        Ingest(1, 1),
        Seal,
        Ingest(1, 1),
        Compact,
        Advance(HOUR),
        Ingest(0, 1),
        Compact,
        Merge,
        Corrupt(34),
        LostCheck(24, false),
    ]);
    assert_eq!(c.inputs_held, 1);
}

#[test]
fn a_log_scoped_range_whose_positions_lost_files_name_holds_both_sides() {
    use Op::*;
    let c = pinned(&[
        Seal,
        Ingest(1, 1),
        Seal,
        Ingest(1, 1),
        Advance(HOUR),
        Ingest(1, 1),
        Compact,
        Corrupt(55),
        Advance(8 * DAY),
        LogLoss(2),
        Release,
        RecordLost(0, true),
        Advance(8 * DAY),
        Ingest(0, 1),
        Seal,
        Release,
    ]);
    assert!(c.log_scoped_over_lost_file > 0);
}

#[test]
fn a_log_scoped_range_written_just_before_a_call_stays_log_scoped_in_the_mirror() {
    use Op::*;
    pinned(&[
        Ingest(0, 1),
        Ingest(0, 1),
        Seal,
        Compact,
        Advance(8 * DAY),
        Ingest(0, 1),
        Seal,
        Release,
        Corrupt(0),
        Scrub,
        LogLoss(0),
        RecordLost(0, false),
        Compact,
        Advance(8 * DAY),
        Ingest(0, 1),
        Seal,
    ]);
}

#[test]
fn a_file_lost_under_an_acknowledged_log_loss_identity_does_not_hold_the_release() {
    use Op::*;
    pinned(&[
        Seal,
        Ingest(0, 1),
        Seal,
        Compact,
        RecordLost(13, false),
        Advance(8 * DAY),
        Release,
        LogLoss(0),
        AckLogLoss(0),
        RecordLost(0, true),
        Ingest(0, 1),
        Advance(8 * DAY),
        Ingest(0, 1),
    ]);
}

#[test]
fn a_segment_compacted_with_a_gap_holds_alike_on_both_sides() {
    use Op::*;
    let c = pinned(&[
        Ingest(0, 3),
        Ingest(0, 3),
        GapLoss(0),
        Compact,
        Release,
        AckLogLoss(0),
        Advance(8 * DAY),
        Release,
        Seal,
        Advance(8 * DAY),
        Release,
        Ingest(0, 1),
        Seal,
        Release,
    ]);
    assert_eq!(c.gap_losses, 1);
    assert_eq!(c.gap_published, 1);
    assert_eq!(c.gap_released, 1);
}

#[test]
fn a_gap_record_names_the_segment_it_was_cut_from_not_segment_zero() {
    use Op::*;
    let c = pinned(&[
        Seal,
        Ingest(0, 1),
        Ingest(0, 1),
        Advance(HOUR),
        Ingest(0, 1),
        GapLoss(0),
        Compact,
        Advance(8 * DAY),
    ]);
    assert_eq!(c.gap_losses, 1);
}

#[test]
fn a_lost_file_that_is_back_covers_its_segment_again_on_both_sides() {
    use Op::*;
    let c = pinned(&[
        Seal,
        Ingest(0, 1),
        Seal,
        Compact,
        Corrupt(7),
        Scrub,
        Advance(8 * DAY),
        Release,
        RecordLost(0, true),
        FileBack(0),
        Ingest(0, 1),
        Seal,
        RemoveRetired,
        Advance(8 * DAY),
        RemoveRetired,
        Release,
    ]);
    assert_eq!(c.files_back, 1);
    assert_eq!((c.released, c.released_under_loss), (2, 0));
}

/// Q-13109: a file back and lost again beside a lower loss of the log stays under its own loss, whose first record the
/// hold runs from.
#[test]
fn a_file_lost_again_beside_a_lower_loss_keeps_its_identity_and_its_hold_on_both_sides() {
    use Op::*;
    let c = pinned(&[
        Seal,
        Ingest(1, 1),
        Ingest(0, 2),
        Merge,
        Seal,
        Ingest(0, 1),
        GapLoss(0),
        Seal,
        Compact,
        RecordLost(190, false),
        Ingest(0, 1),
        Scrub,
        Advance(8 * DAY),
        Release,
        RecordLost(0, true),
        FileBack(0),
        Ingest(0, 1),
        LogLoss(3),
        Advance(8 * DAY),
        RecordLost(64, false),
        AckLogLoss(88),
        RecordLost(0, true),
    ]);
    assert_eq!(c.files_back, 1);
}

#[test]
fn a_file_lost_again_beside_a_lower_loss_is_listed_again_on_both_sides() {
    use Op::*;
    let c = pinned(&[
        Seal,
        Ingest(1, 1),
        Ingest(0, 2),
        Merge,
        Seal,
        Ingest(0, 1),
        GapLoss(0),
        Compact,
        RecordLost(190, false),
        Seal,
        Ingest(0, 1),
        Scrub,
        Advance(8 * DAY),
        Release,
        RecordLost(0, true),
        FileBack(0),
        Ingest(0, 1),
        LogLoss(3),
        RecordLost(64, false),
        RecordLost(0, true),
        Scrub,
        FileBack(0),
    ]);
    assert_eq!(c.files_back, 2);
}

#[test]
fn the_segments_around_a_withdrawn_one_are_released_on_both_sides() {
    use Op::*;
    let mut r = Run::new();
    let mut cover = Cover::default();
    let mut play = |r: &mut Run, ops: &[Op]| {
        for op in ops {
            r.apply(*op, &mut cover);
            r.compare_checks(&mut cover);
        }
    };
    let sealed = [Ingest(0, 3), Seal];
    play(&mut r, &sealed.repeat(3));
    let segs = r.sealed_local();
    let &[.., middle, above] = &segs[..] else {
        panic!("{segs:?}")
    };
    r.m.corrupt_hot(middle);
    assert_eq!(r.m.scrub(), vec![middle]);
    r.m.withdraw(middle).unwrap();
    let v = r.view();
    assert!(v.c.is_withdrawn(pair(&r.m, middle)));
    assert!(v.c.quarantined().is_empty());
    let end = [
        Compact,
        AckLogLoss(0),
        Ingest(0, 1),
        Seal,
        Advance(8 * DAY),
        Release,
    ];
    play(&mut r, &end);
    let left = r.sealed_local();
    assert!(
        !left.contains(&middle) && !left.contains(&above),
        "{left:?}"
    );
    assert_eq!(cover.released, segs.len() as u64 - 1);
}
