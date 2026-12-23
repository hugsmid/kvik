//! A start from the seed files (`spec.md` §3 Order of a start).

use super::*;

/// A seeded start (`spec.md` §3 Order of a start): the writer and the deliverer start from the registry file and the
/// series directory at `seed`, then share one pass over the log above it. `None` when it gives way to the start from
/// the whole log ([`start::GiveWay`]); what it noted in `latch` that start finds again.
pub(super) fn start_seeded(
    config: &StoreConfig,
    writer: &LogWriter,
    env: &Env,
    clocks: &Arc<clock::Clocks>,
    latch: &Arc<Latch>,
    store_id: [u8; 16],
    seed: Seed,
) -> Option<Seeded> {
    let dir = &config.dir;
    let mut scanned = None;
    if scan::scan_order(dir) == scan::ScanOrder::BeforeOpen {
        let never = std::sync::atomic::AtomicBool::new(false);
        let found = scan::scan_below(dir, env, seed.through, latch, &never).ok()??;
        if found.below {
            #[cfg(test)]
            seed::probe(|p| p.gave_way = Some(start::GiveWay::Below));
            return None;
        }
        scanned = Some(found.regions);
    }
    #[cfg(test)]
    seed::probe(|p| {
        p.recoveries_naming = seed
            .recoveries()
            .filter(|(_, r)| !r.consumers.is_empty())
            .count();
    });
    let budget = window_budget(&config.limits);
    let hook = derived::seeded_hook(writer, &seed);
    let mut d = deliver::Deliverer::new(
        dir,
        env,
        store_id,
        config.limits.consumer_queue,
        config.limits.max_consumers,
        budget,
        latch.clone(),
        Some(hook.fold.clone()),
    )
    .ok()?;
    d.set_delivery_memory(config.limits.delivery_memory, config.env.delivery_records());
    d.seed(&seed);
    let mut tail = start::Tail::new(&seed, budget);
    let reader = start::log_reader(dir, env).ok();
    let passed = reader.and_then(|mut r| {
        let ctx = deliver::Deliverer::loading_ctx(dir, env, clocks);
        let pass = (|| {
            if !r.start_after(seed.reader_after()).unwrap_or(false) {
                return Err(start::GiveWay::Seed);
            }
            let recorded = r.lost_ranges().to_vec();
            d.seed_lost(&recorded);
            tail.seed_lost(&recorded);
            hook.fold.recorded(&recorded);
            let mut first = true;
            loop {
                let (u, more) = r
                    .refresh_some(start::PART)
                    .map_err(|_| start::GiveWay::Read)?;
                let mut events = u.events;
                if first {
                    start::pass_recorded(&mut events, &recorded);
                    if !events.is_empty() {
                        let e = events.remove(0);
                        tail.at_seed(&e)?;
                        d.seed_commit(&e);
                        first = false;
                    }
                }
                tail.take(&events, u.state.durable, latch)?;
                d.take_shared(events, u.state.durable, &ctx);
                if !more {
                    return if first {
                        Err(start::GiveWay::Seed)
                    } else {
                        Ok(())
                    };
                }
            }
        })();
        let resumed = pass.is_ok() && d.resume_after_pass();
        #[cfg(test)]
        seed::probe(|p| {
            p.gave_way = pass.err();
            p.resume_failed = pass.is_ok() && !resumed;
        });
        if resumed {
            Some(r)
        } else {
            let _ = r.close();
            None
        }
    });
    let Some(reader) = passed else {
        d.close();
        return None;
    };
    let past = covered_unopenable(env, dir, store_id);
    let kept = match tail.finish(reader, || start::log_reader_past(dir, env, past), latch) {
        Ok(k) => k,
        Err(_) => {
            d.close();
            return None;
        }
    };
    derived::settle(&hook, latch, &kept.recorded);
    Some(Seeded {
        kept,
        hook,
        deliverer: d,
        scanned,
    })
}

/// The highest sealed segment that cannot be opened, when the live compacted files cover every position up to its
/// end: the decider's lookups pass over it and every segment before it, as at a start from the log (Q-11701).
fn covered_unopenable(env: &Env, dir: &Path, store_id: [u8; 16]) -> Option<(u32, u64)> {
    let fs = &*env.fs;
    let log = dir.join(kvik_log::store::LOG_DIR);
    let mut sealed: Vec<kvik_log::name::SegmentName> = fs
        .read_dir(&log)
        .ok()?
        .into_iter()
        .filter_map(|e| kvik_log::name::SegmentName::parse(&e.name).filter(|n| n.sealed))
        .collect();
    sealed.sort_by_key(|n| (n.generation, n.file_id));
    let n = sealed.iter().rev().find(|n| {
        fs.open(&log.join(n.to_string()), kvik_log::fs::OpenMode::Read)
            .is_err()
    })?;
    let mut reader = start::log_reader(dir, env).ok()?;
    let through = reader.start_past(n.generation, n.file_id);
    let _ = reader.close();
    let through = through.ok()??;
    released::covers(fs, dir, store_id, through).then_some((n.generation, n.file_id))
}
