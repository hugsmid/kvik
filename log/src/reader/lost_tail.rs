//! What a segment before the mark's lost at its end: only the mark's can have a torn tail, so what lies between its
//! last batch and its known end is lost (`spec.md` §3 Recovery rule 2, Q-13337 (b)).

use super::continuity::Judged;
use super::continuity::base_in;
use super::files::{OpenSegment, read_at_full};
use super::{LogReader, MAX_SEGMENT_FILE, ReadEvent, ReaderError, View, io_err};
use crate::batch::SegmentIdentity;
use crate::block::{block_type, read_block};
use crate::error::FormatError;
use crate::fs::FsFile;
use crate::header::HEADER_LEN;
use crate::mark::MarkSlot;
use crate::name::SegmentName;
use crate::scan::{Found, HeaderState, InvalidRegion, LossCause, Resume, ScanLimit, Scanner, Tail};
use crate::sealed_check::Named;
use crate::writer::Position;

/// Where a segment of an earlier generation ends, by what is around it. Headers are read afresh, not from
/// [`super::continuity::Verified`], so that a pass and a lookup of any two readers judge the same file alike.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct TailEnd {
    /// The last sequence the segment, with any unreadable whole after it, can have held; set-aside ones included.
    held: Option<u64>,
    /// `held`, or the restored end if that is lower.
    in_force: Option<u64>,
    /// The segment whose first position gives `held`.
    next: Option<SegmentName>,
}

impl TailEnd {
    /// The last sequence no later segment of the generation is judged to miss.
    pub(super) fn floor(&self) -> Option<u64> {
        self.held.or(self.in_force)
    }
}

/// What follows the last batch of a segment read to its end, where no seal reads.
#[derive(Clone, Copy, Debug)]
pub(super) struct Unsealed {
    /// To the file's end, zeros included, so that every reader gives it one span.
    region: InvalidRegion,
    /// The last sequence before it: its last batch's, else the one below its header's `base_sequence`.
    held: Option<u64>,
    /// It begins with a valid seal block: every batch before it was read (Q-13629).
    seal_blocks: bool,
}

impl Unsealed {
    /// `s`, a scan of the whole file, has returned its last item.
    pub(super) fn of(s: &Scanner<'_>) -> Option<Self> {
        let bytes = s.bytes();
        let cause = match s.tail()? {
            Tail::Torn { cause, .. } => *cause,
            Tail::Clean { .. } => LossCause::Corruption,
        };
        let from = s.resume_point();
        let len = bytes.len() as u64;
        let seal_blocks = read_block(bytes, from.offset, len).is_ok_and(|b| {
            matches!(
                b.header.block_type,
                block_type::SEGMENT_INDEX | block_type::SERIES_BATCHES | block_type::TRAILER
            )
        });
        Some(Self {
            region: InvalidRegion {
                start: from.offset,
                end: len.max(from.offset),
                last_sequence_before: from.last_sequence,
                first_sequence_after: None,
                cause,
            },
            held: from.last_sequence.or(below_base(s.header())),
            seal_blocks,
        })
    }

    pub(super) fn held(&self) -> Option<u64> {
        self.held
    }

    /// What follows `from`, the point read to, in a segment since cut below it to `len` bytes.
    pub(super) fn past(from: Resume, header: HeaderState, len: u64) -> Self {
        Self {
            region: InvalidRegion {
                start: from.offset,
                end: len.max(from.offset),
                last_sequence_before: from.last_sequence,
                first_sequence_after: None,
                cause: LossCause::Corruption,
            },
            held: from.last_sequence.or(below_base(header)),
            seal_blocks: false,
        }
    }

    /// The last sequence a region that ran to the mark, met just before it in segment `n`, took with it.
    fn reported(&self, n: SegmentName, to_mark: Option<ToMark>) -> u64 {
        to_mark
            .filter(|t| (t.file_id, t.before) == (n.file_id, self.region.last_sequence_before))
            .map_or(0, |t| t.last)
    }

    /// Whether positions in force above `last` are lost with it, in a segment ending at `end`.
    fn loses(&self, last: u64, end: &TailEnd) -> bool {
        end.in_force.map_or(!self.seal_blocks, |e| e > last)
    }
}

/// The last sequence below a segment's `base_sequence`.
fn below_base(header: HeaderState) -> Option<u64> {
    match header {
        HeaderState::Valid(h) => h.base_sequence.checked_sub(1),
        HeaderState::Invalid => None,
    }
}

/// The mark a read goes up to, as far as the ends of the segments before its own need it.
#[derive(Clone, Copy, Debug)]
pub(super) struct Until {
    pub(super) generation: u32,
    pub(super) file_id: u64,
    pub(super) last_sequence: u64,
}

impl Until {
    pub(super) fn of(m: &MarkSlot) -> Self {
        Self {
            generation: m.generation,
            file_id: m.file_id,
            last_sequence: m.last_sequence,
        }
    }

    /// Whether segment `n`, read to its end, is one that cannot end in a torn tail: any before the mark's, sealed or
    /// not.
    pub(super) fn is_past(&self, n: SegmentName) -> bool {
        (n.generation, n.file_id) < (self.generation, self.file_id)
    }
}

/// A region found to run to the mark, with no batch after it: every position up to the mark's last was in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ToMark {
    pub(super) file_id: u64,
    /// The region's `last_sequence_before`.
    pub(super) before: Option<u64>,
    /// The mark's last sequence.
    pub(super) last: u64,
}

/// The end of an unsealed segment of the mark's generation before the mark's own.
#[derive(Clone, Copy, Debug)]
struct OpenEnd {
    /// The last sequence before the next readable segment's first.
    known: u64,
    /// The positions lost there that no record holds: above the first, up to the second.
    lost: Option<(u64, u64)>,
}

impl LogReader {
    /// Where segment `n` of an earlier generation ends, `last` the last sequence known held by then: below the first
    /// position of the next segment of its generation in `names` (by file id), and below a recorded loss of a later
    /// file (Q-13628). `SegmentMissing` if a segment named is gone.
    pub(super) fn tail_end(
        &self,
        n: SegmentName,
        names: &[SegmentName],
        last: u64,
    ) -> Result<TailEnd, ReaderError> {
        let g = n.generation;
        let mut end = TailEnd::default();
        for &next in names
            .iter()
            .filter(|x| x.generation == g && x.file_id > n.file_id)
        {
            let Some((next, f)) = self.probe(next.file_id, g)? else {
                return Err(ReaderError::SegmentMissing {
                    file_id: next.file_id,
                });
            };
            if let Some(first) = self.first_sequence(next, &*f)? {
                end.held = Some(first.saturating_sub(1));
                end.next = Some(next);
                break;
            }
        }
        let recorded = self
            .lost
            .iter()
            .filter(|r| r.first.0 == g && r.file_id > n.file_id && r.first.1 > last)
            .map(|r| r.first.1 - 1)
            .min();
        if let Some(r) = recorded
            && end.held.is_none_or(|h| r < h)
        {
            end.held = Some(r);
            end.next = None;
        }
        end.in_force = end
            .held
            .into_iter()
            .chain(self.cfg.set_aside.through_of(g))
            .min();
        Ok(end)
    }

    /// The first position of `n`, open as `f`: its header's `base_sequence`, else its first complete batch's; `None` if
    /// neither reads, or for an identical copy of another segment.
    fn first_sequence(&self, n: SegmentName, f: &dyn FsFile) -> Result<Option<u64>, ReaderError> {
        let (base, copy) = self.base_now(n, f)?;
        if copy || base.is_some() {
            return Ok(base.filter(|_| !copy));
        }
        self.scan_whole(n, f, |s| {
            for found in &mut *s {
                if let Found::Batch(b) = found? {
                    return Ok(Some(b.commit.first_sequence));
                }
            }
            Ok(None)
        })
    }

    /// The `base_sequence` in the header of `n` as the file is now, if it is in use, and whether `n` is an identical
    /// copy of another segment.
    pub(super) fn base_now(
        &self,
        n: SegmentName,
        f: &dyn FsFile,
    ) -> Result<(Option<u64>, bool), ReaderError> {
        let path = self.log_dir.join(n.to_string());
        let mut head = [0u8; HEADER_LEN];
        let got = read_at_full(f, &mut head, 0).map_err(io_err(&path))?;
        let base = base_in(&head[..got]);
        let copy = base.is_some() && matches!(self.named(n, &head[..got])?, Named::Copy);
        Ok((base, copy))
    }

    /// `take` of a scan of the whole of `n`, open as `f`.
    pub(super) fn scan_whole<T>(
        &self,
        n: SegmentName,
        f: &dyn FsFile,
        take: impl FnOnce(&mut Scanner<'_>) -> Result<T, FormatError>,
    ) -> Result<T, ReaderError> {
        let path = self.log_dir.join(n.to_string());
        let len = f.len().map_err(io_err(&path))?;
        if len > MAX_SEGMENT_FILE {
            return Err(ReaderError::TooLong { path, len });
        }
        let mut bytes = vec![0u8; usize::try_from(len).unwrap_or(0)];
        let got = read_at_full(f, &mut bytes, 0).map_err(io_err(&path))?;
        bytes.truncate(got);
        let id = SegmentIdentity {
            store_id: self.store_id,
            file_id: n.file_id,
            generation: n.generation,
        };
        Scanner::new(&bytes, &id, ScanLimit::End)
            .and_then(|mut s| take(&mut s))
            .map_err(|error| ReaderError::Unsupported { path, error })
    }

    /// The segment before `n` in its generation that is no copy: in `names`, by file id, or by name with none.
    fn segment_before(
        &self,
        n: SegmentName,
        names: Option<&[SegmentName]>,
        until: &Until,
    ) -> Result<Option<OpenSegment>, ReaderError> {
        let copy = |(prev, f): &OpenSegment| Ok::<_, ReaderError>(self.base_now(*prev, &**f)?.1);
        let Some(names) = names else {
            let mut at = n.file_id;
            while let Some(prev) = self.previous_present(at, n.generation)? {
                if !copy(&prev)? {
                    return Ok(Some(prev));
                }
                at = prev.0.file_id;
            }
            return Ok(None);
        };
        let below = |x: &&SegmentName| x.generation == n.generation && x.file_id < n.file_id;
        for x in names.iter().rev().filter(below) {
            self.gone.is_back((x.generation, x.file_id));
            if let Some(prev) = self.probe_once(x.file_id, n.generation, until.file_id)?
                && !copy(&prev)?
            {
                return Ok(Some(prev));
            }
        }
        Ok(None)
    }

    /// [`LogReader::tail_lost`], judged again before it says that any are lost: by the losses the manifest records now, of
    /// which a reader that makes lookups alone holds those of its last lease (L-2), and with each segment found absent
    /// before looked for, as one may be back (Q-13864), past the names of a search by a listing ([`Gone::forget`]).
    pub(super) fn tail_lost_now(
        &mut self,
        n: SegmentName,
        tail: Option<Unsealed>,
        until: &Until,
        to_mark: Option<ToMark>,
    ) -> Result<Option<(u64, u64, u64)>, ReaderError> {
        let lost = self.tail_lost(n, tail, until, to_mark)?;
        if lost.is_none() {
            return Ok(lost);
        }
        let absent = self.gone.forget(n.generation, self.search_limit());
        let recorded = self.take_manifest().is_ok() && self.take_losses();
        if !absent && !recorded {
            return Ok(lost);
        }
        self.tail_lost(n, tail, until, to_mark)
    }

    /// The span a pass reports as lost where a lookup found `tail` at the end of segment `n`, with its segment; with no
    /// `tail`, for the head of `n`. A run of segments whose first positions do not read is lost at the end of the
    /// earliest with no seal that reads, of them or the segment before them ([`LogReader::open_end`] passes over the
    /// rest), whatever trailers read between, but for one at or past the restored end.
    fn tail_lost(
        &self,
        n: SegmentName,
        tail: Option<Unsealed>,
        until: &Until,
        to_mark: Option<ToMark>,
    ) -> Result<Option<(u64, u64, u64)>, ReaderError> {
        let g = n.generation;
        let names = if g == until.generation {
            None
        } else {
            let mark = self.read_mark()?;
            let mut names = self.listing_to(&mark)?;
            self.fill(&mut names, &mark)?;
            Some(names)
        };
        let mut at = n;
        let mut lost_in = tail.map(|t| (n, t));
        let held = loop {
            if let Some(held) = lost_in.filter(|l| l.0 == at).and_then(|l| l.1.held) {
                break held;
            }
            let Some((prev, f)) = self.segment_before(at, names.as_deref(), until)? else {
                break if names.is_none() {
                    self.released_through(g)
                } else {
                    0
                };
            };
            at = prev;
            if let Some(last) = self.trailer_last(prev)? {
                // Nothing in force lies above a restored end.
                let restored = self.cfg.set_aside.through_of(g);
                if restored.is_some_and(|r| r <= last) || self.first_sequence(prev, &*f)?.is_some()
                {
                    break last;
                }
                continue;
            }
            // Read afresh: the lookup may have taken `prev` from what it kept of it.
            let end = self.scan_whole(prev, &*f, |s| {
                for found in &mut *s {
                    found?;
                }
                Ok(Unsealed::of(s))
            })?;
            let Some(end) = end else {
                // Its seal reads after all: sealed since. Lost until the next lookup judges it again.
                break 0;
            };
            lost_in = Some((prev, end));
        };
        let Some((of, tail)) = lost_in else {
            return Ok(None);
        };
        let last = held.max(tail.reported(of, to_mark));
        let lost = match &names {
            Some(names) => tail.loses(last, &self.tail_end(of, names, last)?),
            None => {
                let served = self.served.get(&g).copied();
                let end = self.open_end(of, last, until, served)?;
                end.is_some_and(|e| e.lost.is_some())
            }
        };
        Ok(lost.then_some((of.file_id, tail.region.start, tail.region.end)))
    }

    /// Reports what a pass that found `tail` at the end of segment `n` lost there, and moves the floor to that end, so
    /// that the next segment's base shows no hole over the same positions. `names`: the pass's listing. A listed
    /// segment missing before the next one is `SegmentMissing`, as in [`LogReader::judge`].
    pub(super) fn take_tail(
        &self,
        view: &mut View,
        events: &mut Vec<ReadEvent>,
        n: SegmentName,
        tail: &Unsealed,
        names: &[SegmentName],
    ) -> Result<(), ReaderError> {
        let g = n.generation;
        let at = view.taken.max(view.floor);
        let met = if at.generation == g { at.sequence } else { 0 };
        let last = tail.held.unwrap_or(0).max(met);
        let end = self.tail_end(n, names, last)?;
        if let (Some(held), Some(next)) = (end.held, end.next)
            && held > last
            && next.file_id > n.file_id + 1
        {
            self.judge(Some(n.file_id), next, last + 1, held)?;
        }
        let region = tail.region;
        if tail.loses(last, &end) && view.regions.insert((n.file_id, region.start, region.end)) {
            events.push(ReadEvent::Corruption {
                file_id: n.file_id,
                generation: g,
                earlier: true,
                region,
                through: end.in_force,
            });
        }
        if let Some(sequence) = end.floor() {
            view.floor = view.floor.max(Position {
                generation: g,
                sequence,
            });
        }
        Ok(())
    }

    /// The end of segment `n` of the mark's generation, `last` the last sequence known held by then; `None` where no
    /// later segment reads: the region in the mark's segment then runs from the last batch read. Ids are probed, not
    /// listed but past the names a search tries (Q-13159), and an absent one is passed over unless the manifest names
    /// it (RC-7). `served`: every position up to it
    /// is the caller's to answer for.
    fn open_end(
        &self,
        n: SegmentName,
        last: u64,
        until: &Until,
        served: Option<u64>,
    ) -> Result<Option<OpenEnd>, ReaderError> {
        let g = n.generation;
        let look = |id| self.probe_once(id, g, until.file_id);
        let mut found = None;
        let mut at = n.file_id;
        while let Some((next, f)) = self.next_by(at, (g, until.file_id), &[g], look)? {
            at = next.file_id;
            // A batch above the mark's last position is one no reader takes.
            if let Some(first) = self
                .first_sequence(next, &*f)?
                .filter(|&s| s <= until.last_sequence)
            {
                found = Some((next, first.saturating_sub(1)));
                break;
            }
        }
        let Some((next, known)) = found else {
            return Ok(None);
        };
        let explained = known <= last
            || served.is_some_and(|s| known <= s)
            || !matches!(
                self.judge(Some(n.file_id), next, last + 1, known)?,
                Judged::Hole { .. }
            );
        let lost = (!explained)
            .then(|| self.unrecorded_span(n.generation, last, known))
            .flatten();
        Ok(Some(OpenEnd { known, lost }))
    }

    /// The recorded losses of generation `g`, as first and last sequence.
    fn recorded(&self, g: u32) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.lost
            .iter()
            .filter(move |r| r.first.0 == g)
            .map(move |r| (r.first.1, if r.last.0 > g { u64::MAX } else { r.last.1 }))
    }

    /// The positions above `above` up to `last` less the recorded losses at either end, as such a pair.
    fn unrecorded_span(&self, g: u32, mut above: u64, mut last: u64) -> Option<(u64, u64)> {
        while above < last
            && let Some((_, z)) = self.recorded(g).find(|&(a, z)| a <= above + 1 && z > above)
        {
            above = z;
        }
        while above < last
            && let Some((a, _)) = self.recorded(g).find(|&(a, z)| a <= last && z >= last)
        {
            last = a.saturating_sub(1);
        }
        (above < last).then_some((above, last))
    }

    /// [`LogReader::take_tail`] for segment `n` of the mark's generation, before the mark's own.
    pub(super) fn take_open_end(
        &self,
        view: &mut View,
        events: &mut Vec<ReadEvent>,
        n: SegmentName,
        tail: &Unsealed,
        until: &Until,
    ) -> Result<(), ReaderError> {
        let at = view.taken.max(view.floor);
        let met = if at.generation == n.generation {
            at.sequence
        } else {
            0
        };
        let held = tail.held.unwrap_or(0).max(met);
        // Released positions are not lost; only the first segment read can lie next to them.
        let known = if held == 0 {
            self.released_through(n.generation)
        } else {
            held
        };
        let last = known.max(tail.reported(n, view.to_mark));
        let Some(end) = self.open_end(n, last, until, None)? else {
            return Ok(());
        };
        if let Some((above, through)) = end.lost {
            let mut region = tail.region;
            if above > held {
                region.last_sequence_before = Some(above);
            }
            if view.regions.insert((n.file_id, region.start, region.end)) {
                events.push(ReadEvent::Corruption {
                    file_id: n.file_id,
                    generation: n.generation,
                    earlier: false,
                    region,
                    through: Some(through),
                });
            }
        }
        view.floor = view.floor.max(Position {
            generation: n.generation,
            sequence: end.known,
        });
        Ok(())
    }
}
