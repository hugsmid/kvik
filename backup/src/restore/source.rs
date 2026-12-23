//! The source records of a restore (`spec.md` §8 Generations, Restore step 1): the generation read, its chain
//! (Q-611), the tail checks (Q-612) and its last-uploaded marker (Q-614).

use std::collections::BTreeSet;

use kvik_files::record::{Record, RecordError};
use kvik_files::restore::{Joined, PartRecord, join};
use kvik_sink_api::{BackupSink, SinkError};

use super::store::{get, list_all, open};
use super::{EarlierState, MarkerFallback, RestoreError};
use crate::envelope::Envelope;
use crate::keys::{Keys, ObjectName};
use crate::marker::{self, LatestError, Marker};
use crate::plan::{ChainBreak, PlanError, after_last, check_chain, read_tail, records_to_read};
use crate::uploaded::UploadedRecord;

/// Why no source records were read.
#[derive(Debug)]
pub(super) enum SourceError {
    /// The restore fails.
    Failed(RestoreError),
    /// The marker names `epoch`, which `stat` reports and the listing does not show: the listing lags (Q-614).
    MarkerAhead {
        /// The generation.
        generation: u32,
        /// The record.
        epoch: u64,
    },
}

/// The source records found, with what the marker check reports.
#[derive(Debug)]
pub(super) struct Sourced {
    /// The generation read.
    pub generation: u32,
    /// The records read.
    pub records: Vec<Record>,
    /// The latest marker could not be read and an earlier one was used (Q-614).
    pub fallback: Option<MarkerFallback>,
    /// Records a marker names that the bucket does not hold, accepted (Q-962).
    pub earlier: Option<EarlierState>,
}

/// An object got before the claim: its key and sealed bytes (Q-13541).
pub(super) type Got = Option<(String, Vec<u8>)>;

/// The object under `key`: `had`, where it is that one.
async fn sealed<S: BackupSink>(sink: &S, key: &str, had: &Got) -> Result<Vec<u8>, RestoreError> {
    match had {
        Some((k, b)) if k == key => Ok(b.clone()),
        _ => get(sink, key).await,
    }
}

/// What a restore accepts that the marker check would refuse.
#[derive(Clone, Copy, Debug)]
pub(super) struct Accept {
    /// A generation with records and no marker (Q-614).
    pub unmarked: bool,
    /// Records a marker names that the bucket does not hold (Q-962).
    pub earlier: bool,
}

/// The marker a generation is checked against, and the records it names that are found missing and accepted.
struct Check<'a> {
    m: &'a Marker,
    accept: bool,
    missing: Vec<u64>,
}

impl<T: Into<RestoreError>> From<T> for SourceError {
    fn from(e: T) -> Self {
        Self::Failed(e.into())
    }
}

/// The records a restore reads (`plan::records_to_read`, Q-108) of the highest generation below `generation` that has
/// any. A generation that lists none counts as having none only if `stat` reports no record at epoch 1 (Q-304) and it
/// has no marker. The records from the first read to the last listed must chain (Q-611), `stat` must report no record
/// after the last listed or, where the records read end before the listing, after the last read (Q-612), and the
/// listing must reach what the generation's latest readable marker names (Q-614); a generation with records and no
/// marker fails unless `accept.unmarked`, and a record a marker names that the bucket does not hold unless
/// `accept.earlier` (Q-962), which reports it. A generation with no marker that holds only the first parts of its restore
/// record counts as having none (Q-13745). `had` is not fetched again.
pub(super) async fn source_records<S: BackupSink, E: Envelope>(
    sink: &S,
    env: &E,
    keys: &Keys,
    generation: u32,
    accept: Accept,
    had: Got,
) -> Result<Sourced, SourceError> {
    let mut g = generation;
    let mut earlier = None;
    let mut fallback = None;
    while let Some(below) = g.checked_sub(1) {
        g = below;
        // Q-614: before the listing, so that the records it names were uploaded before the listing began.
        let found = latest_marker(sink, env, keys, g).await?;
        let marker = found.as_ref().map(|(m, _)| *m);
        let mut check = marker.as_ref().map(|m| Check {
            m,
            accept: accept.earlier,
            missing: Vec::new(),
        });
        let mut listed: Vec<(u64, String)> = list_all(sink, &keys.records_prefix(g))
            .await?
            .into_iter()
            .filter_map(|k| match keys.parse(&k) {
                Some(ObjectName::Record { generation, epoch }) if generation == g => {
                    Some((epoch, k))
                }
                _ => None,
            })
            .collect();
        listed.sort();
        let epochs: BTreeSet<u64> = listed.iter().map(|(e, _)| *e).collect();
        let incomplete = RestoreError::ListingIncomplete { generation: g };
        let Some(last) = epochs.last().copied() else {
            // Q-304: absence from a listing proves nothing; a generation's first record is at epoch 1.
            if sink.stat(&keys.record(g, 1)).await?.is_some() {
                return Err(incomplete.into());
            }
            if let Some(c) = &mut check {
                let e = c.m.summary.epoch;
                reach(sink, keys, c, &epochs, e).await?;
                if earlier.is_none() {
                    earlier = c.report(None);
                    fallback = found.and_then(|(_, f)| f);
                }
            }
            continue;
        };
        match &mut check {
            Some(c) => {
                let e = c.m.summary.epoch;
                reach(sink, keys, c, &epochs, e).await?;
            }
            None if first_parts(sink, env, g, &listed, &had).await? => {
                // Q-13745: a part the listing hides would make it a lagging listing, or a restore whose marker is lost.
                if any_reported(sink, keys, g, after_last(last)).await? {
                    return Err(incomplete.into());
                }
                continue;
            }
            None if !accept.unmarked => {
                return Err(RestoreError::MarkerMissing { generation: g }.into());
            }
            None => {}
        }
        // Q-612: right after the listing, so that a record uploaded since, or hidden by it, is seen.
        if any_reported(sink, keys, g, after_last(last)).await? {
            return Err(incomplete.into());
        }
        let mut uploaded: Vec<UploadedRecord> = Vec::with_capacity(listed.len());
        for (epoch, key) in listed {
            let plain = open(env, &key, &sealed(sink, &key, &had).await?)?;
            let invalid = |source| RestoreError::Record {
                key: key.clone(),
                source,
            };
            let u = UploadedRecord::decode(&plain).map_err(invalid)?;
            if u.record.epoch != epoch || u.record.generation != g {
                let why = "an uploaded record under another record's key";
                return Err(invalid(RecordError::Invalid(why)).into());
            }
            uploaded.push(u);
        }
        let records: Vec<Record> = uploaded.iter().map(|u| u.record.clone()).collect();
        let read = records_to_read(&records);
        // With nothing read the listing starts with an unfinished rebuilt manifest, checked from its first record.
        let first = read.first().map_or(0, |f| {
            records.iter().position(|r| r.epoch == f.epoch).unwrap_or(0)
        });
        match check_chain(&uploaded[first..]) {
            Ok(()) => {}
            Err(ChainBreak::Missing { previous, .. })
                if reported(sink, keys, g, previous).await? =>
            {
                return Err(incomplete.into());
            }
            Err(
                ChainBreak::Missing { epoch, previous } | ChainBreak::Forked { epoch, previous },
            ) => {
                return Err(RestoreError::BrokenChain {
                    generation: g,
                    epoch,
                    previous,
                }
                .into());
            }
            Err(ChainBreak::Repeated { epoch }) => {
                return Err(SinkError::Failed {
                    reason: format!("a listing of generation {g}'s records repeats epoch {epoch}"),
                }
                .into());
            }
        }
        if any_reported(sink, keys, g, read_tail(&records, read)).await? {
            return Err(incomplete.into());
        }
        if let Some(c) = &mut check {
            check_read(sink, keys, c, &epochs, read).await?;
            if earlier.is_none() {
                earlier = c.report(read.last().map(|r| r.epoch));
            }
        }
        if fallback.is_none() {
            fallback = found.and_then(|(_, f)| f);
        }
        return Ok(Sourced {
            generation: g,
            records: read.to_vec(),
            fallback,
            earlier,
        });
    }
    Err(PlanError::NoRecords.into())
}

/// Whether the records of `g` listed are the first parts of a restore record, from epoch 1 on, and not all of them. A
/// restore uploads the parts in order before any other object of its generation, so with no marker such a run is a
/// restore that did not get further (Q-13745). Anything that is not one, a damaged part included, is judged as before.
async fn first_parts<S: BackupSink, E: Envelope>(
    sink: &S,
    env: &E,
    g: u32,
    listed: &[(u64, String)],
    had: &Got,
) -> Result<bool, RestoreError> {
    let mut open_run = None;
    for (at, (epoch, key)) in (1..).zip(listed) {
        if *epoch != at {
            return Ok(false);
        }
        let Ok(plain) = open(env, key, &sealed(sink, key, had).await?) else {
            return Ok(false);
        };
        let Ok(u) = UploadedRecord::decode(&plain) else {
            return Ok(false);
        };
        if (u.previous, u.record.epoch, u.record.generation) != (at - 1, at, g) {
            return Ok(false);
        }
        let part = PartRecord::from_body(&u.record.body);
        match part.map(|p| p.and_then(|p| join(open_run.take(), p))) {
            Some(Ok(Joined::Open(j))) if j.generation() == g => open_run = Some(j),
            _ => return Ok(false),
        }
    }
    Ok(open_run.is_some())
}

/// Refuses, before a claim is put, a source generation whose first record holds what this build does not know, such as
/// a restore record with a field reserved for a later version (`format.md` A.14 `0x25`; Q-13541). It looks at epoch 1 of
/// the highest generation at or below `highest` that has a record there. Whatever else is wrong is left to
/// [`source_records`], which takes the record got here and does not fetch it again.
pub(super) async fn refuse_newer_restore_record<S: BackupSink, E: Envelope>(
    sink: &S,
    env: &E,
    keys: &Keys,
    highest: u32,
) -> Result<Got, RestoreError> {
    // Generation 0 begins with no restore record.
    for g in (1..=highest).rev() {
        let key = keys.record(g, 1);
        let sealed = match get(sink, &key).await {
            Ok(b) => b,
            Err(RestoreError::Sink(SinkError::NotFound { .. })) => continue,
            Err(e) => return Err(e),
        };
        return match open(env, &key, &sealed).map(|plain| UploadedRecord::decode(&plain)) {
            Ok(Err(source @ RecordError::Unsupported(_))) => {
                Err(RestoreError::Record { key, source })
            }
            _ => Ok(Some((key, sealed))),
        };
    }
    Ok(None)
}

/// The latest readable marker of `g`, `None` where it has none (Q-614). One that does not open or decode is passed
/// over for the one before it, reported as a fallback; with none readable the restore fails on the latest. One of a
/// version this build does not read fails the restore: a later build wrote it.
async fn latest_marker<S: BackupSink, E: Envelope>(
    sink: &S,
    env: &E,
    keys: &Keys,
    g: u32,
) -> Result<Option<(Marker, Option<MarkerFallback>)>, SourceError> {
    let unreadable = |sequence, reason| RestoreError::MarkerUnreadable {
        generation: g,
        sequence,
        reason,
    };
    let latest = marker::latest(sink, env, keys, g)
        .await
        .map_err(|e| match e {
            LatestError::Sink(e) => e.into(),
            LatestError::Version { sequence, version } => unreadable(
                sequence,
                format!("a marker of version {version}, written by a later build"),
            ),
        })?;
    let mut over = latest.passed_over;
    let Some(m) = latest.readable else {
        return match over.is_empty() {
            true => Ok(None),
            false => {
                let (sequence, reason) = over.swap_remove(0);
                Err(unreadable(sequence, reason).into())
            }
        };
    };
    let fallback = (!over.is_empty()).then(|| MarkerFallback {
        generation: g,
        unreadable: over.iter().map(|(s, _)| *s).collect(),
        used: m.sequence,
    });
    Ok(Some((m, fallback)))
}

impl Check<'_> {
    /// What was accepted as missing, if anything; `read_end` is the last record read.
    fn report(&self, read_end: Option<u64>) -> Option<EarlierState> {
        (!self.missing.is_empty()).then(|| EarlierState {
            generation: self.m.generation,
            sequence: self.m.sequence,
            missing: self.missing.clone(),
            read_end,
            marked_end: self.m.summary.epoch,
        })
    }
}

/// Record `epoch`, which the marker names, is listed; not listed, `stat` tells a lagging listing from a record the
/// bucket does not hold, which fails the restore unless accepted (Q-962).
async fn reach<S: BackupSink>(
    sink: &S,
    keys: &Keys,
    c: &mut Check<'_>,
    epochs: &BTreeSet<u64>,
    epoch: u64,
) -> Result<(), SourceError> {
    let m = c.m;
    if epochs.contains(&epoch) {
        return Ok(());
    }
    if reported(sink, keys, m.generation, epoch).await? {
        return Err(SourceError::MarkerAhead {
            generation: m.generation,
            epoch,
        });
    }
    if c.accept {
        if !c.missing.contains(&epoch) {
            c.missing.push(epoch);
        }
        return Ok(());
    }
    Err(RestoreError::MarkerUnreached {
        generation: m.generation,
        sequence: m.sequence,
        epoch,
    }
    .into())
}

/// The records read start and end no earlier than the marker's read range (Q-614): records uploaded after the marker
/// can only move what a restore reads later. `want.0` cannot be unlisted once the chain check passed; it is asked as
/// a defence.
async fn check_read<S: BackupSink>(
    sink: &S,
    keys: &Keys,
    c: &mut Check<'_>,
    epochs: &BTreeSet<u64>,
    read: &[Record],
) -> Result<(), SourceError> {
    let Some(want) = c.m.summary.read else {
        return Ok(());
    };
    let have = read
        .first()
        .zip(read.last())
        .map(|(f, l)| (f.epoch, l.epoch));
    if have.is_some_and(|h| h >= want) {
        return Ok(());
    }
    for e in [want.0, want.1] {
        reach(sink, keys, c, epochs, e).await?;
    }
    if c.missing.contains(&want.0) || c.missing.contains(&want.1) {
        return Ok(());
    }
    Err(RestoreError::MarkerMismatch {
        generation: c.m.generation,
        sequence: c.m.sequence,
        marked: want,
        read: have,
    }
    .into())
}

/// Whether `stat` reports record `epoch` of generation `g`; an unanswered `stat` fails the restore (Q-612).
async fn reported<S: BackupSink>(
    sink: &S,
    keys: &Keys,
    g: u32,
    epoch: u64,
) -> Result<bool, RestoreError> {
    Ok(sink.stat(&keys.record(g, epoch)).await?.is_some())
}

/// Whether `stat` reports any of `epochs`, asked in order until one is.
async fn any_reported<S: BackupSink>(
    sink: &S,
    keys: &Keys,
    g: u32,
    epochs: impl IntoIterator<Item = u64>,
) -> Result<bool, RestoreError> {
    for e in epochs {
        if reported(sink, keys, g, e).await? {
            return Ok(true);
        }
    }
    Ok(false)
}
