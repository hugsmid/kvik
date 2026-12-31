//! The examination of a damaged sealed segment that holds back the listing of those above it: once two looks at the
//! device agree, its lost positions are recorded and it is described as it stands (`docs/spec.md` §8 Corrupt block,
//! Q-13841). An I/O error, a cache that was not dropped or a doubtful listing never makes a description.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;

use kvik_files::desc::{FileClass, FileDescription, kind};
use kvik_log::batch::SegmentIdentity;
use kvik_log::fs::Fs;
use kvik_log::header::HEADER_LEN;
use kvik_log::manifest::LossCause;
use kvik_log::name::SegmentName;
use kvik_log::scan::{ScanLimit, ScanReport, scan};
use kvik_log::store::LOG_DIR;
use kvik_log::writer::share::{Background, Next};
use kvik_log::writer::{DescribeError, describe_sealed};
use sha2::{Digest, Sha256};

use super::super::loss::{LostSpan, spans};
use super::super::{Parts, Retry};
use super::look::{Names, Place};
use super::ranges::Ranges;
use super::{Below, Records};
use crate::durable::loss::Latch;
use crate::durable::release::DeviceReadBack;
use crate::durable::scrub::PIECE;
use crate::env::Clock;

/// A sealed segment no record lists, as one look found it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Stands {
    pub(crate) generation: u32,
    pub(crate) file_id: u64,
    /// Of the bytes as read.
    pub(crate) hash: [u8; 32],
    /// `None` for one that no position is left to.
    pub(crate) range: Option<(u64, u64)>,
    /// The positions of `range` that verified batches hold, or that no byte stands for ([`spans`]).
    pub(crate) held: Ranges,
    /// The others.
    pub(crate) spans: Vec<LostSpan>,
    /// Header, trailer and `file_crc32c` agree.
    pub(crate) sound: bool,
}

impl Stands {
    pub(crate) fn description(&self) -> FileDescription {
        let g = self.generation;
        FileDescription {
            kind: kind::LOG_SEGMENT,
            class: FileClass::None,
            generation: g,
            file_id: self.file_id,
            range: self.range.map(|(a, z)| ((g, a), (g, z))),
            hash: self.hash,
            inputs: Vec::new(),
        }
    }
}

/// The positions of `first..=last` that need no loss. Not taken from the lost spans, which are checked against them.
pub(super) fn held(report: &ScanReport<'_>, (first, last): (u64, u64)) -> Ranges {
    let mut out = Vec::with_capacity(report.batches.len());
    let (mut next, mut from) = (first, HEADER_LEN as u64);
    for b in &report.batches {
        let c = &b.commit;
        let gap = b.offset <= from;
        let lowest = if gap { next } else { c.first_sequence };
        out.push((lowest.min(c.first_sequence), c.last_sequence));
        next = c.last_sequence.saturating_add(1);
        from = b.end();
    }
    if report.seal.as_ref().is_some_and(|s| s.start <= from) && next <= last {
        out.push((next, last));
    }
    out
}

/// The positions from `first` to the first batch of `report`, of which its bytes say nothing: a lost span with no bytes,
/// as that of a cut.
pub(super) fn unsaid(report: &ScanReport<'_>, first: u64) -> Option<LostSpan> {
    let start = HEADER_LEN as u64;
    let b = report.batches.first().filter(|b| b.offset <= start)?;
    let last = b.commit.first_sequence.checked_sub(1)?;
    (first <= last).then_some(LostSpan {
        first,
        last,
        start,
        end: start,
        cause: LossCause::Corruption,
        time_before: None,
        time_after: Some(b.commit.commit_time),
    })
}

/// What came of asking for a description.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Described {
    /// A record lists the segment now, or did already.
    Listed,
    /// The record names a position above the synced mark: asked again.
    Later,
    /// A position is in no verified batch and in no record, or no record may be written.
    Refused,
}

/// Nothing can be said now; the segment health names for it, if the device is at fault.
type Doubt = Option<u64>;

/// One look under way.
struct Sight {
    name: SegmentName,
    names: Names,
    /// The files the writer has still to act on.
    way: Arc<BTreeSet<u64>>,
    below: Below,
    reading: Option<(SegmentName, DeviceReadBack, Vec<u8>)>,
    /// The segment's bytes, once read whole.
    own: Option<Vec<u8>>,
    /// The next id to look at for where the segment ends, its own trailer not saying.
    above: u64,
}

/// What stands above a segment whose trailer does not read.
enum Above {
    /// The first position of what follows.
    From(u64),
    /// Its header does not read: its first verified batch says.
    Read(SegmentName),
}

impl Sight {
    /// `Ok(None)` while the records cannot be asked.
    fn begin(
        p: Place<'_>,
        (generation, file_id): (u32, u64),
        way: Arc<BTreeSet<u64>>,
        records: &mut dyn Records,
    ) -> Result<Option<Sight>, Doubt> {
        let names = p.list().map_err(|_| Some(file_id))?;
        // A directory without the newest file is not the log's: the open segment, or the mark's.
        if way.last().is_none_or(|f| names.get(*f).is_none()) {
            return Err(Some(file_id));
        }
        let name = names
            .get(file_id)
            .filter(|n| n.sealed && n.generation == generation)
            .filter(|_| !names.swapping(file_id) && !way.contains(&file_id))
            .ok_or(None)?;
        let below = records.below(generation, file_id, u64::MAX);
        Ok(below.map(|below| Sight {
            name,
            names,
            way,
            below,
            reading: None,
            own: None,
            above: file_id.saturating_add(1),
        }))
    }

    /// Reads one piece; what the look found once it is known where the segment ends.
    fn step(&mut self, p: Place<'_>, now: i64) -> Result<Option<Stands>, Doubt> {
        if self.reading.is_none() {
            let name = match self.own {
                None => self.name,
                Some(_) => match self.seek(p)? {
                    Above::From(next) => return self.stands(p, Some(next - 1)),
                    Above::Read(n) => n,
                },
            };
            // The hash is not asked of these bytes: it is what is looked for.
            let rb = DeviceReadBack::start(p.fs, &p.path(name), [0; 32], now)
                .map_err(|_| Some(name.file_id))?;
            self.reading = Some((name, rb, Vec::new()));
        }
        let Some((name, rb, bytes)) = &mut self.reading else {
            return Ok(None);
        };
        let done = rb
            .step_feeding(PIECE, &mut |b| bytes.extend_from_slice(b))
            .map_err(|_| Some(name.file_id))?;
        let Some(done) = done else {
            return Ok(None);
        };
        // Q-10378: a read that may be the page cache's says nothing.
        if !done.cache_dropped {
            return Err(None);
        }
        let Some((name, _, bytes)) = self.reading.take() else {
            return Ok(None);
        };
        if self.own.is_none() {
            self.own = Some(bytes);
            return self.stands(p, None);
        }
        let s = scan(&bytes, &p.id(name), ScanLimit::End).map_err(|_| Some(name.file_id))?;
        match s.batches.first() {
            Some(b) => self.stands(p, Some(b.commit.first_sequence.saturating_sub(1))),
            None => {
                self.above = name.file_id.saturating_add(1);
                Ok(None)
            }
        }
    }

    /// The next segment above that may say where this one ends. The header of a segment not yet in use says nothing.
    fn seek(&self, p: Place<'_>) -> Result<Above, Doubt> {
        for id in self.above..=self.names.last() {
            let Some(n) = self.names.get(id) else {
                self.is_gone(p, id)?;
                continue;
            };
            if n.generation != self.name.generation || self.names.swapping(id) {
                return Err(None);
            }
            let head = p.head(n, HEADER_LEN).map_err(|_| Some(id))?;
            match p.base(n, &head.ok_or(None)?) {
                Some(0) => {}
                Some(base) => return Ok(Above::From(base)),
                None if self.way.contains(&id) => return Err(None),
                None => return Ok(Above::Read(n)),
            }
        }
        Err(None)
    }

    /// A file the listing does not show is under neither name.
    fn is_gone(&self, p: Place<'_>, id: u64) -> Result<(), Doubt> {
        match p.gone(self.name.generation, id) {
            Ok(true) => Ok(()),
            Ok(false) => Err(None),
            Err(_) => Err(Some(id)),
        }
    }

    /// The segment from its own bytes, `above` being the last position before what follows it; `Ok(None)` while that
    /// is not known and has to be.
    fn stands(&self, p: Place<'_>, above: Option<u64>) -> Result<Option<Stands>, Doubt> {
        let (g, file_id) = (self.name.generation, self.name.file_id);
        let Some(bytes) = &self.own else {
            return Ok(None);
        };
        // A refusal (another store, a newer version) is no damage (Q-12739).
        let s = scan(bytes, &p.id(self.name), ScanLimit::End).map_err(|_| Some(file_id))?;
        let trailer = s.seal.as_ref().map(|s| &s.trailer);
        let trailer = trailer.filter(|t| t.batch_count > 0);
        let Some(last) = trailer.map(|t| t.last_sequence).or(above) else {
            return Ok(None);
        };
        let base = p.base(self.name, bytes).filter(|&b| b > 0);
        let said = base.or(trailer.map(|t| t.first_sequence));
        let first = match said {
            Some(first) => Some(first),
            None => {
                for id in self.below.id.saturating_add(1)..file_id {
                    if self.names.get(id).is_none() {
                        self.is_gone(p, id)?;
                    }
                }
                match self.below.id {
                    0 if g == 0 => Some(1),
                    0 => None,
                    _ => Some(self.below.last.saturating_add(1)),
                }
            }
        };
        let batches = (s.batches.first(), s.batches.last());
        let (first, last) = match batches {
            (Some(a), Some(z)) => {
                let own = a.commit.first_sequence;
                let first = first.map_or(own, |f| f.min(own));
                (first, last.max(z.commit.last_sequence))
            }
            _ => (first.ok_or(None)?, last),
        };
        let range = (first <= last).then_some((first, last));
        let mut lost = range.map_or(Vec::new(), |(a, z)| {
            spans(&s, bytes.len() as u64, ((g, a), (g, z)))
        });
        // Another segment may have held what lies between this one and the one described below it, unless they are
        // neighbours; no recovery gap can be told from its positions then.
        let apart = said.is_none() && self.below.id.saturating_add(1) < file_id;
        let gap = range.filter(|_| apart).and_then(|r| unsaid(&s, r.0));
        let from = gap.map(|g| g.last + 1);
        lost.splice(0..0, gap);
        Ok(Some(Stands {
            generation: g,
            file_id,
            hash: Sha256::digest(bytes).into(),
            range,
            held: range.map_or(Vec::new(), |(a, z)| held(&s, (from.unwrap_or(a), z))),
            spans: lost,
            sound: base.is_some() && s.seal.as_ref().is_some_and(|s| s.file_crc_matches(bytes)),
        }))
    }
}

#[derive(Debug, Default)]
struct Item {
    kept: Option<Stands>,
    retry: Option<Retry>,
}

pub(crate) struct Describe {
    fs: Arc<dyn Fs>,
    dir: PathBuf,
    store_id: [u8; 16],
    clock: Arc<dyn Clock>,
    latch: Arc<Latch>,
    records: Box<dyn Records>,
    items: BTreeMap<(u32, u64), Item>,
    looking: Option<Sight>,
    /// Agreed on, and not taken by the records yet.
    agreed: Option<Stands>,
    busy: bool,
}

impl Describe {
    pub(super) fn new(p: &Parts, records: Box<dyn Records>) -> Self {
        Self {
            fs: p.fs.clone(),
            dir: p.dir.clone(),
            store_id: p.store_id,
            clock: p.clock.clone(),
            latch: p.latch.clone(),
            records,
            items: BTreeMap::new(),
            looking: None,
            agreed: None,
            busy: false,
        }
    }

    fn mono(&self) -> u64 {
        self.clock.monotonic().0
    }

    fn candidate(&self) -> Option<(u32, u64)> {
        let mono = self.mono();
        self.records.blocked().into_iter().find(|s| {
            let retry = self.items.get(s).and_then(|i| i.retry.as_ref());
            retry.is_none_or(|r| r.at <= mono)
        })
    }

    fn start(&mut self) {
        let Some(s) = self.candidate() else {
            return;
        };
        // The store cannot write, or its log does not run yet.
        let Some(way) = self.records.on_way() else {
            return self.doubted(s, None);
        };
        let place = Place {
            fs: &*self.fs,
            dir: &self.dir,
            store_id: self.store_id,
        };
        match Sight::begin(place, s, way, &mut *self.records) {
            Ok(Some(sight)) => self.looking = Some(sight),
            Ok(None) => self.busy = true,
            Err(doubt) => self.doubted(s, doubt),
        }
    }

    fn read(&mut self) {
        let Some(mut sight) = self.looking.take() else {
            return;
        };
        let place = Place {
            fs: &*self.fs,
            dir: &self.dir,
            store_id: self.store_id,
        };
        match sight.step(place, self.clock.wall().0) {
            Ok(None) => self.looking = Some(sight),
            Ok(Some(found)) => self.seen(found),
            Err(doubt) => self.doubted((sight.name.generation, sight.name.file_id), doubt),
        }
    }

    /// Two looks that agree in everything are acted on; else the later counts as the first.
    fn seen(&mut self, found: Stands) {
        self.name(found.file_id, None);
        let mono = self.mono();
        let item = self
            .items
            .entry((found.generation, found.file_id))
            .or_default();
        if item.kept.as_ref() == Some(&found) {
            self.agreed = Some(found);
            return;
        }
        item.kept = Some(found);
        item.retry = Some(Retry::after(None, mono));
    }

    fn act(&mut self) {
        let Some(s) = self.agreed.take() else {
            return;
        };
        let at = (s.generation, s.file_id);
        let whole = match s.sound.then(|| self.checked(&s)) {
            Some(Err(_)) => return self.doubted(at, Some(s.file_id)),
            Some(Ok(whole)) => whole,
            None => None,
        };
        let now = self.clock.wall().0;
        match self.records.describe(whole.as_ref().unwrap_or(&s), now) {
            None => {
                self.busy = true;
                self.agreed = Some(s);
            }
            Some(Ok(Described::Listed)) => {
                self.items.remove(&at);
                if whole.is_some() {
                    self.latch.withdraw(s.file_id);
                }
            }
            Some(Ok(Described::Later)) => self.put_off(at),
            Some(Ok(Described::Refused) | Err(_)) => self.doubted(at, None),
        }
    }

    /// `s` as its own checks describe it, now that they pass: `None` if they still fail.
    fn checked(&self, s: &Stands) -> std::io::Result<Option<Stands>> {
        let id = SegmentIdentity {
            store_id: self.store_id,
            file_id: s.file_id,
            generation: s.generation,
        };
        match describe_sealed(&*self.fs, &self.dir.join(LOG_DIR), &id) {
            Ok(f) if f.sha256 == s.hash => Ok(Some(Stands {
                range: f.sequences,
                held: f.sequences.into_iter().collect(),
                spans: Vec::new(),
                ..s.clone()
            })),
            Ok(_) => Err(std::io::Error::other("the file changed")),
            Err(DescribeError::Io(e)) => Err(e),
            Err(DescribeError::NotSealed | DescribeError::Invalid(_)) => Ok(None),
        }
    }

    fn doubted(&mut self, at: (u32, u64), doubt: Doubt) {
        self.name(at.1, doubt);
        self.items.entry(at).or_default().kept = None;
        self.put_off(at);
    }

    fn put_off(&mut self, at: (u32, u64)) {
        let mono = self.mono();
        let item = self.items.entry(at).or_default();
        item.retry = Some(Retry::after(item.retry.as_ref(), mono));
    }

    /// The first field keeps these apart from the names of the examination of holes.
    fn name(&self, segment: u64, unreadable: Doubt) {
        self.latch.name_hole((3, segment, 0), unreadable);
    }
}

impl Background for Describe {
    fn next(&mut self) -> Next {
        if std::mem::take(&mut self.busy) {
            Next::Idle
        } else if self.agreed.is_some() {
            Next::Device(0)
        } else if self.looking.is_some() || self.candidate().is_some() {
            Next::Device(PIECE as u64)
        } else {
            Next::Idle
        }
    }

    fn step(&mut self) {
        if self.agreed.is_some() {
            self.act();
        } else if self.looking.is_some() {
            self.read();
        } else {
            self.start();
        }
    }
}
