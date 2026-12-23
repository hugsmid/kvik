//! One look at a hole: a fresh listing, every file that may hold its positions read from the device, and what is still
//! missing by the file it was in (Q-13018, Q-13019).

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};

use kvik_log::batch::SegmentIdentity;
use kvik_log::fs::{Fs, OpenMode};
use kvik_log::header::{FileHeader, HEADER_LEN};
use kvik_log::manifest::LossCause;
use kvik_log::name::SegmentName;
use kvik_log::scan::{HeaderState, ScanLimit, scan};
use kvik_log::store::LOG_DIR;

use super::super::Listed;
use super::super::loss::{LostSpan, spans};
use super::Records;
use super::ranges::{Ranges, minus, within};
use crate::durable::release::DeviceReadBack;
use crate::durable::scrub::PIECE;
use crate::durable::side_names::COPY_TMP;

/// Lost positions of one file: what two looks are compared by.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Piece {
    pub(super) generation: u32,
    /// The file they were in; of files gone that no description tells apart, the lowest id (Q-13019).
    pub(super) file_id: u64,
    pub(super) gone: bool,
    pub(super) listed: Option<Listed>,
    pub(super) spans: Vec<LostSpan>,
}

/// What a look found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Seen {
    /// Every position is in a verified batch.
    Whole,
    /// So are they, and the damaged segment's bytes are sound.
    Sound,
    /// These are in none.
    Lost(Vec<Piece>),
    /// Nothing can be said now; the segment health names for it, if the device is at fault.
    Undecided(Option<u64>),
}

/// The positions looked for: `first..=last`, before segment `next`, in ids above `floor`.
#[derive(Clone, Copy, Debug)]
pub(super) struct Target {
    pub(super) generation: u32,
    /// `None` for those of `damaged`, whose header does not say.
    pub(super) first: Option<u64>,
    pub(super) damaged: Option<u64>,
    /// The first position above `floor`, if known: where a file starts that has no other below it.
    pub(super) start: Option<u64>,
    pub(super) last: u64,
    pub(super) next: u64,
    pub(super) floor: u64,
}

/// The log directory as listed once.
#[derive(Default)]
pub(super) struct Names {
    /// The segments, by file id; of one id the highest generation's, sealed if one is.
    all: BTreeMap<u64, SegmentName>,
    /// Those a copy is on its way for.
    swapping: BTreeSet<u64>,
}

impl Names {
    pub(super) fn get(&self, file_id: u64) -> Option<SegmentName> {
        self.all.get(&file_id).copied()
    }
}

/// The store a look reads.
#[derive(Clone, Copy)]
pub(super) struct Place<'a> {
    pub(super) fs: &'a dyn Fs,
    pub(super) dir: &'a Path,
    pub(super) store_id: [u8; 16],
}

impl Place<'_> {
    pub(super) fn list(&self) -> io::Result<Names> {
        let mut n = Names::default();
        for e in self.fs.read_dir(&self.dir.join(LOG_DIR))? {
            if let Some(name) = SegmentName::parse(&e.name) {
                let held = n.all.entry(name.file_id).or_insert(name);
                *held = (*held).max(name);
            } else if let Some(name) = e.name.strip_suffix(COPY_TMP).and_then(SegmentName::parse) {
                n.swapping.insert(name.file_id);
            }
        }
        Ok(n)
    }

    fn path(&self, n: SegmentName) -> PathBuf {
        self.dir.join(LOG_DIR).join(n.to_string())
    }

    fn id(&self, n: SegmentName) -> SegmentIdentity {
        SegmentIdentity {
            store_id: self.store_id,
            file_id: n.file_id,
            generation: n.generation,
        }
    }

    /// The first bytes of `n` from the device; `Ok(None)` if the cache was not dropped.
    fn head(&self, n: SegmentName, len: usize) -> io::Result<Option<Vec<u8>>> {
        let f = self.fs.open(&self.path(n), OpenMode::Read)?;
        if !f.drop_cache()? {
            return Ok(None);
        }
        let mut b = vec![0; len];
        let mut got = 0;
        while got < len {
            match f.read_at(&mut b[got..], got as u64)? {
                0 => break,
                k => got += k,
            }
        }
        b.truncate(got);
        Ok(Some(b))
    }

    /// The base in `head` if it is `n`'s own valid header; 0 for one not yet in use.
    fn base(&self, n: SegmentName, head: &[u8]) -> Option<u64> {
        let h = head.get(..HEADER_LEN).and_then(FileHeader::decode)?;
        let own = (h.store_id, h.file_id, h.generation);
        (own == (self.store_id, n.file_id, n.generation)).then_some(h.base_sequence)
    }

    /// Whether `file_id` is under neither name, asked of each name and not of a listing; any other error fails.
    fn gone(&self, generation: u32, file_id: u64) -> io::Result<bool> {
        for sealed in [true, false] {
            let name = SegmentName {
                generation,
                file_id,
                sealed,
            };
            match self.fs.open(&self.path(name), OpenMode::Read) {
                Ok(_) => return Ok(false),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(true)
    }

    /// The first segment of `generation` in `names` above `file_id` with a valid base, with that base.
    pub(super) fn base_above(
        &self,
        names: &Names,
        generation: u32,
        file_id: u64,
    ) -> io::Result<Option<(u64, u64)>> {
        let above = names.all.range(file_id + 1..).map(|(_, n)| *n);
        for n in above.filter(|n| n.generation == generation) {
            let head = self.head(n, HEADER_LEN)?.unwrap_or_default();
            if let Some(base) = self.base(n, &head).filter(|&b| b > 0) {
                return Ok(Some((n.file_id, base)));
            }
        }
        Ok(None)
    }

    /// The base in the valid header of `n`.
    pub(super) fn own_base(&self, n: SegmentName) -> io::Result<Option<u64>> {
        let head = self.head(n, HEADER_LEN)?.unwrap_or_default();
        Ok(self.base(n, &head).filter(|&b| b > 0))
    }
}

/// A file read whole.
struct Read {
    name: SegmentName,
    /// Its first position, as its header or what lies below it says.
    base: Option<u64>,
    held: Ranges,
    last_time: Option<i64>,
    /// The lost spans of its described range, or of its own up to the next file's.
    lost: Vec<LostSpan>,
    sound: bool,
}

/// A look under way.
pub(super) struct Look {
    pub(super) t: Target,
    /// Ids to read, ascending, with each header's base.
    todo: Vec<(SegmentName, Option<u64>)>,
    gone: Vec<u64>,
    /// The commit time of the first batch of the segment after.
    after: Option<i64>,
    reading: Option<(DeviceReadBack, Vec<u8>)>,
    read: Vec<Read>,
}

impl Look {
    /// Finds the files to read: down from the segment after, until one whose base is not above the first position.
    /// Fails with what the look then comes to.
    pub(super) fn begin(p: Place<'_>, names: &Names, t: Target) -> Result<Look, Seen> {
        let io = |f: u64| move |_: io::Error| Seen::Undecided(Some(f));
        let near = t.next - 1;
        let of = |id| names.get(id).filter(|n| n.generation == t.generation);
        let Some(next) = of(t.next) else {
            return Err(Seen::Undecided(Some(near)));
        };
        let head = p
            .head(next, PIECE)
            .map_err(io(t.next))?
            .ok_or(Seen::Undecided(None))?;
        if p.base(next, &head) != Some(t.last + 1) {
            return Err(Seen::Undecided(None));
        }
        let after = scan(&head, &p.id(next), ScanLimit::End)
            .ok()
            .and_then(|s| s.batches.first().map(|b| b.commit))
            .filter(|c| c.first_sequence == t.last + 1)
            .map(|c| c.commit_time);
        let (mut todo, mut gone) = (Vec::new(), Vec::new());
        for id in (t.floor + 1..t.next).rev() {
            if names.get(id).is_some_and(|n| n.generation < t.generation) {
                break;
            }
            // A swap under way: the file is about to be another.
            if names.swapping.contains(&id) {
                return Err(Seen::Undecided(None));
            }
            let Some(n) = of(id) else {
                if !p.gone(t.generation, id).map_err(io(id))? {
                    return Err(Seen::Undecided(None));
                }
                gone.push(id);
                continue;
            };
            let head = p
                .head(n, HEADER_LEN)
                .map_err(io(id))?
                .ok_or(Seen::Undecided(None))?;
            let base = p.base(n, &head);
            if base == Some(0) {
                continue;
            }
            todo.push((n, base));
            let below = |f| base.is_some_and(|b| b <= f);
            if t.first
                .map_or(base.is_some() && Some(id) < t.damaged, below)
            {
                break;
            }
        }
        todo.reverse();
        gone.reverse();
        Ok(Look {
            t,
            todo,
            gone,
            after,
            reading: None,
            read: Vec::new(),
        })
    }

    /// The files the look rests on, gone ones too.
    pub(super) fn ids(&self) -> impl Iterator<Item = u64> + '_ {
        let read = self.todo.iter().map(|(n, _)| n.file_id);
        read.chain(self.gone.iter().copied())
    }

    /// Reads one piece; what the look found once every file is read.
    pub(super) fn step(
        &mut self,
        p: Place<'_>,
        now: i64,
        records: &mut dyn Records,
    ) -> Option<Seen> {
        let Some(&(name, base)) = self.todo.first() else {
            return Some(self.pieces(records).unwrap_or_else(|s| s));
        };
        let failed = Some(Seen::Undecided(Some(name.file_id)));
        if self.reading.is_none() {
            // The hash is not asked of these bytes: what no good batch holds is lost whatever they hash to.
            match DeviceReadBack::start(p.fs, &p.path(name), [0; 32], now) {
                Ok(rb) => self.reading = Some((rb, Vec::new())),
                Err(_) => return failed,
            }
        }
        let (rb, bytes) = self.reading.as_mut()?;
        let done = match rb.step_feeding(PIECE, &mut |b| bytes.extend_from_slice(b)) {
            Ok(None) => return None,
            Ok(Some(done)) => done,
            Err(_) => return failed,
        };
        // Q-10378: nothing is lost by a read that may be the page cache's.
        if !done.cache_dropped {
            return Some(Seen::Undecided(None));
        }
        let (_, bytes) = self.reading.take()?;
        self.todo.remove(0);
        // A refusal (another store, a newer version) names no lost position (Q-12739).
        let Ok(s) = scan(&bytes, &p.id(name), ScanLimit::End) else {
            return failed;
        };
        let Some(listed) = records.segment(name.file_id) else {
            return Some(Seen::Undecided(None));
        };
        if s.header == HeaderState::Invalid && base.is_some() {
            return Some(Seen::Undecided(None));
        }
        let before = self.read.last().map(|r| r.end());
        let first = base.or(before.map(|b| b + 1)).or(self.t.start);
        let next = self.todo.iter().find_map(|(_, b)| *b);
        let end = match &s.seal {
            Some(seal) => seal.trailer.last_sequence,
            None => next.map_or(self.t.last, |b| b - 1),
        };
        let own = first.map(|a| ((name.generation, a), (name.generation, end)));
        let range = listed.and_then(|l| l.range).or(own);
        let Some(range) = range else {
            return Some(Seen::Undecided(None));
        };
        self.read.push(Read {
            name,
            base: first,
            held: s
                .batches
                .iter()
                .map(|b| (b.commit.first_sequence, b.commit.last_sequence))
                .collect(),
            last_time: s.batches.last().map(|b| b.commit.commit_time),
            lost: spans(&s, bytes.len() as u64, range),
            sound: s.regions.is_empty() && s.seal.is_some(),
        });
        None
    }

    fn pieces(&self, records: &mut dyn Records) -> Result<Seen, Seen> {
        const WAIT: Seen = Seen::Undecided(None);
        // The damaged segment's first position, now that the one below it is read.
        let own = self
            .read
            .iter()
            .find(|r| Some(r.name.file_id) == self.t.damaged);
        let first = self.t.first.or(own.and_then(|r| r.base)).ok_or(WAIT)?;
        let owed = records.owed(self.t.generation, first, self.t.last);
        let held: Ranges = self.read.iter().flat_map(|r| r.held.clone()).collect();
        let mut missing = minus(owed.ok_or(WAIT)?, &held);
        let mut out = Vec::new();
        for r in &self.read {
            let file_id = r.name.file_id;
            let mine: Vec<LostSpan> = r.lost.iter().flat_map(|s| clip(s, &missing)).collect();
            if mine.is_empty() {
                continue;
            }
            let listed = records.segment(file_id).ok_or(WAIT)?;
            if !r.name.sealed {
                return Err(WAIT);
            }
            missing = minus(missing, &positions(&mine));
            // The examination of a listed segment compares its own read's spans with these: they are not clipped.
            let spans = if listed.is_some() {
                r.lost.clone()
            } else {
                mine
            };
            out.push(Piece {
                generation: self.t.generation,
                file_id,
                gone: false,
                listed,
                spans,
            });
        }
        let mut unlisted = None;
        for &file_id in &self.gone {
            let Some(l) = records.segment(file_id).ok_or(WAIT)? else {
                unlisted = unlisted.or(Some(file_id));
                continue;
            };
            let described = l.range.map_or(Vec::new(), |(a, z)| vec![(a.1, z.1)]);
            let mine = within(&missing, &described);
            if !mine.is_empty() {
                missing = minus(missing, &mine);
                out.push(self.without_bytes(file_id, Some(l), &mine));
            }
        }
        if !missing.is_empty() {
            let file_id = unlisted.unwrap_or(self.t.next);
            out.push(self.without_bytes(file_id, None, &missing));
        }
        out.sort_by_key(|p| p.file_id);
        Ok(match out.is_empty() {
            true if own.is_some_and(|r| r.sound) => Seen::Sound,
            true => Seen::Whole,
            false => Seen::Lost(out),
        })
    }

    /// Positions of a file that is gone (Q-13019).
    fn without_bytes(&self, file_id: u64, listed: Option<Listed>, lost: &Ranges) -> Piece {
        let before = |a: u64| {
            let below = self.read.iter().rev().find(|r| r.name.file_id < file_id);
            below.filter(|r| r.end() + 1 == a).and_then(|r| r.last_time)
        };
        let span = |&(first, last): &(u64, u64)| LostSpan {
            first,
            last,
            start: 0,
            end: 0,
            cause: LossCause::Corruption,
            time_before: before(first),
            time_after: self.after.filter(|_| last == self.t.last),
        };
        Piece {
            generation: self.t.generation,
            file_id,
            gone: true,
            listed,
            spans: lost.iter().map(span).collect(),
        }
    }
}

impl Read {
    /// The last position the file holds, or the one below its base.
    fn end(&self) -> u64 {
        let below = self.base.map_or(0, |b| b.saturating_sub(1));
        self.held.last().map_or(below, |r| r.1)
    }
}

fn positions(spans: &[LostSpan]) -> Ranges {
    spans.iter().map(|s| (s.first, s.last)).collect()
}

/// The parts of `s` that `missing` holds, each with its bytes: a record names no position another file holds.
fn clip(s: &LostSpan, missing: &Ranges) -> Vec<LostSpan> {
    let part = |(first, last)| LostSpan { first, last, ..*s };
    within(missing, &[(s.first, s.last)])
        .into_iter()
        .map(part)
        .collect()
}
