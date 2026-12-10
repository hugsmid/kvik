//! The lease rule (Q-4511, Q-7093): every due renewal takes the manifest, the lease never names an epoch
//! above a live cut, a reader of the writer's process reads the manifest only on an announce, and a manifest that
//! does not extend the held one ends every cut.
mod dirs_rig;

use dirs_rig::*;
use kvik_log::fs::OpenMode;
use kvik_log::lease::{CutEnd, LeaseSlot};
use kvik_log::manifest::{LossCause, LostRange, RECORD_LOST_RANGE};
use kvik_log::published::Published;
use kvik_log::reader::{LogReader, ReaderConfig, ReaderError};
use kvik_log::writer::Log;

fn closed_store(n: usize) -> Rig {
    let mut r = Rig::new(cfg());
    ingest(&mut r, n, 0);
    r.settle();
    r.dirs = None;
    r.w = None;
    r
}

fn reader_cfg(r: &Rig) -> ReaderConfig {
    ReaderConfig::new(
        dir(),
        Arc::new(r.fs.clone()),
        r.clock.clone(),
        Some([1; 16]),
        [7; 16],
    )
}

fn manifest(r: &Rig) -> Vec<u8> {
    r.fs.read(&dir().join("MANIFEST")).unwrap()
}

/// Appends in place a record one epoch above the last, stamped `time`; its epoch.
fn publish_at(r: &Rig, time: i64) -> u64 {
    let m = read_manifest(&manifest(r), &STORE_ID).unwrap();
    let end = m
        .records
        .last()
        .map_or(m.valid_end, |x| x.end.max(m.valid_end));
    let epoch = m.last_epoch() + 1;
    let rec = encode_record(RECORD_EMPTY, epoch, 0, time, None);
    let f =
        r.fs.open(&dir().join("MANIFEST"), OpenMode::ReadWrite)
            .unwrap();
    f.write_at(&rec, end).unwrap();
    epoch
}

fn publish(r: &Rig) -> u64 {
    publish_at(r, T0)
}

fn lease_epoch(r: &Rig, rd: &LogReader) -> u64 {
    LeaseSlot::decode_file(&r.fs.read(rd.lease_path()).unwrap(), &STORE_ID)
        .unwrap()
        .epoch
}

fn half_refresh(rd: &LogReader) -> Duration {
    rd.ages().0 / 2
}

#[test]
fn a_reader_that_only_keeps_alive_names_the_current_epoch_at_its_next_due_renewal() {
    let r = closed_store(5);
    let mut rd = LogReader::open(reader_cfg(&r)).unwrap();
    let first = lease_epoch(&r, &rd);
    let e = publish(&r);
    assert!(!rd.keep_alive().unwrap(), "not due yet");
    assert_eq!(lease_epoch(&r, &rd), first);
    r.clock.advance(half_refresh(&rd));
    assert!(rd.keep_alive().unwrap());
    assert_eq!(lease_epoch(&r, &rd), e);
    // A live older cut holds the lease at its epoch; released, the next due renewal takes the current one.
    let c = rd.hold();
    let e2 = publish(&r);
    r.clock.advance(half_refresh(&rd));
    rd.check_cut(c.id).unwrap();
    assert_eq!(lease_epoch(&r, &rd), e);
    rd.release(c.id);
    r.clock.advance(half_refresh(&rd));
    assert!(rd.keep_alive().unwrap());
    assert_eq!(lease_epoch(&r, &rd), e2);
}

#[test]
fn an_in_process_reader_takes_the_manifest_when_an_epoch_is_announced_and_reads_no_file_otherwise()
{
    let mut r = Rig::new(cfg());
    ingest(&mut r, 5, 0);
    r.settle();
    r.dirs = None;
    let log = Log::start(r.w.take().unwrap(), r.clock.clone()).unwrap();
    let published = Published::new();
    let mut c = reader_cfg(&r);
    c.writer = Some(log.watch());
    c.published = Some(published.clone());
    let mut rd = LogReader::open(c).unwrap();
    rd.refresh().unwrap();
    let held = rd.witness().epoch;
    let e = publish(&r);
    r.fs.fail_opens(Some("MANIFEST"));
    for _ in 0..3 {
        rd.refresh().unwrap();
    }
    r.clock.advance(half_refresh(&rd));
    assert!(
        rd.keep_alive().unwrap(),
        "a due renewal with nothing announced reads no file"
    );
    assert_eq!(rd.witness().epoch, held);
    published.announce(held);
    rd.refresh().unwrap();
    published.announce(e);
    assert!(
        rd.refresh().is_err(),
        "an announce above the held epoch reads the manifest"
    );
    r.fs.fail_opens(None);
    rd.refresh().unwrap();
    assert_eq!(rd.witness().epoch, e);
    // A due renewal of the writer's process follows an announce too.
    let e2 = publish(&r);
    published.announce(e2);
    r.clock.advance(half_refresh(&rd));
    assert!(rd.keep_alive().unwrap());
    assert_eq!((rd.witness().epoch, lease_epoch(&r, &rd)), (e2, e2));
    drop(rd);
    log.shutdown().unwrap();
}

#[test]
fn a_manifest_that_does_not_extend_the_held_one_ends_every_cut() {
    let path = dir().join("MANIFEST");
    // Shorter: the held last record is gone. Replaced: another record of the same length at its offset.
    for replaced in [false, true] {
        let r = closed_store(5);
        let before = manifest(&r);
        let e = publish(&r);
        let mut rd = LogReader::open(reader_cfg(&r)).unwrap();
        let (a, b) = (rd.hold(), rd.hold());
        let f = r.fs.open(&path, OpenMode::ReadWrite).unwrap();
        f.set_len(before.len() as u64).unwrap();
        if replaced {
            assert_eq!(publish_at(&r, T0 + 1), e);
        }
        rd.refresh().unwrap();
        for id in [a.id, b.id] {
            assert!(
                matches!(
                    rd.check_cut(id),
                    Err(ReaderError::CutEnded(CutEnd::LeaseLost))
                ),
                "replaced {replaced}"
            );
        }
        let later = rd.hold();
        rd.check_cut(later.id).unwrap();
    }
}

#[test]
fn a_manifest_that_grew_keeps_every_cut() {
    let r = closed_store(5);
    let mut rd = LogReader::open(reader_cfg(&r)).unwrap();
    let c = rd.hold();
    publish(&r);
    rd.refresh().unwrap();
    rd.check_cut(c.id).unwrap();
}

#[derive(Clone, Debug)]
enum Op {
    Hold,
    Release(usize),
    Advance(u64),
    KeepAlive,
    Refresh,
    Publish,
}

fn ops() -> impl Strategy<Value = Vec<Op>> {
    prop::collection::vec(
        prop_oneof![
            Just(Op::Hold),
            (0..8usize).prop_map(Op::Release),
            (0..20u64).prop_map(Op::Advance),
            Just(Op::KeepAlive),
            Just(Op::Refresh),
            Just(Op::Publish),
        ],
        1..40,
    )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(
        std::env::var("PROPTEST_CASES").ok().and_then(|s| s.parse().ok()).unwrap_or(256)
    ))]

    /// Q-4511: at every lease write the epoch named is at or below the epoch of every live cut.
    #[test]
    fn a_lease_never_names_an_epoch_above_a_live_cut(ops in ops()) {
        let r = closed_store(2);
        let mut rd = LogReader::open(reader_cfg(&r)).unwrap();
        let mut held = Vec::new();
        for op in ops {
            match op {
                Op::Hold => held.push(rd.hold()),
                Op::Release(i) if !held.is_empty() => {
                    let c = held.remove(i % held.len());
                    rd.release(c.id);
                }
                Op::Release(_) => {}
                Op::Advance(m) => r.clock.advance(Duration::from_secs(60 * m)),
                Op::KeepAlive => { rd.keep_alive().unwrap(); }
                Op::Refresh => { rd.refresh().unwrap(); }
                Op::Publish => { publish(&r); }
            }
            for c in &held {
                if rd.check_cut(c.id).is_ok() {
                    prop_assert!(lease_epoch(&r, &rd) <= c.epoch, "{c:?}");
                }
            }
        }
    }
}

#[test]
fn a_manifest_replaced_by_another_file_holding_the_held_last_record_ends_every_cut() {
    let r = closed_store(5);
    let mut rd = LogReader::open(reader_cfg(&r)).unwrap();
    let c = rd.hold();
    // The same bytes in another file: only the identity differs.
    rewrite(&r, &dir().join("MANIFEST"), &manifest(&r));
    rd.refresh().unwrap();
    assert!(matches!(
        rd.check_cut(c.id),
        Err(ReaderError::CutEnded(CutEnd::LeaseLost))
    ));
}

fn lost_range() -> LostRange {
    LostRange {
        identity: (0, 2),
        first: (0, 2),
        last: (0, 3),
        file_id: 1,
        offset: 0,
        length: 0,
        cause: LossCause::Corruption,
        boot_id: [0; 16],
        time_before: None,
        time_after: None,
        extends: false,
        stamp: None,
        id_floor: 0,
        positions: None,
    }
}

#[test]
fn a_cut_taken_after_a_renewal_moved_the_manifest_carries_its_lost_ranges() {
    let r = closed_store(5);
    let mut rd = LogReader::open(reader_cfg(&r)).unwrap();
    rd.refresh().unwrap();
    let before = rd.lost_ranges().len();
    let m = read_manifest(&manifest(&r), &STORE_ID).unwrap();
    let end = m
        .records
        .last()
        .map_or(m.valid_end, |x| x.end.max(m.valid_end));
    let e = m.last_epoch() + 1;
    let rec = encode_record(RECORD_LOST_RANGE, e, 0, T0, Some(&lost_range()));
    r.fs.open(&dir().join("MANIFEST"), OpenMode::ReadWrite)
        .unwrap()
        .write_at(&rec, end)
        .unwrap();
    r.clock.advance(half_refresh(&rd));
    assert!(rd.keep_alive().unwrap());
    let c = rd.hold();
    assert_eq!(c.epoch, e);
    assert_eq!(rd.lost_ranges().len(), before + 1);
}

#[test]
fn an_in_process_reader_without_a_handle_takes_the_manifest_at_a_due_renewal() {
    let mut r = Rig::new(cfg());
    ingest(&mut r, 5, 0);
    r.settle();
    r.dirs = None;
    let log = Log::start(r.w.take().unwrap(), r.clock.clone()).unwrap();
    let mut c = reader_cfg(&r);
    c.writer = Some(log.watch());
    let mut rd = LogReader::open(c).unwrap();
    rd.refresh().unwrap();
    let e = publish(&r);
    r.clock.advance(half_refresh(&rd));
    assert!(rd.keep_alive().unwrap());
    assert_eq!((rd.hold().epoch, lease_epoch(&r, &rd)), (e, e));
    drop(rd);
    log.shutdown().unwrap();
}

#[test]
fn a_reader_with_a_handle_and_no_writer_of_its_process_takes_the_manifest_at_a_due_renewal() {
    let r = closed_store(5);
    let mut c = reader_cfg(&r);
    c.published = Some(Published::new());
    let mut rd = LogReader::open(c).unwrap();
    let e = publish(&r);
    r.clock.advance(half_refresh(&rd));
    assert!(rd.keep_alive().unwrap());
    assert_eq!((rd.hold().epoch, lease_epoch(&r, &rd)), (e, e));
}
