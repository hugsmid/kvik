//! Readers against a released prefix, each against the executor (reader cuts 3.5, RC-14, RC-17, RC-18).

use super::executor::{appender, compacted, everything, later, present, releaser, step};
use super::*;
use crate::durable::release_executor::Did;
use crate::error::QueryError;
use kvik_log::reader::{LogReader, ReaderConfig as LogReaderConfig, ReaderError};

fn log_reader(r: &Rig, id: u8) -> LogReader {
    LogReader::open(LogReaderConfig::new(
        &r.dir,
        r.config.env.fs.clone(),
        Arc::new(kvik_log::writer::SystemClock::default()),
        r.config.env.boot.current(),
        [id; 16],
    ))
    .unwrap()
}

/// Steps the executor until it rests.
fn release_all(r: &Rig) -> Vec<Did> {
    let (mut a, mut rel, at) = (appender(r), releaser(), later(r));
    let mut out = Vec::new();
    for _ in 0..10_000 {
        let d = step(&mut rel, &mut a, r, &at, &BTreeSet::new()).unwrap();
        match d {
            Did::Read => {}
            Did::Nothing | Did::Held(_) => {
                out.push(d);
                return out;
            }
            d => out.push(d),
        }
    }
    panic!("no end: {out:?}")
}

#[test]
fn a_released_segment_met_by_the_tailing_pass_is_released_and_reaches_no_latch() {
    let (r, _, descs, _) = compacted("rc18-tailing");
    let mut log = log_reader(&r, 0x18);
    let (u, more) = log.refresh_some(1).unwrap();
    assert!(more && !u.events.is_empty());
    // Stopped past its lease's hour: the lease no longer holds the unlink.
    r.fs.remove_file(log.lease_path()).unwrap();
    let did = release_all(&r);
    assert!(!present(&r, &descs[0]), "{did:?}");
    let got = log.refresh();
    assert!(
        matches!(got, Err(ReaderError::Released { file_id, .. }) if file_id == descs[0].file_id),
        "{got:?}"
    );
}

fn drop_leases(r: &Rig) {
    let leases = r.dir.join(kvik_log::store::LEASES_DIR);
    for e in r.fs.read_dir(&leases).unwrap() {
        r.fs.remove_file(&leases.join(&e.name)).unwrap();
    }
}

#[test]
fn a_stalled_cut_whose_segment_was_released_ends_with_cut_expired_and_reports_no_loss() {
    let (r, w, id) = sealed_store("rc18-stalled-cut", 3);
    let names = sealed_names(&r);
    let descs: Vec<_> = names.iter().map(|n| describe(&r, w.store_id, n)).collect();
    // The lowest segment's facts: positions 1 to 3, event times 0 and 1.
    let wanted: Vec<_> = (1..=3)
        .flat_map(|sequence| {
            [0, 1].map(|t| kvik_log::reader::WantedAt {
                series_id: id.0,
                t,
                position: kvik_log::writer::Position {
                    generation: 0,
                    sequence,
                },
            })
        })
        .collect();
    let store_id = kvik_log::store::read_descriptor(&r.fs, &r.dir)
        .unwrap()
        .store_id;
    let hour = Duration::from_secs(3_600);
    let reader =
        crate::durable::reader::DurableReader::open(&r.dir, &r.config.env, hour, hour).unwrap();
    reader.refresh().unwrap();
    // Older than the compaction, so it reads the log for the positions the release takes.
    let cut = reader.snapshot().unwrap();
    let before = reader.lookup_at(&cut, &wanted).unwrap();
    assert!(!before.is_empty());
    compact_and_release(&r, &w, 2, false);
    w.shutdown().unwrap();
    drop(w);
    let compacted = durable_reader(&r);
    compacted.refresh().unwrap();
    let served = compacted.snapshot().unwrap();
    // Stopped past its lease's hour: the lease no longer holds the unlink.
    drop_leases(&r);
    let did = release_all(&r);
    assert!(!present(&r, &descs[0]), "{did:?}");
    let got = reader.lookup_at(&cut, &wanted);
    assert!(matches!(got, Err(QueryError::CutExpired)), "{got:?}");
    // The prefix's last position, the second segment's only one: still in the prefix.
    let last = [kvik_log::reader::WantedAt {
        series_id: id.0,
        t: 0,
        position: kvik_log::writer::Position {
            generation: 0,
            sequence: 4,
        },
    }];
    let got = reader.lookup_at(&cut, &last);
    assert!(matches!(got, Err(QueryError::CutExpired)), "{got:?}");
    // Q-12874: a cut that knows the compacted files reads these positions from them.
    assert_eq!(compacted.lookup_at(&served, &wanted).unwrap(), before);
    reader.find_losses().unwrap();
    assert_eq!(lost_count(&r, &store_id), 0);
}

fn durable_reader(r: &Rig) -> crate::durable::reader::DurableReader {
    let hour = Duration::from_secs(3_600);
    crate::durable::reader::DurableReader::open(&r.dir, &r.config.env, hour, hour).unwrap()
}

#[test]
fn a_cut_older_than_the_residence_record_holds_the_unlink() {
    let (r, _, descs, _) = compacted("rc14-cut-holds");
    let reader = durable_reader(&r);
    reader.refresh().unwrap();
    let _cut = reader.snapshot().unwrap();
    let did = release_all(&r);
    assert!(matches!(did.last(), Some(Did::Held(_))), "{did:?}");
    assert!(present(&r, &descs[0]) && present(&r, &descs[1]), "{did:?}");
}

#[test]
fn a_reader_whose_position_is_in_a_released_prefix_gets_released_not_a_gap() {
    let (r, _, descs, _) = compacted("rc14-position-in-prefix");
    let store_id = kvik_log::store::read_descriptor(&r.fs, &r.dir)
        .unwrap()
        .store_id;
    let mut log = log_reader(&r, 0x14);
    log.refresh_some(1).unwrap();
    drop_leases(&r);
    release_all(&r);
    assert!(!present(&r, &descs[0]));
    let got = log.refresh();
    assert!(matches!(got, Err(ReaderError::Released { .. })), "{got:?}");
    log.restart();
    let u = log.refresh().unwrap();
    assert!(
        !u.events
            .iter()
            .any(|e| matches!(e, kvik_log::reader::ReadEvent::Corruption { .. }))
    );
    assert_eq!(lost_count(&r, &store_id), 0);
}

#[test]
fn every_reader_kind_reads_the_same_rows_across_a_release() {
    let (r, id, descs, before) = compacted("rc14-every-kind");
    let durable = durable_reader(&r);
    durable.refresh().unwrap();
    let mut log = log_reader(&r, 0x15);
    let read_before = log.refresh().unwrap().events.len();
    drop(log);
    drop(durable);
    release_all(&r);
    assert!(!present(&r, &descs[0]) && !present(&r, &descs[1]));
    assert_eq!(everything(&r, id), before);
    let durable = durable_reader(&r);
    durable.refresh().unwrap();
    durable.find_losses().unwrap();
    let mut log = log_reader(&r, 0x16);
    let u = log.refresh().unwrap();
    assert!(
        !u.events
            .iter()
            .any(|e| matches!(e, kvik_log::reader::ReadEvent::Corruption { .. }))
    );
    assert!(u.events.len() < read_before && !u.events.is_empty());
}
