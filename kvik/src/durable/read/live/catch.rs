//! The catch-up of `Tail`s opened from a start (query design A1.6 QE-4; Q-8305, Q-8331): read from the log by a
//! reader of the session's own, at most `max_rows` facts a batch, outside the shared tail and so outside its backlog
//! limits, until a batch reaches its view's cut; the session then joins the shared tail at that view's round.

use kvik_log::reader::{LogReader, ReaderError};

use super::super::hub::pieces_of;
use super::*;

#[cfg(test)]
thread_local! {
    /// Catch-up log reads discarded on this thread.
    pub(super) static DISCARDS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

pub(in crate::durable::read) struct Catch {
    log: LogReader,
    /// What the log reader returned and no batch took yet, in log order.
    pending: Vec<Piece>,
    /// Lost ranges put among the pieces already.
    put: Vec<(LogPos, LogPos)>,
    /// Finds damage the catch-up read meets that the manifest has not recorded (`api.md`, Tail `Gap`).
    finder: crate::durable::loss::Finder,
    /// The lowest position a fact is wanted above.
    low: LogPos,
    /// The last released position, met and not yet told as `Lagged` (Q-8305).
    released: Option<LogPos>,
    /// The store was restored under it: it begins again at the next view.
    restored: bool,
}

/// Whether the log is a restored store's, whose ends `e`'s reader was not opened with.
fn restored(e: &ReaderError) -> bool {
    matches!(e, ReaderError::OtherGeneration { .. })
}

impl std::fmt::Debug for Catch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Catch")
            .field("pending", &self.pending.len())
            .field("low", &self.low)
            .field("released", &self.released)
            .finish_non_exhaustive()
    }
}

/// A catch-up batch and what the session keeps once its cut proved live.
struct Caught {
    batch: Option<UpdateBatch>,
    reads: BTreeMap<LiveId, Read>,
    /// Pieces the batch took.
    taken: usize,
    named: Vec<(LogPos, LogPos)>,
    recorded: Vec<(LogPos, LogPos)>,
    /// The batch reached its view's cut: the catch-up is over.
    done: bool,
    /// The log read was discarded: nothing is taken this turn (Q-11200).
    discarded: bool,
}

impl Caught {
    fn nothing() -> Self {
        Caught {
            batch: None,
            reads: BTreeMap::new(),
            taken: 0,
            named: Vec::new(),
            recorded: Vec::new(),
            done: false,
            discarded: true,
        }
    }
}

/// A log reader started after `after`.
fn started(r: &DurableReader, after: LogPos) -> Result<LogReader, ReaderError> {
    let mut log = r.second_reader()?;
    log.start_after(after)?;
    Ok(log)
}

impl Session {
    pub(super) fn catching(&self) -> bool {
        self.catch.is_some()
            || (!self.started
                && self
                    .reads
                    .values()
                    .any(|r| matches!(r, Read::Tail(t) if t.start.is_some())))
    }

    pub(super) fn catch_turn(&mut self, mono: Duration) -> Result<Turn, QueryError> {
        let r = self.reader.clone();
        let sub = self.subscribe(&r, mono);
        let v = r.snapshot()?;
        let round = v.round();
        let out = self.caught(&r, &v);
        let live = r.end(v);
        let next = out?;
        live?;
        if next.discarded {
            return Ok(Turn::Sleep(Duration::ZERO));
        }
        let c = self.catch.as_mut().expect("begun by the batch");
        c.pending.drain(..next.taken);
        c.released = None;
        self.reads = next.reads;
        self.named = next.named;
        self.judged = mono;
        (self.last_poll, self.last_full) = (Some(mono), Some(mono));
        if next.done {
            self.catch = None;
            self.started = true;
            self.at = (round, 0);
            self.rest = false;
            self.recorded = next.recorded;
            self.refreshes = r.clocks().refreshes();
        }
        // Every catch-up turn moves the cursor, so the hub keeps no round below this view for the session.
        r.hub().start(sub, round, self.cap());
        Ok(match next.batch {
            Some(b) => {
                self.last_batch = Some(mono);
                Turn::Batch(b)
            }
            // Catch-up batches are not paced (Q-10783): read on at once.
            None => Turn::Sleep(Duration::ZERO),
        })
    }

    /// Starts the catch-up at the lowest start: each `Tail` from a start takes facts above its own, chosen by the
    /// registry as of the lowest, or as of the release when one is met (Q-895). A `Tail` told anything before the
    /// store was restored under it is `Reset` to the origin and takes the restored log whole, as one that has caught up
    /// takes a new generation. `false`, nothing begun, when the store was restored since `v`.
    fn begin(&mut self, r: &DurableReader, v: &View) -> Result<bool, QueryError> {
        let again = self.catch.is_some()
            && self
                .reads
                .values()
                .any(|x| matches!(x, Read::Tail(t) if t.opened && t.start.is_none()));
        let low = self
            .reads
            .values()
            .filter_map(|x| match x {
                Read::Tail(t) => t.start,
                _ => None,
            })
            .min()
            // Begun again, no start is left: the first batch took each, and none opens after it.
            .unwrap_or_default();
        // A start below the kept log is told `Lagged` to the last released position at the first batch (Q-8305).
        let released = r.released_through()?.filter(|t| *t > low);
        let log = match started(r, released.unwrap_or(low)) {
            Err(e) if restored(&e) => return Ok(false),
            log => log.map_err(|e| r.log_error(e))?,
        };
        let names = v.latest().registry_at(low);
        for x in self.reads.values_mut() {
            if let Read::Tail(t) = x
                && let Some(p) = t.start.or((again && t.opened).then_some(low))
            {
                t.opened = true;
                t.from = p;
                t.names = names.clone();
            }
        }
        self.catch = Some(Catch {
            log,
            pending: again.then_some(Piece::Void(low)).into_iter().collect(),
            put: Vec::new(),
            finder: Default::default(),
            low: released.unwrap_or(low),
            released,
            restored: false,
        });
        Ok(true)
    }

    /// Reads on from the log until the pieces hold `max_rows` facts or reach `v`'s cut, and computes the batch.
    fn caught(&mut self, r: &Arc<DurableReader>, v: &Arc<View>) -> Result<Caught, QueryError> {
        if self.catch.as_ref().is_none_or(|c| c.restored) && !self.begin(r, v)? {
            return Ok(Caught::nothing());
        }
        let durable = v.state().durable;
        let want = self
            .reads
            .values()
            .filter_map(|x| match x {
                Read::Tail(t) => Some(t.opts.max_rows),
                _ => None,
            })
            .max()
            // With no `Tail` left a `Latest` still needs every piece to the cut: read on at the default limit.
            .unwrap_or(LiveOptions::default().max_rows);
        let c = self.catch.as_mut().expect("begun above");
        let mut reached = false;
        loop {
            let facts = c
                .pending
                .iter()
                .filter(|p| matches!(p, Piece::Fact(_)))
                .count();
            if facts >= want {
                break;
            }
            match c.log.refresh_upto(want - facts, durable) {
                Ok((u, more)) => {
                    // A start may have rewritten what the pass read, and the reader's position no longer tells what
                    // the pieces hold: no batch this turn (Q-11200).
                    if u.discarded {
                        #[cfg(test)]
                        DISCARDS.with(|c| c.set(c.get() + 1));
                        return Ok(Caught::nothing());
                    }
                    pieces_of(&u.events, |p| c.pending.push(p));
                    let found = c.finder.apply(&u.events, durable);
                    let found = found.iter().map(|f| f.closed).filter(|g| g.0 <= g.1);
                    for g in ranges(c.log.lost_ranges()).into_iter().chain(found) {
                        if g.1 > c.low && !c.put.contains(&g) {
                            c.put.push(g);
                            c.pending.push(Piece::Gap(g.0, g.1));
                        }
                    }
                    if !more {
                        reached = true;
                        break;
                    }
                }
                // Below the kept log facts are ordered by series, not position: one `Lagged` to the last released
                // position, delivery going on above it (Q-8305, query design P4).
                Err(ReaderError::Released {
                    through: Some(t), ..
                }) if t > c.low => {
                    let t = LogPos {
                        generation: t.generation,
                        sequence: t.sequence,
                    };
                    c.log = match started(r, t) {
                        Err(e) if restored(&e) => {
                            c.restored = true;
                            return Ok(Caught::nothing());
                        }
                        log => log.map_err(|e| r.log_error(e))?,
                    };
                    c.finder = Default::default();
                    // A gap put already is named by the walk; the walk's list stops a second telling (Q-11201).
                    c.pending
                        .retain(|p| matches!(p, Piece::Gap(_, last) if *last > t));
                    c.low = t;
                    c.released = Some(t);
                }
                Err(e) if restored(&e) => {
                    c.restored = true;
                    return Ok(Caught::nothing());
                }
                Err(e) => return Err(r.log_error(e)),
            }
        }
        let mut reads = self.reads.clone();
        let mut lags: BTreeMap<LiveId, LiveEvent> = BTreeMap::new();
        if let Some(t) = c.released {
            let names = v.latest().registry_at(t);
            for (id, x) in reads.iter_mut() {
                if let Read::Tail(tr) = x
                    && tr.opened
                {
                    // Reading starts again above `t`, so every catching `Tail` resolves names from there.
                    tr.names = names.clone();
                    if tr.from >= t {
                        continue;
                    }
                    lags.insert(
                        *id,
                        LiveEvent::Lagged {
                            from: pos(next_pos(tr.from)),
                            to: pos(t),
                        },
                    );
                    tr.from = t;
                }
            }
        }
        let c = self.catch.as_ref().expect("begun above");
        let pieces: Vec<(u64, usize, &Piece)> = c
            .pending
            .iter()
            .enumerate()
            .map(|(i, p)| (0, i, p))
            .collect();
        let mut walk = self.walk_pieces(v, &pieces, &mut reads, false);
        let named = std::mem::take(&mut walk.named);
        let (cut, taken) = match walk.stop {
            Some((_, i, cut)) => (cut, i),
            None if reached => (durable, pieces.len()),
            None => (c.log.state().durable.min(durable), pieces.len()),
        };
        let now = r.now();
        let at_cut = At {
            r,
            v,
            cut,
            inside: cut != durable,
            now,
            unsure: now.saturating_add(
                i64::try_from(self.opts.min_batch_interval.as_nanos()).unwrap_or(i64::MAX),
            ),
        };
        let registry = at_cut.registry();
        // The facts from the last cut to a release met reach no read but the `Tail`'s `Lagged`: a lag (Q-11490).
        let skipped = c.released.is_some();
        let mut events = Vec::new();
        for (id, read) in reads.iter_mut() {
            let mut mine: Vec<LiveEvent> = lags.remove(id).into_iter().collect();
            match read {
                Read::Tail(t) => walk::tail(&at_cut, (*id, t), &walk, false, &mut mine),
                Read::Facts(f) => {
                    rows::facts_read(&at_cut, &registry, f, &walk, skipped, &mut mine)?
                }
                Read::At(a) => rows::at_read(&at_cut, a, &walk, skipped, &mut mine)?,
                Read::Buckets(b) => {
                    charts::buckets_read(&at_cut, &registry, b, &walk, skipped, &mut mine)?
                }
                Read::Calendar(c) => {
                    charts::calendar_read(&at_cut, &registry, c, &walk, skipped, &mut mine)?
                }
                Read::Window(w) => {
                    rolling::window_read(&at_cut, &registry, w, &walk, skipped, &mut mine)?
                }
                Read::Latest(l) => walk::latest_read(
                    &at_cut,
                    &registry,
                    l,
                    &walk,
                    (skipped, &BTreeSet::new()),
                    &mut mine,
                )?,
            }
            mine.sort_by_key(event_rank);
            events.extend(mine.into_iter().map(|e| (*id, e)));
        }
        let done = reached && walk.stop.is_none();
        // The hand-over batch is given even with no event: its cut is the sign the catch-up is over (Q-11140).
        let batch = (done || !events.is_empty()).then(|| UpdateBatch {
            durable: pos(cut),
            now: Timestamp(now),
            events,
        });
        Ok(Caught {
            batch,
            reads,
            taken,
            named,
            recorded: recorded(v),
            done,
            discarded: false,
        })
    }
}
