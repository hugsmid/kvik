//! What a sealed segment of an earlier generation lost at its end: it has no torn tail, so what lies between its last
//! batch and its known end is lost (`spec.md` §3 Recovery rule 2, Q-13337 (b)).

use super::files::read_at_full;
use super::{LogReader, MAX_SEGMENT_FILE, ReadEvent, ReaderError, View, io_err};
use crate::batch::SegmentIdentity;
use crate::block::{block_type, read_block};
use crate::fs::FsFile;
use crate::header::{FileHeader, HEADER_LEN};
use crate::name::SegmentName;
use crate::scan::{Found, HeaderState, InvalidRegion, LossCause, ScanLimit, Scanner, Tail};
use crate::writer::Position;

/// Where a segment of an earlier generation ends, by what is around it. Headers are read afresh, not from
/// [`super::continuity::Verified`], so that a pass and a lookup of any two readers judge the same file alike.
#[derive(Clone, Copy, Debug, Default)]
struct TailEnd {
    /// The last sequence the segment, with any unreadable whole after it, can have held; set-aside ones included.
    held: Option<u64>,
    /// `held`, or the restored end if that is lower.
    in_force: Option<u64>,
    /// The segment whose first position gives `held`.
    next: Option<SegmentName>,
}

impl TailEnd {
    /// The last sequence no later segment of the generation is judged to miss.
    fn floor(&self) -> Option<u64> {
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
    /// `s` has returned its last item; `bytes` are the file's.
    pub(super) fn of(s: &Scanner<'_>, bytes: &[u8]) -> Option<Self> {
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
            held: from.last_sequence.or(match s.header() {
                HeaderState::Valid(h) => h.base_sequence.checked_sub(1),
                HeaderState::Invalid => None,
            }),
            seal_blocks,
        })
    }

    /// Its byte span.
    pub(super) fn span(&self) -> (u64, u64) {
        (self.region.start, self.region.end)
    }

    /// Whether positions in force above `last` are lost with it, in a segment ending at `end`.
    fn loses(&self, last: u64, end: &TailEnd) -> bool {
        end.in_force.map_or(!self.seal_blocks, |e| e > last)
    }
}

/// Whether segment `n`, read to its end, is one that cannot end in a torn tail.
pub(super) fn sealed_before(n: SegmentName, generation: u32) -> bool {
    n.sealed && n.generation < generation
}

impl LogReader {
    /// Where segment `n` of an earlier generation ends, `last` the last sequence known held by then: below the first
    /// position of the next segment of its generation in `names` (by file id), and below a recorded loss of a later
    /// file (Q-13628). `SegmentMissing` if a segment named is gone.
    fn tail_end(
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
            if let Some(first) = self.first_sequence(next)? {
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
            .min()
            // Its own trailer, read before the damage.
            .or_else(|| self.verified.last((g, n.file_id)));
        Ok(end)
    }

    /// The first position of `n`: its header's `base_sequence`, else its first complete batch's; `None` if neither
    /// reads.
    fn first_sequence(&self, n: SegmentName) -> Result<Option<u64>, ReaderError> {
        let Some((n, f)) = self.probe(n.file_id, n.generation)? else {
            return Err(ReaderError::SegmentMissing { file_id: n.file_id });
        };
        let path = self.log_dir.join(n.to_string());
        if let Some(base) = header_base(&*f).map_err(io_err(&path))? {
            return Ok(Some(base));
        }
        let len = f.len().map_err(io_err(&path))?;
        if len > MAX_SEGMENT_FILE {
            return Err(ReaderError::TooLong { path, len });
        }
        let mut bytes = vec![0u8; usize::try_from(len).unwrap_or(0)];
        let got = read_at_full(&*f, &mut bytes, 0).map_err(io_err(&path))?;
        bytes.truncate(got);
        let id = SegmentIdentity {
            store_id: self.store_id,
            file_id: n.file_id,
            generation: n.generation,
        };
        let refused = |error| ReaderError::Unsupported {
            path: path.clone(),
            error,
        };
        for found in Scanner::new(&bytes, &id, ScanLimit::End).map_err(refused)? {
            if let Found::Batch(b) = found.map_err(refused)? {
                return Ok(Some(b.commit.first_sequence));
            }
        }
        Ok(None)
    }

    /// The last sequence below segment `n` of its generation, where neither its header nor a batch of it reads: what a
    /// pass would have read or reported by then.
    fn held_before(&self, n: SegmentName, names: &[SegmentName]) -> Result<u64, ReaderError> {
        let below = |x: &&SegmentName| x.generation == n.generation && x.file_id < n.file_id;
        let Some(&prev) = names.iter().rfind(below) else {
            return Ok(0);
        };
        Ok(match self.read_trailer(prev) {
            Some((_, t, _)) => t.last_sequence,
            None => self.tail_end(prev, names, 0)?.floor().unwrap_or(0),
        })
    }

    /// Whether a lookup that found `tail` at the end of segment `n` met lost positions, judged as a pass judges it.
    pub(super) fn tail_lost(&self, n: SegmentName, tail: &Unsealed) -> Result<bool, ReaderError> {
        let mark = self.read_mark()?;
        let mut names = self.listing_to(&mark)?;
        self.fill(&mut names, &mark)?;
        let last = match tail.held {
            Some(l) => l,
            None => self.held_before(n, &names)?,
        };
        Ok(tail.loses(last, &self.tail_end(n, &names, last)?))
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
}

/// The `base_sequence` of a segment in use whose header reads.
fn header_base(f: &dyn FsFile) -> std::io::Result<Option<u64>> {
    let mut b = [0u8; HEADER_LEN];
    let got = read_at_full(f, &mut b, 0)?;
    Ok(b.get(..got)
        .and_then(FileHeader::decode)
        .map(|h| h.base_sequence)
        .filter(|&s| s >= 1))
}
