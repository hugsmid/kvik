//! Store runs: the release held under a backup (Q-9562), the port differential (I-2, with compacted files and kills)
//! and the kill sweep (I-3).

use super::*;

fn release_config(c: StoreConfig) -> StoreConfig {
    let mut c = compaction_on(c);
    c.log.release_after = Some(Duration::from_secs(60));
    c
}

/// Q-9562, 3.3: the release is held by the backup row `why` and nothing is released.
fn held_by(r: &Rig, s: &Store, why: &str) {
    until("the release was never held by the backup", || {
        r.clock.advance(Duration::from_secs(600));
        s.tick().unwrap();
        crate::settle_retry::settle_retrying(|| s.settle());
        let m = s.stats().maintenance;
        assert_eq!(m.released_segments, 0);
        m.awaiting_release
            .as_deref()
            .is_some_and(|a| a.starts_with(why))
    });
}

fn held_by_backup(r: &Rig, s: &Store) {
    held_by(r, s, "BackupDetached");
}

/// Steps the store until a segment is released, or panics.
fn released_some(r: &Rig, s: &Store) {
    until("nothing was released under the backup", || {
        r.clock.advance(Duration::from_secs(600));
        s.tick().unwrap();
        crate::settle_retry::settle_retrying(|| s.settle());
        s.stats().maintenance.released_segments > 0
    });
}

fn open_release(r: &Rig) -> Store {
    crate::durable::LOG_ON_ENV_CLOCK.set(true);
    let s = open_with(r, release_config);
    crate::durable::LOG_ON_ENV_CLOCK.set(false);
    s
}

/// 3.3: every segment released under an attached backup had its deep copy at or below the marked epoch.
#[test]
fn an_attached_store_releases_only_segments_copied_at_or_below_the_marked_epoch() {
    let r = Rig::new();
    let s = open(&r);
    ingest(&r, &s, 8, 4);
    shut(s);
    let s = open_release(&r);
    assert!(!catalogue(&s).has_backup());
    attach(&s, Arc::new(MemSink::new())).unwrap();
    released_some(&r, &s);
    let marked = w(&s).backup.gauge.read(Duration::ZERO).marked_through;
    let c = catalogue(&s);
    assert!(!c.released().is_empty());
    for f in c.released().keys() {
        let e = c.file(*f).unwrap();
        assert!(e.deep_verified_at.is_some_and(|d| d <= marked), "{e:?}");
    }
    shut(s);
    let v = residences(&r);
    assert!(
        !v.is_empty() && v.iter().all(|&x| x == RELEASED_DEEP),
        "{v:?}"
    );
}

/// Field 2 of every residence record in `SRC`'s manifest.
fn residences(r: &Rig) -> Vec<u8> {
    use kvik_log::block::FLAG_SKIPPABLE;
    let path = Path::new(SRC).join(kvik_log::store::MANIFEST);
    let bytes = kvik_log::fs::read_whole(
        &*r.fs.open(&path, OpenMode::Read).unwrap(),
        kvik_log::fs::NO_LIMIT,
    )
    .unwrap();
    let id = kvik_log::store::read_descriptor(&r.fs, Path::new(SRC))
        .unwrap()
        .store_id;
    let read = kvik_log::manifest::read_manifest(&bytes, &id).unwrap();
    read.records
        .iter()
        .filter(|x| x.record_type == kvik_files::record::record_type::RESIDENCE)
        .map(|x| {
            let b = &bytes[x.offset as usize..x.end as usize];
            let len = u32::from_le_bytes(b[4..8].try_into().unwrap()) as usize;
            let rec = kvik_files::record::Record::decode(
                b[0],
                b[1] & FLAG_SKIPPABLE != 0,
                &b[16..16 + len],
            )
            .unwrap();
            Residence::from_body(&rec.body).unwrap().unwrap().residence
        })
        .collect()
}

/// Q-9562: `attached` is read at the release step, under the slot, not when the job is built.
#[test]
fn an_attach_after_the_job_started_holds_the_release_with_no_copy_recorded() {
    let r = Rig::new();
    let s = open(&r);
    ingest(&r, &s, 8, 4);
    shut(s);
    crate::durable::LOG_ON_ENV_CLOCK.set(true);
    let s = open_with(&r, |c| release_config(c).backup(never_stalled()));
    crate::durable::LOG_ON_ENV_CLOCK.set(false);
    let sink = Arc::new(HoldSink {
        spare: Some("/probe"),
        ..HoldSink::default()
    });
    sink.hold(true);
    attach(&s, sink.clone()).unwrap();
    held_by(&r, &s, "NotCopied");
    assert!(!catalogue(&s).has_backup());
    sink.hold(false);
    shut(s);
}

#[test]
fn nothing_is_released_with_a_deep_copy_and_no_attach() {
    let r = Rig::new();
    let s = open(&r);
    ingest(&r, &s, 8, 4);
    attach(&s, Arc::new(MemSink::new())).unwrap();
    wait_idle(&s);
    shut(s);
    let s = open_release(&r);
    assert!(catalogue(&s).has_backup());
    held_by_backup(&r, &s);
    shut(s);
}

/// Copies every file under `from` to `to`.
fn copy_dir(fs: &kvik_log::fs::MemFs, from: &str, to: &str) {
    for p in fs.paths() {
        let Ok(rel) = p.strip_prefix(from) else {
            continue;
        };
        let Ok(f) = fs.open(&p, OpenMode::Read) else {
            continue;
        };
        let bytes = kvik_log::fs::read_whole(&*f, kvik_log::fs::NO_LIMIT).unwrap();
        let dst = Path::new(to).join(rel);
        fs.create_dir_all(dst.parent().unwrap()).unwrap();
        let g = fs.open(&dst, OpenMode::CreateNew).unwrap();
        g.write_at(&bytes, 0).unwrap();
        g.sync_all().unwrap();
    }
}

/// I-2: the objects put through `attach_backup` are those `Uploader` over `DirectPort` puts on a copy.
fn differential(n: i64, per: i64) {
    let r = Rig::new();
    let s = open(&r);
    ingest(&r, &s, n, per);
    copy_dir(&r.fs, SRC, "copy");
    let a = Arc::new(MemSink::new());
    attach(&s, a.clone()).unwrap();
    wait_idle(&s);
    shut(s);
    let b = Arc::new(MemSink::new());
    r.upload("copy", &b);
    // The probe's objects are named by fresh nonces (format A.17), which the two runs draw apart.
    let files = |s: &MemSink| {
        let mut o = s.objects();
        o.retain(|k, _| !k.contains("/probe"));
        o
    };
    assert_eq!(files(&a), files(&b));
}

/// Compaction run to rest before the attach (F11): the manifest takes no record over three rounds of ticks.
fn compacted_to_rest(r: &Rig, s: &Store) {
    ingest(r, s, 6, 2);
    until_published(r, s, 0);
    let (mut last, mut quiet) = (catalogue(s).last_epoch(), 0);
    while quiet < 3 {
        r.clock.advance(Duration::from_secs(30));
        s.tick().unwrap();
        crate::settle_retry::settle_retrying(|| s.settle());
        std::thread::sleep(Duration::from_millis(5));
        let now = catalogue(s).last_epoch();
        (last, quiet) = if now == last {
            (now, quiet + 1)
        } else {
            (now, 0)
        };
    }
    assert!(
        catalogue(s)
            .live()
            .any(|e| e.description.kind == kind::COMPACTED)
    );
}

/// I-2 as F11 states it: a store at rest with compacted files; with `kill`, the attach's run is killed at that sink
/// operation, then the store restarts and attaches again.
fn differential_compacted(kill: Option<u64>) -> u64 {
    let r = Rig::new();
    let s = open_with(&r, compaction_on);
    compacted_to_rest(&r, &s);
    copy_dir(&r.fs, SRC, "copy");
    let a = Arc::new(MemSink::new());
    let s = match kill {
        None => s,
        Some(k) => {
            a.kill_at(Some(k));
            if attach(&s, a.clone()).is_ok() {
                until("neither killed nor idle", || a.ops() > k || all_copied(&s));
            }
            shut(s);
            a.kill_at(None);
            let s = open_with(&r, compaction_on);
            *lock(&w(&s).backup.tuning) = fast();
            s
        }
    };
    attach(&s, a.clone()).unwrap();
    wait_idle(&s);
    shut(s);
    let b = Arc::new(MemSink::new());
    r.upload("copy", &b);
    let files = |s: &MemSink| {
        let mut o = s.objects();
        o.retain(|k, _| !k.contains("/probe"));
        o
    };
    assert!(files(&b).keys().any(|k| k.contains("/files/02/")));
    assert_eq!(files(&a), files(&b), "kill at {kill:?}");
    a.ops()
}

#[test]
fn with_compaction_run_to_rest_the_store_port_puts_what_the_direct_port_puts() {
    differential_compacted(None);
}

#[test]
fn with_compacted_files_a_kill_at_any_sink_operation_ends_with_the_direct_ports_objects() {
    let total = differential_compacted(None);
    assert!(total > 10, "{total}");
    for k in 0..total {
        differential_compacted(Some(k));
    }
}

#[test]
fn the_store_port_puts_what_the_direct_port_puts() {
    differential(5, 2);
}

proptest::proptest! {
    #[test]
    fn the_store_port_puts_what_the_direct_port_puts_for_any_history(n in 1i64..10, per in 1i64..5) {
        differential(n, per);
    }
}

/// I-3: a kill at any sink operation, then a restart and attach, reach idle with every segment copied; the bucket
/// refuses a key put with other content, which would stop uploads short of idle.
#[test]
fn a_kill_at_any_sink_operation_then_restart_and_attach_reach_idle() {
    let total = {
        let r = Rig::new();
        let s = open(&r);
        ingest(&r, &s, 4, 2);
        let sink = Arc::new(MemSink::new());
        attach(&s, sink.clone()).unwrap();
        wait_idle(&s);
        shut(s);
        sink.ops()
    };
    assert!(total > 10, "{total}");
    for k in 0..total {
        let r = Rig::new();
        let s = open(&r);
        ingest(&r, &s, 4, 2);
        let sink = Arc::new(MemSink::new());
        sink.kill_at(Some(k));
        // The operations to idle vary with timing, so a late `k` may never be reached: then the run ended unkilled.
        if attach(&s, sink.clone()).is_ok() {
            until("neither killed nor idle", || {
                sink.ops() > k || all_copied(&s)
            });
        }
        shut(s);
        sink.kill_at(None);
        let s = open(&r);
        *lock(&w(&s).backup.tuning) = fast();
        attach(&s, sink.clone()).unwrap_or_else(|e| panic!("kill at {k}: {e}"));
        wait_idle(&s);
        shut(s);
    }
}

/// I-3's file half: the store stops at any file operation from the attach on, then a restart and attach reach idle
/// with every segment copied, the bucket refusing any key put with other content.
#[test]
fn a_stop_at_any_file_operation_then_restart_and_attach_reach_idle() {
    let r = Rig::new();
    let s = open(&r);
    ingest(&r, &s, 4, 2);
    shut(s);
    let clean = r.fs.snapshot();
    let (mut quiet, mut stopped) = (0, 0);
    for n in 0..400 {
        if quiet == 3 {
            assert!(stopped > 0);
            return;
        }
        let run = Rig {
            fs: clean.snapshot(),
            clock: r.clock.clone(),
            envs: r.envs.clone(),
        };
        let s = open(&run);
        let sink = Arc::new(MemSink::new());
        run.fs.crash_after(n);
        if attach(&s, sink.clone()).is_ok() {
            until("neither stopped nor idle", || {
                run.fs.crashed() || all_copied(&s)
            });
        }
        if run.fs.crashed() {
            (quiet, stopped) = (0, stopped + 1);
        } else {
            quiet += 1;
        }
        drop(s);
        run.fs.restart();
        // The test entropy restarts per open, so the probe meets its own earlier value (Q-11430).
        let s = open(&run);
        attach(&s, sink).unwrap_or_else(|e| panic!("stop after {n}: {e}"));
        wait_idle(&s);
        shut(s);
    }
    panic!("every run stopped");
}

/// The release reason after `rounds` ten-minute ticks, asserting nothing was released.
fn reason_after(r: &Rig, s: &Store, rounds: u32) -> Option<String> {
    for _ in 0..rounds {
        r.clock.advance(Duration::from_secs(600));
        let _ = s.tick();
        let _ = s.settle();
        std::thread::sleep(Duration::from_millis(20));
    }
    let m = s.stats().maintenance;
    assert_eq!(m.released_segments, 0);
    m.awaiting_release
}

/// 3.3 row 2, 3.4: a claim landing after the attach supersedes the store; the backup reads stalled and nothing is
/// released. The retired store runs no release check, so the reason left by a check before the claim stays as it was.
#[test]
fn a_claim_landing_under_an_attached_backup_stalls_it_and_releases_nothing() {
    let r = Rig::new();
    let s = open(&r);
    ingest(&r, &s, 8, 4);
    shut(s);
    let s = open_release(&r);
    let sink = Arc::new(MemSink::new());
    attach(&s, sink.clone()).unwrap();
    wait_idle(&s);
    sink.set(
        &Keys::new(w(&s).store_id).claim(1),
        &superseded::sealed_claim(&s, 1),
    );
    // 3.4: the claims read runs with the next upload, so writes succeed until a sealed file sends one.
    until("writes went on after the claim", || {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ingest(&r, &s, 4, 2))).is_err()
    });
    assert!(w(&s).backup.superseded().is_some());
    let settled = reason_after(&r, &s, 2);
    assert_eq!(reason_after(&r, &s, 20), settled);
    assert!(w(&s).backup.gauge.read(Duration::ZERO).stalled);
    assert!(block_on(s.shutdown()).is_err());
}

/// 3.3 row 2, D-1: a directory put back behind its bucket diverges; the release stops at `UploadStalled`.
#[test]
fn a_put_back_directory_under_an_attached_backup_holds_the_release_as_stalled() {
    let r = Rig::new();
    let s = open(&r);
    ingest(&r, &s, 8, 4);
    shut(s);
    copy_dir(&r.fs, SRC, "old");
    let s = open(&r);
    ingest(&r, &s, 8, 4);
    let sink = Arc::new(MemSink::new());
    attach(&s, sink.clone()).unwrap();
    wait_idle(&s);
    shut(s);
    for p in r.fs.paths() {
        if p.starts_with(SRC) {
            r.fs.remove_file(&p).unwrap();
        }
    }
    copy_dir(&r.fs, "old", SRC);
    let s = open_release(&r);
    attach(&s, sink.clone()).unwrap();
    // Each tick makes the chunk job due again and the release steps only while it waits, so wait on the reason.
    held_by(&r, &s, "UploadStalled");
    assert_eq!(reason_after(&r, &s, 2).as_deref(), Some("UploadStalled"));
    shut(s);
}
