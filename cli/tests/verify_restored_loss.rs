//! `kvik verify` and both manifest parsers over a real store's manifest that then records a compacted file lost and
//! listed again (`format.md` A.14 `0x21`, Q-12876). The records are appended here: a store writes them only once a
//! backup serves its copies to the repair.

mod common;

use std::time::{Duration, Instant};

use common::{Fixture, block_on};
use kvik::{CompactionConfig, Reading, Store, StoreConfig, Value};
use kvik_files::appender::{Appender, Opened};
use kvik_files::catalogue::Catalogue;
use kvik_files::corruption::Corruption;
use kvik_files::desc::{FileDescription, kind};
use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
use kvik_files::record::{
    AckedLoss, Acknowledgement, Body, OUTCOME_FROM_COPY, OUTCOME_RESTORED, Publish, Record,
};
use kvik_log::manifest::{LossCause, LostRange, read_manifest};

fn records(f: &Fixture) -> Vec<Record> {
    let b = f.fs.read(&f.dir.join("MANIFEST")).unwrap();
    let image = kvik_files::image::read(&b, &f.store_id()).unwrap();
    image.records().cloned().collect()
}

fn compacted(f: &Fixture) -> Option<FileDescription> {
    let c = Catalogue::replay(&records(f)).unwrap();
    c.live()
        .find(|e| e.description.kind == kind::COMPACTED)
        .map(|e| e.description.clone())
}

/// A shut store and one of its compacted files.
fn store() -> (Fixture, FileDescription) {
    let mut f = Fixture::new();
    f.shut();
    let mut config = StoreConfig::new(&f.dir, "Etc/UTC")
        .compaction(CompactionConfig::default().enabled(true).run_bytes(1))
        .env(f.env.clone());
    config.log.seal_interval = Duration::from_millis(20);
    config.log.release_after = None;
    f.store = Some(block_on(Store::open(config)).unwrap());
    let deadline = Instant::now() + Duration::from_secs(90);
    let file = loop {
        if let Some(d) = compacted(&f) {
            break d;
        }
        assert!(Instant::now() < deadline, "no compacted file");
        f.clock.advance(Duration::from_secs(1));
        let r = Reading::new(f.ids[0], f.at(0), Value::F64(1.0));
        f.emit(&[r]);
        f.store.as_ref().unwrap().tick().unwrap();
        std::thread::sleep(Duration::from_millis(5));
    };
    f.shut();
    (f, file)
}

/// The records from the finding on `d` to its loss closed as restored in full; without `back`, up to its retirement.
fn lost_and_back(f: &Fixture, d: &FileDescription, back: bool) {
    let mut a = match Appender::open(&f.fs, &f.dir, f.store_id(), 0).unwrap() {
        Opened::Ready(a) => *a,
        Opened::Corrupt(_) => panic!("corrupt"),
    };
    let c = Catalogue::replay(&records(f)).unwrap();
    let layout = c.layout(d.file_ref()).unwrap();
    let positions = layout.positions.iter().map(|(_, n)| *n).sum();
    let name = format!("{:08x}-{:016x}.kvc", d.generation, d.file_id);
    let on_disk = f.fs.paths().into_iter().find(|p| p.ends_with(&name));
    let length = f.fs.read(&on_disk.unwrap()).unwrap().len() as u64;
    let (first, last) = d.range.unwrap();
    let quarantine = Quarantine {
        file: d.clone(),
        reason: Reason::DamagedOnHot,
        copy_tried: CopyTried::None,
    };
    let lost = LostRange {
        identity: first,
        first,
        last,
        file_id: d.file_id,
        offset: 0,
        length,
        cause: LossCause::Corruption,
        boot_id: [0; 16],
        id_floor: 0,
        time_before: None,
        time_after: None,
        extends: false,
        stamp: None,
        positions: Some(positions),
    };
    let retired = Publish {
        retired: vec![d.clone()],
        ..Publish::default()
    };
    let at = f.clock.wall().0;
    let epoch = a.append(quarantine.to_body(), at).unwrap();
    a.append(Body::LostRange(lost), at).unwrap();
    a.append(Body::Publish(retired), at).unwrap();
    if !back {
        return;
    }
    let listed = Publish {
        published: vec![d.clone()],
        ..Publish::default()
    };
    let cleared = Acknowledgement {
        outcome: Some(OUTCOME_FROM_COPY),
        seen: vec![Corruption::File {
            file: d.file_ref(),
            epoch,
        }],
        ..Acknowledgement::default()
    };
    let closed = Acknowledgement {
        losses: vec![AckedLoss {
            identity: first,
            first,
            last,
        }],
        outcome: Some(OUTCOME_RESTORED),
        restored: Some(positions),
        ..Acknowledgement::default()
    };
    a.append(Body::Publish(listed), at).unwrap();
    a.append(Body::Acknowledgement(cleared), at).unwrap();
    a.append(Body::Acknowledgement(closed), at).unwrap();
}

/// The rows that are not ok, but for a compaction output still in flight at shutdown (Q-7661).
fn not_ok(f: &Fixture) -> Vec<String> {
    let (out, _) = f.run_both("verify --no-lease --format csv", f.env.clone());
    assert!(out.contains("MANIFEST,manifest,ok,"), "{out}");
    out.lines()
        .skip(1)
        .filter(|r| !r.contains(",ok,") && !r.contains(",temp,warning,A.12,"))
        .map(String::from)
        .collect()
}

fn read_by_both_parsers(f: &Fixture, d: &FileDescription) {
    let b = f.fs.read(&f.dir.join("MANIFEST")).unwrap();
    let log = read_manifest(&b, &f.store_id()).unwrap();
    assert_eq!(log.records.len(), records(f).len());
    let lost: Vec<u64> = log.lost_ranges().map(|l| l.file_id).collect();
    assert_eq!(lost, [d.file_id]);
}

#[test]
fn a_file_lost_and_listed_again_reads_back_and_the_store_verifies_clean() {
    let (f, d) = store();
    assert_eq!(not_ok(&f), Vec::<String>::new(), "before");
    lost_and_back(&f, &d, true);
    read_by_both_parsers(&f, &d);
    assert_eq!(compacted(&f).unwrap(), d);
    assert_eq!(not_ok(&f), Vec::<String>::new());
}

/// The segments under the file are still local, so its loss leaves nothing for `verify` to report.
#[test]
fn a_file_lost_and_not_listed_again_reads_back_as_not_live() {
    let (f, d) = store();
    lost_and_back(&f, &d, false);
    read_by_both_parsers(&f, &d);
    let c = Catalogue::replay(&records(&f)).unwrap();
    assert!(!c.live().any(|e| e.description == d));
    assert_eq!(not_ok(&f), Vec::<String>::new());
}
