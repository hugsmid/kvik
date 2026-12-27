//! Opening the deliverer on the kept log (`spec.md` §3 Order of a start, step 7).

use super::*;

/// Items the open takes from the log at a time.
pub(super) const LOAD_PART: usize = 1 << 16;

/// Part sizes tests set for the store in a directory, in place of [`LOAD_PART`].
#[cfg(test)]
pub(crate) static LOAD_PARTS: std::sync::Mutex<Vec<(std::path::PathBuf, usize)>> =
    std::sync::Mutex::new(Vec::new());

/// Items the deliverer's reads of the whole log take at a time.
pub(super) fn load_part(dir: &Path) -> usize {
    #[cfg(test)]
    if let Some((_, p)) = LOAD_PARTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find(|(d, _)| d == dir)
    {
        return *p;
    }
    let _ = dir;
    LOAD_PART
}

/// The reset points the registry file's recovery entries give at a start in `generation`, with the consumers each
/// names as having no cursor file: every entry of that generation that no recorded lost range holds (`spec.md` §4
/// Resync, §11 Health; Q-1033).
pub(super) fn kept_resets<'a>(
    file: &'a kvik_log::registry::RegistryFile,
    generation: u32,
    lost: &'a [kvik_log::manifest::LostRange],
) -> impl Iterator<Item = (LogPos, LogPos, &'a [String])> + 'a {
    file.entries
        .iter()
        .filter(move |_| file.generation == generation)
        .filter_map(move |(seq, _, e)| {
            let Entry::Recovery(r) = e else {
                return None;
            };
            let at = (file.generation, *seq);
            if lost
                .iter()
                .any(|l| (l.first.0, l.first.1) <= at && at <= (l.last.0, l.last.1))
            {
                return None;
            }
            let pos = |sequence| LogPos {
                generation: file.generation,
                sequence,
            };
            Some((pos(*seq), pos(r.after), r.consumers.as_slice()))
        })
}

/// What a start from the log restored from the compacted files below the kept log.
#[derive(Default)]
pub(crate) struct Below {
    pub(crate) rows: Vec<crate::durable::read::chunk_source::EntryRow>,
    /// What the compacted copy's indexes say of each series, when it stands in for a released or torn prefix.
    pub(crate) compacted: Option<crate::durable::read::chunk_source::Compacted>,
    /// The last arrival of series the kept log holds no fact of.
    pub(crate) arrivals: BTreeMap<u32, i64>,
}

impl Deliverer {
    /// Takes what the compacted files hold below the kept log before the log is loaded, so the load ranks and
    /// routes against it (Q-11702, Q-12055, Q-12056).
    pub(super) fn take_below(&mut self, below: Below) {
        let Below {
            mut rows,
            compacted,
            arrivals,
        } = below;
        for (id, received_at) in arrivals {
            self.last_arrival.insert(id, received_at);
        }
        rows.retain(|r| !r.2.is_label());
        rows.sort_by_key(|r| r.0);
        rows.dedup_by_key(|r| r.0);
        if self.index.restore_below(rows.iter().cloned()) {
            for (p, _, e) in rows {
                self.view.apply(p, &e);
                self.entries.insert(p, e);
            }
        }
        // Q-11640: the kept log alone cannot say which keys the released or torn prefix held.
        for (id, t) in compacted.into_iter().flat_map(|c| c.latest) {
            let span = crate::durable::history::span_of(&self.view.registry, id);
            self.recent.claim_through(id, t, span);
            self.released.insert(id, t);
        }
    }

    /// Opens the deliverer on the kept log, before the writer's threads take calls: reads the whole log, the
    /// manifest's lost ranges and every cursor file, and sets each known consumer up to resume (`spec.md` §3 Order of
    /// a start, step 7).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open(
        dir: &Path,
        env: &Env,
        clocks: &Clocks,
        store_id: [u8; 16],
        capacity: usize,
        max_consumers: usize,
        window_budget: usize,
        latch: Arc<LossLatch>,
        fold: Option<Arc<crate::durable::derived::SeriesFold>>,
        generation: u32,
        past: Option<(u32, u64)>,
        below: Below,
    ) -> io::Result<Deliverer> {
        let mut d = Deliverer::new(
            dir,
            env,
            store_id,
            capacity,
            max_consumers,
            window_budget,
            latch,
            fold,
        )?;
        // The start's origin read passed over this segment and those before it as a torn prefix (Q-7645).
        if let Some((g, f)) = past
            && let Some(r) = d.reader.get_mut().as_mut()
            && r.start_past(g, f)
                .map_err(|e| io::Error::other(e.to_string()))?
                .is_none()
        {
            return Err(io::Error::other(format!(
                "no segment after {f} to start past"
            )));
        }
        d.past = past;
        d.take_below(below);
        d.load(dir, env, clocks)?;
        d.finish(dir, env, generation)?;
        Ok(d)
    }

    /// A deliverer with its log reader open and nothing taken.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        dir: &Path,
        env: &Env,
        store_id: [u8; 16],
        capacity: usize,
        max_consumers: usize,
        window_budget: usize,
        latch: Arc<LossLatch>,
        fold: Option<Arc<crate::durable::derived::SeriesFold>>,
    ) -> io::Result<Deliverer> {
        let mut id = [0u8; 16];
        env.entropy.fill(&mut id);
        let mut cfg = LogReaderConfig::new(
            dir,
            env.fs.clone(),
            Arc::new(LogClock::new(env.clock.clone())),
            env.boot.current(),
            id,
        );
        cfg.lease_refresh = Duration::from_secs(30 * 60);
        cfg.set_aside = (*env.set_aside).clone();
        let reader = LogReader::open(cfg).map_err(|e| io::Error::other(e.to_string()))?;
        let mut d = Deliverer {
            restored: None,
            reader: RefCell::new(Some(reader)),
            store_id,
            past: None,
            index: Index::without_facts(),
            released: BTreeMap::new(),
            recent: recent::Recent::with_limits(
                crate::durable::history::WINDOW_FACTS,
                window_budget,
            ),
            folds: RefCell::default(),
            lasting: RefCell::default(),
            tree: None,
            window_budget,
            window_shed: 0,
            damaged: Regions::default(),
            finder: Finder::default(),
            chunks: RefCell::new(crate::durable::keys::chunks::ChunkFacts::new(
                env.fs.clone(),
                dir.to_path_buf(),
                store_id,
                latch.clone(),
            )),
            latch,
            closed_seen: 0,
            slow: Cell::new(0),
            incomplete: Cell::new(false),
            deferred: Cell::new(false),
            doubted: Default::default(),
            unread: std::cell::RefCell::new(Regions::default()),
            regions_unread: Cell::new(0),
            items: BTreeMap::new(),
            items_from: LogPos::default(),
            items_cap: intake::cap_of(crate::config::DELIVERY_MEMORY_DEFAULT),
            voids: 0,
            entries: BTreeMap::new(),
            pending: VecDeque::new(),
            stamps: BTreeMap::new(),
            stamped: Stamp::default(),
            last_arrival: crate::durable::by_id::ById::default(),
            arrival_unknown: RefCell::new(BTreeMap::new()),
            seeded: None,
            view: View::default(),
            view_changes: 0,
            head: LogPos::default(),
            last_commit_time: i64::MIN,
            gate_floor: None,
            gate_config: gate_resume::GateConfig::default(),
            judging: gate_start::Judging::default(),
            #[cfg(test)]
            floor_hold: None,
            #[cfg(test)]
            gate_fail_at: None,
            #[cfg(test)]
            gate_reads: Cell::new(0),
            #[cfg(test)]
            gate_facts_read: Cell::new(0),
            resets: BTreeMap::new(),
            gate_losses: gate_losses::GateLosses::default(),
            lost: BTreeMap::new(),
            consumers: BTreeMap::new(),
            taking: BTreeSet::new(),
            sequences: BTreeMap::new(),
            capacity,
            max_consumers,
            wakers: BTreeMap::new(),
            notify: BTreeSet::new(),
            wake_all: false,
            faulted: None,
            failed: false,
            owed: owed::Owed::default(),
            ticked_at: Stamp::default(),
            ticked: false,
            stats: DeliveryStats::default(),
            loading: true,
            closed_complete: false,
            stopping: false,
            closed: false,
            side: None,
            #[cfg(test)]
            records: 0,
            #[cfg(test)]
            held_peak: 0,
        };
        if let Some(f) = fold {
            d.index.set_fold(f);
        }
        Ok(d)
    }

    /// The context the open takes the log with: `now` places the recent window (roadmap 11.0).
    pub(crate) fn loading_ctx<'a>(dir: &'a Path, env: &'a Env, clocks: &'a Clocks) -> Ctx<'a> {
        Ctx {
            watch: None,
            bound: None,
            fault: None,
            env,
            dir,
            clocks,
            now: clocks.now(),
            wall: 0,
            mono: 0,
        }
    }

    /// Takes the whole kept log, in parts, before anything is delivered: a read that fails stops the open.
    pub(super) fn load(&mut self, dir: &Path, env: &Env, clocks: &Clocks) -> io::Result<()> {
        let ctx = Deliverer::loading_ctx(dir, env, clocks);
        loop {
            let read = self
                .reader
                .get_mut()
                .as_mut()
                .map(|r| r.refresh_some(load_part(dir)))
                .transpose()
                .map_err(|e| io::Error::other(e.to_string()))?;
            let Some((u, more)) = read else { break };
            self.take_events(u.events, u.state.durable);
            self.take_pending(&ctx);
            if !more {
                break;
            }
        }
        Ok(())
    }

    /// Ends the open once the log is taken: the reset points of the manifest's lost ranges and the registry file's
    /// recovery entries, and every consumer with or without a cursor file set up to resume.
    pub(crate) fn finish(&mut self, dir: &Path, env: &Env, generation: u32) -> io::Result<()> {
        let d = self;
        d.loading = false;
        let lost: Vec<_> = d
            .reader
            .get_mut()
            .as_ref()
            .map(|r| r.lost_ranges().to_vec())
            .unwrap_or_default();
        let store_id = d.store_id;
        if let Ok(Some((_, file))) = kvik_log::registry::read_latest(&*env.fs, dir, &store_id) {
            for (p, after, consumers) in kept_resets(&file, generation, &lost) {
                d.resets.entry(p).or_insert(after);
                for c in consumers {
                    let l = d.lost.entry(c.clone()).or_insert(after);
                    *l = (*l).min(after);
                }
            }
        }
        d.take_losses(&lost, dir, env);
        // Consumers with a cursor file resume after it; known ones without a readable one start without a cursor.
        for (name, r) in cursor::read_all_cursors(&*env.fs, dir, &store_id)? {
            let rt = d.consumers.entry(name).or_default();
            match r {
                Ok(f) => {
                    rt.has_cursor = true;
                    rt.cursor = f.state.position;
                    rt.latches = f.state.latches.iter().map(|l| (l.funnel, *l)).collect();
                    rt.reset = f.state.reset;
                    rt.gate_saved = f.state.gate;
                    rt.checkpoint = f.checkpoint.map(Arc::new);
                    rt.file_end = Some(f.end);
                    rt.behind = Some(next(f.state.position));
                    rt.resume = Some(d.head);
                }
                Err(_) => rt.dormant = true,
            }
        }
        let known: Vec<String> = d
            .view
            .consumers
            .keys()
            .chain(d.lost.keys())
            .cloned()
            .collect();
        for name in known {
            d.consumers.entry(name).or_insert_with(|| Rt {
                dormant: true,
                ..Rt::default()
            });
        }
        d.prune();
        Ok(())
    }
}
