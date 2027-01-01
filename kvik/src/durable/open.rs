//! Opening and shutting down the durable store (`docs/api.md` Opening, `spec.md` §3 Order of a start).

use super::loss::Regions;
use super::seed::Seed;
use super::wfold_tree::TreeSeat;

mod below_fold;
mod maintenance;
mod passed;
pub(crate) mod released;
mod seeded;
mod served;
mod shutdown;
mod unseeded;
use super::*;
use kvik_log::store::LOG_DIR;
pub(crate) use released::released_prefix;
use seeded::start_seeded;
use served::note_served;

/// A drill's directory opens as [`super::Drill`], never with a `LogWriter` (restore-83 A.6 R2b).
fn drill_refused(dir: &Path) -> OpenError {
    OpenError::Io {
        path: dir.to_path_buf(),
        source: io::Error::new(
            io::ErrorKind::Unsupported,
            "a drill's directory opens read-only",
        ),
    }
}

/// Q-11532: `{LOCK, MANIFEST}` holding a restore record is a restore stopped before its `STORE`, never a
/// creation cut short; refused as `RestoreUnfinished` under the lock, so a running restore stays `Locked`.
pub(super) fn restore_before_store(
    fs: &Arc<dyn kvik_log::fs::Fs>,
    dir: &Path,
) -> Result<(), OpenError> {
    let top = kvik_log::fs::read_dir_or_absent(&**fs, dir)
        .map_err(|source| OpenError::Io {
            path: dir.to_path_buf(),
            source,
        })?
        .unwrap_or_default();
    let has = |n: &str| top.iter().any(|e| e.name == n);
    if has(kvik_log::store::STORE) || !has(kvik_log::store::MANIFEST) {
        return Ok(());
    }
    let _lock = kvik_log::store::lock_dir(&**fs, dir).map_err(|e| store_error(dir, e))?;
    match super::restore::state(fs, dir)? {
        Some(r) => Err(OpenError::RestoreUnfinished {
            files_left: r.unfinished.len() as u64,
        }),
        None => Ok(()),
    }
}

impl Writer {
    /// Opens the store (`docs/api.md` Opening).
    pub(crate) fn open(config: &StoreConfig) -> Result<Arc<Writer>, OpenError> {
        config.validate()?;
        let dir = config.dir.clone();
        let mut env = config.env.clone();
        jiff::tz::TimeZone::get(&config.time_zone).map_err(|_| OpenError::UnknownZone)?;
        let wall = env.clock.wall().0;
        let new = config.create_if_missing.then(|| {
            let mut store_id = [0u8; 16];
            env.entropy.fill(&mut store_id);
            NewStore {
                store_id,
                created_at: wall,
                site_zone: config.time_zone.clone(),
                tzdata: tzdata_name(env.tz.current().version()),
                software: format!("kvik {}", env!("CARGO_PKG_VERSION")),
            }
        });
        restore_before_store(&env.fs, &dir)?;
        let store =
            StoreDir::open(env.fs.clone(), &dir, new.as_ref()).map_err(|e| store_error(&dir, e))?;
        let descriptor = store.descriptor().clone();
        // A failed read refuses here rather than being read past (Q-4605).
        if super::restore::state(&env.fs, &dir)?.is_some_and(|r| r.drill) {
            return Err(drill_refused(&dir));
        }
        let rebuilt = manifest::rebuild_if_corrupt(&*env.fs, &dir, descriptor.store_id, wall)?;
        let (restore_dir, report) = super::restore::opening(&env.fs, &dir)?.unzip();
        env.set_aside = Arc::new(
            restore_dir
                .as_ref()
                .map(|r| r.start.set_aside.clone())
                .unwrap_or_default(),
        );
        let restore_from = restore_dir.as_ref().map(|r| (r.source, r.start.generation));
        if restore_dir.as_ref().is_some_and(|r| r.drill) {
            return Err(drill_refused(&dir));
        }
        let clock = Arc::new(LogClock::new(env.clock.clone()));
        let wcfg = writer_config(config);
        let writer = LogWriter::open_with(
            store,
            wcfg,
            env.boot.current(),
            kvik_log::writer::Clock::monotonic(&*clock),
            wall,
            kvik_log::writer::StartOptions {
                generation: restore_dir.as_ref().map(|r| r.start.clone()),
                ..Default::default()
            },
        )
        .map_err(|e| match e {
            LogOpenError::Store(e) => store_error(&dir, e),
            LogOpenError::Config(c) => OpenError::Config {
                key: "log",
                reason: c.0.into(),
            },
            other => OpenError::Io {
                path: dir.clone(),
                source: io::Error::other(other.to_string()),
            },
        })?;
        let slot_count = config
            .query_slots
            .unwrap_or(crate::config::DEFAULT_QUERY_SLOTS);
        // After the log writer's open: `STORE` is valid and this process is the writer (`format.md` A.12). A failure
        // leaves fewer slot files, which readers tolerate (the query design's A1.5 failure model, Q-10131).
        let _ = super::read::admit::make_slots(&*env.fs, &dir, slot_count);
        let start_fault = writer.fault().cloned();
        let start_losses = start_losses(&writer, env.boot.current());
        let latch = Arc::new(Latch::timed(env.clock.clone()));
        let found = writer.start_report();
        latch.set_strays(manifest::listing::Strays {
            named: found
                .strays
                .iter()
                .map(|n| (n.generation, n.file_id))
                .collect(),
            aside: found.aside.iter().cloned().collect(),
        });
        let clocks = Arc::new(clock::Clocks::new(env.clock.clone()));
        // A seeded start where the files allow it (`spec.md` §3 Order of a start); otherwise the kept log, read once
        // in parts: the registry, the decision state, the counters and the losses passed over (roadmap 11.0, Q-947);
        // its reader then becomes the loss watch (Q-927).
        let rebuild_owed = super::rebuild::marked(&*env.fs, &dir);
        let seeded = (start_fault.is_none() && !rebuild_owed)
            .then(|| Seed::find(&writer, &*env.fs, &dir, &descriptor.store_id))
            .flatten()
            .and_then(|seed| {
                let through = seed.through;
                start_seeded(
                    config,
                    &writer,
                    &env,
                    &clocks,
                    &latch,
                    descriptor.store_id,
                    seed,
                )
                .map(|s| (s, through))
            });
        let (kept, seeded, skipped, passed_through) = match seeded {
            Some((s, through)) => (
                s.kept,
                Some((s.hook, s.deliverer, through, s.scanned)),
                Vec::new(),
                None,
            ),
            None => {
                let first =
                    start::log_reader(&dir, &env).map_err(|e| reader::open_error(&dir, e))?;
                let o =
                    start::read_origin(first, &dir, &env, window_budget(&config.limits), &latch)
                        .map_err(|e| reader::open_error(&dir, e))?;
                (o.kept, None, o.past, o.through)
            }
        };
        let start::Kept {
            mut index,
            mut decider,
            counters: series_counters,
            local,
            read_whole,
            passed,
            recorded,
            mut watch,
        } = kept;
        let mut restored = if seeded.is_none() {
            unseeded::compacted(
                &env,
                &dir,
                descriptor.store_id,
                &skipped,
                passed_through,
                &mut index,
                &mut decider,
                &latch,
            )?
        } else {
            deliver::Below::default()
        };
        watch.restore_below(&restored.rows);
        let served_unread = note_served(
            &mut decider,
            &env,
            &dir,
            descriptor.store_id,
            &latch,
            &recorded,
        );
        let standing: Vec<u64> = start_losses.iter().filter_map(|l| l.file_id).collect();
        // The site zone in force must be the configured one (`docs/api.md` Opening).
        let tz = env.tz.current();
        let canonical = |z: &str| tz.canonical(z).unwrap_or_else(|| z.to_string());
        let in_force = index
            .registry()
            .site_zone(&descriptor.site_zone)
            .to_string();
        if canonical(&in_force) != canonical(&config.time_zone) {
            return Err(OpenError::SiteZoneMismatch {
                configured: config.time_zone.clone(),
                in_force,
            });
        }
        let tzdata_in_force = index.registry().tzdata(&descriptor.tzdata).to_string();
        // Under `ScanOrder::BeforeOpen` the scan below the seed has run: its regions the pass did not meet count here,
        // as the background scan counts them when it ends.
        let scanned_regions = match &seeded {
            Some((_, _, _, Some(scanned))) => scan::unmet(scanned, &passed, &recorded, &standing),
            _ => 0,
        };
        let counters = Counters {
            series: series_counters,
            start_whole: read_whole,
            start_seeded: seeded.is_some(),
            positions_above_seed: seeded.as_ref().map_or(0, |(_, _, through, _)| {
                let durable = writer.stats().durable.sequence;
                durable.saturating_sub(through.sequence)
            }),
            start_regions: passed.unrecorded(&recorded, &standing)
                + scanned_regions
                + served_unread,
            start_unreadable: skipped.iter().map(|&(_, f)| f).collect(),
            ..Counters::default()
        };
        // The derived check of the registry file (Q-33): the registry is rebuilt at every start, from the kept log or,
        // in a seeded start, from the file up to the seed and the log above it, and the file, which must equal that
        // up to the last synced mark with the recovery entries of the file read carried forward (Q-1033), is
        // written again whenever it does not. Its id floor is the writer's, which recovery folded in from the mark,
        // the kept log, its recovery entries and the file read, so a lost definition's id stays assigned.
        let mut start_fault = start_fault;
        let registry_written: derived::RegistryWritten = Arc::default();
        if start_fault.is_none() {
            let stats = writer.stats();
            let mut expected = index.registry_file(stats.mark_synced, stats.max_series_id);
            let current = kvik_log::registry::read_latest(&*env.fs, &dir, &descriptor.store_id)
                .ok()
                .flatten();
            if let Some((_, f)) = &current {
                expected.carry_recovery(f);
            }
            if current.is_none_or(|(_, f)| f != expected)
                && let Err(e) =
                    kvik_log::registry::write(&*env.fs, &dir, descriptor.store_id, wall, &expected)
            {
                start_fault = Some(registry_fault(&dir, &e));
            } else {
                *lock(&registry_written) = Some(stats.mark_synced);
            }
        }
        // The chunk job's manifest writer, after the log's start wrote its own records (Q-3573) and before any thread
        // of the log runs.
        #[cfg(test)]
        super::pause::at(&dir, super::pause::Point::ManifestOpen);
        // Opened and kept on every start: its clean-up of `data/` (Q-4453) and the acknowledgements (Q-7084).
        let opening = match start_fault
            .is_none()
            .then(|| manifest::open_after(&*env.fs, &dir, descriptor.store_id, rebuilt.as_ref()))
        {
            Some(Ok(o)) => Some(o),
            Some(Err(manifest::OpenFailure::Fault(f))) => {
                start_fault = Some(f);
                None
            }
            // Unreachable while the log's start and kvik-files refuse the same records (Q-7261); kept so a
            // divergence refuses rather than opening without the manifest.
            Some(Err(manifest::OpenFailure::Unsupported)) => {
                return Err(OpenError::UnsupportedFormat {
                    file: dir.join(kvik_log::store::MANIFEST),
                    found: u32::from(kvik_log::FORMAT_MAJOR),
                    supported: u32::from(kvik_log::FORMAT_MAJOR),
                    offset: None,
                    detail: format!(
                        "{} (a manifest record the log's start accepted)",
                        kvik_log::NEWER_VERSION
                    ),
                });
            }
            None => None,
        };
        #[cfg(test)]
        super::pause::at(&dir, super::pause::Point::ManifestOpened);
        // Consumers resume from their cursor files and the kept log (`spec.md` §3 Order of a start, step 7).
        let (hook, delivering, seed_through) = match seeded {
            Some((hook, mut d, through, scanned)) => {
                if let Some(r) = &restore_from {
                    d.set_restored(r.0, r.1);
                }
                let delivering = d.finish(&dir, &env, writer.generation()).map(|()| d);
                (hook, delivering, scanned.is_none().then_some(through))
            }
            None => {
                let hook = derived::hook(
                    &writer,
                    &*env.fs,
                    &dir,
                    descriptor.store_id,
                    &latch,
                    &recorded,
                );
                if passed_through.is_some() {
                    derived::passed_over(&hook);
                }
                below_fold::complete(
                    &hook,
                    &env,
                    &dir,
                    descriptor.store_id,
                    &index,
                    &mut restored,
                    &latch,
                    wall,
                );
                let d = deliver::Deliverer::open(
                    &dir,
                    &env,
                    &clocks,
                    descriptor.store_id,
                    config.limits.consumer_queue,
                    config.limits.max_consumers,
                    window_budget(&config.limits),
                    latch.clone(),
                    Some(hook.fold.clone()),
                    writer.generation(),
                    skipped.last().copied(),
                    restored,
                );
                let d = d.map(|mut d| {
                    d.set_delivery_memory(
                        config.limits.delivery_memory,
                        config.env.delivery_records(),
                    );
                    if let Some(r) = &restore_from {
                        d.set_restored(r.0, r.1);
                    }
                    d
                });
                (hook, d, None)
            }
        };
        let hub = match delivering {
            Ok(mut d) => {
                let c = &config.conditions;
                d.set_copy_wait(config.repair.copy_wait);
                d.set_gate_config(deliver::GateConfig {
                    span: i64::try_from(c.replay_max.span.as_nanos()).unwrap_or(i64::MAX),
                    facts: c.replay_max.facts,
                    interval: i64::try_from(c.checkpoint_interval.as_nanos()).unwrap_or(i64::MAX),
                });
                // No batch commits below a checkpoint's instant or a confirmed timer's (G10, Q-1394).
                if let Some(t) = d.gate_start_floor() {
                    writer.commit_clock().raise(t);
                }
                Some(deliver::Hub::new(d, env.clone(), &dir, clocks.clone()))
            }
            Err(_) if start_fault.is_some() => None,
            Err(source) => {
                return Err(OpenError::Io {
                    path: dir.clone(),
                    source,
                });
            }
        };
        let dirty = Arc::new(tree::Dirty::default());
        #[cfg(feature = "unstable-tree-gauges")]
        let tree_off = tree::gauge::tree_off();
        #[cfg(not(feature = "unstable-tree-gauges"))]
        let tree_off = false;
        let tree_id = {
            let ds = writer.directory_start();
            kvik_tree::write::Identity {
                generation: ds.generation,
                reset: ds.stamp.unwrap_or_default(),
                store_id: descriptor.store_id,
            }
        };
        latch.set_recorded(&recorded);
        let tree_job = (config.tree.enabled && start_fault.is_none() && !tree_off).then(|| {
            let ds = writer.directory_start();
            let job = Arc::new(tree::Job::new(tree::job::Parts {
                dir: dir.clone(),
                env: env.clone(),
                latch: latch.clone(),
                id: tree_id,
                reset_after: ds.reset_after.map(|after| kvik_tree::write::PriorReset {
                    prior: ds.prior_stamp.unwrap_or_default(),
                    after,
                }),
                fresh: writer.stats().max_series_id == 0,
                dirty: dirty.clone(),
                disk_critical: config.limits.disk_critical,
            }));
            hook.tree(job.clone());
            job
        });
        // Design 4.1 C1b: the listing of sealed segments holds the maintenance thread's one task slot.
        // Q-7103: the kept writer builds no `Compactor` with both off, so no publish, retire or release.
        let listing = opening
            .as_ref()
            .filter(|_| config.chunk_job || config.compaction.enabled)
            .filter(|_| manifest::listing::lists())
            .map(|_| manifest::listing::Handle::default());
        let gauge = Arc::new(super::backup::Gauge::new(config.backup.stall_after));
        let driver = Arc::new(super::repair::driver::RepairDriver::new(gauge.clone()));
        let copy = Arc::new(super::repair_copy::Shared::new(
            config.repair.copy_wait,
            driver.clone(),
            latch.clone(),
        ));
        let lists_segments = listing.is_some();
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        let share = compact::job::share(&config.maintenance, cores);
        // The governor charges a step the log clock's movement, so on a manual clock a test's advance inside a step
        // would put the job off for a multiple of it; a full share charges nothing.
        #[cfg(test)]
        let share = kvik_log::writer::share::ShareConfig {
            cpu_share: if super::LOG_ON_ENV_CLOCK.get() {
                config.maintenance.cpu_share.unwrap_or(1.0)
            } else {
                share.cpu_share
            },
            ..share
        };
        let blocks: Arc<manifest::listing::Blocks> = Arc::default();
        let job = listing.clone().map(|h| {
            let mut lister = manifest::listing::Lister::new(
                h.clone(),
                env.fs.clone(),
                dir.join(LOG_DIR),
                clock.clone(),
            );
            lister.name_blocks(blocks.clone());
            compact::job::Compactor::new(compact::job::Parts {
                lister,
                ctx: h,
                fs: env.fs.clone(),
                dir: dir.clone(),
                store_id: descriptor.store_id,
                generation: writer.generation(),
                clock: clock.clone(),
                engine: env.clock.clone(),
                set_aside: env.set_aside.clone(),
                settings: compact::job::Settings::of(
                    config,
                    opening.as_ref().is_some_and(manifest::Opening::holds),
                    kvik_log::writer::Clock::wall(&*clock),
                ),
                env_clock: env.clock.clone(),
                boot_id: env.boot.current().unwrap_or_default(),
                latch: latch.clone(),
                gauge: gauge.clone(),
                copy: copy.clone(),
            })
        });
        let job_report = job.as_ref().map(compact::job::Compactor::report);
        let job = job.map(|j| Arc::new(Mutex::new(j)));
        let slot_cell = super::scrub::SlotSource::default();
        let (scrub, scrub_handle) = opening
            .as_ref()
            .and_then(|_| super::scrub::build(config, &env, &dir, &latch, &slot_cell))
            .unzip();
        let cover = super::repair::rebuild::Cover::default();
        let hole_log = super::repair::segment::hole::LogCell::default();
        // `docs/spec.md` §8 Corrupt block, Q-13018: with the chunk job and the check off too; a start that failed records
        // nothing.
        let examine = opening
            .as_ref()
            .filter(|_| super::repair::segment::runs())
            .filter(|_| job.is_some() || start_fault.is_none())
            .map(|_| {
                let rebuild = job.clone().map(|job| {
                    let hook = hook.clone();
                    super::repair::rebuild::Parts::new(
                        (env.fs.clone(), dir.clone()),
                        descriptor.store_id,
                        writer.generation(),
                        cover.clone(),
                        Some(job),
                        Box::new(move |lost| hook.ask_reread(lost)),
                    )
                });
                maintenance::Examined {
                    env: &env,
                    dir: &dir,
                    store_id: descriptor.store_id,
                    slot: &slot_cell,
                    gauge: &gauge,
                    latch: &latch,
                    driver: &driver,
                    check: scrub_handle.clone(),
                    stamp: writer.directory_start().stamp,
                    log: &hole_log,
                    blocks: &blocks,
                    rebuild,
                }
                .build()
            });
        let turn_reports: super::repair::turn::ReportsCell = Arc::default();
        let turn = opening
            .as_ref()
            .filter(|_| super::repair::turn::runs())
            .map(|_| super::repair::turn::Turn::new(slot_cell.clone(), turn_reports.clone()));
        let task = maintenance::task(job.clone(), examine, scrub, turn, share);
        let log = Log::start_with_task(writer, clock, Some(derived::options(&hook)), task)
            .map_err(|source| OpenError::Io {
                path: dir.clone(),
                source,
            })?;
        if let Some(job) = &tree_job {
            job.marks(log.watch());
        }
        let watch_log = log.watch();
        hook.fold.follow(move || watch_log.mark_synced());
        let counters = Arc::new(Mutex::new(counters));
        let waiting = Arc::new(super::waiting::Waiting::default());
        let own_fault = Arc::new(Mutex::new(start_fault));
        maintenance::follow(&hole_log, log.watch(), own_fault.clone());
        let published = kvik_log::published::Published::new();
        let acks = Arc::new(Mutex::new(super::acks::Acks::default()));
        let manifest = opening
            .map(|o| {
                let watch = log.watch();
                o.start(
                    Box::new(move || {
                        let m = watch.mark_synced();
                        (m.generation, m.sequence)
                    }),
                    own_fault.clone(),
                    published.clone(),
                    acks.clone(),
                    latch.clone(),
                )
            })
            .or_else(|| {
                let c = super::acks::catalogue(&*env.fs, &dir, &descriptor.store_id)?;
                driver.note_catalogue(&c);
                Some(manifest::Manifest::unopened(&c, &acks, &latch))
            });
        // Corruption-ack design 4, W2: before the job can plan, with compaction off too; a failure is the store's fault.
        let made = super::repair_copy::MadeWithout {
            fs: env.fs.clone(),
            dir: dir.clone(),
            store_id: descriptor.store_id,
            fold: hook.fold.clone(),
            dirty: dirty.clone(),
        };
        if let Some(slot) = manifest.as_ref().and_then(|m| m.slot.clone())
            && let Ok(mut d) = slot.wait()
        {
            let _ = super::lost_file::roll_forward(&mut d, env.clock.wall().0);
            let _ = super::repair_copy::roll_forward(
                &mut d,
                &*env.fs,
                &dir,
                &latch,
                &made,
                env.clock.wall().0,
            );
            dirty.relist(tree::Relisted::back(d.appender().catalogue()));
            // Q-12173: the first answer of `losses` already knows whether the store has a backup.
            driver.note_catalogue(d.appender().catalogue());
        }
        if let Some(slot) = manifest.as_ref().and_then(|m| m.slot.clone()) {
            let _ = slot_cell.0.set(slot);
        }
        if let (Some(h), Some(slot)) = (&listing, manifest.as_ref().and_then(|m| m.slot.clone())) {
            let _ = h.set(manifest::listing::Ctx {
                slot,
                watch: log.watch(),
            });
        }
        let scan = seed_through.map(|through| {
            let c = counters.clone();
            scan::Scan::spawn(
                &dir,
                &env,
                through,
                latch.clone(),
                passed.clone(),
                recorded.clone(),
                standing.clone(),
                move |n| lock(&c).start_regions += n,
            )
        });
        if let Some(h) = &hub {
            let c = Arc::new(cover_registry(
                h.clone(),
                log.watch(),
                env.clone(),
                &dir,
                descriptor.store_id,
                registry_written.clone(),
            ));
            let _ = cover.set(Box::new({
                let c = c.clone();
                move |p| c(p)
            }));
            hook.registry(move |p| c(p));
            h.start(log.watch(), own_fault.clone())
                .map_err(|source| OpenError::Io {
                    path: dir.clone(),
                    source,
                })?;
        }
        let reader = Arc::new(Mutex::new(None));
        let closed = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));
        let readers = tree_job.as_ref().map(|_| {
            Writer::readers(
                (&reader, &closed, &dropped),
                &dir,
                &env,
                &clocks,
                &latch,
                (log.watch(), published.clone()),
            )
        });
        let restore = match restore_dir.as_ref().zip(report) {
            Some((r, report)) => {
                let aside = r.start.set_aside.clone();
                let reports =
                    super::set_aside::reports(&dir, &env, &aside).map_err(|e| OpenError::Io {
                        path: dir.clone(),
                        source: io::Error::other(e.to_string()),
                    })?;
                Some(super::Restore {
                    report,
                    aside,
                    reports,
                })
            }
            None => None,
        };
        let watch = Arc::new(Mutex::new(watch));
        let reports = Arc::new(super::loss::Reports {
            dir: dir.clone(),
            env: env.clone(),
            store_id: descriptor.store_id,
            watch: watch.clone(),
            reader: reader.clone(),
            start_losses,
            latch: latch.clone(),
            acks: acks.clone(),
            repair: config.repair,
            driver: driver.clone(),
            copy: copy.clone(),
            closed: closed.clone(),
            dropped: dropped.clone(),
            own_fault: own_fault.clone(),
            log: log.watch(),
            hub: hub.as_ref().map(Arc::downgrade).unwrap_or_default(),
            failed: AtomicBool::new(false),
        });
        let backup = Arc::new(super::backup::Backup::new(
            config.backup,
            config.scrub.period,
            gauge,
        ));
        let sources = Arc::new(super::reasons::Sources {
            reports: reports.clone(),
            counters: counters.clone(),
            rebuilds: manifest.as_ref().map(|m| m.rebuilds.clone()),
            damaged: manifest.as_ref().map(|m| m.damaged.clone()),
            held: manifest.as_ref().and_then(|m| m.hold.as_ref()?.reason()),
            appends: manifest.as_ref().is_some_and(|m| m.slot.is_some()),
            tree: tree_job.clone(),
            job: job_report.clone(),
            scrub: scrub_handle.clone(),
            copy: copy.clone(),
            set_aside: restore
                .as_ref()
                .map(|r: &super::Restore| r.reports.clone())
                .unwrap_or_default(),
            limits: config.limits.clone(),
            disk: Mutex::default(),
            backup: backup.clone(),
            calls: waiting.clone(),
            last: Mutex::default(),
        });
        hook.share(sources.clone(), slot_count);
        let w = Arc::new(Writer {
            restore,
            copy,
            made,
            dir: dir.clone(),
            limits: config.limits.clone(),
            repair: config.repair,
            driver,
            log: RwLock::new(Some(log)),
            own_fault,
            store_id: descriptor.store_id,
            decider: Mutex::new(decider),
            entry_done: Condvar::new(),
            local: Mutex::new(Box::new(keys::chunks::Layered {
                log: local,
                chunks: keys::chunks::ChunkFacts::new(
                    env.fs.clone(),
                    dir.clone(),
                    descriptor.store_id,
                    latch.clone(),
                ),
            })),
            counters,
            waiting,
            reader,
            acks,
            inflight: Mutex::new(BTreeMap::new()),
            next_call: AtomicU64::new(1),
            closed,
            dropped,
            clocks,
            hub,
            latch,
            watch,
            reports: reports.clone(),
            registry_written,
            scan: Mutex::new(scan),
            bucket_warning: config.log.bucket_warning(),
            fast: Arc::default(),
            dirty,
            rebuild_owed: AtomicBool::new(rebuild_owed),
            tree: tree_job,
            job: job_report,
            job_task: job,
            scrub: scrub_handle,
            published,
            sources,
            env,
            gates_live: AtomicBool::new(super::gates::LIVE),
            manifest,
            backup,
            lists_segments,
        });
        if rebuild_owed {
            w.mark_every_series(w.synced_now());
        }
        // Not before those marks: with a rebuild owed the root's nodes may be wrong. No window is evaluated until a
        // consumer is taken, which the open's return allows.
        if let (Some(h), Some(_)) = (&w.hub, &w.tree) {
            let latch = w.latch.clone();
            h.tree(TreeSeat::new(
                w.dirty.clone(),
                latch,
                &w.dir,
                &w.env,
                tree_id,
            ));
        }
        // Q-2830: after `marks`; the job begins no checkpoint until it has this.
        if let (Some(job), Some(readers)) = (&w.tree, readers) {
            job.readers(readers);
        }
        // A tzdata entry when the host's release is not the version in force, before ingest (`docs/api.md`
        // Opening). A release whose name is not a valid entry is left out.
        let release = tzdata_name(tz.version());
        if w.fault().is_none() && release != tzdata_in_force && !release.is_empty() {
            w.commit_entry(|_| {
                Ok(Decided::Entry(
                    Entry::Tzdata {
                        version: release.clone(),
                    },
                    (),
                ))
            })
            .map_err(|e| OpenError::Io {
                path: w.dir.clone(),
                source: io::Error::other(e.to_string()),
            })?;
        }
        w.drive_repair();
        let _ = turn_reports.set(reports);
        Ok(w)
    }

    /// Waits for a seeded start's damage scan to end.
    #[cfg(test)]
    pub(crate) fn wait_scan(&self) {
        if let Some(s) = lock(&self.scan).as_mut() {
            s.wait();
        }
    }

    /// The tree job's call for the store's reader. It holds no `Writer`: one whose last owner dropped on `kvik-maint`
    /// would leave the log's threads detached and the lock held after the store's drop returned (`docs/api.md`
    /// Handles and life cycle). Gives none once the writer is dropped, as a stop after a drop takes no checkpoint.
    fn readers(
        (slot, closed, dropped): (&ReaderSlot, &Arc<AtomicBool>, &Arc<AtomicBool>),
        dir: &Path,
        env: &Env,
        clocks: &Arc<clock::Clocks>,
        latch: &Arc<Latch>,
        local: super::reader::Local,
    ) -> tree::job::Readers {
        let (slot, closed, dropped) = (slot.clone(), closed.clone(), dropped.clone());
        let (dir, env, clocks, latch) = (
            dir.to_path_buf(),
            env.clone(),
            clocks.clone(),
            latch.clone(),
        );
        Box::new(move |open| {
            if dropped.load(Ordering::SeqCst) {
                return Ok(None);
            }
            #[cfg(test)]
            crate::durable::pause::at(&dir, crate::durable::pause::Point::TreeReaders);
            if open {
                open_reader(&slot, &dir, &env, &clocks, &latch, || {
                    (!closed.load(Ordering::SeqCst)).then(|| local.clone())
                })
                .map(Some)
                .map_err(|e| e.to_string())
            } else {
                Ok(lock(&slot).clone())
            }
        })
    }

    /// `Store::settle`: the chunk job, then the tree (Q-3450, Q-3582).
    pub(crate) fn settle_store(&self) -> Result<(), crate::SettleError> {
        self.settle_job()?;
        self.settle_tree()?;
        // With no tree job the rebuild stays owed, marker and all, for a start that has one (Q-8461).
        if self.tree.is_some()
            && self.rebuild_owed.swap(false, Ordering::SeqCst)
            && let Err(e) = self.finish_rebuild()
        {
            self.rebuild_owed.store(true, Ordering::SeqCst);
            return Err(crate::SettleError::Failed {
                cause: e.to_string(),
            });
        }
        if let Some(r) = lock(&self.reader).as_ref() {
            r.forget_tree_listing();
        }
        Ok(())
    }

    /// Drives the chunk job on this thread until C(g) covers every segment sealed when the call began (design 4.1
    /// C1e); seals nothing early.
    pub(crate) fn settle_job(&self) -> Result<(), crate::SettleError> {
        let closed = || self.closed.load(Ordering::SeqCst);
        let Some(job) = &self.job_task else {
            return Ok(());
        };
        let mut target = {
            let mut j = lock(job);
            j.settle_begin();
            compact::job::Target::new(j.sealed_now().map_err(|e| crate::SettleError::Failed {
                cause: format!("log directory: {e}"),
            })?)
        };
        loop {
            if closed() {
                return Err(crate::SettleError::Closed);
            }
            match lock(job).settle_step(&mut target) {
                compact::job::SettleStep::Reached => return Ok(()),
                compact::job::SettleStep::More => std::thread::yield_now(),
                compact::job::SettleStep::Idle => std::thread::sleep(Duration::from_millis(1)),
                compact::job::SettleStep::Failed(cause) => {
                    return Err(crate::SettleError::Failed { cause });
                }
            }
        }
    }

    /// The tree's part of `Store::settle` (Q-3450).
    pub(crate) fn settle_tree(&self) -> Result<(), crate::SettleError> {
        let closed = || self.closed.load(Ordering::SeqCst);
        if closed() {
            return Err(crate::SettleError::Closed);
        }
        let Some(job) = &self.tree else {
            return Ok(());
        };
        job.settle(&closed).map_err(|e| match e {
            tree::job::Unsettled::Closed => crate::SettleError::Closed,
            tree::job::Unsettled::Failed(cause) => crate::SettleError::Failed { cause },
        })
    }

    /// Clean shutdown: final commit and mark sync, threads joined, the last files written, lock released.
    pub(crate) fn shutdown(&self) -> Result<(), WriteError> {
        self.closed.store(true, Ordering::SeqCst);
        // Before the slot closes: the upload thread takes it (backup-81d 3.1).
        self.backup.stop();
        if let Some(m) = &self.manifest {
            m.close();
        }
        let log = self
            .log
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let Some(log) = log else {
            return Ok(());
        };
        // The deliverer takes what is acknowledged, so that the series directory the shutdown writes covers it (A.18
        // Cadence).
        if let Some(h) = &self.hub {
            h.run(|d, c| {
                d.pump(c);
                d.stopping();
            });
            // Before the log stops: a faulted shutdown releases the store's lock inside it (Q-13298).
            h.cursor_writes_end();
        }
        let shut = log.shutdown_then(|w| self.last_files(w));
        // The loss watch gives up its reader; its reports stay (Q-926). A damage scan still running stops.
        lock(&self.watch).close();
        drop(lock(&self.scan).take());
        #[cfg(test)]
        super::pause::at(&self.dir, super::pause::Point::ShutdownStopped);
        // Again when the shutdown returned a fault, which writes no file: another writer may hold the lock by now, so no
        // later call may write one either (Q-13298). Consumers waiting are woken.
        if let Some(h) = &self.hub {
            h.close();
            h.run(|d, _| d.close());
        }
        // A call offered before the log shut down is published under the decision lock: once it is free, every
        // such call is in the ring before the streams are told to close.
        drop(lock(&self.decider));
        self.fast.close();
        let written = shut.map_err(|f| WriteError::ReadOnly(self.fault_of(&f)))?;
        if let Some(f) = self.hub_fault() {
            return Err(WriteError::ReadOnly(self.fault_of(&f)));
        }
        if let Err(e) = written {
            *lock(&self.own_fault) = Some(registry_fault(&self.dir, &e));
        }
        match lock(&self.own_fault).as_ref() {
            Some(f) => Err(WriteError::ReadOnly(self.fault_of(f))),
            None => Ok(()),
        }
    }
}

/// What a seeded start built before the registry check: the writer's state, the series directory hook and the
/// deliverer, which still has to read the cursor files.
struct Seeded {
    kept: start::Kept,
    hook: Arc<derived::Hook>,
    deliverer: deliver::Deliverer,
    /// The regions the scan below the seed met, when it ran before the open (Q-1115 (a)).
    scanned: Option<Regions>,
}

/// The losses a start found and did not record, as reports (`spec.md` §3 Order of a start, step 3).
fn start_losses(w: &LogWriter, boot_id: Option<[u8; 16]>) -> Vec<LossReport> {
    let report = w.start_report();
    let g = w.stats().durable.generation;
    let mark_state = match report.rule {
        kvik_log::writer::StartRule::Reboot(m) => mark_state_out(m),
        _ => crate::health::MarkState::Readable,
    };
    report
        .losses
        .iter()
        .filter(|l| !l.recorded)
        .map(|l| LossReport {
            identity: Position::new(g, l.identity),
            kind: match l.kind {
                kvik_log::writer::LossKind::DataLost => LossKind::DataLost,
                kvik_log::writer::LossKind::PossibleLoss => LossKind::PossibleLoss,
            },
            cause: cause_out(l.cause),
            first: l.first.map(|s| Position::new(g, s)),
            last: l.last.map(|s| Position::new(g, s)),
            file_id: Some(l.file_id),
            bytes: l.bytes,
            readable_commit_blocks: l.readable_commits,
            mark_state,
            boot_id,
            commit_time_before: None,
            commit_time_after: None,
            cursors_missing: Vec::new(),
            recorded: false,
            acknowledged: false,
            absorbed: Vec::new(),
            state: None,
        })
        .collect()
}

/// The fault of a failed registry file write.
pub(super) fn registry_fault(dir: &Path, e: &io::Error) -> LogFault {
    LogFault {
        op: FaultOp::Write,
        path: dir.join(kvik_log::registry::REGISTRY_DIR),
        kind: e.kind(),
        message: e.to_string(),
    }
}

/// What makes the registry file cover every entry a series directory covers (Q-1001): written up to the
/// directory's `through` from the deliverer's index when an entry was taken above the file's `through`, under the
/// lock every write of the file takes. A failed write is no fault: that directory is not written.
fn cover_registry(
    hub: Arc<deliver::Hub>,
    watch: kvik_log::writer::Watch,
    env: Env,
    dir: &Path,
    store_id: [u8; 16],
    written: derived::RegistryWritten,
) -> impl Fn(kvik_log::writer::Position) -> bool + Send + Sync + 'static {
    let dir = dir.to_path_buf();
    move |through| {
        let mut w = lock(&written);
        if w.is_some_and(|w| w >= through) {
            return true;
        }
        let floor = watch.stats().max_series_id;
        let Some(file) = hub.run_quiet(|d, c| d.routing_registry_file(c, through, floor)) else {
            return false;
        };
        let wall = env.clock.wall().0;
        let ok = kvik_log::registry::write(&*env.fs, &dir, store_id, wall, &file).is_ok();
        if ok {
            *w = Some(through);
        }
        ok
    }
}

/// The ASCII release name of at most 15 bytes a tzdata entry and the store descriptor carry; anything else is
/// left out.
fn tzdata_name(v: &str) -> String {
    if v.is_empty() || v.len() > 15 || !v.is_ascii() {
        String::new()
    } else {
        v.to_string()
    }
}

fn writer_config(config: &StoreConfig) -> WriterConfig {
    let l = &config.log;
    let lim = &config.limits;
    WriterConfig {
        segment_size: l.segment_size,
        seal_interval: l.seal_interval,
        min_sync_interval: l.min_sync_interval,
        sync_interval_floor: l.sync_interval_floor,
        max_batch_bytes: l.max_batch_bytes,
        mark_sync: match l.mark_sync {
            MarkSync::Interval(d) => LogMarkSync::Interval(d),
            MarkSync::EveryCommit => LogMarkSync::EveryCommit,
        },
        commit_on_caller: l.commit_on_caller,
        ingest_queue: lim.ingest_queue,
        ingest_queue_bytes: lim.ingest_queue_bytes,
        disk_low_percent: lim.disk_low.percent(),
        disk_low_bytes: lim.disk_low.bytes,
        disk_critical: lim.disk_critical,
        ..WriterConfig::default()
    }
}

#[cfg(test)]
mod tests;
