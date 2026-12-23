//! A kill at every file, manifest and sink operation of a repair, from the mark to the sweep of the kept file, then a
//! power loss, a start and a new attach (`docs/spec.md` §8 Self-repair, Q-13022).

use std::sync::atomic::AtomicU32;

use super::lost_back::{facts, give_up, on, open_reader, positions, records, state_of};
use super::*;
use crate::durable::compact::job::GRACE;
use crate::durable::repair_copy::remove_kept;
use crate::health::{Alert, Closed, LossState};
use kvik_backup::DriverFuture;
use kvik_backup::fetch::FetchState;
use kvik_backup::repair::{DeepSource, Fetched, Looked};
use kvik_files::restore::RestoredFile;

/// A bucket whose call `left` kills the process.
#[derive(Debug)]
struct Kills {
    source: Arc<Fake>,
    fs: MemFs,
    left: AtomicU32,
}

impl Kills {
    fn call(&self) {
        if self.left.fetch_sub(1, AtomicOrdering::SeqCst) == 0 {
            self.fs.crash_after(0);
        }
    }
}

impl DeepSource for Kills {
    fn look_up<'a>(
        &'a self,
        file: &'a RestoredFile,
        state: &'a mut FetchState,
        now: Duration,
    ) -> DriverFuture<'a, Looked> {
        self.call();
        self.source.look_up(file, state, now)
    }

    fn fetch<'a>(
        &'a self,
        file: &'a RestoredFile,
        state: &'a mut FetchState,
        now: Duration,
    ) -> DriverFuture<'a, Fetched> {
        self.call();
        self.source.fetch(file, state, now)
    }

    fn bad_download(&self, state: &mut FetchState, now: Duration, reason: String) -> Fetched {
        self.source.bad_download(state, now, reason)
    }
}

#[derive(Clone, Copy, Debug)]
enum Kill {
    Sink(u32),
    File(usize),
}

/// The operator names every repair seen, and the kept files go past the grace hour; whether none is left.
fn seen_and_swept(r: &Rig, w: &Writer) -> bool {
    let ids = w.attention().into_iter().filter_map(|a| match a {
        Alert::Corruption(c) => Some(c.id),
        _ => None,
    });
    let _ = w.acknowledge_corruptions(&ids.collect::<Vec<_>>());
    let Ok(d) = slot(w).wait().map(|d| d.appender().catalogue().clone()) else {
        return false;
    };
    remove_kept(&r.fs, &r.dir, &d, 2 * GRACE).is_ok_and(|(_, left)| !left)
}

/// Kill points in a row that no operation of the repair reached, which end the sweep.
const SPENT: usize = 6;

fn sweep(name: &str, lost: bool) {
    let (r, f, plain) = copy_store_with(name, false);
    let key = (f.generation, f.file_id);
    let damaged = r.fs.read(&n_path(&r, &f)).unwrap();
    let whole = {
        let run = on(&r, r.fs.snapshot());
        run.fs.poke(&n_path(&run, &f), 0, &plain);
        facts(&open_reader(&run)).unwrap()
    };
    if lost {
        let source = Fake::new(Vec::new());
        source.set(Answer::Unreachable);
        let w = open_with(&r, &source);
        w.latch.mark_damaged(key, "a read failed".into());
        give_up(&r, &w, &f);
        w.shutdown().unwrap();
    }
    let clean = r.fs.snapshot();
    let restored = Some(LossState::Closed(Closed::Restored {
        positions: positions(&records(&r), &f),
    }));
    let (mut at, mut quiet) = (0, 0);
    let mut states = std::collections::BTreeSet::new();
    while quiet < SPENT {
        let kill = match at {
            0 | 1 => Kill::Sink(at as u32),
            n => Kill::File(n - 2),
        };
        let run = on(&r, clean.snapshot());
        let source = Fake::new(plain.clone());
        let w = Writer::open(&run.config).unwrap();
        let bucket = Kills {
            source: source.clone(),
            fs: run.fs.clone(),
            left: AtomicU32::new(match kill {
                Kill::Sink(n) => n,
                Kill::File(_) => u32::MAX,
            }),
        };
        w.set_copy_source(Arc::new(bucket), COPY_WAIT);
        if let Kill::File(n) = kill {
            run.fs.crash_after(n);
        }
        if !lost {
            w.latch.mark_damaged(key, "a read failed".into());
        }
        for _ in 0..3 {
            let _ = step(&w);
        }
        seen_and_swept(&run, &w);
        quiet = if run.fs.crashed() { 0 } else { quiet + 1 };
        drop(w);
        if at % 2 == 0 {
            run.fs.power_loss();
        } else {
            run.fs.power_loss_partial(at as u64);
        }
        let n = run.fs.read(&n_path(&run, &f)).unwrap();
        assert!(n == damaged || n == plain, "{kill:?}: N is neither");

        let w = Writer::open(&run.config).unwrap_or_else(|e| panic!("{kill:?}: {e}"));
        let finding = quarantine_epoch(&w, &f).is_some();
        states.insert((n == plain, finding));
        if !lost {
            // Never lost beside its copy; where the mark went with the process, the call finds the damage again.
            let got = w.record_file_lost(call(&f));
            let clean = LostRefusal::ReadsClean { cleared: false };
            match got {
                Err(RecordLostError::Refused(e)) => {
                    assert!(
                        e == LostRefusal::Backup || (e == clean && n == plain),
                        "{kill:?}: {e:?}"
                    );
                }
                e => panic!("{kill:?}: {e:?}"),
            }
        }
        w.set_copy_source(source, COPY_WAIT);
        let _ = swap(&w);
        w.drive_repair();
        // The copy is in place, and the history is the store's before the damage.
        assert_eq!(
            run.fs.read(&n_path(&run, &f)),
            Some(plain.clone()),
            "{kill:?}"
        );
        assert_eq!(run.fs.read(&tmp(&run, &f)), None, "{kill:?}");
        assert_eq!(quarantine_epoch(&w, &f), None, "{kill:?}");
        assert_eq!(w.latch.damage(key), None, "{kill:?}");
        assert_eq!(facts(&open_reader(&run)).unwrap(), whole, "{kill:?}");
        if lost {
            assert_eq!(state_of(&w.losses(), &f), restored, "{kill:?}");
        } else {
            assert_eq!(records(&run).losses().count(), 0, "{kill:?}");
        }
        assert!(seen_and_swept(&run, &w), "{kill:?}");
        w.shutdown().unwrap();
        at += 1;
    }
    // Damaged without and with its finding, and repaired.
    let want: &[(bool, bool)] = if lost {
        &[(false, true), (true, false)]
    } else {
        &[(false, false), (false, true), (true, false)]
    };
    assert!(want.iter().all(|s| states.contains(s)), "{states:?}");
}

#[test]
fn a_kill_anywhere_in_the_repair_of_a_live_file_is_finished_after_the_next_attach() {
    sweep("sweep-live", false);
}

#[test]
fn a_kill_anywhere_in_the_repair_of_a_lost_file_is_finished_after_the_next_attach() {
    sweep("sweep-lost", true);
}
