//! The model's manifest replayed into the engine's catalogue, record for record, with the facts the catalogue does
//! not hold (`release-under-file-loss-2` 5.1): the engine's checks then see exactly the model's files.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use kvik_files::catalogue::Catalogue;
use kvik_files::corruption::Corruption;
use kvik_files::damage::Damaged;
use kvik_files::desc::{FileClass, FileDescription, FileRef, kind};
use kvik_files::layout::CompactedLayout;
use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
use kvik_files::record::{
    Acknowledgement, Body, OUTCOME_FROM_COPY, OUTCOME_RESEND_ENDED, OUTCOME_RESTORED, Publish,
    Record,
};
use kvik_files::release::{
    Clocks, Evidence, Facts, Held, ReadBack, Release, Rules, expected_positions, open_log_loss,
    release_check,
};
use kvik_files::residence::{RELEASED_NO_COPY, Residence};
use kvik_files::withdrawn::SegmentWithdrawn;
use kvik_log::manifest::{LossCause, LostRange};
use kvik_model::engine::Held as ModelHeld;
use kvik_model::engine::{FileClass as ModelClass, FileId, ManifestOp, ManifestRecord, Model};
use kvik_model::recovery::Outcome;
use kvik_model::types::Position;

/// The engine's reference to a model file: segments and compacted files share the model's id space.
pub fn pair(m: &Model, f: FileId) -> FileRef {
    let k = match m.disk.files[&f].class {
        ModelClass::Segment => kind::LOG_SEGMENT,
        _ => kind::COMPACTED,
    };
    FileRef {
        kind: k,
        file_id: f.0,
    }
}

fn pos(p: Position) -> (u32, u64) {
    (p.generation, p.sequence)
}

fn description(m: &Model, f: FileId, inputs: Vec<FileRef>) -> FileDescription {
    let file = &m.disk.files[&f];
    let span = m.disk.span(f);
    let mut hash = [0u8; 32];
    hash[..8].copy_from_slice(&file.hash().to_le_bytes());
    let r = pair(m, f);
    FileDescription {
        kind: r.kind,
        class: match file.class {
            ModelClass::Segment => FileClass::None,
            ModelClass::Current => FileClass::Current,
            ModelClass::Revision => FileClass::Revision,
        },
        generation: span.map_or(0, |(a, _)| a.generation),
        file_id: f.0,
        range: span.map(|(a, b)| (pos(a), pos(b))),
        hash,
        inputs,
    }
}

fn layout(m: &Model, d: &FileDescription, run: u64) -> CompactedLayout {
    let mut positions: BTreeMap<u32, u64> = BTreeMap::new();
    for e in m.disk.files[&FileId(d.file_id)].entries() {
        *positions.entry(e.position.generation).or_default() += 1;
    }
    let n = positions.values().sum();
    CompactedLayout {
        file_id: d.file_id,
        level: 0,
        period_start: 0,
        period_len: 86_400_000_000_000,
        run_id: run,
        run_count: 1,
        min_t: 0,
        max_reach: 0,
        first_commit_time: 1,
        last_commit_time: 2,
        fact_count: n,
        positions: positions.into_iter().collect(),
        has_entries: false,
        has_set_aside: false,
        complete: true,
        name_range: None,
    }
}

/// Entry count of generation `g` in a compacted file, as its layout says.
pub fn layout_positions(m: &Model, f: FileId, g: u32) -> u64 {
    m.disk.files[&f]
        .entries()
        .filter(|e| e.position.generation == g)
        .count() as u64
}

fn lost(
    identity: Position,
    first: Position,
    last: Position,
    file_id: u64,
    n: Option<u64>,
) -> LostRange {
    LostRange {
        identity: pos(identity),
        first: pos(first),
        last: pos(last),
        file_id,
        offset: 0,
        length: 8,
        cause: LossCause::Corruption,
        boot_id: [0xB0; 16],
        id_floor: 0,
        time_before: None,
        time_after: None,
        extends: false,
        stamp: None,
        positions: n,
    }
}

/// The engine's view of a model.
pub struct Mirror {
    /// The replayed catalogue.
    pub c: Catalogue,
    /// Each record's time, by epoch.
    pub written_at: BTreeMap<u64, i64>,
    /// Sealed segments on the fast disk, by id.
    pub local: BTreeSet<u64>,
    /// The same as references.
    pub local_refs: BTreeSet<FileRef>,
    /// Retired compacted files still on the fast disk.
    pub on_disk: BTreeSet<FileRef>,
    /// Quarantined compacted files.
    pub quarantined: BTreeSet<FileRef>,
    /// Read-backs: at publish for every holder, on the device for every live one.
    pub evidence: Evidence,
    /// The engine clocks.
    pub clocks: Clocks,
    /// The release rules.
    pub rules: Rules,
}

/// Replays `m`'s manifest; `since_start` is the monotonic time since the last start.
pub fn mirror(m: &Model, since_start: i64) -> Mirror {
    let d = &m.disk;
    let of_call = d.call_records();
    let mut records = Vec::new();
    let mut written_at = BTreeMap::new();
    // The store clears the finding of a file that is back in a record of its own, which the model has not: every
    // other epoch is left for it.
    let epoch = |r: &ManifestRecord| 2 * r.epoch;
    for (i, r) in d.manifest.iter().enumerate() {
        let mut also = None;
        let body = match &r.op {
            ManifestOp::Seal { file, .. } => Body::Sealed(vec![description(m, *file, Vec::new())]),
            ManifestOp::Publish { added, retired, .. } => {
                let added: Vec<_> = added
                    .iter()
                    .filter(|a| d.files[&a.file].class != ModelClass::Segment)
                    .collect();
                if added.is_empty() && retired.is_empty() {
                    continue;
                }
                let retired_refs: Vec<FileRef> = retired.iter().map(|f| pair(m, *f)).collect();
                let mut published: Vec<FileDescription> = added
                    .iter()
                    .map(|a| {
                        let mut inputs: Vec<FileRef> = if a.from.is_empty() {
                            retired_refs.clone()
                        } else {
                            a.from.iter().map(|f| pair(m, *f)).collect()
                        };
                        inputs.sort();
                        description(m, a.file, inputs)
                    })
                    .collect();
                published.sort_by_key(|p| p.file_ref());
                let layouts = published.iter().map(|p| layout(m, p, r.epoch)).collect();
                let mut retired: Vec<FileDescription> = retired
                    .iter()
                    .map(|f| retiring_description(m, *f))
                    .collect();
                retired.sort_by_key(|p| p.file_ref());
                // K-3 C-4: an input segment's span less what it holds is what its compaction left out.
                let inputs: BTreeSet<FileId> = added
                    .iter()
                    .flat_map(|a| a.from.iter().copied())
                    .chain(retired.iter().map(|f| FileId(f.file_id)))
                    .filter(|f| d.files[f].class == ModelClass::Segment)
                    .collect();
                let mut left_out: Vec<kvik_files::record::LeftOut> = inputs
                    .into_iter()
                    .filter_map(|f| {
                        let (a, b) = d.span(f)?;
                        let held = d.files[&f].entries().count() as u64;
                        let n = (b.sequence - a.sequence + 1).checked_sub(held)?;
                        (a.generation == b.generation && n > 0).then_some(
                            kvik_files::record::LeftOut {
                                generation: a.generation,
                                file_id: f.0,
                                positions: n,
                            },
                        )
                    })
                    .collect();
                left_out.sort_by_key(|l| (l.generation, l.file_id));
                Body::Publish(Publish {
                    left_out,
                    published,
                    retired,
                    layouts,
                })
            }
            ManifestOp::LostRange { .. } if of_call.contains(&i) => {
                continue;
            }
            ManifestOp::LostRange {
                from, to, identity, ..
            } => {
                let seg = d
                    .files
                    .iter()
                    .find(|(id, s)| {
                        // A gap's position is no longer an entry; the writer names the segment it was cut from
                        // (`format.md` A.14 `0x23` field 4), which holds that segment (spec.md §8 Release, Q-10933).
                        s.class == ModelClass::Segment
                            && d.span(**id).is_some_and(|(a, b)| a <= *from && *from <= b)
                    })
                    .map_or(0, |(id, _)| id.0);
                Body::LostRange(lost(*identity, *from, *to, seg, None))
            }
            ManifestOp::FileLost { file, identity, .. } => {
                let (a, b) = d.span(*file).expect("a lost file holds a position");
                let n = layout_positions(m, *file, a.generation);
                Body::LostRange(lost(*identity, a, b, file.0, Some(n)))
            }
            ManifestOp::FileBack { file } => {
                // The model's scrub may record a second finding of a file already lost; the store keeps one open.
                let found = d.manifest[..i].iter().filter_map(|q| match q.op {
                    ManifestOp::Quarantine { file: f, .. } if f == *file => {
                        Some(Corruption::File {
                            file: pair(m, f),
                            epoch: epoch(q),
                        })
                    }
                    _ => None,
                });
                let cleared = Acknowledgement {
                    outcome: Some(OUTCOME_FROM_COPY),
                    seen: found.collect(),
                    ..Default::default()
                };
                also = Some(Body::Acknowledgement(cleared));
                Body::Publish(Publish {
                    published: vec![retiring_description(m, *file)],
                    ..Publish::default()
                })
            }
            ManifestOp::Quarantine { file, .. } => Quarantine {
                file: retiring_description(m, *file),
                reason: Reason::DamagedOnHot,
                copy_tried: CopyTried::None,
            }
            .to_body(),
            ManifestOp::Residence { files } => Residence {
                segments: files
                    .iter()
                    .map(|f| description(m, *f, Vec::new()))
                    .collect(),
                residence: RELEASED_NO_COPY,
            }
            .to_body(),
            ManifestOp::Withdrawn { file } => SegmentWithdrawn {
                file: description(m, *file, Vec::new()),
                finding: d.manifest[..i].iter().rev().find_map(|q| match q.op {
                    ManifestOp::Quarantine { file: f, .. } if f == *file => {
                        Some(Corruption::File {
                            file: pair(m, f),
                            epoch: epoch(q),
                        })
                    }
                    _ => None,
                }),
            }
            .to_body(),
            ManifestOp::Acknowledge { losses, seen } if seen.is_empty() => {
                let (outcome, restored) = match losses[0].outcome {
                    Outcome::Restored(n) => (Some(OUTCOME_RESTORED), Some(n)),
                    Outcome::ResendEnded => (Some(OUTCOME_RESEND_ENDED), None),
                    Outcome::Operator => (None, None),
                };
                Body::Acknowledgement(Acknowledgement {
                    outcome,
                    restored,
                    losses: losses
                        .iter()
                        .map(|a| kvik_files::record::AckedLoss {
                            identity: pos(a.identity),
                            first: pos(a.from),
                            last: pos(a.to),
                        })
                        .collect(),
                    ..Default::default()
                })
            }
            ManifestOp::Restore { .. } | ManifestOp::Acknowledge { .. } => {
                panic!("not generated: {:?}", r.op)
            }
        };
        for (e, body) in (epoch(r)..).zip([body].into_iter().chain(also)) {
            written_at.insert(e, r.at);
            records.push(Record::new(e, 0, r.at, body));
        }
    }
    let c = Catalogue::replay(&records).expect("the mirror's records replay");
    let sealed_hot = |f: &FileId| {
        let s = &d.files[f];
        s.class == ModelClass::Segment && s.sealed
    };
    let local: BTreeSet<u64> = d
        .hot
        .iter()
        .filter(|f| sealed_hot(f))
        .map(|f| f.0)
        .collect();
    let local_refs = local
        .iter()
        .map(|id| FileRef {
            kind: kind::LOG_SEGMENT,
            file_id: *id,
        })
        .collect();
    let on_disk = d
        .hot
        .iter()
        .filter(|f| d.files[f].class != ModelClass::Segment && d.retired().contains_key(f))
        .map(|f| pair(m, *f))
        .collect();
    let quarantined = d.quarantined.iter().map(|f| pair(m, *f)).collect();
    let mut evidence = Evidence::default();
    for e in c.files().filter(|e| e.description.kind == kind::COMPACTED) {
        let key = (e.description.file_ref(), e.description.hash);
        evidence.at_publish.insert(key);
        if e.is_live() {
            evidence.device.insert(
                key,
                ReadBack {
                    started_at: m.wall,
                    cache_dropped: true,
                    matched: !d.corrupt.contains(&FileId(e.description.file_id)),
                },
            );
        }
    }
    Mirror {
        c,
        written_at,
        local,
        local_refs,
        on_disk,
        quarantined,
        evidence,
        clocks: Clocks {
            now: m.wall,
            synchronised: m.clock_synchronised,
            since_start: Duration::from_nanos(u64::try_from(since_start).unwrap_or(0)),
        },
        rules: Rules {
            release_after: Some(Duration::from_nanos(m.config.release_after as u64)),
            grace: Duration::from_nanos(m.config.grace as u64),
        },
    }
}

/// A description as first published, so a retire or quarantine record names the file the catalogue holds.
fn retiring_description(m: &Model, f: FileId) -> FileDescription {
    let inputs = match m.disk.files[&f].class {
        ModelClass::Segment => Vec::new(),
        _ => {
            let mut v: Vec<FileRef> = m
                .disk
                .inputs_of(f)
                .into_iter()
                .map(|g| pair(m, g))
                .collect();
            v.sort();
            v
        }
    };
    description(m, f, inputs)
}

impl Mirror {
    /// The engine's release check for segment `s` of the model, with `local` as given.
    pub fn check(&self, m: &Model, s: FileId, local: &BTreeSet<u64>) -> Result<Release, Held> {
        let file = &m.disk.files[&s];
        let g = m.disk.span(s).map_or(0, |(a, _)| a.generation);
        let range = m.disk.span(s).map(|(a, b)| (pos(a), pos(b)));
        let damaged = Damaged::of(self.quarantined.iter().copied(), &self.c);
        let f = Facts {
            segment: (g, s.0),
            last_commit: file.sealed_at.unwrap_or(i64::MAX),
            local,
            written_at: &self.written_at,
            expected_positions: expected_positions(&self.c, g),
            damaged: &damaged,
            manifest_held: false,
            open_loss: range.and_then(|r| open_log_loss(&self.c, s.0, r)),
            seed_through: Some(u64::MAX),
            backup: None,
            has_labels: false,
            labels_through: None,
        };
        release_check(&self.c, &f, &self.evidence, self.clocks, self.rules)
    }
}

/// The model's verdicts an engine verdict may stand for (5.3's map); `None` for one that must not occur.
pub fn verdict_class(h: &Held) -> Option<&'static [ModelHeld]> {
    use ModelHeld as M;
    Some(match h {
        Held::NotCompacted => &[M::NotCompacted, M::Uncovered],
        Held::HolderNotLive(_)
        | Held::CountsNotConserved
        | Held::Incomplete(_)
        | Held::NoPublishReadBack(_)
        | Held::NoDeviceReadBack(_) => &[M::Uncovered],
        Held::Unsynchronised => &[M::Unsynchronised],
        Held::Hold => &[M::Hold],
        Held::Grace => &[M::Grace],
        Held::Order => &[M::Order],
        Held::Manifest | Held::LossOpen(_) => &[M::Lost],
        Held::NoLabelPart => &[M::NoLabelPart],
        Held::NoSeed
        | Held::BackupDetached
        | Held::UploadStalled
        | Held::NotCopied(_)
        | Held::HolderNotCopied(_)
        | Held::NotUploaded => return None,
    })
}
