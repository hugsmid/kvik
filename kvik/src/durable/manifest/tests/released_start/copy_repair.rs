//! Repair of a damaged compacted file from its verified copy (restore-83 2.4, A.4; I-8 to I-11).

use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};
use std::time::Duration;

use super::executor::appender;
use super::lost_file::{call, damage, live_compacted};
use super::*;
use crate::durable::repair_copy::{COPY_WAIT, CopyStep, NO_IDENTITY, NO_LINKS};
use crate::health::Reason as HealthReason;
use crate::lost::{LostRefusal, RecordLostError};
use kvik_backup::DriverFuture;
use kvik_backup::fetch::FetchState;
use kvik_backup::repair::{DeepSource, Fetched};
use kvik_files::catalogue::Tier;
use kvik_files::corruption::Corruption;
use kvik_files::restore::RestoredFile;
use kvik_files::tier::{CopyVerified, DeepCopy};
use kvik_log::fs::{DirEntry, Fs, FsFile, OpenMode, Space};

mod lost_back;
mod model_twin;
mod recheck;
mod start;

/// What the fake bucket answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Answer {
    Copy,
    /// The copy, cut short: it passes the fake's own check and fails the device read-back (S3).
    Torn,
    Unreachable,
    Retry,
    Lost,
}

/// A [`DeepSource`] holding one file's plaintext; three bad downloads are a loss (Q-82).
#[derive(Debug)]
pub(super) struct Fake {
    plain: Vec<u8>,
    answer: Mutex<Answer>,
    bad: AtomicU32,
    pub(super) fetches: AtomicU32,
}

impl Fake {
    pub(super) fn new(plain: Vec<u8>) -> Arc<Self> {
        Arc::new(Self {
            plain,
            answer: Mutex::new(Answer::Copy),
            bad: AtomicU32::new(0),
            fetches: AtomicU32::new(0),
        })
    }

    pub(super) fn set(&self, a: Answer) {
        *self.answer.lock().unwrap() = a;
    }
}

impl DeepSource for Fake {
    fn fetch<'a>(
        &'a self,
        _file: &'a RestoredFile,
        _state: &'a mut FetchState,
        _now: Duration,
    ) -> DriverFuture<'a, Fetched> {
        self.fetches.fetch_add(1, AtomicOrdering::SeqCst);
        let a = *self.answer.lock().unwrap();
        Box::pin(async move {
            match a {
                Answer::Copy => Fetched::Plain(self.plain.clone()),
                Answer::Torn => Fetched::Plain(self.plain[..self.plain.len() / 2].to_vec()),
                Answer::Unreachable => Fetched::Unreachable {
                    reason: "no answer".into(),
                },
                Answer::Retry => Fetched::Retry {
                    after: Duration::ZERO,
                    reason: "absent".into(),
                },
                Answer::Lost => Fetched::Lost,
            }
        })
    }

    fn bad_download(&self, _state: &mut FetchState, _now: Duration, reason: String) -> Fetched {
        if self.bad.fetch_add(1, AtomicOrdering::SeqCst) + 1 >= 3 {
            Fetched::Lost
        } else {
            Fetched::Retry {
                after: Duration::ZERO,
                reason,
            }
        }
    }
}

pub(super) fn block_on<F: std::future::Future>(f: F) -> F::Output {
    let mut f = std::pin::pin!(f);
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    loop {
        if let std::task::Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
    }
}

pub(super) fn step(w: &Writer) -> CopyStep {
    block_on(w.repair_step())
}

pub(super) fn n_path(r: &Rig, f: &FileDescription) -> PathBuf {
    final_path(&r.dir, f.generation, f.file_id)
}

pub(super) fn tmp(r: &Rig, f: &FileDescription) -> PathBuf {
    crate::durable::side_names::copy_tmp(&n_path(r, f))
}

pub(super) fn kept(r: &Rig, f: &FileDescription, epoch: u64) -> PathBuf {
    crate::durable::side_names::kept(&n_path(r, f), epoch)
}

/// A released store whose first live compacted file has a verified deep copy, is damaged on disk and named by a
/// quarantine record; the writer is shut down. Returns the file and its clean bytes.
pub(super) fn copy_store(name: &str) -> (Rig, FileDescription, Vec<u8>) {
    copy_store_with(name, true)
}

fn copy_store_with(name: &str, quarantine: bool) -> (Rig, FileDescription, Vec<u8>) {
    let r = released_store(name);
    let w = Writer::open(&r.config).unwrap();
    let f = live_compacted(&w).remove(0);
    w.shutdown().unwrap();
    drop(w);
    let plain = r.fs.read(&n_path(&r, &f)).unwrap();
    let mut a = appender(&r);
    let cv = CopyVerified {
        file: f.clone(),
        tier: Tier::Deep,
        copy: DeepCopy {
            restatement: 0,
            size: plain.len() as u64 + 40,
            sha256: [7; 32],
        },
    };
    a.append(cv.to_body(), 11).unwrap();
    if quarantine {
        let q = kvik_files::quarantine::Quarantine {
            file: f.clone(),
            reason: kvik_files::quarantine::Reason::DamagedOnHot,
            copy_tried: kvik_files::quarantine::CopyTried::None,
        };
        a.append(q.to_body(), 12).unwrap();
    }
    drop(a);
    damage(&r, &f);
    (r, f, plain)
}

pub(super) fn open_with(r: &Rig, source: &Arc<Fake>) -> Arc<Writer> {
    let w = Writer::open(&r.config).unwrap();
    w.set_copy_source(source.clone(), COPY_WAIT);
    w
}

pub(super) fn quarantine_epoch(w: &Writer, f: &FileDescription) -> Option<u64> {
    let s = slot(w);
    let d = s.wait().unwrap();
    d.appender()
        .catalogue()
        .quarantined()
        .get(&f.file_ref())
        .copied()
}

/// How finding `epoch` of `f` stands: `Some(5)` cleared and not seen (only outcome 5 does that), `Some(4)` cleared
/// and seen, `None` uncleared.
pub(super) fn cleared_by(w: &Writer, f: &FileDescription, epoch: u64) -> Option<u8> {
    let finding = Corruption::File {
        file: f.file_ref(),
        epoch,
    };
    let s = slot(w);
    let d = s.wait().unwrap();
    let c = d.appender().catalogue();
    match (c.cleared(&finding), c.seen().contains(&finding)) {
        (false, _) => None,
        (true, false) => Some(5),
        (true, true) => Some(4),
    }
}

pub(super) fn repaired_alert(
    w: &Writer,
    f: &FileDescription,
) -> Option<crate::health::CorruptionReport> {
    w.attention().into_iter().find_map(|a| match a {
        crate::health::Alert::Corruption(c)
            if matches!(c.id, crate::health::CorruptionId::File { file_id, .. } if file_id == f.file_id) =>
        {
            Some(c)
        }
        _ => None,
    })
}

fn damage_text(w: &Writer, f: &FileDescription) -> Option<String> {
    let reasons = match w.health() {
        Health::Degraded { reasons } | Health::ReadOnly { reasons, .. } => reasons,
        _ => Vec::new(),
    };
    reasons.into_iter().find_map(|r| match r {
        HealthReason::CompactedFileDamaged { file_id, error, .. } if file_id == f.file_id => {
            Some(error)
        }
        _ => None,
    })
}

/// Runs steps until one other than `Fetched` returns.
pub(super) fn swap(w: &Writer) -> CopyStep {
    loop {
        match step(w) {
            CopyStep::Fetched { .. } => {}
            s => return s,
        }
    }
}

#[test]
fn a_damaged_file_is_replaced_by_its_copy_under_outcome_5_and_reads_whole() {
    let (r, f, plain) = copy_store("copy-swap");
    let source = Fake::new(plain.clone());
    let w = open_with(&r, &source);
    assert_eq!(step(&w), CopyStep::Fetched { file: f.file_ref() });
    assert!(damage_text(&w, &f).is_some(), "{:?}", w.health());
    assert_eq!(r.fs.read(&tmp(&r, &f)), Some(plain.clone()));
    assert_ne!(r.fs.read(&n_path(&r, &f)), Some(plain.clone()));
    let e = quarantine_epoch(&w, &f).unwrap();
    let CopyStep::Swapped { file, epoch } = step(&w) else {
        panic!("not swapped")
    };
    assert_eq!(file, f.file_ref());
    assert!(epoch > e);
    assert_eq!(r.fs.read(&n_path(&r, &f)), Some(plain.clone()));
    assert_eq!(r.fs.read(&tmp(&r, &f)), None);
    assert!(r.fs.read(&kept(&r, &f, e)).is_some_and(|k| k != plain));
    assert_eq!(quarantine_epoch(&w, &f), None);
    assert_eq!(cleared_by(&w, &f, e), Some(5));
    assert!(w.published.epoch() >= epoch, "S7: the record is announced");
    assert_eq!(damage_text(&w, &f), None, "{:?}", w.health());
    assert_eq!(step(&w), CopyStep::Idle);
    let alert = repaired_alert(&w, &f).unwrap();
    assert!(alert.repaired);
    assert_eq!(
        alert.kept.as_deref(),
        kept(&r, &f, e).strip_prefix(&r.dir).ok()
    );
    // Debug of a path doubles a backslash separator.
    insta::assert_snapshot!(
        "a_repaired_alert_names_its_kept_file",
        format!("{alert:#?}").replace("\\\\", "/")
    );
    w.shutdown().unwrap();
    drop(w);
    r.fs.power_loss();
    assert_eq!(r.fs.read(&n_path(&r, &f)), Some(plain), "I-8: synced at S5");
}

#[test]
fn s1_writes_the_quarantine_record_of_a_file_marked_only_in_this_run() {
    let (r, f, plain) = copy_store_with("copy-s1", false);
    let source = Fake::new(plain.clone());
    let w = open_with(&r, &source);
    assert_eq!(
        step(&w),
        CopyStep::Idle,
        "not damaged as far as the run knows"
    );
    w.latch
        .mark_damaged((f.generation, f.file_id), "a read failed".into());
    assert_eq!(quarantine_epoch(&w, &f), None);
    assert_eq!(step(&w), CopyStep::Fetched { file: f.file_ref() });
    let e = quarantine_epoch(&w, &f).expect("S1");
    assert!(matches!(step(&w), CopyStep::Swapped { .. }));
    assert_eq!(cleared_by(&w, &f, e), Some(5));
    assert_eq!(r.fs.read(&n_path(&r, &f)), Some(plain));
    assert!(w.latch.damage((f.generation, f.file_id)).is_none(), "S7");
    w.shutdown().unwrap();
}

/// Q-10500: the finding is about the copy, so the whole local file is left alone, and a damaged one goes to the other
/// repairs at once.
#[test]
fn a_file_whose_copy_was_judged_lost_is_neither_quarantined_nor_fetched_for_the_copy() {
    let (r, f, plain) = copy_store_with("copy-judged", false);
    let source = Fake::new(plain);
    let w = open_with(&r, &source);
    let q = kvik_files::quarantine::Quarantine {
        file: f.clone(),
        reason: kvik_files::quarantine::Reason::LostInBucket,
        copy_tried: kvik_files::quarantine::CopyTried::Deep,
    };
    let e = slot(&w).wait().unwrap().append(q.to_body(), 13).unwrap();
    assert_eq!(step(&w), CopyStep::Idle);
    assert_eq!(quarantine_epoch(&w, &f), Some(e), "nothing else is written");
    w.latch
        .mark_damaged((f.generation, f.file_id), "a read failed".into());
    assert_eq!(step(&w), CopyStep::Idle);
    let s = slot(&w);
    let d = s.wait().unwrap();
    let c = d.appender().catalogue();
    assert!(
        !w.copy_shared()
            .refuses_loss(c, f.file_ref(), Duration::ZERO)
    );
    drop(d);
    w.shutdown().unwrap();
}

#[test]
fn a_repaired_corruption_alerts_until_seen_across_a_restart_and_its_kept_file_goes_after_the_grace_hour()
 {
    let (r, f, plain) = copy_store("copy-alert");
    let source = Fake::new(plain);
    let w = open_with(&r, &source);
    let e = quarantine_epoch(&w, &f).unwrap();
    assert!(matches!(swap(&w), CopyStep::Swapped { .. }));
    w.shutdown().unwrap();
    drop(w);
    let w = Writer::open(&r.config).unwrap();
    let alert = repaired_alert(&w, &f).expect("P-6: alerts after a restart");
    assert!(alert.repaired && alert.kept.is_some());
    assert!(r.fs.read(&kept(&r, &f, e)).is_some());
    let c = || {
        let s = slot(&w);
        let d = s.wait().unwrap();
        d.appender().catalogue().clone()
    };
    let rm = |c: &kvik_files::catalogue::Catalogue, since| {
        crate::durable::repair_copy::remove_kept(&r.fs, &r.dir, c, since).unwrap()
    };
    let grace = crate::durable::compact::job::GRACE;
    let sweep = |since| crate::durable::repair_copy::sweep_kept(&r.fs, &r.dir, &c(), since);
    let ten = Duration::from_secs(600);
    assert_eq!(
        sweep(grace - ten),
        Some(ten),
        "Q-11114: at the grace hour's end"
    );
    assert_eq!(sweep(3 * grace), Some(grace), "Q-11114: then hourly");
    assert_eq!(rm(&c(), grace), (0, true), "I-9: not seen");
    w.acknowledge_corruptions(&[alert.id]).unwrap();
    assert_eq!(repaired_alert(&w, &f), None);
    assert_eq!(
        rm(&c(), grace - Duration::from_secs(1)),
        (0, true),
        "I-9: grace hour"
    );
    assert_eq!(rm(&c(), grace), (1, false));
    assert_eq!(sweep(grace), None);
    r.fs.power_loss();
    assert_eq!(r.fs.read(&kept(&r, &f, e)), None, "the removal is synced");
    w.shutdown().unwrap();
}

#[test]
fn a_file_retired_while_its_copy_is_fetched_is_not_swapped() {
    let (r, f, plain) = copy_store("copy-retired-between");
    let source = Fake::new(plain);
    let w = open_with(&r, &source);
    let before = r.fs.read(&n_path(&r, &f));
    assert_eq!(step(&w), CopyStep::Fetched { file: f.file_ref() });
    {
        let s = slot(&w);
        let mut d = s.wait().unwrap();
        let body = Body::Publish(kvik_files::record::Publish {
            retired: vec![f.clone()],
            ..Default::default()
        });
        d.append(body, 20).unwrap();
    }
    assert_eq!(step(&w), CopyStep::Idle);
    assert_eq!(r.fs.read(&tmp(&r, &f)), None, "S3c removes the copy");
    assert_eq!(r.fs.read(&n_path(&r, &f)), before);
    w.shutdown().unwrap();
}

#[test]
fn a_file_recorded_lost_while_its_copy_is_fetched_is_not_swapped() {
    let (r, f, plain) = copy_store("copy-lost-between");
    let source = Fake::new(plain);
    let w = open_with(&r, &source);
    let before = r.fs.read(&n_path(&r, &f));
    assert_eq!(step(&w), CopyStep::Fetched { file: f.file_ref() });
    source.set(Answer::Lost);
    w.copy_shared().hand_back_for_test(f.file_ref());
    w.record_file_lost(call(&f)).unwrap();
    assert_eq!(step(&w), CopyStep::Idle);
    assert_eq!(r.fs.read(&tmp(&r, &f)), None);
    assert_eq!(r.fs.read(&n_path(&r, &f)), before);
    w.shutdown().unwrap();
}

#[test]
fn the_manifest_takes_records_while_a_copy_is_fetched() {
    let (r, f, plain) = copy_store("copy-manifest-free");
    let source = Fake::new(plain);
    let w = open_with(&r, &source);
    assert_eq!(step(&w), CopyStep::Fetched { file: f.file_ref() });
    let s = slot(&w);
    {
        let mut d = drive_soon(&s);
        let next = d.appender().next_epoch();
        d.settle(next - 1, 20).unwrap();
        assert_eq!(d.appender().next_epoch(), next + 1);
    }
    assert!(matches!(step(&w), CopyStep::Swapped { .. }));
    w.shutdown().unwrap();
}

#[test]
fn a_copy_that_fails_its_device_read_back_is_removed_and_counts_towards_no_copy() {
    let (r, f, plain) = copy_store("copy-torn");
    let source = Fake::new(plain);
    source.set(Answer::Torn);
    let w = open_with(&r, &source);
    let before = r.fs.read(&n_path(&r, &f));
    for _ in 0..2 {
        assert!(matches!(step(&w), CopyStep::Waiting { .. }));
        assert_eq!(r.fs.read(&tmp(&r, &f)), None);
        assert_eq!(r.fs.read(&n_path(&r, &f)), before);
    }
    assert_eq!(step(&w), CopyStep::NoCopy { file: f.file_ref() });
    assert_eq!(step(&w), CopyStep::Idle, "handed back for the run");
    assert!(w.record_file_lost(call(&f)).unwrap().report.recorded);
    w.shutdown().unwrap();
}

#[test]
fn record_file_lost_is_refused_while_a_copy_is_recorded() {
    let (r, f, plain) = copy_store("copy-refuses-loss");
    let source = Fake::new(plain);
    source.set(Answer::Retry);
    let w = open_with(&r, &source);
    let refused = |w: &Writer| {
        matches!(
            w.record_file_lost(call(&f)),
            Err(RecordLostError::Refused(LostRefusal::Backup))
        )
    };
    assert!(refused(&w), "before any try");
    assert!(matches!(step(&w), CopyStep::Waiting { .. }));
    r.clock.advance(2 * COPY_WAIT);
    assert!(refused(&w), "the bucket answers, so the wait does not run");
    assert_eq!(w.lost_check(call(&f).file, false), Err(LostRefusal::Backup));
    source.set(Answer::Lost);
    assert_eq!(step(&w), CopyStep::NoCopy { file: f.file_ref() });
    assert!(w.record_file_lost(call(&f)).unwrap().report.recorded);
    w.shutdown().unwrap();
}

#[test]
fn record_file_lost_is_accepted_after_the_copy_wait_and_never_before() {
    let (r, f, plain) = copy_store("copy-wait");
    let source = Fake::new(plain);
    source.set(Answer::Unreachable);
    let w = open_with(&r, &source);
    let refused = |w: &Writer| {
        matches!(
            w.record_file_lost(call(&f)),
            Err(RecordLostError::Refused(LostRefusal::Backup))
        )
    };
    assert!(matches!(step(&w), CopyStep::Waiting { .. }));
    let text = damage_text(&w, &f).unwrap();
    assert!(text.contains("the bucket is unreachable"), "{text}");
    assert!(text.contains("refused for 3600s more"), "{text}");
    r.clock.advance(COPY_WAIT / 2);
    assert!(matches!(step(&w), CopyStep::Waiting { .. }));
    assert!(
        damage_text(&w, &f)
            .unwrap()
            .contains("refused for 1800s more")
    );
    // Q-10860: an answer starts the wait again.
    source.set(Answer::Retry);
    assert!(matches!(step(&w), CopyStep::Waiting { .. }));
    source.set(Answer::Unreachable);
    r.clock.advance(COPY_WAIT / 2);
    assert!(matches!(step(&w), CopyStep::Waiting { .. }));
    r.clock.advance(COPY_WAIT - Duration::from_secs(1));
    assert!(refused(&w));
    r.clock.advance(Duration::from_secs(1));
    assert!(
        damage_text(&w, &f)
            .unwrap()
            .contains("the copy wait has passed")
    );
    assert!(w.record_file_lost(call(&f)).unwrap().report.recorded);
    assert!(
        matches!(step(&w), CopyStep::Waiting { .. }),
        "Q-12876: the copy is still asked for while the loss is open"
    );
    w.shutdown().unwrap();
}

/// A file system whose files give no identity.
#[derive(Debug)]
struct NoIdentity(MemFs);

#[derive(Debug)]
struct Anonymous(Box<dyn FsFile>);

impl FsFile for Anonymous {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
        self.0.read_at(buf, offset)
    }
    fn write_at(&self, buf: &[u8], offset: u64) -> std::io::Result<()> {
        self.0.write_at(buf, offset)
    }
    fn sync_data(&self) -> std::io::Result<()> {
        self.0.sync_data()
    }
    fn drop_cache(&self) -> std::io::Result<bool> {
        self.0.drop_cache()
    }
    fn sync_all(&self) -> std::io::Result<()> {
        self.0.sync_all()
    }
    fn set_len(&self, len: u64) -> std::io::Result<()> {
        self.0.set_len(len)
    }
    fn len(&self) -> std::io::Result<u64> {
        self.0.len()
    }
    fn try_lock_exclusive(&self) -> std::io::Result<bool> {
        self.0.try_lock_exclusive()
    }
}

/// A file system that makes no second names.
#[derive(Debug)]
struct NoLinks(MemFs);

macro_rules! forward_fs {
    ($t:ty, $open:expr, $link:expr) => {
        impl Fs for $t {
            fn open(&self, path: &Path, mode: OpenMode) -> std::io::Result<Box<dyn FsFile>> {
                ($open)(self.0.open(path, mode))
            }
            fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
                self.0.create_dir_all(path)
            }
            fn read_dir(&self, path: &Path) -> std::io::Result<Vec<DirEntry>> {
                self.0.read_dir(path)
            }
            fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
                self.0.rename(from, to)
            }
            fn remove_file(&self, path: &Path) -> std::io::Result<()> {
                self.0.remove_file(path)
            }
            fn sync_dir(&self, path: &Path) -> std::io::Result<()> {
                self.0.sync_dir(path)
            }
            fn space(&self, path: &Path) -> std::io::Result<Space> {
                self.0.space(path)
            }
            fn hard_link(&self, from: &Path, to: &Path) -> std::io::Result<()> {
                ($link)(&self.0, from, to)
            }
        }
    };
}

forward_fs!(
    NoIdentity,
    |r: std::io::Result<Box<dyn FsFile>>| r.map(|f| Box::new(Anonymous(f)) as Box<dyn FsFile>),
    |fs: &MemFs, a: &Path, b: &Path| fs.hard_link(a, b)
);
forward_fs!(
    NoLinks,
    std::convert::identity,
    |_: &MemFs, _: &Path, _: &Path| Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
);

fn open_on(r: &Rig, fs: Arc<dyn Fs>, source: &Arc<Fake>) -> Arc<Writer> {
    let mut config = r.config.clone();
    config.env.fs = fs;
    let w = Writer::open(&config).unwrap();
    w.set_copy_source(source.clone(), COPY_WAIT);
    w
}

#[test]
fn a_filesystem_without_file_identity_starts_no_swap_and_never_writes_outcome_5() {
    let (r, f, plain) = copy_store("copy-no-identity");
    let source = Fake::new(plain);
    let w = open_on(&r, Arc::new(NoIdentity(r.fs.clone())), &source);
    assert_eq!(
        step(&w),
        CopyStep::Refused {
            file: f.file_ref(),
            reason: NO_IDENTITY.into()
        }
    );
    assert_eq!(source.fetches.load(AtomicOrdering::SeqCst), 0);
    assert!(damage_text(&w, &f).unwrap().contains(NO_IDENTITY));
    assert_eq!(step(&w), CopyStep::Idle);
    assert!(w.record_file_lost(call(&f)).unwrap().report.recorded);
    w.shutdown().unwrap();
}

#[test]
fn a_filesystem_without_second_names_refuses_the_swap_and_hands_the_file_back() {
    let (r, f, plain) = copy_store("copy-no-links");
    let source = Fake::new(plain);
    let w = open_on(&r, Arc::new(NoLinks(r.fs.clone())), &source);
    let before = r.fs.read(&n_path(&r, &f));
    assert_eq!(
        swap(&w),
        CopyStep::Refused {
            file: f.file_ref(),
            reason: NO_LINKS.into()
        }
    );
    assert_eq!(r.fs.read(&n_path(&r, &f)), before);
    assert_eq!(r.fs.read(&tmp(&r, &f)), None);
    let text = damage_text(&w, &f).unwrap();
    assert!(
        text.contains(NO_LINKS) && !text.contains(NO_IDENTITY),
        "{text}"
    );
    assert!(w.record_file_lost(call(&f)).unwrap().report.recorded);
    w.shutdown().unwrap();
}

#[test]
fn no_step_runs_while_the_store_cannot_write() {
    let (r, f, plain) = copy_store("copy-read-only");
    let source = Fake::new(plain);
    let w = open_with(&r, &source);
    *lock(&w.own_fault) = Some(crate::durable::open::registry_fault(
        &r.dir,
        &std::io::Error::other("a failed sync"),
    ));
    assert_eq!(step(&w), CopyStep::Idle);
    assert_eq!(source.fetches.load(AtomicOrdering::SeqCst), 0);
    assert!(quarantine_epoch(&w, &f).is_some());
    drop(w);
}
