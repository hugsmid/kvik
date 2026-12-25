//! The deliverer's intake of the log: refreshes, the losses they find (Q-930), and the batches taken once
//! acknowledged.

use super::recent::Unread;
use super::*;

impl Deliverer {
    pub(super) fn take_events(&mut self, events: Vec<ReadEvent>, durable: LogPos) {
        self.finder.follow(&self.latch);
        let found = self.finder.apply(&events, durable);
        if !found.is_empty() {
            self.latch.note(&found);
        }
        for e in events {
            match e {
                ReadEvent::Batch(b) => self.pending.push_back(b),
                ReadEvent::Void { above, .. } => self.void(above),
                // A region below the mark: the writer's next start records the loss; positions in it are never
                // delivered.
                ReadEvent::Hole { .. } => {}
                ReadEvent::Corruption {
                    file_id, region, ..
                } => {
                    self.stats.corruptions += 1;
                    self.damaged.insert(file_id, region.start, region.end);
                    self.gate_starts_void();
                }
            }
        }
    }

    /// Takes the batches acknowledged since the last call.
    pub(crate) fn pump(&mut self, ctx: &Ctx<'_>) {
        // Ranges found lost before the batches are taken apply to them, wherever and whenever they are read back.
        self.forget_latched();
        let Some(r) = self.reader.get_mut().as_mut() else {
            return;
        };
        // A refresh that fails changes nothing the reader holds; the next one reads it again. It is counted.
        match read_new(r, ctx.watch.map(|w| w.stats().durable)) {
            Ok(Some(u)) => self.take_events(u.events, u.state.durable),
            Ok(None) => {}
            Err(_) => self.stats.refresh_errors += 1,
        }
        self.take_pending(ctx);
        self.forget_latched();
        self.gate_starts_due(ctx);
        self.gate_timers(ctx);
        self.keep_window_budget();
    }

    /// Takes in the ranges the scanning readers of the process found lost since the last call: one the reader had read
    /// leaves the summaries to be rebuilt (Q-930).
    pub(super) fn forget_latched(&mut self) {
        let read = self.reader.get_mut().as_ref().map(|r| r.state().durable);
        for (first, last) in self.latch.closed_since(&mut self.closed_seen) {
            if read.is_some_and(|r| first <= r) {
                self.index.forget(first, last);
            }
        }
    }

    /// Damaged regions a consumer's read met that no scanning reader of the process has reported (Q-929).
    pub(crate) fn regions_unreported(&self) -> u64 {
        self.unread
            .borrow()
            .spans()
            .filter(|&(f, a, z)| !self.latch.covers(f, a, z))
            .count() as u64
    }

    /// Keeps the instants of acknowledgements noted since the last call ([`super::hub::Hub::acked`]).
    pub(crate) fn note_acked(&mut self, acked: Vec<(LogPos, Stamp)>) {
        // An acknowledgement noted after its batch was taken has nothing left to time (Q-1119).
        for (p, s) in acked.into_iter().filter(|(p, _)| *p > self.head) {
            let e = self.stamps.entry(p).or_insert(s);
            *e = (*e).min(s);
        }
    }

    /// Takes the batches read that are acknowledged.
    pub(super) fn take_pending(&mut self, ctx: &Ctx<'_>) {
        let stats = ctx.watch.map(Watch::stats);
        let mut read: HashMap<
            crate::durable::history::Key,
            (Vec<kvik_log::reader::FoundFact>, bool),
        > = HashMap::new();
        while let Some(b) = self.pending.front() {
            if let Some(st) = &stats {
                let entry = b.content.items.iter().any(|i| matches!(i, Item::Entry(_)));
                if b.last > st.durable || (entry && b.last > st.mark_synced) {
                    break;
                }
            }
            let b = self.pending.pop_front().expect("looked at above");
            // As of its acknowledgement, as when the emit read its batch back itself; never before an instant
            // already taken as of (a condition runner created later would otherwise fire early).
            let kept = self.stamps.split_off(&next(b.last));
            let at = std::mem::replace(&mut self.stamps, kept)
                .into_iter()
                .filter(|(p, _)| *p >= b.first)
                .map(|(_, s)| s)
                .min()
                .unwrap_or(Stamp {
                    now: ctx.now,
                    wall: ctx.wall,
                    mono: ctx.mono,
                })
                .max(self.stamped);
            self.stamped = at;
            let c = Ctx {
                now: at.now,
                wall: at.wall,
                mono: at.mono,
                ..*ctx
            };
            self.take_batch(b, &c, &mut read);
            // Q-12516: after each batch, not after the backlog, or a quiet backlog is held whole until taken.
            self.prune();
        }
    }

    /// Drops the records no consumer taken in this run can read again: at or below the lowest cursor (a consumer
    /// without one starts at the last position). One not taken holds none; its take reads the log again (Q-1201).
    pub(super) fn prune(&mut self) {
        let taken = || self.consumers.values().filter(|rt| rt.attached);
        let floor = taken()
            .filter(|rt| rt.has_cursor)
            .map(|rt| rt.cursor)
            .chain(taken().filter_map(|rt| rt.behind.map(before)))
            .min()
            .unwrap_or(self.head);
        let keep = self.items.split_off(&next(floor));
        self.items = keep;
        self.items_from = self.items_from.max(next(floor));
    }

    /// Sets the bound on held records from `limits.delivery_memory` (Q-12516).
    pub(crate) fn set_delivery_memory(&mut self, bytes: u64, records: Option<usize>) {
        self.items_cap = records.map_or_else(|| cap_of(bytes), |r| r.max(2));
    }

    /// Records `items` may keep: the bound less one catch-up read.
    fn kept_cap(&self) -> usize {
        self.items_cap - self.chunk_cap()
    }

    /// Positions one catch-up read from the log covers when the records it needs would not fit in `items`.
    fn chunk_cap(&self) -> usize {
        (self.items_cap / 4).max(1)
    }

    /// Keeps a record taken, the oldest leaving first at the bound (Q-12516).
    fn hold(&mut self, p: LogPos, r: Rec) {
        if self.items.len() >= self.kept_cap()
            && let Some((q, _)) = self.items.pop_first()
        {
            self.items_from = self.items_from.max(next(q));
        }
        self.items.insert(p, r);
        self.note_held(0);
    }

    fn note_held(&mut self, side: usize) {
        #[cfg(test)]
        {
            self.held_peak = self.held_peak.max(self.items.len() + side);
        }
        #[cfg(not(test))]
        let _ = side;
    }

    /// The records from `at` for consumer `name`'s catch-up: `Held` when `items` holds them (restored there when they
    /// fit the bound), else a read of the log of at most a chunk of positions, reused from the kept slot when it
    /// covers `at`, or `Wait` while the queue is more than half full and a new read is needed (Q-12516, Q-12556).
    pub(super) fn records_from(
        &mut self,
        name: &str,
        at: LogPos,
        queued: usize,
        ctx: &Ctx<'_>,
    ) -> Result<Catch, Unread> {
        // Positions of two generations give no count, so a catch-up from an earlier one always reads the log in chunks
        // (Q-12517).
        let held = at >= self.items_from
            || (at.generation == self.items_from.generation
                && (self.items_from.sequence - at.sequence)
                    .saturating_add(self.items.len() as u64)
                    <= self.kept_cap() as u64);
        if held {
            if self.side.as_ref().is_some_and(|s| s.owner == name) {
                self.side = None;
            }
            return self.restore_items(at, ctx).map(|()| Catch::Held);
        }
        if let Some(s) = self.side.take_if(|s| s.from <= at && at <= s.read.1) {
            self.note_held(s.read.0.len());
            return Ok(Catch::Side(s.read));
        }
        // Each new read buys at least half a queue of deliveries, so consumers far behind together do not take the
        // slot from each other on every poll (Q-12556).
        if queued > self.capacity / 2 {
            return Ok(Catch::Wait);
        }
        let end = LogPos {
            generation: at.generation,
            sequence: at.sequence.saturating_add(self.chunk_cap() as u64),
        };
        // Its commit times are left out of the index, which would have a gap up to the batches it holds.
        let recent::Span { facts, after, .. } = match self.facts_between(at, end, ctx) {
            Ok(f) => f,
            Err(e) => {
                if e == Unread::Failed {
                    self.stats.refresh_errors += 1;
                }
                return Err(e);
            }
        };
        let mut side: BTreeMap<LogPos, Rec> = self
            .entries
            .range(at..end)
            .map(|(p, e)| (*p, Rec::Entry(e.clone())))
            .collect();
        for (stored, outranked, unchecked) in facts {
            side.insert(
                stored.position,
                Rec::Fact(Arc::new(FactRec {
                    stored,
                    outranked,
                    unchecked,
                })),
            );
        }
        self.note_held(side.len());
        // Where nothing of `at`'s generation is left from `end`, the read covers the rest of it, and the next starts at
        // the first position of the generation that follows.
        let entry = self.entries.range(end..).next().map(|(p, _)| p.generation);
        let follows = after
            .into_iter()
            .chain(entry)
            .min()
            .unwrap_or(self.items_from.generation);
        let last = if follows > at.generation {
            LogPos {
                generation: follows,
                sequence: 0,
            }
        } else {
            before(end)
        };
        // Positions above the head are not taken yet: a read kept across polls covers only those it saw.
        Ok(Catch::Side((side, last.min(self.head))))
    }

    /// Keeps what is left of a catch-up's side read from `at` for the next poll; one wholly passed is dropped.
    pub(super) fn keep_side(&mut self, name: &str, at: LogPos, read: Option<SideRead>) {
        if let Some((mut m, last)) = read
            && at <= last
        {
            self.side = Some(SideSlot {
                owner: name.to_owned(),
                from: at,
                read: (m.split_off(&at), last),
            });
        }
    }

    /// Rebuilds the records from `at` up to where they are kept, from the entries and the log's facts. A read of the
    /// log that fails changes nothing and is counted (`refresh_errors`): the consumer stays behind and the next
    /// call that catches it up reads again. Returns whether the records from `at` are held, or why not.
    pub(super) fn restore_items(&mut self, at: LogPos, ctx: &Ctx<'_>) -> Result<(), Unread> {
        if at >= self.items_from {
            return Ok(());
        }
        let to = self.items_from;
        let recent::Span { facts, commits, .. } = match self.facts_between(at, to, ctx) {
            Ok(f) => f,
            Err(e) => {
                if e == Unread::Failed {
                    self.stats.refresh_errors += 1;
                }
                return Err(e);
            }
        };
        // The index holds every batch from the lowest it has to the head, those of `items_from` on among them.
        self.index.take_commits(commits);
        for (p, e) in self.entries.range(at..to) {
            self.items.insert(*p, Rec::Entry(e.clone()));
        }
        for (stored, outranked, unchecked) in facts {
            self.items.insert(
                stored.position,
                Rec::Fact(Arc::new(FactRec {
                    stored,
                    outranked,
                    unchecked,
                })),
            );
        }
        self.items_from = at;
        self.note_held(0);
        Ok(())
    }

    pub(super) fn void(&mut self, above: LogPos) {
        self.pending.retain(|b| b.last <= above);
        self.index.apply(
            &[ReadEvent::Void {
                above,
                cause: kvik_log::reader::VoidCause::Rewritten,
            }],
            above,
        );
        self.recent.void(above);
        self.gate_starts_void();
        self.folds.get_mut().clear();
        self.items.retain(|p, _| *p <= above);
        self.items_from = self.items_from.min(next(above));
        self.side = None;
        self.entries.retain(|p, _| *p <= above);
        self.resets.retain(|p, _| *p <= above);
        self.head = self.head.min(above);
        let mut view = View::default();
        for (p, e) in &self.entries {
            view.apply(*p, e);
        }
        self.view = view;
        for rt in self.consumers.values_mut() {
            rt.stale_runners = true;
        }
    }

    pub(super) fn take_batch(
        &mut self,
        b: ReadBatch,
        ctx: &Ctx<'_>,
        read: &mut HashMap<crate::durable::history::Key, (Vec<kvik_log::reader::FoundFact>, bool)>,
    ) {
        self.index.batch(&b);
        // Versioned facts below the recent window: their keys' earlier facts are read from the log, once per pass.
        let mut keys: Vec<crate::durable::history::Key> = b
            .content
            .items
            .iter()
            .filter_map(|i| match i {
                Item::Fact(r) if r.changed_at.is_some() => Some((r.series_id, r.t)),
                _ => None,
            })
            .filter(|k| self.recent.key(*k).is_none() && !read.contains_key(k))
            .collect();
        keys.sort_unstable();
        keys.dedup();
        if !keys.is_empty() {
            let found = self.read_keys(&keys);
            for k in keys {
                let facts = found.facts.get(&k).cloned().unwrap_or_default();
                read.insert(k, (facts, found.unreadable.contains(&k)));
            }
        }
        let mut fed: Vec<u32> = Vec::new();
        let commit = b.content.received_at;
        // Each item's call fires the timers due by `commit` first (Q-1144); they queue by position.
        let mut gating = !self.loading && self.gating();
        if gating {
            self.gate_batch();
        }
        let mut gate_names = if gating {
            self.gate_names()
        } else {
            Vec::new()
        };
        let mut sequence = b.first.sequence;
        let names: Vec<String> = self.consumers.keys().cloned().collect();
        // The consumers with more to take after the batch; an entry may change what any of them takes.
        let mut more = vec![false; names.len()];
        for item in b.content.items {
            let p = LogPos {
                generation: b.first.generation,
                sequence,
            };
            sequence += item.sequences();
            let core_fact = match &item {
                Item::Fact(row) if gating => Some(gate_history::fact_item(row, self)),
                _ => None,
            };
            let gate_route = match &item {
                Item::Entry(e) if !self.loading => match &**e {
                    Entry::Routing(r) if r.gate.is_some() => Some(r.clone()),
                    _ => None,
                },
                _ => None,
            };
            let define = match &item {
                Item::Entry(e) if gating => gate_history::defined(e),
                _ => None,
            };
            let changed = match &item {
                Item::Entry(e) if gating => gate_history::params_changed(e),
                _ => None,
            };
            let mut fact_outranked = false;
            match item {
                Item::Fact(row) => {
                    let key = (row.series_id, row.t);
                    // An earlier fact of this batch may have moved the window's floor past a key it held when the
                    // batch's keys were looked at.
                    if row.changed_at.is_some()
                        && self.recent.key(key).is_none()
                        && !read.contains_key(&key)
                    {
                        let found = self.read_keys(&[key]);
                        let facts = found.facts.get(&key).cloned().unwrap_or_default();
                        read.insert(key, (facts, found.unreadable.contains(&key)));
                    }
                    let (outranked, unchecked) = match row.changed_at {
                        Some(c) => self.outranked(key, p, c, read),
                        None => (false, false),
                    };
                    self.unchecked += u64::from(unchecked);
                    fact_outranked = outranked;
                    let rec = Arc::new(FactRec {
                        stored: Stored {
                            position: p,
                            received_at: b.content.received_at,
                            row,
                        },
                        outranked,
                        unchecked,
                    });
                    let series = rec.stored.row.series_id;
                    let registry = &self.view.registry;
                    self.recent.note(
                        &rec,
                        || crate::durable::history::span_of(registry, series),
                        ctx.now,
                    );
                    if !outranked {
                        self.feed_folds(&rec.stored);
                        fed.push(series);
                        self.last_arrival.insert(series, b.content.received_at);
                    }
                    if !self.loading {
                        for (name, more) in names.iter().zip(more.iter_mut()) {
                            *more |= self.deliver_live(name, &rec);
                        }
                        self.hold(p, Rec::Fact(rec));
                        #[cfg(test)]
                        {
                            self.records += 1;
                        }
                    }
                }
                // Q-9984: a label change feeds no routing state and is never delivered as an entry.
                Item::Entry(e) if matches!(*e, Entry::Ignored { .. } | Entry::Label(_)) => {}
                Item::Entry(e) => {
                    let e = *e;
                    self.view.apply(p, &e);
                    if let Some(s) = gate_history::defined(&e).or(gate_history::params_changed(&e))
                    {
                        self.folds.get_mut().registry_changed(s);
                    }
                    if let Some(s) = gate_history::params_changed(&e) {
                        self.refresh_staleness(s);
                    }
                    if let Entry::Recovery(r) = &e {
                        let after = LogPos {
                            generation: p.generation,
                            sequence: r.after,
                        };
                        self.resets.insert(p, after);
                        for c in &r.consumers {
                            let l = self.lost.entry(c.clone()).or_insert(after);
                            *l = (*l).min(after);
                        }
                    }
                    more.fill(true);
                    let routing = matches!(e, Entry::Routing(_));
                    self.entries.insert(p, e.clone());
                    if !self.loading {
                        self.hold(p, Rec::Entry(e));
                    }
                    if routing && !self.loading {
                        for name in &names {
                            self.sync_runners(name, ctx.mono);
                        }
                    }
                }
            }
            match (core_fact, &gate_route) {
                (Some(f), _) => self.gate_item(
                    p,
                    commit,
                    &gates::Feed::Fact(f, fact_outranked),
                    &mut gate_names,
                ),
                (None, Some(r)) => {
                    self.gate_item(p, commit, &gates::Feed::Routing(r), &mut gate_names);
                    gating = self.gating();
                }
                (None, None) if gating => {
                    let feed = match (define, changed) {
                        (Some(id), _) => gates::Feed::Define(
                            kvik_model::types::SeriesId(id),
                            gate_history::names_of(id, &self.view),
                        ),
                        (None, Some(id)) => gates::Feed::Params(kvik_model::types::SeriesId(id)),
                        (None, None) => gates::Feed::Other,
                    };
                    self.gate_item(p, commit, &feed, &mut gate_names);
                }
                _ => {}
            }
        }
        self.head = self.head.max(b.last);
        self.last_commit_time = self.last_commit_time.max(commit);
        if !self.loading {
            for (name, _) in names.iter().zip(&more).filter(|(_, m)| **m) {
                self.changed(name);
            }
            for name in &names {
                self.evaluate(name, Some(&fed), ctx);
            }
        }
    }
}

/// Records a catch-up read from the log beside `items`, and the last position they cover.
pub(super) type SideRead = (BTreeMap<LogPos, Rec>, LogPos);

/// Where a catch-up reads its records from.
pub(super) enum Catch {
    Held,
    Side(SideRead),
    Wait,
}

/// A side read kept across polls, by the consumer that last read it: it covers `from` to its last position.
#[derive(Debug)]
pub(super) struct SideSlot {
    owner: String,
    from: LogPos,
    read: SideRead,
}

#[cfg(test)]
impl SideSlot {
    pub(super) fn holds(&self, p: LogPos) -> bool {
        self.read.0.contains_key(&p)
    }
}

/// Records `bytes` of `limits.delivery_memory` hold.
pub(super) fn cap_of(bytes: u64) -> usize {
    usize::try_from(bytes / RECORD_BYTES)
        .unwrap_or(usize::MAX)
        .max(2)
}
