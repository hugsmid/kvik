//! [`Restorer`]: the restore driver over a sink and an envelope (`spec.md` §8 Restore, Generations, Restore drill).

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use kvik_files::appender::Appender;
use kvik_files::catalogue::{Catalogue, CatalogueError};
use kvik_files::desc::{FileRef, kind};
use kvik_files::record::{Body, Record, RecordError, record_type};
use kvik_files::restore::{self, PART_BODY_MAX, RestoreFindings, RestoreRecord, RestoredFile};
use kvik_files::tier::DeepCopy;
use kvik_log::manifest::{LossCause, LostRange, MAX_MANIFEST_FILE};
use kvik_log::mark::ResetStamp;
use kvik_sink_api::BackupSink;
use sha2::{Digest, Sha256};

use super::local::{self, Found, invalid};
use super::source::{Accept, SourceError, Sourced, refuse_newer_restore_record, source_records};
use super::store::{check_key, fetch_store, find_store, list_all, object};
use super::{
    LocalRestore, MARKER_LISTING_TRIES, Prepared, RestoreConfig, RestoreDriver, RestoreError,
    RestoreProgress, RestoreStep, probe,
};
use crate::claim;
use crate::envelope::Envelope;
use crate::fetch::{FetchState, Tried, fetch};
use crate::keys::{Keys, ObjectName};
use crate::marker::{self, PutError, Summary};
use crate::plan::{self, PlanError, PlanFn, PlanInput, PlanMode, RestorePlan, fetch_set};
use crate::uploaded::UploadedRecord;
use crate::{DriverFuture, LocalStore};

fn sha256(b: &[u8]) -> [u8; 32] {
    Sha256::digest(b).into()
}

/// The restore driver (S11). A drill claims nothing, uploads nothing and reads the claims once.
pub struct Restorer<S, E> {
    sink: S,
    envelope: Box<dyn Fn([u8; 16]) -> E + Send>,
    local: LocalStore,
    plan: PlanFn,
    nonce: Box<dyn FnMut() -> u64 + Send>,
    cfg: RestoreConfig,
    run: Option<Run<E>>,
    /// The generation this restorer claimed, kept across failed `prepare` calls (Q-266).
    claimed: Option<Claimed>,
    /// Consecutive `prepare` calls that found the marker ahead of the listing (Q-614).
    marker_ahead: u32,
    /// The longest body of the restore record; a longer record is written in parts (Q-13743).
    part_limit: usize,
}

#[derive(Clone, Copy)]
struct Claimed {
    store_id: [u8; 16],
    generation: u32,
    nonce: u64,
}

struct Pending {
    file: RestoredFile,
    done: bool,
    state: FetchState,
}

/// The files of the fetch set in fetch order.
struct Files {
    all: Vec<Pending>,
    /// Every file before it is done, so that a step does not pass over them all again.
    head: usize,
}

impl Files {
    fn new(all: Vec<Pending>) -> Self {
        Self { all, head: 0 }
    }

    /// The files from the first not done on.
    fn rest(&mut self) -> &[Pending] {
        while self.all.get(self.head).is_some_and(|p| p.done) {
            self.head += 1;
        }
        &self.all[self.head..]
    }

    /// The first file not done that may be tried at `now`.
    fn next(&mut self, now: Duration) -> Option<usize> {
        let at = self
            .rest()
            .iter()
            .position(|p| !p.done && p.state.not_before <= now)?;
        Some(self.head + at)
    }

    /// The file to be tried again first, once none may be tried now.
    fn waiting(&mut self) -> Option<&Pending> {
        let left = self.rest().iter().filter(|p| !p.done);
        left.min_by_key(|p| p.state.not_before)
    }
}

struct Run<E> {
    env: E,
    keys: Keys,
    stamp: ResetStamp,
    appender: Appender,
    wall: i64,
    files: Files,
    /// The log losses the record carries.
    carried: Vec<LostRange>,
}

/// Only a claim that opens supersedes the restore of `g`; another object above it is passed over (Q-13174).
async fn not_superseded<S: BackupSink, E: Envelope>(
    sink: &S,
    env: &E,
    keys: &Keys,
    g: u32,
) -> Result<(), RestoreError> {
    match claim::above(sink, env, keys, g).await?.claimed {
        Some(by) => Err(RestoreError::Superseded { by }),
        None => Ok(()),
    }
}

/// The files of generation `g` in the bucket that no record of `source` names (Q-613).
async fn unnamed<S: BackupSink>(
    sink: &S,
    keys: &Keys,
    g: u32,
    source: &Catalogue,
) -> Result<Vec<FileRef>, RestoreError> {
    let mut out = Vec::new();
    for prefix in [keys.log_prefix(g), keys.files_prefix()] {
        for k in list_all(sink, &prefix).await? {
            if let Some(ObjectName::File {
                file, generation, ..
            }) = keys.parse(&k)
                && generation == g
                && source.file(file).is_none()
            {
                out.push(file);
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Rule W (Q-10990): what the bucket holds under the key of each restated live log segment with no
/// copy record. The fetch checks the plaintext against the description's hash, so a wrong object is only lost.
async fn reported<S: BackupSink>(
    sink: &S,
    keys: &Keys,
    source: &Catalogue,
) -> Result<BTreeMap<FileRef, DeepCopy>, RestoreError> {
    let mut out = BTreeMap::new();
    for e in source.live().filter(|e| plan::rule_w(e)) {
        let d = &e.description;
        if let Some(s) = sink.stat(&keys.file(d, e.restatement)).await? {
            let copy = DeepCopy {
                size: s.size,
                sha256: s.sha256,
                restatement: e.restatement,
            };
            out.insert(d.file_ref(), copy);
        }
    }
    Ok(out)
}

/// The findings a restore record holds, in its first part where it has parts.
fn findings(written: &[Record]) -> RestoreFindings {
    written
        .first()
        .map_or_else(Default::default, |r| RestoreFindings::of(&r.body))
}

/// The restore record that refuses `records`, by its first record's epoch, and why; `None` where something else does.
fn unfolded(e: CatalogueError, records: &[Record]) -> Option<(u64, RecordError)> {
    let CatalogueError::Restore(source) = e else {
        return None;
    };
    let restore = |r: &&Record| r.body.record_type() == record_type::RESTORE;
    Some((records.iter().find(restore)?.epoch, source))
}

/// Installed, or named by a lost-range record under the record's stamp.
fn settled(
    f: &RestoredFile,
    record: &RestoreRecord,
    lost: &[LostRange],
    names: &BTreeSet<String>,
) -> bool {
    loss_of(f, record.stamp).is_some_and(|l| lost.contains(&l))
        || local::is_installed(names, &f.description)
}

/// The restore record in `local`, if the directory holds one, with the files of its fetch set left to settle.
pub fn local_restore(local: &LocalStore) -> Result<Option<LocalRestore>, RestoreError> {
    let Found::Resume {
        store_id,
        written,
        record,
        lost,
        next_file_id,
    } = local::inspect(local)?
    else {
        return Ok(None);
    };
    let names = local::installed(local)?;
    let unfinished = fetch_set(&record)
        .iter()
        .filter(|f| {
            !settled(f, &record, &lost, &names)
                && !loss_of(f, record.stamp).is_some_and(|l| covered(&record.losses, &l))
        })
        .map(|f| f.description.file_ref())
        .collect();
    let recorded = fetch_set(&record)
        .iter()
        .filter_map(|f| loss_of(f, record.stamp).filter(|l| lost.contains(l)))
        .collect();
    Ok(Some(LocalRestore {
        store_id,
        next_file_id,
        findings: findings(&written),
        record: *record,
        unfinished,
        lost: recorded,
    }))
}

/// The plan agrees with the input, and fetches exactly the files its record lists (Q-301: a resume derives the
/// files to fetch from the record), each a log segment holding positions (Q-302).
fn check_plan(
    p: &RestorePlan,
    generation: u32,
    nonce: u64,
    source: u32,
    drill: bool,
) -> Result<(), PlanError> {
    let r = &p.record;
    if r.generation != generation
        || r.stamp.nonce != nonce
        || r.source_generation != source
        || r.drill != drill
    {
        return Err(PlanError::Invalid(
            "a plan whose record disagrees with its input",
        ));
    }
    let refs = |fs: &[RestoredFile]| {
        fs.iter()
            .map(|f| f.description.file_ref())
            .collect::<BTreeSet<FileRef>>()
    };
    if refs(&p.fetch) != refs(&r.files) || p.fetch.len() != r.files.len() {
        return Err(PlanError::Invalid(
            "a plan that fetches other files than its record lists",
        ));
    }
    if r.files
        .iter()
        .any(|f| f.description.kind != kind::LOG_SEGMENT || f.description.range.is_none())
    {
        return Err(PlanError::Invalid(
            "a restore installs log segments holding positions only",
        ));
    }
    Ok(())
}

/// The lost range of a listed file the bucket has lost or corrupted (Q-82, Q-302), under the restore record's reset
/// stamp, the one in force (spec §7 Readers).
fn loss_of(f: &RestoredFile, stamp: ResetStamp) -> Option<LostRange> {
    let (first, last) = f.description.range?;
    Some(LostRange {
        positions: None,
        identity: first,
        first,
        last,
        file_id: f.description.file_id,
        offset: 0,
        length: 0,
        cause: LossCause::LostInBucket,
        boot_id: [0; 16],
        id_floor: 0,
        time_before: None,
        time_after: None,
        extends: false,
        stamp: Some(stamp),
    })
}

fn covered(carried: &[LostRange], l: &LostRange) -> bool {
    carried
        .iter()
        .any(|c| c.first <= l.first && l.last <= c.last)
}

impl<S: BackupSink, E: Envelope> Restorer<S, E> {
    /// `envelope` makes the cipher once the store id is known; `nonce` supplies fresh random values: the reset
    /// stamp's nonce and the probe's bytes.
    pub fn new(
        sink: S,
        envelope: Box<dyn Fn([u8; 16]) -> E + Send>,
        local: LocalStore,
        plan: PlanFn,
        nonce: Box<dyn FnMut() -> u64 + Send>,
        cfg: RestoreConfig,
    ) -> Self {
        Self {
            sink,
            envelope,
            local,
            plan,
            nonce,
            cfg,
            run: None,
            claimed: None,
            marker_ahead: 0,
            part_limit: PART_BODY_MAX,
        }
    }

    /// Writes a restore record longer than `max_body` bytes in parts, so that a test needs no record of a block's
    /// length.
    #[doc(hidden)]
    pub fn with_part_limit(mut self, max_body: usize) -> Self {
        self.part_limit = max_body;
        self
    }

    fn drill(&self) -> bool {
        self.cfg.mode == PlanMode::Drill
    }

    async fn prepare_inner(&mut self, wall: i64) -> Result<Prepared, RestoreError> {
        self.run = None;
        match local::inspect(&self.local)? {
            Found::NotEmpty => Err(RestoreError::NotEmpty),
            Found::Leftovers => {
                local::clear_leftovers(&self.local)?;
                self.fresh(wall).await
            }
            Found::Empty => self.fresh(wall).await,
            Found::Resume {
                store_id,
                written,
                record,
                lost,
                ..
            } => {
                // First, so that a store in service is refused with no request.
                if !record.drill && local::in_service(&self.local, &store_id, &record)? {
                    return Err(RestoreError::InService {
                        generation: record.generation,
                    });
                }
                if self.cfg.store_id.is_some_and(|id| id != store_id) {
                    return Err(invalid("the directory holds a restore of another store id"));
                }
                if record.drill != self.drill() {
                    return Err(invalid("the directory holds a restore of the other mode"));
                }
                let keys = Keys::new(store_id);
                let env = (self.envelope)(store_id);
                check_key(&self.sink, &env, &keys).await?;
                let store = fetch_store(&self.sink, &env, &keys).await?;
                let appender = local::open_appender(&self.local, store_id)?;
                self.finish(
                    keys,
                    env,
                    appender,
                    written,
                    *record,
                    &lost,
                    &store,
                    wall,
                    true,
                    Vec::new(),
                )
                .await
            }
        }
    }

    async fn fresh(&mut self, wall: i64) -> Result<Prepared, RestoreError> {
        let store_id = find_store(&self.sink, self.cfg.store_id).await?;
        let keys = Keys::new(store_id);
        let env = (self.envelope)(store_id);
        check_key(&self.sink, &env, &keys).await?;
        let store = fetch_store(&self.sink, &env, &keys).await;
        // A sink that checks a whole download against the reported hash meets such a bucket here, before the probe.
        let store = if self.drill() {
            store?
        } else {
            store.map_err(probe::unreported)?
        };
        if !self.drill() {
            probe::probe(&self.sink, &env, &keys, &mut *self.nonce).await?;
        }
        let mine = self
            .claimed
            .filter(|c| !self.drill() && c.store_id == store_id);
        let mut looked_at = None;
        let (generation, nonce) = match mine {
            // Q-266: a retry after a failure past the claim runs in the generation claimed, unless superseded.
            Some(c) => {
                not_superseded(&self.sink, &env, &keys, c.generation).await?;
                (c.generation, c.nonce)
            }
            None => {
                let highest = claim::highest_taken(&self.sink, &keys, 0).await?;
                let nonce = (self.nonce)();
                let generation = if self.drill() {
                    highest
                        .checked_add(1)
                        .ok_or(PlanError::GenerationsExhausted)?
                } else {
                    looked_at =
                        refuse_newer_restore_record(&self.sink, &env, &keys, highest).await?;
                    let generation = claim::claim(&self.sink, &env, &keys, highest, nonce).await?;
                    self.claimed = Some(Claimed {
                        store_id,
                        generation,
                        nonce,
                    });
                    generation
                };
                (generation, nonce)
            }
        };
        let found = source_records(
            &self.sink,
            &env,
            &keys,
            generation,
            Accept {
                unmarked: self.cfg.accept_unmarked,
                earlier: self.cfg.accept_earlier_state,
            },
            looked_at,
        )
        .await;
        let Sourced {
            generation: source_generation,
            records,
            fallback,
            earlier,
        } = match found {
            Ok(v) => {
                self.marker_ahead = 0;
                v
            }
            Err(SourceError::Failed(e)) => {
                self.marker_ahead = 0;
                return Err(e);
            }
            Err(SourceError::MarkerAhead { generation, epoch }) => {
                self.marker_ahead = self.marker_ahead.saturating_add(1);
                if self.marker_ahead >= MARKER_LISTING_TRIES {
                    return Err(RestoreError::MarkerNotListed {
                        generation,
                        epoch,
                        tries: self.marker_ahead,
                    });
                }
                return Err(RestoreError::ListingIncomplete { generation });
            }
        };
        let source = Catalogue::replay(&records).map_err(|e| {
            unfolded(e, &records)
                .map(|(epoch, source)| RestoreError::Record {
                    key: keys.record(source_generation, epoch),
                    source,
                })
                .unwrap_or_else(|| {
                    PlanError::Invalid("the records read contradict each other").into()
                })
        })?;
        let unnamed = unnamed(&self.sink, &keys, source_generation, &source).await?;
        let reported = reported(&self.sink, &keys, &source).await?;
        let plan = (self.plan)(&PlanInput {
            generation,
            nonce,
            source_generation,
            source: &source,
            mode: self.cfg.mode.clone(),
            recovery_after: &[],
            reported: &reported,
        })?;
        check_plan(&plan, generation, nonce, source_generation, self.drill())?;
        let mut bodies = plan.record.to_bodies(self.part_limit);
        // Before the record is first written: a repeated upload sends the same bytes (Q-13170).
        RestoreFindings {
            unnamed: unnamed.len() as u64,
            marker_fallback: fallback.as_ref().map(|f| restore::MarkerFallback {
                generation: f.generation,
                used: f.used,
                passed_over: f.unreadable.len() as u64,
            }),
        }
        .push(&mut bodies[0]);
        let written: Vec<Record> = (1..)
            .zip(bodies)
            .map(|(epoch, body)| Record::new(epoch, generation, wall, body))
            .collect();
        local::write_manifest(
            &self.local,
            store_id,
            generation,
            &written,
            wall,
            MAX_MANIFEST_FILE,
        )?;
        let appender = local::open_appender(&self.local, store_id)?;
        let mut p = self
            .finish(
                keys,
                env,
                appender,
                written,
                plan.record,
                &[],
                &store,
                wall,
                false,
                unnamed,
            )
            .await?;
        p.marker_fallback = fallback;
        p.earlier_state = earlier;
        Ok(p)
    }

    /// After the record is synced: settle and upload it, its parts in order before any other object of the generation
    /// (Q-13745), read the claims again (Full), copy `STORE`, list what is
    /// left to fetch.
    #[allow(clippy::too_many_arguments)]
    async fn finish(
        &mut self,
        keys: Keys,
        env: E,
        mut appender: Appender,
        written: Vec<Record>,
        record: RestoreRecord,
        lost: &[LostRange],
        store: &[u8],
        wall: i64,
        resumed: bool,
        unnamed: Vec<FileRef>,
    ) -> Result<Prepared, RestoreError> {
        let g = record.generation;
        // `record.drill` is the configured mode here: `prepare_inner` refuses a directory of the other mode and
        // `check_plan` a plan of it, so a drill never writes to the bucket.
        if !record.drill {
            if let Some(last) = written.last() {
                appender.settle(last.epoch, wall)?;
            }
            // A generation's first record names no predecessor (format A.17, Q-610).
            let mut previous = 0;
            for r in &written {
                let key = keys.record(g, r.epoch);
                let plain = UploadedRecord {
                    previous,
                    record: r.clone(),
                }
                .encode()
                .map_err(|e| RestoreError::Append(e.into()))?;
                let sealed = env.seal(&key, &plain).map_err(object(&key))?;
                let sha = sha256(&sealed);
                self.sink.put(&key, sealed.into(), sha).await?;
                previous = r.epoch;
            }
            // Q-614: the generation's first marker, after its restore record.
            marker::put(&self.sink, &env, &keys, g, 1, Summary::of(&written))
                .await
                .map_err(|e| match e {
                    PutError::Sink(e) => RestoreError::Sink(e),
                    PutError::Envelope(e) => object(&keys.markers_prefix(g))(e),
                })?;
            not_superseded(&self.sink, &env, &keys, g).await?;
        }
        local::write_store(&self.local, store)?;
        let names = local::installed(&self.local)?;
        let files = fetch_set(&record)
            .into_iter()
            .map(|file| Pending {
                done: settled(&file, &record, lost, &names),
                file,
                state: FetchState::default(),
            })
            .collect();
        self.run = Some(Run {
            env,
            keys: keys.clone(),
            stamp: record.stamp,
            appender,
            wall,
            files: Files::new(files),
            carried: record.losses.clone(),
        });
        Ok(Prepared {
            store_id: keys.store_id(),
            record,
            resumed,
            findings: findings(&written),
            unnamed,
            marker_fallback: None,
            earlier_state: None,
        })
    }

    async fn step_inner(&mut self, now: Duration) -> RestoreStep {
        let Some(run) = self.run.as_mut() else {
            return RestoreStep::Failed(invalid("step before a successful prepare"));
        };
        let Some(i) = run.files.next(now) else {
            return match run.files.waiting() {
                None => RestoreStep::Done,
                Some(p) => RestoreStep::Retry {
                    after: p.state.not_before.saturating_sub(now),
                    file: p.file.description.file_ref(),
                    reason: p.state.reason.clone(),
                },
            };
        };
        let p = &mut run.files.all[i];
        let file = p.file.description.file_ref();
        let got = fetch(
            &self.sink,
            &run.env,
            &run.keys,
            &self.cfg.judge(),
            &p.file,
            &mut p.state,
            now,
        )
        .await;
        match got {
            Tried::Plain(plain) => match local::install(&self.local, &p.file.description, &plain) {
                Ok(()) => {
                    p.done = true;
                    RestoreStep::Installed { file }
                }
                Err(e) => RestoreStep::Failed(e.into()),
            },
            Tried::Lost(_) => {
                let Some(loss) = loss_of(&p.file, run.stamp) else {
                    return RestoreStep::Failed(invalid(
                        "a listed log segment holding no position",
                    ));
                };
                // A loss the record carries is recorded already; one record each, as at a start (Q-9355).
                if covered(&run.carried, &loss) {
                    p.done = true;
                    return RestoreStep::Lost { file, loss };
                }
                match run.appender.append(Body::LostRange(loss.clone()), run.wall) {
                    Ok(_) => {
                        p.done = true;
                        RestoreStep::Lost { file, loss }
                    }
                    Err(e) => RestoreStep::Failed(e.into()),
                }
            }
            Tried::WrongKey => RestoreStep::Failed(RestoreError::WrongKey),
            Tried::Failed(e) => RestoreStep::Failed(e.into()),
            Tried::Retry(_) | Tried::Unanswered => {
                let reason = p.state.reason.clone();
                let next = run.files.waiting().map_or(now, |p| p.state.not_before);
                RestoreStep::Retry {
                    after: next.saturating_sub(now),
                    file,
                    reason,
                }
            }
        }
    }
}

impl<S: BackupSink, E: Envelope> RestoreDriver for Restorer<S, E> {
    fn prepare<'a>(&'a mut self, wall: i64) -> DriverFuture<'a, Result<Prepared, RestoreError>> {
        Box::pin(self.prepare_inner(wall))
    }

    fn step<'a>(&'a mut self, now: Duration) -> DriverFuture<'a, RestoreStep> {
        Box::pin(self.step_inner(now))
    }

    fn progress(&self) -> RestoreProgress {
        let Some(run) = &self.run else {
            return RestoreProgress::default();
        };
        let mut p = RestoreProgress::default();
        for f in &run.files.all {
            p.files_total = p.files_total.saturating_add(1);
            p.bytes_total = p.bytes_total.saturating_add(f.file.copy.size);
            if !f.done {
                p.files_left = p.files_left.saturating_add(1);
                p.bytes_left = p.bytes_left.saturating_add(f.file.copy.size);
            }
        }
        p
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn range(first: u64, last: u64) -> LostRange {
        LostRange {
            positions: None,
            identity: (0, first),
            first: (0, first),
            last: (0, last),
            file_id: 2,
            offset: 0,
            length: 0,
            cause: LossCause::LostInBucket,
            boot_id: [0; 16],
            id_floor: 0,
            time_before: None,
            time_after: None,
            extends: false,
            stamp: None,
        }
    }

    /// A step looks at the files from the first not done on, however each file before it was done.
    #[test]
    fn the_files_done_are_passed_over_once_and_those_waiting_keep_their_order() {
        let file = |file_id| Pending {
            file: RestoredFile {
                description: kvik_files::desc::FileDescription {
                    kind: kind::LOG_SEGMENT,
                    class: kvik_files::desc::FileClass::None,
                    generation: 0,
                    file_id,
                    range: None,
                    hash: [0; 32],
                    inputs: Vec::new(),
                },
                tier: kvik_files::catalogue::Tier::Hot,
                copy: DeepCopy {
                    size: 0,
                    sha256: [0; 32],
                    restatement: 0,
                },
            },
            done: false,
            state: FetchState::default(),
        };
        let (now, later) = (Duration::ZERO, Duration::from_secs(5));
        let mut f = Files::new((0..6).map(file).collect());
        for i in 0..3 {
            assert_eq!((f.next(now), f.rest().len()), (Some(i), 6 - i));
            f.all[i].done = true;
        }
        // The fourth waits, and those after it are tried first.
        f.all[3].state.not_before = later;
        assert_eq!(f.next(now), Some(4));
        f.all[4].done = true;
        assert_eq!((f.next(now), f.rest().len()), (Some(5), 3));
        f.all[5].state.not_before = later * 2;
        assert_eq!(f.next(now), None);
        assert_eq!(f.waiting().unwrap().file.description.file_id, 3);
        assert_eq!(f.next(later), Some(3));
        f.all[3].done = true;
        assert_eq!((f.next(later * 2), f.rest().len()), (Some(5), 1));
        f.all[5].done = true;
        assert!(f.next(later * 2).is_none() && f.waiting().is_none());
    }

    #[test]
    fn a_carried_loss_covers_a_range_only_when_it_contains_it() {
        let carried = [range(3, 6)];
        assert!(covered(&carried, &range(3, 6)));
        assert!(covered(&carried, &range(4, 5)));
        assert!(!covered(&carried, &range(2, 6)));
        assert!(!covered(&carried, &range(3, 7)));
        assert!(!covered(&carried, &range(8, 9)));
    }
}
