//! The scheduled check of the bucket (`spec.md` §8 Hashes, Self-repair; Q-10257): a step
//! function like the upload driver. A pass lists the store's files, looks up by `stat` each copy the listing leaves
//! out, downloads and verifies one object, and records what is lost. An object is judged only by the thresholds of
//! Q-82, by lookups the bucket answered: a listing that leaves a key out proves nothing (Q-12776).

use std::collections::BTreeMap;
use std::time::Duration;

use kvik_files::bucket_loss::lost_with;
use kvik_files::catalogue::{Catalogue, FileEntry, Tier};
use kvik_files::desc::{FileRef, kind};
use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
use kvik_files::record::Body;
use kvik_files::restore::RestoredFile;
use kvik_files::tier::CopyVerified;
use kvik_log::manifest::{LossCause, LostRange, RecordPosition};
use kvik_sink_api::{BackupSink, SinkError};

use crate::LocalStore;
use crate::envelope::Envelope;
use crate::fetch::{FetchState, Judge, LookedUp, LostBy, Tried, fetch, look_up};
use crate::keys::Keys;
use crate::port::{ManifestPort, PortError};

mod ask;
mod pass;
mod state;

pub use ask::AskStep;
pub use pass::Listing;
use pass::{Due, Job, Pass, Tries};
use state::{Key, State};

/// How long the wall clock must stay behind the last pass's start before a new pass starts, as for the check of the
/// local files (Q-10389).
const BEHIND_RESET: Duration = Duration::from_secs(3_600);

/// The check's settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CheckConfig {
    /// The thresholds and back-off an object is judged by.
    pub judge: Judge,
    /// From the start of one pass to the start of the next.
    pub period: Duration,
    /// Whether each pass downloads and verifies one object.
    pub sample: bool,
}

/// What one [`BucketCheck::step`] did: at most one listing page, one lookup, one download or one append.
#[derive(Debug)]
#[non_exhaustive]
pub enum CheckStep {
    /// Nothing is due before `next` (wall nanoseconds), or, with none, before a copy is recorded.
    Idle {
        /// When the next pass is due.
        next: Option<i64>,
    },
    /// A page was listed.
    Listed,
    /// An object was looked up, or a download failed under the thresholds.
    LookedUp,
    /// A copy judged lost or damaged was recorded (`0x26`).
    Judged {
        /// The file.
        file: FileRef,
        /// Lost, or damaged.
        reason: Reason,
    },
    /// A range lost with a file that is on no local disk was recorded (`0x23` of cause 3).
    Lost {
        /// The file.
        file: FileRef,
    },
    /// An object judged lost that answers again, or one found for a damaged file no copy record named, was recorded
    /// as a copy (`0x27`).
    Found {
        /// The file.
        file: FileRef,
    },
    /// The bucket holds no copy of a damaged file no copy record names; nothing is written (Q-12781).
    NoCopy {
        /// The file.
        file: FileRef,
    },
    /// An object was downloaded and verified.
    Sampled {
        /// The file.
        file: FileRef,
    },
    /// Call again after `after`.
    Retry {
        /// How long to wait.
        after: Duration,
    },
    /// The step failed; a later call tries again.
    Failed(CheckError),
}

/// What the check did: the pass times as kept across restarts, the rest in this process.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Figures {
    /// The start of the latest pass (wall nanoseconds).
    pub pass_start: Option<i64>,
    /// The end of the last complete pass.
    pub last_complete: Option<i64>,
    /// What the latest pass listed.
    pub listing: Listing,
    /// Objects looked up by `stat`.
    pub lookups: u64,
    /// Copies recorded lost.
    pub lost: u64,
    /// Copies recorded damaged.
    pub damaged: u64,
    /// Objects downloaded by a pass and verified.
    pub sampled: u64,
    /// The bytes of those objects.
    pub sampled_bytes: u64,
}

/// Why a step of the check failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CheckError {
    /// The sink failed in a way repeating will not cure.
    #[error(transparent)]
    Sink(#[from] SinkError),
    /// The manifest port failed.
    #[error(transparent)]
    Port(#[from] PortError),
    /// Writing `BUCKET-CHECK` failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// The backup's key does not open an object.
    #[error("the backup's key does not open the object of file {file:?}")]
    WrongKey {
        /// The file.
        file: FileRef,
    },
}

/// The check of one store's bucket.
#[derive(Debug)]
pub struct BucketCheck<S, E> {
    sink: S,
    envelope: E,
    keys: Keys,
    local: LocalStore,
    cfg: CheckConfig,
    state: Option<State>,
    /// `state` holds what its file does not yet.
    unsaved: bool,
    pass: Option<Pass>,
    /// Each file's tries in this process, and the restatement of the copy they are of: one sent since is another object.
    /// A restart starts them again (Q-82).
    tries: Tries,
    /// The back-off of listings.
    listing: FetchState,
    /// The damaged files no copy record names, by key.
    asked: BTreeMap<(FileRef, u32), ask::Asked>,
    first_pass: bool,
    /// Since when, on the monotonic clock, the wall clock has been behind the last pass's start.
    behind_since: Option<Duration>,
    figures: Figures,
}

/// Whether the file's copy must be in the bucket: verified there; or found damaged there, so that its removal by hand
/// is noticed and the file goes up again (Q-12777).
fn expected(e: &FileEntry, c: &Catalogue) -> bool {
    let damaged = || {
        let found = c.bucket_finding(e.description.file_ref());
        found.is_some_and(|(_, r)| r == Reason::DamagedInDeep)
    };
    e.is_live() && e.deep.is_some() && (e.verified.contains(&Tier::Deep) || damaged())
}

fn meets(l: &LostRange, first: RecordPosition, last: RecordPosition) -> bool {
    l.first <= last && first <= l.last
}

/// Whether the file is judged lost and may count as copied again: once a recorded loss meets it, only a repair of
/// that loss may say so (Q-600).
fn may_return(e: &FileEntry, c: &Catalogue) -> bool {
    let f = e.description.file_ref();
    let lost = c
        .bucket_finding(f)
        .is_some_and(|(_, r)| r == Reason::LostInBucket);
    let meeting = |(a, z): (RecordPosition, RecordPosition)| {
        c.losses().any(|l| {
            let mut parts = l.log.iter().chain(l.files.iter().map(|f| &f.record));
            parts.any(|p| meets(p, a, z))
        })
    };
    e.is_live() && e.deep.is_some() && lost && !e.description.range.is_some_and(meeting)
}

fn copy_of(e: &FileEntry) -> Option<RestoredFile> {
    e.deep.as_ref().map(|c| RestoredFile {
        description: e.description.clone(),
        tier: Tier::Deep,
        copy: c.clone(),
    })
}

/// The lost range of one run of a file's positions; a run that meets a recorded loss is part of it.
fn loss_of(c: &Catalogue, first: RecordPosition, last: RecordPosition) -> LostRange {
    let met = c
        .losses()
        .filter(|l| l.log.as_ref().is_some_and(|r| meets(r, first, last)))
        .map(|l| l.identity())
        .min();
    // The field names a log segment, which a release holds on by its id; 0 where none is listed at `first`.
    let segment = c
        .files()
        .map(|e| &e.description)
        .find(|d| {
            d.kind == kind::LOG_SEGMENT && d.range.is_some_and(|(a, z)| a <= first && first <= z)
        })
        .map_or(0, |d| d.file_id);
    LostRange {
        positions: None,
        identity: met.unwrap_or(first),
        first,
        last,
        file_id: segment,
        offset: 0,
        length: 0,
        cause: LossCause::LostInBucket,
        boot_id: [0; 16],
        id_floor: 0,
        time_before: None,
        time_after: None,
        extends: met.is_some(),
        // Later than every reset, as the port gives no stamp (`spec.md` §7 Readers).
        stamp: None,
    }
}

impl<S: BackupSink, E: Envelope> BucketCheck<S, E> {
    /// A check of the bucket behind `sink`, whose objects `envelope` opens under `keys`, resuming what the store in
    /// `local` says of an earlier process.
    pub fn new(sink: S, envelope: E, keys: Keys, local: LocalStore, cfg: CheckConfig) -> Self {
        let state = State::read(&local);
        Self {
            sink,
            envelope,
            keys,
            local,
            cfg,
            state,
            unsaved: false,
            pass: None,
            tries: BTreeMap::new(),
            listing: FetchState::default(),
            asked: BTreeMap::new(),
            first_pass: true,
            behind_since: None,
            figures: Figures::default(),
        }
    }

    /// Whether the store's first pass may start now (default yes); a later one follows the schedule alone.
    pub fn allow_first_pass(&mut self, on: bool) {
        self.first_pass = on;
    }

    /// What the check has done.
    pub fn figures(&self) -> Figures {
        Figures {
            pass_start: self.state.as_ref().map(|s| s.pass_start),
            last_complete: self.state.as_ref().and_then(|s| s.last_complete),
            listing: self.listing(),
            ..self.figures
        }
    }

    /// What the latest pass of this process has listed.
    pub fn listing(&self) -> Listing {
        self.pass.as_ref().map(|p| p.seen).unwrap_or_default()
    }

    /// One step at `mono` on the monotonic clock, which the thresholds use, and `wall` nanoseconds, which the
    /// schedule uses. `local` says whether a file is on the local disk.
    pub async fn step<M: ManifestPort>(
        &mut self,
        port: &mut M,
        mono: Duration,
        wall: i64,
        local: &(dyn Fn(FileRef) -> bool + Sync),
    ) -> CheckStep {
        match self.advance(port, mono, wall, local).await {
            Ok(s) => s,
            Err(e) => CheckStep::Failed(e),
        }
    }

    async fn advance<M: ManifestPort>(
        &mut self,
        port: &mut M,
        mono: Duration,
        wall: i64,
        local: &(dyn Fn(FileRef) -> bool + Sync),
    ) -> Result<CheckStep, CheckError> {
        let behind = self.behind(mono, wall);
        if port.holds() {
            return Ok(CheckStep::Retry {
                after: self.cfg.judge.retry_max,
            });
        }
        self.save()?;
        let snap = port.snapshot();
        if let Some(s) = record_loss(port, &snap, local)? {
            return Ok(s);
        }
        if self.pass.as_ref().is_none_or(Pass::ended) {
            match pass::due(self.state.as_ref(), &snap, self.cfg.period, wall, behind) {
                Due::Not { next } => return Ok(CheckStep::Idle { next }),
                Due::Start(_) if self.state.is_none() && !self.first_pass => {
                    return Ok(CheckStep::Idle { next: None });
                }
                Due::Resume => {}
                Due::Start(s) => {
                    self.state = Some(s);
                    self.unsaved = true;
                    self.save()?;
                }
            }
            self.pass = Some(Pass::begin(&snap));
        }
        let Some(pass) = self.pass.as_mut() else {
            return Ok(CheckStep::Idle { next: None });
        };
        if pass.listing.is_some() {
            return self.list(&snap, mono).await;
        }
        let recorded = pass.record(port, &snap)?;
        if let (Some(key), Some(s)) = (pass.take_settled(), self.state.as_mut()) {
            s.sample(key);
            self.unsaved = true;
        }
        if let Some(s) = recorded {
            if let CheckStep::Judged { file, .. } | CheckStep::Found { file } = s {
                self.tries.remove(&file);
            }
            match s {
                CheckStep::Judged {
                    reason: Reason::LostInBucket,
                    ..
                } => self.figures.lost += 1,
                CheckStep::Judged { .. } => self.figures.damaged += 1,
                _ => {}
            }
            self.save()?;
            return Ok(s);
        }
        let sampled = !self.cfg.sample || self.state.as_ref().is_none_or(|s| s.sampled);
        let last = self.state.as_ref().and_then(|s| s.last);
        pass.refresh(&snap, last, sampled);
        let Some((at, job)) = pass.next(&self.tries) else {
            pass.end();
            self.tries.clear();
            if let Some(s) = self.state.as_mut() {
                s.complete(wall);
                self.unsaved = true;
            }
            self.save()?;
            // The hour behind counts from the pass's end, so a long pass is not followed at once by another (Q-12779).
            self.behind_since = None;
            let behind = self.behind(mono, wall);
            let next = match pass::due(self.state.as_ref(), &snap, self.cfg.period, wall, behind) {
                Due::Not { next } => next,
                Due::Start(_) | Due::Resume => Some(wall),
            };
            return Ok(CheckStep::Idle { next });
        };
        if at > mono {
            return Ok(CheckStep::Retry { after: at - mono });
        }
        match job {
            Job::Returned(f) | Job::Missing(f) => self.look_up(&snap, f, mono).await,
            Job::Sample(f) => self.sample(&snap, f, mono).await,
        }
    }

    fn behind(&mut self, mono: Duration, wall: i64) -> bool {
        if self.state.as_ref().is_none_or(|s| wall >= s.pass_start) {
            self.behind_since = None;
            return false;
        }
        let since = *self.behind_since.get_or_insert(mono);
        mono.saturating_sub(since) >= BEHIND_RESET
    }

    async fn list(&mut self, snap: &Catalogue, mono: Duration) -> Result<CheckStep, CheckError> {
        let wait = self.listing.not_before().saturating_sub(mono);
        if wait > Duration::ZERO {
            return Ok(CheckStep::Retry { after: wait });
        }
        let Some(pass) = self.pass.as_mut() else {
            return Ok(CheckStep::Listed);
        };
        let (prefix, after) = pass.page(&self.keys);
        match self.sink.list(&prefix, after.as_deref()).await {
            Ok(page) => {
                self.listing = FetchState::default();
                pass.take_page(&self.keys, snap, &page);
                Ok(CheckStep::Listed)
            }
            Err(e) if e.is_transient() => {
                self.listing.transient(&self.cfg.judge, mono, e.to_string());
                Ok(retry(&self.listing, mono))
            }
            Err(e) => Err(e.into()),
        }
    }

    async fn look_up(
        &mut self,
        snap: &Catalogue,
        f: FileRef,
        mono: Duration,
    ) -> Result<CheckStep, CheckError> {
        let (Some(pass), Some(file)) = (self.pass.as_mut(), snap.file(f).and_then(copy_of)) else {
            return Ok(CheckStep::LookedUp);
        };
        let state = pass::tries_of(&mut self.tries, &file);
        let judge = &self.cfg.judge;
        let open = snap.bucket_finding(f).map(|(_, r)| r);
        self.figures.lookups += 1;
        match look_up(&self.sink, &self.keys, judge, &file, state, mono).await {
            LookedUp::Present => {
                self.tries.remove(&f);
                pass.resolve(f);
                if open == Some(Reason::LostInBucket) {
                    pass.found(file);
                }
            }
            // A file already judged lost needs no second judgement.
            LookedUp::Absent(_) | LookedUp::Lost if open == Some(Reason::LostInBucket) => {
                pass.resolve(f);
            }
            LookedUp::Absent(_) => {}
            LookedUp::Lost => pass.judge(file, Reason::LostInBucket, false),
            LookedUp::OtherContent if open == Some(Reason::DamagedInDeep) => pass.resolve(f),
            LookedUp::OtherContent => pass.judge(file, Reason::DamagedInDeep, false),
            LookedUp::Unanswered => return Ok(retry(state, mono)),
            LookedUp::Failed(e) => {
                state.transient(judge, mono, e.to_string());
                return Err(e.into());
            }
        }
        Ok(CheckStep::LookedUp)
    }

    async fn sample(
        &mut self,
        snap: &Catalogue,
        f: FileRef,
        mono: Duration,
    ) -> Result<CheckStep, CheckError> {
        let (Some(pass), Some(file)) = (self.pass.as_mut(), snap.file(f).and_then(copy_of)) else {
            return Ok(CheckStep::LookedUp);
        };
        let (env, judge) = (&self.envelope, &self.cfg.judge);
        let state = pass::tries_of(&mut self.tries, &file);
        let key = Key::of(&file.description);
        let step = match fetch(&self.sink, env, &self.keys, judge, &file, state, mono).await {
            Tried::Plain(_) => {
                self.figures.sampled += 1;
                self.figures.sampled_bytes += file.copy.size;
                CheckStep::Sampled { file: f }
            }
            Tried::Retry(_) => return Ok(CheckStep::LookedUp),
            Tried::Unanswered => return Ok(retry(state, mono)),
            Tried::Lost(by) => {
                let reason = match by {
                    LostBy::Absence => Reason::LostInBucket,
                    LostBy::Content => Reason::DamagedInDeep,
                };
                pass.judge(file, reason, true);
                // Not yet sampled: a stop before the record would lose the verdict until the file's next turn.
                self.tries.remove(&f);
                return Ok(CheckStep::LookedUp);
            }
            Tried::WrongKey => {
                state.transient(judge, mono, "wrong key".into());
                return Err(CheckError::WrongKey { file: f });
            }
            Tried::Failed(e) => {
                state.transient(judge, mono, e.to_string());
                return Err(e.into());
            }
        };
        self.tries.remove(&f);
        if let Some(s) = self.state.as_mut() {
            s.sample(key);
            self.unsaved = true;
        }
        self.save()?;
        Ok(step)
    }

    /// A state whose write failed is written by the next step, before it asks anything of the bucket.
    fn save(&mut self) -> Result<(), CheckError> {
        if let Some(s) = self.state.as_ref().filter(|_| self.unsaved) {
            s.write(&self.local)?;
            self.unsaved = false;
        }
        Ok(())
    }
}

fn retry(s: &FetchState, mono: Duration) -> CheckStep {
    CheckStep::Retry {
        after: s.not_before().saturating_sub(mono),
    }
}

/// The next lost range owed for a file whose only copy was judged lost or damaged, if any: also the one a crash after
/// its finding left out. A file whose copy in the bucket is verified holds its positions too, as a restore reads it;
/// those of a released segment are held by the files it was released for (Q-12778, Q-12783).
fn record_loss<M: ManifestPort>(
    port: &mut M,
    snap: &Catalogue,
    local: &(dyn Fn(FileRef) -> bool + Sync),
) -> Result<Option<CheckStep>, CheckError> {
    let holds = |h: FileRef| {
        let copied = |e: &FileEntry| e.verified.contains(&Tier::Deep);
        local(h) || snap.file(h).is_some_and(copied)
    };
    for f in snap.quarantined().keys().copied() {
        let gone = snap.bucket_finding(f).is_some()
            && snap.file(f).is_some_and(FileEntry::is_live)
            && !snap.released().contains_key(&f)
            && !local(f);
        if !gone {
            continue;
        }
        if let Some((a, z)) = lost_with(snap, f, holds).first() {
            // A release or a retirement recorded since `snap` may be why a file is not there; the next step asks again.
            if port.snapshot().last_epoch() != snap.last_epoch() {
                return Ok(None);
            }
            port.append(Body::LostRange(loss_of(snap, *a, *z)))?;
            return Ok(Some(CheckStep::Lost { file: f }));
        }
    }
    Ok(None)
}

/// The record of one verdict on `file`'s copy, unless the file has moved on since the lookup.
fn verdict_body(v: &pass::Verdict, snap: &Catalogue) -> Option<(Body, CheckStep)> {
    let e = snap.file(v.file.description.file_ref())?;
    let f = e.description.file_ref();
    if e.description != v.file.description || e.deep.as_ref() != Some(&v.file.copy) {
        return None;
    }
    // Other content where the object was judged lost: nothing can be uploaded under the key any more (Q-12777).
    let taken = v.reason == Some(Reason::DamagedInDeep) && may_return(e, snap);
    match v.reason {
        Some(reason) if taken || expected(e, snap) => {
            let q = Quarantine {
                file: e.description.clone(),
                reason,
                copy_tried: CopyTried::Deep,
            };
            Some((q.to_body(), CheckStep::Judged { file: f, reason }))
        }
        None if may_return(e, snap) => {
            let c = CopyVerified {
                file: e.description.clone(),
                tier: Tier::Deep,
                copy: v.file.copy.clone(),
            };
            Some((c.to_body(), CheckStep::Found { file: f }))
        }
        _ => None,
    }
}
