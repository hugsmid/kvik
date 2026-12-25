//! What `record_file_lost` answers for a live file with a backup, the clock of `repair.copy_wait` and what health says
//! of it (Q-11303, Q-13022 to Q-13025).

use std::panic::{AssertUnwindSafe, catch_unwind};

use super::*;
use crate::lost::RecordLost;
use kvik_backup::DriverFuture;
use kvik_backup::fetch::FetchState;
use kvik_backup::repair::{DeepSource, Fetched, Looked};
use kvik_files::restore::RestoredFile;
use kvik_log::fs::FaultOp;

const SEC: Duration = Duration::from_secs(1);
const MIN: Duration = Duration::from_secs(60);

type Answered = Result<(), LostRefusal>;

fn record(w: &Writer, call: RecordLost) -> Answered {
    match w.record_file_lost(call) {
        Ok(l) => {
            assert!(l.report.recorded);
            Ok(())
        }
        Err(RecordLostError::Refused(r)) => Err(r),
        Err(e) => panic!("{e}"),
    }
}

fn unreadable_taken(f: &FileDescription) -> RecordLost {
    RecordLost {
        accept_unreadable: true,
        ..call(f)
    }
}

/// The loss is refused, by the call and by the check, until `left` has passed, and then recorded.
fn ends_after(r: &Rig, w: &Writer, f: &FileDescription, left: Duration) {
    r.clock.advance(left - SEC);
    assert_eq!(record(w, call(f)), Err(LostRefusal::Backup));
    assert_eq!(w.lost_check(call(f).file, false), Err(LostRefusal::Backup));
    let text = damage_text(w, f).unwrap();
    assert!(text.contains("refused for 1s more"), "{text}");
    r.clock.advance(SEC);
    let text = damage_text(w, f).unwrap();
    assert!(text.contains("the copy wait has passed"), "{text}");
    assert!(w.lost_check(call(f).file, false).is_ok());
    assert_eq!(record(w, call(f)), Ok(()));
}

/// A [`copy_store`] whose damage no record names yet, open with its bucket attached.
fn unmarked(name: &str) -> (Rig, FileDescription, Vec<u8>, Arc<Fake>, Arc<Writer>) {
    let (r, f, plain) = copy_store_with(name, false);
    let source = Fake::new(plain.clone());
    let w = open_with(&r, &source);
    (r, f, plain, source, w)
}

fn mark(w: &Writer, f: &FileDescription) {
    w.latch
        .mark_damaged((f.generation, f.file_id), "a read failed".into());
}

/// Q-11303: the attach is hours old, and the first call finds the damage.
#[test]
fn record_file_lost_on_an_unmarked_file_reads_it_and_then_refuses() {
    let (r, f, plain, _, w) = unmarked("wait-unmarked");
    r.clock.advance(5 * COPY_WAIT);
    assert_eq!(record(&w, call(&f)), Err(LostRefusal::Backup));
    assert!(w.losses().is_empty());
    assert!(w.latch.damage((f.generation, f.file_id)).is_some());
    assert!(quarantine_epoch(&w, &f).is_some());
    assert!(matches!(swap(&w), CopyStep::Swapped { .. }));
    assert_eq!(r.fs.read(&n_path(&r, &f)), Some(plain));
    assert_eq!(
        record(&w, call(&f)),
        Err(LostRefusal::ReadsClean { cleared: false }),
        "a file not known as damaged is read first"
    );
    w.shutdown().unwrap();
}

/// Q-11303: the check reads nothing, so it answers as the call would if the file proved damaged.
#[test]
fn the_check_refuses_an_unmarked_file_whose_copy_may_come_and_marks_nothing() {
    let (r, f, _, _, w) = unmarked("wait-check-unmarked");
    r.clock.advance(5 * COPY_WAIT);
    assert_eq!(w.lost_check(call(&f).file, false), Err(LostRefusal::Backup));
    assert!(w.latch.damage((f.generation, f.file_id)).is_none());
    assert_eq!(quarantine_epoch(&w, &f), None);
    w.shutdown().unwrap();
}

/// A file repaired while health was asked is told no wait.
#[test]
fn the_state_of_a_repair_names_no_wait_for_an_unmarked_file() {
    let (_r, f, _, _, w) = unmarked("wait-status-unmarked");
    let status = || w.copy_shared().status(f.file_ref(), w.mono());
    assert_eq!(status(), None);
    mark(&w, &f);
    let text = status().unwrap();
    assert!(text.contains("refused for 3600s more"), "{text}");
    w.shutdown().unwrap();
}

#[test]
fn accept_unreadable_on_an_unmarked_file_refuses_and_brings_the_copy() {
    let (r, f, plain, _, w) = unmarked("wait-unreadable");
    r.clock.advance(5 * COPY_WAIT);
    let name = n_path(&r, &f);
    r.fs.fail_reads(name.file_name().unwrap().to_str());
    let got = record(&w, call(&f));
    assert!(matches!(got, Err(LostRefusal::Unreadable { .. })));
    assert!(w.latch.damage((f.generation, f.file_id)).is_none());
    assert_eq!(quarantine_epoch(&w, &f), None);
    assert_eq!(record(&w, unreadable_taken(&f)), Err(LostRefusal::Backup));
    assert!(quarantine_epoch(&w, &f).is_some());
    assert!(w.losses().is_empty());
    r.fs.fail_reads(None);
    assert!(matches!(swap(&w), CopyStep::Swapped { .. }));
    assert_eq!(r.fs.read(&name), Some(plain));
    w.shutdown().unwrap();
}

/// Once accepted, the unreadable file is recorded lost as without a backup.
#[test]
fn accept_unreadable_records_the_loss_after_the_wait() {
    let (r, f, _, _, w) = unmarked("wait-unreadable-after");
    mark(&w, &f);
    r.fs.fail_reads(n_path(&r, &f).file_name().unwrap().to_str());
    r.clock.advance(COPY_WAIT);
    let got = record(&w, call(&f));
    assert!(matches!(got, Err(LostRefusal::Unreadable { .. })));
    assert_eq!(record(&w, unreadable_taken(&f)), Ok(()));
    r.fs.fail_reads(None);
    w.shutdown().unwrap();
}

#[test]
fn the_wait_runs_without_a_try() {
    let (r, f, _, _, w) = unmarked("wait-no-try");
    r.clock.advance(7 * MIN);
    mark(&w, &f);
    ends_after(&r, &w, &f, COPY_WAIT);
    w.shutdown().unwrap();
}

/// A finding of an earlier run does not put the wait off: it runs from the attach.
#[test]
fn the_wait_of_a_file_quarantined_before_the_start_runs_from_the_attach() {
    let (r, f, plain) = copy_store("wait-quarantined");
    let w = Writer::open(&r.config).unwrap();
    r.clock.advance(2 * COPY_WAIT);
    w.set_copy_source(Fake::new(plain), COPY_WAIT);
    r.clock.advance(COPY_WAIT - SEC);
    assert_eq!(record(&w, call(&f)), Err(LostRefusal::Backup));
    r.clock.advance(SEC);
    assert_eq!(record(&w, call(&f)), Ok(()));
    w.shutdown().unwrap();
}

#[test]
fn health_gives_the_time_left_before_any_try() {
    let (r, f, _) = copy_store_with("wait-health", false);
    let w = Writer::open(&r.config).unwrap();
    mark(&w, &f);
    let text = || damage_text(&w, &f).unwrap();
    assert!(text().contains("attach the backup first"), "{}", text());
    w.copy_shared().attach_tried(w.mono());
    assert!(text().contains("no attach of the backup has passed"));
    assert!(text().contains("refused for 3600s more"), "{}", text());
    r.clock.advance(10 * MIN);
    w.set_copy_source(Fake::new(Vec::new()), COPY_WAIT);
    assert!(text().contains("waits for an answer from the bucket"));
    assert!(text().contains("refused for 3600s more"), "{}", text());
    r.clock.advance(10 * MIN);
    assert!(text().contains("refused for 3000s more"), "{}", text());
    w.repairer().end();
    assert!(text().contains("have ended for this run"), "{}", text());
    assert!(text().contains("refused for 3000s more"), "{}", text());
    w.shutdown().unwrap();
}

/// Absent, a bad download, and an object there while the disk has no room for it.
#[test]
fn an_answer_restarts_the_wait() {
    for (n, a) in [Answer::Retry, Answer::Torn, Answer::Copy]
        .into_iter()
        .enumerate()
    {
        let (r, f, _, source, w) = unmarked(&format!("wait-answer-{n}"));
        mark(&w, &f);
        source.set(Answer::Unreachable);
        assert!(matches!(step(&w), CopyStep::Waiting { .. }));
        r.clock.advance(COPY_WAIT - SEC);
        source.set(a);
        if a == Answer::Copy {
            r.fs.set_free_space(r.config.limits.disk_critical);
        }
        assert!(matches!(step(&w), CopyStep::Waiting { .. }), "{a:?}");
        r.fs.set_free_space(u64::MAX / 2);
        source.set(Answer::Unreachable);
        r.clock.advance(5 * MIN);
        assert!(matches!(step(&w), CopyStep::Waiting { .. }), "{a:?}");
        ends_after(&r, &w, &f, COPY_WAIT - 5 * MIN);
        w.shutdown().unwrap();
    }
}

/// The copy is here already, so a try of its swap asks the bucket nothing.
#[test]
fn a_try_of_the_swap_restarts_the_wait() {
    let (r, f, _, source, w) = unmarked("wait-swap");
    mark(&w, &f);
    source.set(Answer::Copy);
    assert_eq!(step(&w), CopyStep::Fetched { file: f.file_ref() });
    r.clock.advance(COPY_WAIT - SEC);
    let asked = source.lookups.load(AtomicOrdering::SeqCst);
    let name = n_path(&r, &f);
    let name = name.file_name().unwrap().to_str().unwrap();
    r.fs.fail_nth(FaultOp::Rename, name, 0, std::io::ErrorKind::Other);
    let did = step(&w);
    assert!(matches!(did, CopyStep::Waiting { .. }), "{did:?}");
    assert_eq!(source.lookups.load(AtomicOrdering::SeqCst), asked);
    ends_after(&r, &w, &f, COPY_WAIT);
    w.shutdown().unwrap();
}

/// A repair whose download panics.
#[derive(Debug)]
struct Panics;

impl DeepSource for Panics {
    fn look_up<'a>(
        &'a self,
        _: &'a RestoredFile,
        _: &'a mut FetchState,
        _: Duration,
    ) -> DriverFuture<'a, Looked> {
        Box::pin(async { Looked::Present })
    }

    fn fetch<'a>(
        &'a self,
        _: &'a RestoredFile,
        _: &'a mut FetchState,
        _: Duration,
    ) -> DriverFuture<'a, Fetched> {
        panic!("no such download")
    }

    fn bad_download(&self, _: &mut FetchState, _: Duration, _: String) -> Fetched {
        Fetched::Lost
    }
}

#[test]
fn the_wait_ends_after_an_answer_and_a_panic() {
    let (r, f, _, source, w) = unmarked("wait-panic");
    mark(&w, &f);
    r.clock.advance(MIN);
    source.set(Answer::Retry);
    assert!(matches!(step(&w), CopyStep::Waiting { .. }));
    r.clock.advance(MIN);
    w.copy_shared().set_source(Arc::new(Panics));
    assert!(catch_unwind(AssertUnwindSafe(|| step(&w))).is_err());
    w.repairer().panicked("no such download");
    let text = damage_text(&w, &f).unwrap();
    assert!(text.contains("no such download"), "{text}");
    assert_eq!(step(&w), CopyStep::Idle);
    ends_after(&r, &w, &f, COPY_WAIT - MIN);
    w.shutdown().unwrap();
}

#[test]
fn a_get_that_never_answers_lets_the_wait_pass_though_the_lookup_does() {
    let (r, f, _, source, w) = unmarked("wait-mute");
    mark(&w, &f);
    source.set(Answer::Mute);
    for _ in 0..59 {
        assert!(matches!(step(&w), CopyStep::Waiting { .. }));
        r.clock.advance(MIN);
    }
    ends_after(&r, &w, &f, MIN);
    w.shutdown().unwrap();
}

#[test]
fn a_full_disk_never_lets_the_wait_pass_while_the_object_answers() {
    let (r, f, _, source, w) = unmarked("wait-full");
    mark(&w, &f);
    for _ in 0..36 {
        r.fs.set_free_space(r.config.limits.disk_critical);
        assert!(matches!(step(&w), CopyStep::Waiting { .. }));
        r.clock.advance(5 * MIN);
        assert_eq!(w.lost_check(call(&f).file, false), Err(LostRefusal::Backup));
    }
    let text = damage_text(&w, &f).unwrap();
    assert!(text.contains("no room"), "{text}");
    assert_eq!(source.fetches.load(AtomicOrdering::SeqCst), 0);
    r.fs.set_free_space(u64::MAX / 2);
    ends_after(&r, &w, &f, COPY_WAIT - 5 * MIN);
    w.shutdown().unwrap();
}

#[test]
fn a_manifest_hold_never_lets_the_wait_pass() {
    let (r, f, _, _, w) = unmarked("wait-held");
    mark(&w, &f);
    let m = w.manifest.as_ref().unwrap();
    for _ in 0..36 {
        {
            // Each driver given back tells the hold anew.
            let s = slot(&w);
            let _d = s.wait().unwrap();
            lock(&m.rebuilds).holds = true;
            assert_eq!(step(&w), CopyStep::Idle);
        }
        r.clock.advance(5 * MIN);
        assert_eq!(record(&w, call(&f)), Err(LostRefusal::Backup));
    }
    let text = damage_text(&w, &f).unwrap();
    assert!(text.contains("the manifest is held"), "{text}");
    ends_after(&r, &w, &f, COPY_WAIT - 5 * MIN);
    w.shutdown().unwrap();
}

/// Q-13023: no links gets an answer before it is refused, no identity gets none.
#[test]
fn a_store_that_cannot_swap_still_refuses_for_the_wait() {
    for links in [true, false] {
        let (r, f, plain) = copy_store_with(&format!("wait-no-swap-{links}"), false);
        let fs: Arc<dyn Fs> = if links {
            Arc::new(NoIdentity(r.fs.clone()))
        } else {
            Arc::new(NoLinks(r.fs.clone()))
        };
        let w = open_on(&r, fs, &Fake::new(plain));
        mark(&w, &f);
        r.clock.advance(MIN);
        assert!(matches!(swap(&w), CopyStep::Refused { .. }));
        let text = damage_text(&w, &f).unwrap();
        assert!(text.contains("on another file system"), "{text}");
        let left = if links { COPY_WAIT - MIN } else { COPY_WAIT };
        ends_after(&r, &w, &f, left);
        w.shutdown().unwrap();
    }
}

fn waits_for_its_copy(w: &Writer, f: &FileDescription) -> bool {
    let s = slot(w);
    let d = s.wait().unwrap();
    w.copy_shared()
        .awaits(d.appender().catalogue(), f.file_ref())
}

#[test]
fn a_store_that_cannot_swap_hands_the_file_to_the_job_at_once() {
    let (r, f, plain) = copy_store("wait-to-the-job");
    let w = open_on(&r, Arc::new(NoLinks(r.fs.clone())), &Fake::new(plain));
    assert!(waits_for_its_copy(&w, &f));
    assert!(matches!(swap(&w), CopyStep::Refused { .. }));
    assert!(!waits_for_its_copy(&w, &f));
    assert_eq!(record(&w, call(&f)), Err(LostRefusal::Backup));
    w.shutdown().unwrap();
}

/// Q-13025: from the first try left unanswered, until one is answered.
#[test]
fn the_job_leaves_a_file_to_its_copy_until_a_try_is_unanswered() {
    let (_r, f, _, source, w) = unmarked("wait-job-rule");
    mark(&w, &f);
    assert!(waits_for_its_copy(&w, &f), "before any try");
    for (a, waits) in [
        (Answer::Retry, true),
        (Answer::Unreachable, false),
        (Answer::Retry, true),
        (Answer::Mute, false),
    ] {
        source.set(a);
        assert!(matches!(step(&w), CopyStep::Waiting { .. }));
        assert_eq!(waits_for_its_copy(&w, &f), waits, "{a:?}");
    }
    w.shutdown().unwrap();
}

/// Q-13023: nothing to keep, so a store without second names repairs it too.
#[test]
fn a_missing_file_comes_back_from_its_copy() {
    for links in [true, false] {
        let (r, f, plain) = copy_store(&format!("wait-gone-{links}"));
        r.fs.remove_file(&n_path(&r, &f)).unwrap();
        let source = Fake::new(plain.clone());
        let fs: Arc<dyn Fs> = if links {
            Arc::new(r.fs.clone())
        } else {
            Arc::new(NoLinks(r.fs.clone()))
        };
        let w = open_on(&r, fs, &source);
        let e = quarantine_epoch(&w, &f).unwrap();
        assert!(matches!(swap(&w), CopyStep::Swapped { .. }));
        assert_eq!(r.fs.read(&n_path(&r, &f)), Some(plain));
        assert_eq!(cleared_by(&w, &f, e), Some(5));
        assert_eq!(r.fs.read(&kept(&r, &f, e)), None);
        assert_eq!(source.fetches.load(AtomicOrdering::SeqCst), 1);
        w.shutdown().unwrap();
    }
}

#[test]
fn a_missing_file_without_identities_is_refused_and_counts_no_bad_download() {
    let (r, f, plain) = copy_store("wait-gone-no-identity");
    r.fs.remove_file(&n_path(&r, &f)).unwrap();
    let source = Fake::new(plain);
    let w = open_on(&r, Arc::new(NoIdentity(r.fs.clone())), &source);
    let refused = CopyStep::Refused {
        file: f.file_ref(),
        reason: NO_IDENTITY.into(),
    };
    assert_eq!(step(&w), refused);
    assert_eq!(source.fetches.load(AtomicOrdering::SeqCst), 1);
    assert_eq!(r.fs.read(&tmp(&r, &f)), None);
    assert_eq!(r.fs.read(&n_path(&r, &f)), None);
    w.shutdown().unwrap();
}

/// Its name may be lost with the power, so no outcome 4 clears the finding the next start needs.
#[test]
fn a_copy_whose_name_was_not_synced_is_not_recorded_as_reading_clean() {
    let (r, f, plain) = copy_store("wait-unsynced");
    let w = open_with(&r, &Fake::new(plain.clone()));
    let e = quarantine_epoch(&w, &f).unwrap();
    assert!(matches!(step(&w), CopyStep::Fetched { .. }));
    let data = r.dir.join(crate::durable::compact::run::DATA_DIR);
    let other = std::io::ErrorKind::Other;
    r.fs.fail_nth(FaultOp::SyncDir, data.to_str().unwrap(), 1, other);
    assert!(matches!(step(&w), CopyStep::Refused { .. }));
    r.clock.advance(COPY_WAIT);
    assert_eq!(
        record(&w, call(&f)),
        Err(LostRefusal::ReadsClean { cleared: false })
    );
    assert_eq!(cleared_by(&w, &f, e), None);
    assert!(damage_text(&w, &f).unwrap().contains("a restart finishes"));
    w.shutdown().unwrap();
    drop(w);
    let w = Writer::open(&r.config).unwrap();
    assert_eq!(cleared_by(&w, &f, e), Some(5));
    assert_eq!(r.fs.read(&n_path(&r, &f)), Some(plain));
    w.shutdown().unwrap();
}
