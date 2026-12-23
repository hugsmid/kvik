//! The examination of a sealed segment that a read or the scheduled check found damaged: one device read, begun with
//! a fresh drop, feeds the hash and the log scan the same bytes, and repair design A1.3's table decides what is
//! written (Q-10420, Q-10421, Q-11567).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use kvik_files::catalogue::Tier;
use kvik_files::desc::{FileRef, kind};
use kvik_log::batch::SegmentIdentity;
use kvik_log::fs::Fs;
use kvik_log::scan::{InvalidRegion, ScanLimit, scan};
use kvik_log::writer::share::{Background, Next};
use kvik_log::writer::{DESCRIBE_RETRY_INTERVAL, DESCRIBE_RETRY_MAX};

use super::copy::{Attachment, CopyAnswer, CopyOracle, Oracle};
use crate::durable::loss::Latch;
use crate::durable::release::DeviceReadBack;
use crate::durable::scrub::{Handle, PIECE, SlotSource};
use crate::env::Clock;

#[cfg(test)]
mod tests;

/// What put a segment up for examination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Why {
    /// The scheduled check's set: two reads mismatched.
    Check,
    /// A reader's found span.
    Reader,
}

/// A listed, live, sealed segment on hot, as the catalogue gives it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Listed {
    pub(crate) generation: u32,
    pub(crate) hash: [u8; 32],
    pub(crate) copy: CopyAnswer,
}

/// What an examination decided (repair design A1.3's table), kept for the run as the examined mark.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Examined {
    pub(crate) listed: Listed,
    /// The deciding read's hash is the catalogue's.
    pub(crate) matched: bool,
    /// The log scan's invalid regions in the deciding read's bytes.
    pub(crate) regions: Vec<InvalidRegion>,
    /// The deciding read began with the file's cached pages dropped.
    pub(crate) cache_dropped: bool,
}

impl Examined {
    /// A1.3's row: 1 whole, 2 damage where no batch is, 3 damaged batches, 4 a sealed bad batch.
    pub(crate) fn row(&self) -> u8 {
        match (self.matched, self.regions.is_empty()) {
            (true, true) => 1,
            (false, true) => 2,
            (false, false) => 3,
            (true, false) => 4,
        }
    }
}

/// The catalogue as the examination sees it; `None` while the slot is driven.
pub(crate) trait Segments: Send {
    /// Segment `file_id` if listed, live, sealed and on hot; `Some(None)` if not.
    fn segment(&mut self, file_id: u64) -> Option<Option<Listed>>;
    /// Appends a `0x26` reason 1 naming the segment if it is still listed with `hash` and no uncleared record names
    /// it: whether one was appended, or why the append failed.
    fn quarantine(
        &mut self,
        file_id: u64,
        hash: [u8; 32],
        now: i64,
    ) -> Option<Result<bool, String>>;
}

/// The slot's catalogue plus whether a backup is attached in this run (A1.3 step 1).
#[derive(Clone)]
pub(crate) struct SlotSegments {
    pub(crate) slot: SlotSource,
    pub(crate) attached: Arc<crate::durable::backup::Gauge>,
}

impl Segments for SlotSegments {
    fn segment(&mut self, file_id: u64) -> Option<Option<Listed>> {
        let d = self.slot.0.get()?.drive().ok()?;
        let c = d.appender().catalogue();
        let f = FileRef {
            kind: kind::LOG_SEGMENT,
            file_id,
        };
        Some(
            c.file(f)
                .filter(|e| e.is_live() && e.tier == Tier::Hot && e.description.hash != [0; 32])
                .map(|e| Listed {
                    generation: e.description.generation,
                    hash: e.description.hash,
                    copy: Oracle {
                        attachment: Attachment::of(
                            c,
                            self.attached.attached.load(Ordering::SeqCst),
                        ),
                        answers: &self.attached.answers,
                    }
                    .answer(f, 0),
                }),
        )
    }

    fn quarantine(
        &mut self,
        file_id: u64,
        hash: [u8; 32],
        now: i64,
    ) -> Option<Result<bool, String>> {
        let mut d = self.slot.0.get()?.drive().ok()?;
        Some(
            d.quarantine_segment(file_id, hash, now)
                .map(|e| e.is_some())
                .map_err(|e| e.to_string()),
        )
    }
}

/// One device read of the examination.
#[derive(Clone, Debug)]
struct Pass {
    matched: bool,
    regions: Vec<InvalidRegion>,
    cache_dropped: bool,
}

struct Reading {
    file_id: u64,
    why: Why,
    listed: Listed,
    rb: DeviceReadBack,
    bytes: Vec<u8>,
    first: Option<Pass>,
}

/// A file whose examination decided nothing yet: tried again after `wait`, doubling to the cap (A-3's retry set).
#[derive(Clone, Copy, Debug)]
struct Retry {
    wait: Duration,
    /// Monotonic nanoseconds.
    at: u64,
}

/// What the examination is built from.
pub(crate) struct Parts {
    pub(crate) fs: Arc<dyn Fs>,
    pub(crate) dir: PathBuf,
    pub(crate) store_id: [u8; 16],
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) segments: Box<dyn Segments>,
    pub(crate) latch: Arc<Latch>,
    pub(crate) check: Option<Arc<Handle>>,
}

/// The examination: one turn of the maintenance thread, after the chunk job's and before the check's (A1.3).
pub(crate) struct Examine {
    fs: Arc<dyn Fs>,
    dir: PathBuf,
    store_id: [u8; 16],
    clock: Arc<dyn Clock>,
    segments: Box<dyn Segments>,
    latch: Arc<Latch>,
    check: Option<Arc<Handle>>,
    /// The examined mark, for the run: a reader's span on a segment here is not read again.
    examined: BTreeMap<u64, Examined>,
    retry: BTreeMap<u64, Retry>,
    reading: Option<Box<Reading>>,
    /// A decision whose `0x26` is not appended yet.
    to_record: Option<(u64, Examined)>,
    busy: bool,
}

impl Examine {
    pub(crate) fn new(p: Parts) -> Self {
        Self {
            fs: p.fs,
            dir: p.dir,
            store_id: p.store_id,
            clock: p.clock,
            segments: p.segments,
            latch: p.latch,
            check: p.check,
            examined: BTreeMap::new(),
            retry: BTreeMap::new(),
            reading: None,
            to_record: None,
            busy: false,
        }
    }

    /// What the examination decided of segment `file_id` in this run.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn examined(&self, file_id: u64) -> Option<&Examined> {
        self.examined.get(&file_id)
    }

    fn mono(&self) -> u64 {
        self.clock.monotonic().0
    }

    /// The next segment to examine: the check's set first, then a reader's span not yet examined.
    fn candidate(&self) -> Option<(u64, Why)> {
        let mono = self.mono();
        let waiting = |f: &u64| self.retry.get(f).is_some_and(|r| mono < r.at);
        let check = self
            .check
            .as_ref()
            .map(|h| h.damaged_segments())
            .unwrap_or_default();
        check
            .into_iter()
            .map(|(f, _)| (f, Why::Check))
            .chain(
                self.latch
                    .found_segments()
                    .into_iter()
                    .filter(|f| !self.examined.get(f).is_some_and(|e| e.row() != 1))
                    .map(|f| (f, Why::Reader)),
            )
            .find(|(f, _)| !waiting(f))
    }

    fn wait(&mut self, file_id: u64) {
        let wait = self
            .retry
            .get(&file_id)
            .map_or(DESCRIBE_RETRY_INTERVAL, |r| {
                (r.wait * 2).min(DESCRIBE_RETRY_MAX)
            });
        let at = self.mono().saturating_add(wait.as_nanos() as u64);
        self.retry.insert(file_id, Retry { wait, at });
    }

    fn path(&self, generation: u32, file_id: u64) -> PathBuf {
        crate::durable::release_executor::segment_path(&self.dir, generation, file_id)
    }

    fn begin(&mut self, file_id: u64, why: Why, listed: Listed, first: Option<Pass>) {
        let path = self.path(listed.generation, file_id);
        let now = self.clock.wall().0;
        match DeviceReadBack::start(&*self.fs, &path, listed.hash, now) {
            Ok(rb) => {
                self.reading = Some(Box::new(Reading {
                    file_id,
                    why,
                    listed,
                    rb,
                    bytes: Vec::new(),
                    first,
                }));
            }
            Err(_) => self.wait(file_id),
        }
    }

    fn start(&mut self) {
        let Some((file_id, why)) = self.candidate() else {
            return;
        };
        match self.segments.segment(file_id) {
            None => self.busy = true,
            Some(None) => self.wait(file_id),
            Some(Some(listed)) => self.begin(file_id, why, listed, None),
        }
    }

    fn read(&mut self) {
        let Some(mut r) = self.reading.take() else {
            return;
        };
        let bytes = &mut r.bytes;
        let rb = match r
            .rb
            .step_feeding(PIECE, &mut |b| bytes.extend_from_slice(b))
        {
            Ok(None) => {
                self.reading = Some(r);
                return;
            }
            Ok(Some(rb)) => rb,
            Err(_) => return self.wait(r.file_id),
        };
        let id = SegmentIdentity {
            store_id: self.store_id,
            file_id: r.file_id,
            generation: r.listed.generation,
        };
        // A refusal (another store, a newer version) names no region: only the hash speaks for the file.
        let regions = scan(&r.bytes, &id, ScanLimit::End)
            .map(|s| s.regions)
            .unwrap_or_default();
        let pass = Pass {
            matched: rb.matched,
            regions,
            cache_dropped: rb.cache_dropped,
        };
        if r.first.is_none() && second_read(r.why, &pass) {
            return self.begin(r.file_id, r.why, r.listed, Some(pass));
        }
        // Q-10256, Q-11569: a matching read then a mismatching one decides nothing, whatever the cache.
        if r.first.as_ref().is_some_and(|f| f.matched) && !pass.matched {
            return self.wait(r.file_id);
        }
        let ex = Examined {
            listed: r.listed,
            matched: pass.matched,
            regions: pass.regions,
            cache_dropped: pass.cache_dropped,
        };
        self.decide(r.file_id, ex);
    }

    fn decide(&mut self, file_id: u64, ex: Examined) {
        self.retry.remove(&file_id);
        match ex.row() {
            // Q-11768: no mark for row 1; a span found again is examined after the retry wait.
            1 => {
                self.latch.withdraw(file_id);
                self.handed(file_id, true);
                self.wait(file_id);
            }
            4 => self.handed(file_id, false),
            _ => self.to_record = Some((file_id, ex.clone())),
        }
        self.examined.insert(file_id, ex);
        if self.to_record.is_some() {
            self.record();
        }
    }

    fn handed(&self, file_id: u64, transient: bool) {
        if let Some(h) = &self.check {
            h.examined(file_id, transient);
        }
    }

    fn record(&mut self) {
        let Some((file_id, ex)) = self.to_record.take() else {
            return;
        };
        let now = self.clock.wall().0;
        match self.segments.quarantine(file_id, ex.listed.hash, now) {
            None => {
                self.busy = true;
                self.to_record = Some((file_id, ex));
            }
            Some(Ok(_)) => self.handed(file_id, false),
            Some(Err(_)) => {
                self.examined.remove(&file_id);
                self.wait(file_id);
            }
        }
    }
}

/// The two-read rule, whoever reads: a reader's span with a mismatch or a region is read again with a fresh drop,
/// and a mismatch read through the cache is read again (A1.3, Q-10256).
fn second_read(why: Why, p: &Pass) -> bool {
    (why == Why::Reader && (!p.matched || !p.regions.is_empty()))
        || (!p.matched && !p.cache_dropped)
}

impl Background for Examine {
    fn next(&mut self) -> Next {
        if std::mem::take(&mut self.busy) {
            return Next::Idle;
        }
        if self.to_record.is_some() {
            Next::Device(0)
        } else if self.reading.is_some() || self.candidate().is_some() {
            Next::Device(PIECE as u64)
        } else {
            Next::Idle
        }
    }

    fn step(&mut self) {
        if self.to_record.is_some() {
            self.record();
        } else if self.reading.is_some() {
            self.read();
        } else {
            self.start();
        }
    }
}
