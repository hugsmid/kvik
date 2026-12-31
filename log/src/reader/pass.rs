//! One pass over the log (`spec.md` §7 Readers): the check of the last batches returned, then the segments from the
//! one followed to the mark's, below the mark only.

use super::files::{HeldSegment, read_part};
use super::lost_tail::{ToMark, Unsealed, Until};
use super::missing_end::Left;
use super::{
    Fingerprint, LogReader, MAX_SEGMENT_FILE, RECENT, ReadBatch, ReadEvent, ReaderError, Scratch,
    View, VoidCause, fingerprint, io_err,
};
use crate::batch::SegmentIdentity;
use crate::content::BatchContent;
use crate::error::FormatError;
use crate::header::HEADER_LEN;
use crate::mark::MarkSlot;
use crate::name::SegmentName;
use crate::scan::{Found, Resume, ScanLimit, Scanner, read_header, set_aside};
use crate::writer::Position;

/// Reports a hole judged before segment `n` (RC-8).
fn flush(pending: &mut Option<(u64, u64)>, n: SegmentName, events: &mut Vec<ReadEvent>) {
    if let Some((first, last)) = pending.take() {
        let at = |sequence| Position {
            generation: n.generation,
            sequence,
        };
        events.push(ReadEvent::Hole {
            file_id: n.file_id,
            first: at(first),
            last: at(last),
        });
    }
}

/// Where a pass stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum End {
    /// At the mark: everything below it was read.
    Mark,
    /// At a batch above `upto`.
    Upto,
    /// At the item budget; more may follow.
    Budget,
}

impl LogReader {
    /// One pass; `local`: the writer of this process runs (Q-3280).
    pub(super) fn read_log(
        &self,
        view: &mut View,
        mark: &MarkSlot,
        events: &mut Vec<ReadEvent>,
        (scratch, held): (&mut Scratch, &mut Option<HeldSegment>),
        (budget, upto, local): (Option<usize>, Option<Position>, bool),
    ) -> Result<End, ReaderError> {
        let mut items = 0usize;
        // A new generation: everything taken is void and the log is read again from its start (Q-118 (c)).
        match view.generation {
            Some(g) if g != mark.generation => {
                if view.taken != Position::default() {
                    events.push(ReadEvent::Void {
                        above: Position::default(),
                        cause: VoidCause::Generation {
                            from: g,
                            to: mark.generation,
                        },
                    });
                }
                *view = View::default();
                *held = None;
            }
            _ => {}
        }
        view.generation = Some(mark.generation);
        // In the writer's process nothing below its durable position is rewritten (Q-704); a last batch in an
        // earlier segment is still checked, once, by name, so a segment removed under it is found missing (Q-951).
        if (!local
            || view
                .recent
                .back()
                .is_some_and(|fp| fp.file_id != mark.file_id))
            && self.check_recent(view, events, held.as_ref(), mark)?
        {
            // The kept file holds zeros before the point the last pass read it from.
            scratch.whole = None;
        }
        let until = Until::of(mark);
        let mut listing = None;
        // The names for `leave_generations` in a pass by file id, which `listing` would make strict of absent ids.
        let mut own = None;
        let mut relisted = false;
        let (first, first_generation) = (view.file_id, view.segment_generation);
        // Caught up, but past more ids than are looked for by name (Q-13159).
        let far =
            first != 0 && first_generation >= mark.generation && self.far(first, mark.segment())?;
        let last = mark.file_id;
        'pass: loop {
            // Resumed in an earlier generation's segment (a restored store): the ids up to the mark's are not all the
            // mark's generation, so the listing names them.
            let names: Box<dyn Iterator<Item = SegmentName>> =
                if first == 0 || first_generation < mark.generation {
                    Box::new(
                        self.listed(&mut listing, mark)?
                            .to_vec()
                            .into_iter()
                            .filter(move |n| n.file_id >= first),
                    )
                } else if far {
                    Box::new(
                        self.listed(&mut listing, mark)?
                            .to_vec()
                            .into_iter()
                            .filter(move |n| (first..=last).contains(&n.file_id)),
                    )
                } else {
                    // Caught up: the segments from the one followed to the mark's, by file id (Q-852).
                    Box::new((first..=mark.file_id).map(move |file_id| SegmentName {
                        generation: if file_id == first {
                            first_generation
                        } else {
                            mark.generation
                        },
                        file_id,
                        sealed: file_id < mark.file_id,
                    }))
                };
            let by_id = listing.is_none();
            let mut prev: Option<(u32, u64)> = None;
            let mut absent: Option<(u64, u64)> = None;
            let mut pending: Option<(u64, u64)> = None;
            for name in names {
                let file_id = name.file_id;
                let left = self.leave_generations(
                    view,
                    events,
                    name.generation,
                    upto,
                    (if by_id { &mut own } else { &mut listing }, mark),
                )?;
                if left == Left::Upto {
                    return Ok(End::Upto);
                }
                let limit = if file_id == mark.file_id {
                    ScanLimit::Mark(mark.offset)
                } else {
                    ScanLimit::End
                };
                let resumed = if file_id == view.file_id {
                    view.resume
                } else {
                    None
                };
                let from = resumed.unwrap_or(Resume {
                    offset: HEADER_LEN as u64,
                    last_sequence: None,
                });
                if let ScanLimit::Mark(m) = limit {
                    let m = m.max(HEADER_LEN as u64);
                    // The mark is behind the point reached in its segment, or at it: nothing new is below it. At it, the
                    // pass that reached that point checked the header.
                    if from.offset > m || (resumed.is_some() && from.offset == m) {
                        break;
                    }
                }
                let kept = held
                    .take()
                    .filter(|h| (h.name.file_id, h.name.generation) == (file_id, name.generation));
                let reused = kept.is_some();
                let opened = match kept {
                    Some(h) => Some((h.name, h.file)),
                    // A listed segment gone when opened is missing; an id only the range names, absent under both
                    // names, is passed over (RC-7, Q-951).
                    None if listing.is_some() => self.probe(file_id, name.generation)?,
                    None => match self.probe(file_id, name.generation)? {
                        Some(o) => Some(o),
                        None if file_id == mark.file_id => None,
                        None => {
                            // Q-13159, as `fill` counts them.
                            let (from, n) = absent.map_or((file_id, 1), |(f, n)| (f, n + 1));
                            if n > self.probe_limit {
                                return Err(ReaderError::GapTooLong { from, to: file_id });
                            }
                            absent = Some((from, n));
                            continue;
                        }
                    },
                };
                let Some((n, f)) = opened else {
                    return Err(ReaderError::SegmentMissing { file_id });
                };
                let path = self.log_dir.join(n.to_string());
                let len = match limit {
                    ScanLimit::Mark(m) => m,
                    ScanLimit::End => f.len().map_err(io_err(&path))?,
                };
                if len > MAX_SEGMENT_FILE {
                    return Err(ReaderError::TooLong { path, len });
                }
                let whole = matches!(limit, ScanLimit::End);
                let follows = (!whole).then_some(file_id);
                let unread = !(whole && resumed.is_some() && scratch.whole == Some(file_id));
                scratch.whole = None;
                if unread {
                    if scratch.file_id != follows {
                        scratch.bytes = Vec::new();
                    }
                    // The header is read once per descriptor: the kept bytes hold it.
                    let head_held = reused
                        && follows.is_some()
                        && scratch.file_id == follows
                        && scratch.bytes.len() >= HEADER_LEN;
                    scratch.file_id = follows;
                    read_part(&mut scratch.bytes, &*f, from.offset, len, whole, head_held)
                        .map_err(io_err(&path))?;
                }
                // Nothing of a copy may become where the pass stands: the walk by file id meets it again (Q-12820).
                if resumed.is_none()
                    && file_id != mark.file_id
                    && self.passes_over(n, &scratch.bytes)?
                {
                    continue;
                }
                if resumed.is_none()
                    && let Some(gap) = self.gap_before(view, n, &scratch.bytes)?
                {
                    // The lowest segment of a first pass above the position needed: the listing once more (3.4).
                    if first == 0 && prev.is_none() && !relisted {
                        relisted = true;
                        if self.relist_below(&mut listing, file_id, mark)? {
                            continue 'pass;
                        }
                    }
                    // A first read in parts, its position still in an earlier generation, enters the released start of
                    // this one as one pass does (Q-13341).
                    let held = view.taken.max(view.floor).generation;
                    let placed = first != 0 && (view.caught_up || held == n.generation);
                    pending = match self.judge_gap(gap, n, prev, placed) {
                        // What lies below it is this part's; the next part fails.
                        Err(ReaderError::SegmentMissing { .. })
                            if budget.is_some() && !events.is_empty() =>
                        {
                            return Ok(End::Budget);
                        }
                        r => r?,
                    };
                }
                prev = Some((n.generation, file_id));
                // Only a segment the mark names a batch in is kept: recovery deletes no such segment (Q-951, Q-3282).
                if !whole && len > HEADER_LEN as u64 {
                    *held = Some(HeldSegment { name: n, file: f });
                }
                let bytes = &scratch.bytes[..];
                let id = SegmentIdentity {
                    store_id: self.store_id,
                    file_id,
                    generation: n.generation,
                };
                let refused = |error| ReaderError::Unsupported {
                    path: path.clone(),
                    error,
                };
                let scanner = match Scanner::resume(bytes, &id, limit, from) {
                    Ok(s) => Some(s.keeping_content()),
                    // The point lies past the batches of a segment since cut, or sealed after a loss at its tail
                    // (`spec.md` §3 Recovery rule 2, Q-13588): everything below it was read. With a trailer that reads,
                    // the next segment's base judges what it lost. Under a mark's limit the refusal is of the mark's
                    // own offset.
                    Err(FormatError::ScanPoint { .. }) if whole => {
                        if n.generation == mark.generation
                            && !self.cfg.ends_as_holes
                            && until.is_past(n)
                            && !(n.sealed && self.trailer_last(n)?.is_some())
                        {
                            let header = read_header(bytes, &id).map_err(refused)?;
                            let tail = Unsealed::past(from, header, bytes.len() as u64);
                            self.take_open_end(view, events, n, &tail, &until)?;
                        }
                        None
                    }
                    Err(e) => return Err(refused(e)),
                };
                view.file_id = file_id;
                view.segment_generation = n.generation;
                view.resume = Some(from);
                let Some(mut s) = scanner else {
                    flush(&mut pending, n, events);
                    continue;
                };
                loop {
                    let before = s.resume_point();
                    let Some(found) = s.next() else { break };
                    match found.map_err(refused)? {
                        Found::Region(region) => {
                            if !whole && region.first_sequence_after.is_none() {
                                view.to_mark = Some(ToMark {
                                    file_id,
                                    before: region.last_sequence_before,
                                    last: mark.last_sequence,
                                });
                            }
                            if view.regions.insert((file_id, region.start, region.end)) {
                                let earlier = n.generation < mark.generation;
                                let through = if earlier {
                                    self.in_force_through(n)?
                                } else {
                                    None
                                };
                                // The last positions of its segment: nothing after it misses them again.
                                if let (None, Some(sequence)) =
                                    (region.first_sequence_after, through)
                                {
                                    view.floor = view.floor.max(Position {
                                        generation: n.generation,
                                        sequence,
                                    });
                                }
                                events.push(ReadEvent::Corruption {
                                    file_id,
                                    generation: n.generation,
                                    earlier,
                                    region,
                                    through,
                                });
                            }
                        }
                        // Passed over as below the floor, so the next segment's base is judged from it, not from `taken`.
                        Found::Batch(b) if set_aside(&b, &self.cfg.set_aside) => {
                            view.floor = view.floor.max(Position {
                                generation: b.commit.generation,
                                sequence: b.commit.last_sequence,
                            });
                        }
                        Found::Batch(b)
                            if Position {
                                generation: b.commit.generation,
                                sequence: b.commit.last_sequence,
                            } <= view.floor => {}
                        Found::Batch(b) => {
                            let g = b.commit.generation;
                            let last = Position {
                                generation: g,
                                sequence: b.commit.last_sequence,
                            };
                            // Never above the mark's last position, from any segment, nor above `upto`.
                            if (g == mark.generation && last.sequence > mark.last_sequence)
                                || upto.is_some_and(|u| last > u)
                            {
                                view.resume = Some(before);
                                fingerprint(&mut view.recent, bytes);
                                flush(&mut pending, n, events);
                                return Ok(
                                    if g == mark.generation && last.sequence > mark.last_sequence {
                                        End::Mark
                                    } else {
                                        End::Upto
                                    },
                                );
                            }
                            let content = match s.take_content() {
                                Some(c) => c,
                                None => BatchContent::decode(&b).map_err(|error| {
                                    ReaderError::Content {
                                        path: path.clone(),
                                        offset: b.offset,
                                        error,
                                    }
                                })?,
                            };
                            let rb = ReadBatch {
                                file_id,
                                offset: b.offset,
                                first: Position {
                                    generation: g,
                                    sequence: b.commit.first_sequence,
                                },
                                last,
                                commit_time: b.commit.commit_time,
                                content,
                            };
                            flush(&mut pending, n, events);
                            // Reading only moves forward past batches not read before, or past the last batch that
                            // still reads the same, so every entry met is applied: one written again at the offset
                            // of an earlier one (adopted, Q-117) still removed what followed.
                            if let Some(r) = rb.recovery() {
                                let after = Position {
                                    generation: g,
                                    sequence: r.after,
                                };
                                if after < view.taken {
                                    events.push(ReadEvent::Void {
                                        above: after,
                                        cause: VoidCause::Recovery { entry: rb.first },
                                    });
                                    view.taken = after;
                                    view.recent.retain(|f| f.last <= after);
                                }
                            }
                            if last > view.taken {
                                view.taken = last;
                                view.recent.push_back(Fingerprint {
                                    file_id,
                                    segment: n,
                                    offset: b.offset,
                                    end: b.end(),
                                    crc: None,
                                    first: rb.first,
                                    last,
                                });
                                if view.recent.len() > RECENT {
                                    view.recent.pop_front();
                                }
                                items += rb.content.items.len();
                                events.push(ReadEvent::Batch(rb));
                            }
                        }
                    }
                    view.resume = Some(s.resume_point());
                    if budget.is_some_and(|b| items >= b) {
                        fingerprint(&mut view.recent, bytes);
                        flush(&mut pending, n, events);
                        if whole {
                            scratch.whole = Some(file_id);
                        }
                        return Ok(End::Budget);
                    }
                }
                fingerprint(&mut view.recent, bytes);
                flush(&mut pending, n, events);
                if whole
                    && until.is_past(n)
                    && let Some(tail) = Unsealed::of(&s)
                {
                    if n.generation == mark.generation {
                        if !self.cfg.ends_as_holes {
                            self.take_open_end(view, events, n, &tail, &until)?;
                        }
                    } else {
                        let names = self.listed(&mut listing, mark)?;
                        self.take_tail(view, events, n, &tail, names)?;
                    }
                }
            }
            break 'pass;
        }
        let names = if listing.is_some() {
            &mut listing
        } else {
            &mut own
        };
        Ok(
            match self.leave_generations(view, events, mark.generation, upto, (names, mark))? {
                Left::Done => End::Mark,
                Left::Upto => End::Upto,
            },
        )
    }

    /// Checks that the last batch returned still reads the same. If not, voids what was taken above the last
    /// remembered batch that does, and reads again from there; with none left, from the start of the oldest
    /// remembered batch's segment, where every recovery entry is applied again: the one the truncating start wrote
    /// voids the rest, and an earlier one may void batches that are intact, which are then returned again
    /// (`spec.md` §3 Recovery). Returns whether it reads again.
    fn check_recent(
        &self,
        view: &mut View,
        events: &mut Vec<ReadEvent>,
        held: Option<&HeldSegment>,
        mark: &MarkSlot,
    ) -> Result<bool, ReaderError> {
        let Some(&last) = view.recent.back() else {
            return Ok(false);
        };
        if self.still_reads(&last, held)? {
            return Ok(false);
        }
        let mut keep = 0;
        for fp in &view.recent {
            if !self.still_reads(fp, held)? {
                break;
            }
            keep += 1;
        }
        let oldest = view.recent[0];
        let above = match keep {
            0 => Position {
                generation: oldest.first.generation,
                sequence: oldest.first.sequence.saturating_sub(1),
            },
            k => view.recent[k - 1].last,
        };
        // Recovery deletes only segments holding no batch in use (Q-951), so one gone below the mark is missing, unless
        // recorded losses hold all of it (Q-13146).
        if !self.stands(last.segment.file_id, last.segment.generation)?
            && !self.lost_up_to_next(view.recent.range(keep..), last.segment, above, mark)?
        {
            return Err(ReaderError::SegmentMissing {
                file_id: last.file_id,
            });
        }
        if above < view.taken {
            events.push(ReadEvent::Void {
                above,
                cause: VoidCause::Rewritten,
            });
            view.taken = above;
        }
        view.recent.truncate(keep);
        match view.recent.back() {
            Some(fp) => {
                view.file_id = fp.file_id;
                view.segment_generation = fp.segment.generation;
                view.resume = Some(Resume {
                    offset: fp.end,
                    last_sequence: Some(fp.last.sequence),
                });
            }
            None => {
                view.file_id = oldest.file_id;
                view.segment_generation = oldest.segment.generation;
                view.resume = None;
            }
        }
        Ok(true)
    }
}
