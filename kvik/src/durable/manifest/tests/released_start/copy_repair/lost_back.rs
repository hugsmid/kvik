//! A file recorded lost while the bucket was silent, and restored from its copy once it answers (Q-12876 to
//! Q-12879; `spec.md` §8 Self-repair).

use std::collections::BTreeMap;

use super::*;
use crate::Position;
use crate::config::{ReaderConfig, RepairAcknowledge, RepairConfig};
use crate::durable::acks::catalogue;
use crate::durable::compact::run::DATA_DIR;
use crate::health::{Closed, LossKind, LossReport, LossState};
use crate::read::View;
use crate::store::Reader;
use crate::time::TimeRange;
use kvik_files::catalogue::Catalogue;
use kvik_files::record::{Acknowledgement, OUTCOME_FROM_COPY, OUTCOME_RESTORED, Publish};

mod crash;
mod directory;
mod merged;
mod model_twin;
mod pair;
mod running;
mod unindexed;

const DAY: Duration = Duration::from_secs(24 * 3_600);

/// Records `f` lost once the bucket has not answered for the copy wait.
pub(super) fn give_up(r: &Rig, w: &Writer, f: &FileDescription) {
    assert!(matches!(step(w), CopyStep::Waiting { .. }));
    r.clock.advance(COPY_WAIT);
    assert!(w.record_file_lost(call(f)).unwrap().report.recorded);
}

/// A [`copy_store`] whose file is recorded lost, its bucket silent and its writer open.
struct Lost {
    r: Rig,
    f: FileDescription,
    plain: Vec<u8>,
    source: Arc<Fake>,
    w: Arc<Writer>,
}

fn lost(name: &str) -> Lost {
    lost_with(name, RepairConfig::default())
}

fn lost_with(name: &str, repair: RepairConfig) -> Lost {
    let (mut r, f, plain) = copy_store(name);
    r.config = r.config.repair(repair);
    let source = Fake::new(plain.clone());
    source.set(Answer::Unreachable);
    let w = open_with(&r, &source);
    give_up(&r, &w, &f);
    Lost {
        r,
        f,
        plain,
        source,
        w,
    }
}

impl Lost {
    fn state(&self) -> Option<LossState> {
        state_of(&self.w.losses(), &self.f)
    }

    fn positions(&self) -> u64 {
        positions(&self.catalogue(), &self.f)
    }

    fn restored(&self) -> Option<LossState> {
        Some(LossState::Closed(Closed::Restored {
            positions: self.positions(),
        }))
    }

    fn catalogue(&self) -> Catalogue {
        records(&self.r)
    }

    fn identity(&self) -> Position {
        report(&self.w.losses(), &self.f).expect("listed").identity
    }

    fn n(&self) -> Vec<u8> {
        self.r.fs.read(&n_path(&self.r, &self.f)).unwrap()
    }
}

/// The catalogue the manifest in the store's directory gives.
pub(super) fn records(r: &Rig) -> Catalogue {
    catalogue(&r.fs, &r.dir, &descriptor_id_of(r)).expect("a manifest")
}

pub(super) fn positions(c: &Catalogue, f: &FileDescription) -> u64 {
    let l = c.layout(f.file_ref()).unwrap();
    l.positions.iter().map(|(_, n)| *n).sum()
}

fn report(losses: &[LossReport], f: &FileDescription) -> Option<LossReport> {
    losses
        .iter()
        .find(|l| l.kind == LossKind::DataLost && l.file_id == Some(f.file_id))
        .cloned()
}

pub(super) fn state_of(losses: &[LossReport], f: &FileDescription) -> Option<LossState> {
    report(losses, f).expect("listed").state
}

/// The valid closing records of outcome 1, as `(positions, void)` in the manifest's order.
pub(super) fn restored_closings(c: &Catalogue) -> Vec<(Option<u64>, bool)> {
    let mut v: Vec<_> = c
        .closings()
        .filter(|(_, k)| k.outcome == OUTCOME_RESTORED)
        .collect();
    v.sort_by_key(|(_, k)| k.epoch);
    v.into_iter()
        .map(|(_, k)| (k.restored, c.closing_void(k)))
        .collect()
}

fn has_data_lost(w: &Writer) -> bool {
    match w.health() {
        Health::Degraded { reasons } | Health::ReadOnly { reasons, .. } => reasons
            .iter()
            .any(|x| matches!(x, HealthReason::DataLost(_))),
        _ => false,
    }
}

/// The records the swap appends for `f`, written by hand: listed again, then finding `epoch` cleared by outcome 5.
fn back_records(f: &FileDescription, epoch: u64) -> [Body; 2] {
    let relist = Publish {
        published: vec![f.clone()],
        ..Publish::default()
    };
    let cleared = Acknowledgement {
        outcome: Some(OUTCOME_FROM_COPY),
        seen: vec![Corruption::File {
            file: f.file_ref(),
            epoch,
        }],
        ..Acknowledgement::default()
    };
    [Body::Publish(relist), Body::Acknowledgement(cleared)]
}

pub(super) fn open_reader(r: &Rig) -> Reader {
    Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap()
}

/// Every fact of every known series.
pub(super) fn facts(reader: &Reader) -> Result<Vec<String>, String> {
    let all = TimeRange {
        from: Timestamp(i64::MIN),
        to: Timestamp(i64::MAX),
    };
    let mut out = Vec::new();
    for id in 0..8 {
        match reader.facts(SeriesId(id), all, View::Current) {
            Ok(it) => {
                for f in it {
                    out.push(format!("{:?}", f.map_err(|e| e.to_string())?));
                }
            }
            Err(e) if e.to_string() == "unknown series" => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(out)
}

/// `r` over another image of its file system.
pub(super) fn on(r: &Rig, fs: MemFs) -> Rig {
    let mut config = crate::durable::manifest::tests::config_on(&fs, &r.clock, &r.dir, true);
    config.env.boot = r.config.env.boot.clone();
    Rig {
        config,
        fs,
        clock: r.clock.clone(),
        dir: r.dir.clone(),
    }
}

#[test]
fn a_recorded_loss_whose_copy_answers_is_listed_closed_restored_in_full_with_its_count_and_reads_serve_the_rows()
 {
    let (r, f, plain) = copy_store("back-restored");
    let whole = {
        let run = on(&r, r.fs.snapshot());
        run.fs.poke(&n_path(&run, &f), 0, &plain);
        facts(&open_reader(&run)).unwrap()
    };
    let source = Fake::new(plain.clone());
    source.set(Answer::Unreachable);
    let w = open_with(&r, &source);
    give_up(&r, &w, &f);
    let l = Lost {
        r,
        f,
        plain,
        source,
        w,
    };
    let e = quarantine_epoch(&l.w, &l.f).unwrap();
    let across = open_reader(&l.r);
    let partial = facts(&across).unwrap();
    assert!(partial.len() < whole.len(), "the lost rows are left out");
    assert!(has_data_lost(&l.w));
    let before = report(&l.w.losses(), &l.f).unwrap();
    l.source.set(Answer::Copy);
    assert!(matches!(swap(&l.w), CopyStep::Swapped { .. }));

    assert!(l.positions() > 0);
    let after = report(&l.w.losses(), &l.f).expect("Q-12878: still listed");
    assert_eq!(after.state, l.restored());
    assert!(after.acknowledged);
    assert_eq!(
        (after.first, after.last, after.identity),
        (before.first, before.last, before.identity)
    );
    assert_eq!(l.n(), l.plain);
    let c = l.catalogue();
    assert!(!c.is_lost_file(l.f.file_ref()) && c.file(l.f.file_ref()).unwrap().is_live());
    assert_eq!(restored_closings(&c), [(Some(l.positions()), false)]);
    assert_eq!(cleared_by(&l.w, &l.f, e), Some(5));
    assert!(!has_data_lost(&l.w), "{:?}", l.w.health());
    let alert = repaired_alert(&l.w, &l.f).expect("Q-240: the corruption still alerts");
    assert!(alert.repaired && alert.kept.is_some());

    let served = |reader: &Reader, what: &str| {
        assert_eq!(facts(reader).unwrap(), whole, "{what}");
        assert_eq!(state_of(&reader.losses(), &l.f), l.restored(), "{what}");
    };
    served(&across, "a reader open across the swap");
    served(&open_reader(&l.r), "a second reader");
    let own = l.w.reader().unwrap();
    assert!(l.w.latch.serves((l.f.generation, l.f.file_id)));
    own.refresh().unwrap();
    assert_eq!(state_of(&own.losses().unwrap(), &l.f), l.restored());

    l.w.shutdown().unwrap();
    l.r.fs.power_loss();
    let mut config = l.r.config.clone();
    config.env.reboot();
    let w = Writer::open(&config).unwrap();
    assert_eq!(state_of(&w.losses(), &l.f), l.restored());
    assert!(!has_data_lost(&w));
    assert!(repaired_alert(&w, &l.f).is_some());
    served(&open_reader(&l.r), "after a restart");
    assert_eq!(restored_closings(&records(&l.r)).len(), 1);
    w.shutdown().unwrap();
}

#[test]
fn a_loss_whose_copy_answers_is_copying_and_acknowledge_losses_leaves_it_open() {
    let l = lost("back-copying");
    assert!(
        matches!(l.state(), Some(LossState::AwaitingResend { .. })),
        "Q-12877: the bucket has not answered"
    );
    l.source.set(Answer::Retry);
    assert!(matches!(step(&l.w), CopyStep::Waiting { .. }));
    assert_eq!(l.state(), Some(LossState::Copying));
    assert_eq!(l.w.resend_requests(), []);
    let len = manifest_len(&l.r);
    l.w.acknowledge_losses(&[l.identity()]).unwrap();
    l.w.repair_done(l.identity()).unwrap();
    l.r.clock.advance(2 * DAY);
    assert_eq!(l.w.drive_repair(), 0);
    assert_eq!(manifest_len(&l.r), len);
    assert_eq!(l.state(), Some(LossState::Copying));
    assert!(has_data_lost(&l.w), "open until the copy is in");
    l.source.set(Answer::Copy);
    assert!(matches!(swap(&l.w), CopyStep::Swapped { .. }));
    assert_eq!(l.state(), l.restored());
    l.w.shutdown().unwrap();
}

fn manifest_len(r: &Rig) -> usize {
    manifest_bytes(&r.fs, &r.dir).len()
}

/// Q-12877: `Copying` would shut the operator out for as long as the bucket stays away.
#[test]
fn the_operator_still_closes_the_loss_while_the_bucket_does_not_answer() {
    let l = lost("back-operator");
    l.source.set(Answer::Retry);
    let _ = step(&l.w);
    assert_eq!(l.state(), Some(LossState::Copying));
    l.source.set(Answer::Unreachable);
    assert!(matches!(step(&l.w), CopyStep::Waiting { .. }));
    assert!(matches!(l.state(), Some(LossState::AwaitingResend { .. })));
    l.r.clock.advance(2 * DAY);
    assert_eq!(l.w.drive_repair(), 0, "guarded");
    assert_eq!(l.state(), Some(LossState::AwaitingOperator));
    l.w.acknowledge_losses(&[l.identity()]).unwrap();
    let closed = Some(LossState::Closed(Closed::Operator));
    assert_eq!(l.state(), closed);
    // Q-246: the copy answers too late.
    l.source.set(Answer::Copy);
    let damaged = l.n();
    assert_eq!(step(&l.w), CopyStep::Idle);
    assert_eq!((l.state(), l.n()), (closed, damaged));
    l.w.shutdown().unwrap();
}

#[test]
fn a_loss_closed_while_its_copy_is_fetched_is_not_swapped() {
    let l = lost("back-closed-between");
    let damaged = l.n();
    let identity = l.identity();
    l.source.set(Answer::Copy);
    let file = l.f.file_ref();
    assert_eq!(step(&l.w), CopyStep::Fetched { file });
    {
        // `acknowledge_losses` leaves a loss that is copying open, so by hand as an earlier call's record.
        let p = |p: Position| (p.generation, p.sequence);
        let before = report(&l.w.losses(), &l.f).unwrap();
        let acked = kvik_files::record::AckedLoss {
            identity: p(identity),
            first: p(before.first.unwrap()),
            last: p(before.last.unwrap()),
        };
        let epoch = quarantine_epoch(&l.w, &l.f).unwrap();
        let seen = vec![Corruption::File { file, epoch }];
        let mut d = slot(&l.w).wait().unwrap();
        d.acknowledge(vec![acked], seen, 20).unwrap();
    }
    let len = manifest_len(&l.r);
    assert_eq!(step(&l.w), CopyStep::Idle, "Q-246, under the slot");
    assert_eq!(l.r.fs.read(&tmp(&l.r, &l.f)), None);
    assert_eq!((l.n(), manifest_len(&l.r)), (damaged, len));
    assert_eq!(l.state(), Some(LossState::Closed(Closed::Operator)));
    l.w.shutdown().unwrap();
}

#[test]
fn a_loss_restored_from_its_copy_is_closed_under_manual_too() {
    let manual = RepairConfig::default().acknowledge(RepairAcknowledge::Manual);
    let l = lost_with("back-manual", manual);
    l.source.set(Answer::Copy);
    assert!(matches!(swap(&l.w), CopyStep::Swapped { .. }));
    assert_eq!(l.state(), l.restored());
    l.w.shutdown().unwrap();
}

/// Q-249: the records alone say that the swap happened, so nothing else may end the loss before its closing record.
#[test]
fn no_resend_request_and_no_outcome_2_between_the_relist_and_the_closing_record() {
    let l = lost("back-between");
    let epoch = quarantine_epoch(&l.w, &l.f).unwrap();
    assert_eq!(l.w.resend_requests().len(), 1);
    {
        l.r.fs.poke(&n_path(&l.r, &l.f), 0, &l.plain);
        let mut d = slot(&l.w).wait().unwrap();
        for b in back_records(&l.f, epoch) {
            d.append(b, 20).unwrap();
        }
    }
    let live = open_reader(&l.r);
    let held = |what: &str| {
        assert_eq!(l.state(), Some(LossState::Copying), "{what}");
        let read = state_of(&live.losses(), &l.f);
        assert_eq!(read, Some(LossState::Copying), "a reader, {what}");
        assert_eq!(l.w.resend_requests(), [], "{what}");
    };
    held("listed again");
    l.w.repair_done(l.identity()).unwrap();
    l.w.acknowledge_losses(&[l.identity()]).unwrap();
    l.r.clock.advance(2 * DAY);
    held("the wait over");
    assert_eq!(l.catalogue().closings().count(), 0);
    assert_eq!(l.w.drive_repair(), 1);
    assert_eq!(l.state(), l.restored());
    let c = l.catalogue();
    assert!(c.closings().all(|(_, k)| k.outcome == OUTCOME_RESTORED));
    l.w.shutdown().unwrap();
}

#[test]
fn the_maintenance_thread_closes_a_restored_loss_under_manual_too() {
    use crate::durable::repair::turn::{ReportsCell, Turn};
    use kvik_log::writer::share::{Background, Next};

    let manual = RepairConfig::default().acknowledge(RepairAcknowledge::Manual);
    let l = lost_with("back-turn", manual);
    let epoch = quarantine_epoch(&l.w, &l.f).unwrap();
    let source = crate::durable::scrub::SlotSource::default();
    assert!(source.0.set(slot(&l.w)).is_ok());
    let mut t = Turn::new(source, ReportsCell::new(l.w.reports.clone().into()));
    assert_eq!(t.next(), Next::Idle, "still lost");
    {
        l.r.fs.poke(&n_path(&l.r, &l.f), 0, &l.plain);
        let mut d = slot(&l.w).wait().unwrap();
        for b in back_records(&l.f, epoch) {
            d.append(b, 20).unwrap();
        }
    }
    // The store's own turn may be first, or hold the slot for a moment.
    assert!(t.next() == Next::Device(0) || l.state() == l.restored());
    t.step();
    let until = std::time::Instant::now() + Duration::from_secs(10);
    while t.met_it_held() {
        assert!(std::time::Instant::now() < until, "the slot stayed held");
        assert_eq!(t.next(), Next::Idle);
        t.step();
    }
    assert_eq!(l.state(), l.restored());
    assert_eq!(t.next(), Next::Idle);
    l.w.shutdown().unwrap();
}

#[test]
fn a_relist_the_catalogue_refuses_changes_nothing_on_disk() {
    let l = lost("back-refused");
    l.source.set(Answer::Copy);
    let file = l.f.file_ref();
    assert_eq!(step(&l.w), CopyStep::Fetched { file });
    // The background threads write leases, derived files, the summary tree and the log beside the step.
    let held = || -> BTreeMap<PathBuf, Vec<u8>> {
        let mut paths = l.r.fs.paths();
        paths.retain(|p| {
            p.starts_with(l.r.dir.join(DATA_DIR))
                || [MANIFEST, kvik_log::store::STORE]
                    .iter()
                    .any(|n| *p == l.r.dir.join(n))
        });
        let read = |p: PathBuf| (p.clone(), l.r.fs.read(&p).unwrap());
        paths.into_iter().map(read).collect()
    };
    let series_directories = || {
        let all = kvik_log::directory::list(&l.r.fs, &l.r.dir).unwrap();
        let there = all
            .iter()
            .any(|(family, ..)| *family == kvik_log::directory::Family::Series);
        there && !kvik_log::directory::series_voided(&l.r.fs, &l.r.dir)
    };
    assert!(series_directories());
    assert!(!l.w.made.fold.broken());
    let mut files = held();
    slot(&l.w).wait().unwrap().set_synced(Box::new(|| (0, 0)));
    let refused = step(&l.w);
    assert!(
        matches!(&refused, CopyStep::Refused { file: g, .. } if *g == file),
        "{refused:?}"
    );
    assert!(files.remove(&tmp(&l.r, &l.f)).is_some());
    assert!(held() == files, "only the copy went");
    assert!(series_directories());
    // Q-12881: the check that refuses stands before the series directories are voided.
    assert!(!l.w.made.fold.broken());
    assert_eq!(l.r.fs.read(&tmp(&l.r, &l.f)), None);
    assert_eq!(step(&l.w), CopyStep::Idle, "handed back");
    assert!(matches!(l.state(), Some(LossState::AwaitingResend { .. })));
    l.w.shutdown().unwrap();
}

#[test]
fn a_restored_file_damaged_again_is_marked_and_can_be_lost_again_under_the_same_identity() {
    let l = lost("back-again");
    let identity = l.identity();
    l.source.set(Answer::Copy);
    assert!(matches!(swap(&l.w), CopyStep::Swapped { .. }));
    damage(&l.r, &l.f);
    let key = (l.f.generation, l.f.file_id);
    l.w.latch.mark_damaged(key, "a read failed".into());
    assert!(l.w.latch.damage(key).is_some(), "marked again");
    assert!(!l.w.latch.serves(key));
    l.source.set(Answer::Unreachable);
    give_up(&l.r, &l.w, &l.f);
    assert_eq!(l.identity(), identity);
    let recorded = l.r.clock.wall().0;
    let until = Timestamp(recorded + DAY.as_nanos() as i64);
    assert_eq!(l.state(), Some(LossState::AwaitingResend { until }));
    assert!(has_data_lost(&l.w));
    l.source.set(Answer::Copy);
    assert!(matches!(swap(&l.w), CopyStep::Swapped { .. }));
    assert_eq!(l.state(), l.restored());
    let n = Some(l.positions());
    assert_eq!(
        restored_closings(&l.catalogue()),
        [(n, true), (n, false)],
        "the later loss voids the first"
    );
    assert_eq!(l.n(), l.plain);
    l.w.shutdown().unwrap();
}

/// Under the lower identity its first record would still read as listed again, and no copy could be swapped in
/// (Q-13109).
#[test]
fn a_restored_file_lost_again_beside_a_lower_loss_keeps_its_identity_and_its_copy_is_swapped_in() {
    let l = lost("back-beside");
    let own = l.identity();
    l.source.set(Answer::Copy);
    assert!(matches!(swap(&l.w), CopyStep::Swapped { .. }));
    // A file the store holds no other record of, lost over a range that ends in this one's.
    let below = (own.generation, own.sequence - 1);
    let [_, record] = super::super::lost_file::w1_w2(&l.catalogue(), &l.f);
    let Body::LostRange(record) = record else {
        panic!("a lost range");
    };
    let beside = kvik_log::manifest::LostRange {
        identity: below,
        first: below,
        last: (own.generation, own.sequence),
        file_id: 1 << 50,
        ..record
    };
    let wall = l.r.clock.wall().0;
    let mut d = slot(&l.w).wait().unwrap();
    d.append(Body::LostRange(beside), wall).unwrap();
    drop(d);
    damage(&l.r, &l.f);
    let key = (l.f.generation, l.f.file_id);
    l.w.latch.mark_damaged(key, "a read failed".into());
    l.source.set(Answer::Unreachable);
    give_up(&l.r, &l.w, &l.f);
    let losses = l.w.losses();
    let [one] = &losses[..] else {
        panic!("one loss: {losses:?}");
    };
    assert_eq!(
        (one.identity.sequence, &one.absorbed[..]),
        (below.1, &[own][..])
    );
    l.source.set(Answer::Copy);
    assert!(matches!(swap(&l.w), CopyStep::Swapped { .. }));
    assert_eq!(l.n(), l.plain);
    l.w.shutdown().unwrap();
}

/// Q-10377: later than the record, and again from it after a restart, since nothing records the judgement.
#[test]
fn the_wait_runs_from_the_time_this_run_judged_the_copy_lost() {
    let l = lost("back-judged");
    let until = |at: i64| {
        let until = Timestamp(at + DAY.as_nanos() as i64);
        Some(LossState::AwaitingResend { until })
    };
    let recorded = l.r.clock.wall().0;
    assert_eq!(l.state(), until(recorded));
    l.r.clock.advance(3 * COPY_WAIT);
    let judged = l.r.clock.wall().0;
    l.source.set(Answer::Lost);
    let file = l.f.file_ref();
    assert_eq!(step(&l.w), CopyStep::NoCopy { file });
    l.r.clock.advance(COPY_WAIT);
    assert_eq!(l.state(), until(judged));
    assert_eq!(l.w.resend_requests().len(), 1, "no copy is awaited");
    l.w.shutdown().unwrap();
    let w = open_with(&l.r, &l.source);
    assert_eq!(state_of(&w.losses(), &l.f), until(recorded));
    w.shutdown().unwrap();
}

/// The release and retire checks read a file that is back as the live holder it is, its bytes included.
#[test]
fn the_retire_job_and_the_release_check_take_a_file_that_is_back_as_live() {
    use super::super::executor::{appender, drive, later, releaser};
    use super::super::executor_loss::one_compacted;
    use crate::durable::release_executor::Did;
    use kvik_files::release::{Held, expected_positions};
    let (r, descs) = one_compacted("back-release");
    let mut a = appender(&r);
    let live = |a: &kvik_files::appender::Appender| -> Vec<FileDescription> {
        a.catalogue()
            .live()
            .filter(|e| e.description.kind == kind::COMPACTED)
            .map(|e| e.description.clone())
            .collect()
    };
    let f = live(&a).remove(0);
    let g = f.range.unwrap().0.0;
    let whole = expected_positions(a.catalogue(), g);
    let [q, l] = super::super::lost_file::w1_w2(a.catalogue(), &f);
    let epoch = a.append(q, 13).unwrap();
    a.append(l, 13).unwrap();
    let retired = Publish {
        retired: vec![f.clone()],
        ..Publish::default()
    };
    a.append(Body::Publish(retired), 14).unwrap();
    assert!(expected_positions(a.catalogue(), g) < whole);
    for b in back_records(&f, epoch) {
        a.append(b, 15).unwrap();
    }
    assert_eq!(expected_positions(a.catalogue(), g), whole);
    assert!(live(&a).contains(&f));

    let clean = r.fs.read(&n_path(&r, &f)).unwrap();
    damage(&r, &f);
    let did = drive(&mut releaser(), &mut a, &r, &later(&r));
    assert!(
        matches!(did.last(), Some(Did::Held(Held::HolderNotLive(h) | Held::NoDeviceReadBack(h))) if *h == f.file_ref()),
        "it is read back as a holder: {did:?}"
    );
    r.fs.poke(&n_path(&r, &f), 0, &clean);
    let mut rel = releaser();
    let did = drive(&mut rel, &mut a, &r, &later(&r));
    assert!(
        did.contains(&Did::Unlinked((descs[0].generation, descs[0].file_id))),
        "{did:?}"
    );
    assert_eq!(rel.stats().released_under_file_loss, 0);
}
