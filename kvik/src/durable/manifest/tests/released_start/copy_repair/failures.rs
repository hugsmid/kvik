//! Local failures of a repair and the times between its tries (Q-11302): what may cost a download, and how often.

use std::future::Future;

use kvik_backup::DriverFuture;
use kvik_backup::fake::{MemSink, TestEnvelope};
use kvik_backup::fetch::{FetchState, Judge};
use kvik_backup::repair::{DeepSource, Fetched, Looked, SinkSource};
use kvik_files::restore::RestoredFile;
use kvik_log::fs::FaultOp;

use super::*;
use crate::durable::compact::run::DATA_DIR;

const SEC: Duration = Duration::from_secs(1);
const MIN: Duration = Duration::from_secs(60);
const OTHER: std::io::ErrorKind = std::io::ErrorKind::Other;

fn count(n: &std::sync::atomic::AtomicU32) -> u32 {
    n.load(AtomicOrdering::SeqCst)
}

fn name_of(p: &Path) -> String {
    p.file_name().unwrap().to_str().unwrap().to_owned()
}

/// The minutes of `r`'s clock, over `n` of them, in which `count` rose; a step is taken each minute.
fn minutes(r: &Rig, w: &Writer, n: u32, of: &std::sync::atomic::AtomicU32) -> Vec<u32> {
    let mut out = Vec::new();
    for m in 0..n {
        let before = count(of);
        step(w);
        match count(of) - before {
            0 => {}
            1 => out.push(m),
            more => panic!("{more} in one step"),
        }
        r.clock.advance(MIN);
    }
    out
}

#[test]
fn a_full_disk_makes_no_second_download() {
    let (r, f, plain) = copy_store("copy-full");
    let source = Fake::new(plain.clone());
    let w = open_with(&r, &source);
    let need = plain.len() as u64 + 40 + r.config.limits.disk_critical;
    // Not one byte short: the derived files written beside the steps move the free space.
    r.fs.set_free_space(r.config.limits.disk_critical);
    assert_eq!(minutes(&r, &w, 21, &source.lookups), [0, 5, 10, 15, 20]);
    assert_eq!(count(&source.fetches), 0);
    let text = damage_text(&w, &f).unwrap();
    assert!(text.contains("no room"), "{text}");
    r.fs.set_free_space(need + (1 << 20));
    r.clock.advance(5 * MIN);
    assert!(matches!(swap(&w), CopyStep::Swapped { .. }));
    assert_eq!(count(&source.fetches), 1);
    assert_eq!(r.fs.read(&n_path(&r, &f)), Some(plain));
    w.shutdown().unwrap();
}

#[test]
fn a_copy_has_room_while_its_whole_size_stays_above_the_critical_mark() {
    let (r, _, plain) = copy_store("copy-room");
    let w = Writer::open(&r.config).unwrap();
    // Nothing else moves the free space from here on.
    w.shutdown().unwrap();
    let size = plain.len() as u64 + 40;
    let need = size + r.config.limits.disk_critical;
    for (free, room) in [(need - 1, false), (need, true)] {
        r.fs.set_free_space(free);
        assert_eq!(w.repairer().room(size), room, "{free} of {need}");
    }
}

/// The bucket is asked before the disk: a full disk hides no copy that is gone.
#[test]
fn a_copy_lost_in_the_bucket_is_judged_on_a_full_disk_too() {
    let (r, f, plain) = copy_store("copy-full-lost");
    let source = Fake::new(plain);
    source.set(Answer::Lost);
    let w = open_with(&r, &source);
    r.fs.set_free_space(r.config.limits.disk_critical);
    assert_eq!(step(&w), CopyStep::NoCopy { file: f.file_ref() });
    w.shutdown().unwrap();
}

#[test]
fn free_space_that_is_unknown_counts_as_room() {
    let (r, f, plain) = copy_store("copy-space-unknown");
    let source = Fake::new(plain);
    let w = open_with(&r, &source);
    r.fs.set_free_space_unknown(true);
    assert_eq!(step(&w), CopyStep::Fetched { file: f.file_ref() });
    w.shutdown().unwrap();
}

/// The link or the rename: each keeps the copy.
#[test]
fn a_failed_rename_backs_off_without_a_download() {
    for link in [true, false] {
        let (r, f, plain) = copy_store(&format!("copy-swap-again-{link}"));
        let source = Fake::new(plain.clone());
        let w = open_with(&r, &source);
        let e = quarantine_epoch(&w, &f).unwrap();
        let (op, to) = if link {
            (FaultOp::Link, kept(&r, &f, e))
        } else {
            (FaultOp::Rename, n_path(&r, &f))
        };
        for _ in 0..11 {
            r.fs.fail_nth(op, &name_of(&to), 0, OTHER);
        }
        assert_eq!(step(&w), CopyStep::Fetched { file: f.file_ref() });
        for wait in [1, 2, 4, 8, 16, 32, 64, 128, 256, 300, 300] {
            assert!(matches!(step(&w), CopyStep::Waiting { .. }), "{wait}");
            assert_eq!(r.fs.read(&tmp(&r, &f)), Some(plain.clone()), "kept");
            r.clock.advance(wait * SEC - Duration::from_nanos(1));
            assert_eq!(step(&w), CopyStep::Idle, "before {wait}s");
            r.clock.advance(Duration::from_nanos(1));
        }
        assert!(matches!(step(&w), CopyStep::Swapped { .. }));
        assert_eq!((count(&source.fetches), count(&source.lookups)), (1, 1));
        assert_eq!(r.fs.read(&n_path(&r, &f)), Some(plain));
        w.shutdown().unwrap();
    }
}

#[test]
fn a_failed_write_downloads_at_most_hourly() {
    for op in [FaultOp::Create, FaultOp::Write, FaultOp::Sync] {
        let (r, f, plain) = copy_store(&format!("copy-write-again-{op:?}"));
        let source = Fake::new(plain.clone());
        let w = open_with(&r, &source);
        for _ in 0..9 {
            r.fs.fail_nth(op, ".copy.tmp", 0, OTHER);
        }
        let hour = 60;
        let gets = minutes(&r, &w, 3 * hour + 4, &source.fetches);
        assert_eq!(gets, [0, 1, 3, 7, 15, 31, 63, 123, 183], "{op:?}");
        assert_eq!(r.fs.read(&tmp(&r, &f)), None, "{op:?}");
        let asked = minutes(&r, &w, 55, &source.lookups);
        assert!(
            asked.windows(2).all(|w| w[1] - w[0] <= 5) && asked.len() >= 10,
            "{asked:?}"
        );
        r.clock.advance(6 * MIN);
        assert!(matches!(swap(&w), CopyStep::Swapped { .. }), "{op:?}");
        assert_eq!(r.fs.read(&n_path(&r, &f)), Some(plain));
        w.shutdown().unwrap();
    }
}

/// `spec.md` §3 Write or sync failure: a sync after a failed one proves nothing. The first is the kept file's, the
/// second the copy's name.
#[test]
fn a_failed_directory_sync_is_not_repeated_and_the_next_start_finishes_the_repair() {
    for second in [false, true] {
        let (r, f, plain) = copy_store(&format!("copy-dir-sync-{second}"));
        let damaged = r.fs.read(&n_path(&r, &f));
        let source = Fake::new(plain.clone());
        let w = open_with(&r, &source);
        let e = quarantine_epoch(&w, &f).unwrap();
        assert_eq!(step(&w), CopyStep::Fetched { file: f.file_ref() });
        let data = r.dir.join(DATA_DIR);
        let data = data.to_str().unwrap();
        r.fs.fail_nth(FaultOp::SyncDir, data, usize::from(second), OTHER);
        assert!(matches!(step(&w), CopyStep::Refused { .. }));
        let text = damage_text(&w, &f).unwrap();
        assert_eq!(text.contains("a restart finishes"), second, "{text}");
        assert_eq!(r.fs.read(&tmp(&r, &f)), None);
        let now = r.fs.read(&n_path(&r, &f));
        assert_eq!(now, if second { Some(plain.clone()) } else { damaged });
        r.fs.clear_ops();
        for _ in 0..48 {
            r.clock.advance(30 * MIN);
            assert_eq!(step(&w), CopyStep::Idle);
        }
        assert_eq!(count(&source.fetches), 1);
        assert_eq!(cleared_by(&w, &f, e), None, "the finding stays");
        w.shutdown().unwrap();
        drop(w);
        let w = open_with(&r, &source);
        if !second {
            assert!(matches!(swap(&w), CopyStep::Swapped { .. }));
        }
        assert_eq!(cleared_by(&w, &f, e), Some(5));
        assert_eq!(r.fs.read(&n_path(&r, &f)), Some(plain));
        w.shutdown().unwrap();
    }
}

/// Each piece of the copy is synced by itself, so that a commit's sync waits behind one piece at most.
#[test]
fn a_copy_is_synced_piece_by_piece() {
    let (r, f, _) = copy_store("copy-pieces");
    // Three pieces of 1 MiB; it fails its read-back, after which nothing is swapped.
    let source = Fake::new(vec![7; (2 << 20) + 1]);
    let w = open_with(&r, &source);
    r.fs.clear_ops();
    assert!(matches!(step(&w), CopyStep::Waiting { .. }));
    let name = name_of(&tmp(&r, &f));
    let ops: Vec<String> =
        r.fs.ops()
            .iter()
            .map(|o| format!("{o:?}"))
            .filter(|o| o.contains(&name) && (o.contains("Write") || o.contains("Sync")))
            .map(|o| if o.contains("Write") { "write" } else { "sync" }.into())
            .collect();
    let want = ["write", "sync", "write", "sync", "write", "sync", "sync"];
    assert_eq!(ops, want);
    w.shutdown().unwrap();
}

/// A request that spoils one download and is then never answered.
struct Stalled(SinkSource<MemSink, TestEnvelope>);

impl std::fmt::Debug for Stalled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Stalled")
    }
}

impl DeepSource for Stalled {
    fn look_up<'a>(
        &'a self,
        _file: &'a RestoredFile,
        _state: &'a mut FetchState,
        _now: Duration,
    ) -> DriverFuture<'a, Looked> {
        Box::pin(async { Looked::Present })
    }

    fn fetch<'a>(
        &'a self,
        _file: &'a RestoredFile,
        state: &'a mut FetchState,
        now: Duration,
    ) -> DriverFuture<'a, Fetched> {
        self.bad_download(state, now, "spoilt".into());
        Box::pin(std::future::pending())
    }

    fn bad_download(&self, state: &mut FetchState, now: Duration, reason: String) -> Fetched {
        self.0.bad_download(state, now, reason)
    }
}

/// A shutdown or a detach drops the request; what it learnt of the copy counts on.
#[test]
fn a_request_dropped_unanswered_keeps_the_files_tries() {
    let (r, f, _) = copy_store("copy-dropped-request");
    let w = Writer::open(&r.config).unwrap();
    let judge = Judge {
        lost_tries: 9,
        lost_over: MIN,
        retry_first: SEC,
        retry_max: MIN,
    };
    let env = TestEnvelope::new([1; 32]);
    let source = SinkSource::new(MemSink::new(), env, w.store_id, judge);
    w.set_copy_source(Arc::new(Stalled(source)), COPY_WAIT);
    for n in 1..=2 {
        {
            let mut request = std::pin::pin!(w.repair_step());
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(request.as_mut().poll(&mut cx).is_pending());
        }
        let tries = w.copy_shared().tries_for_test(f.file_ref());
        let want = format!("bad_downloads: {n}");
        assert!(tries.contains(&want), "{tries}");
        r.clock.advance(MIN);
    }
    w.shutdown().unwrap();
}
