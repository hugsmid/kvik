//! The log started on the directory the restore executor leaves (roadmap 8.3c with 8.3b): `init_generation`, a
//! writer in the claimed generation at its first position, and a reader past what the record sets aside.

mod support;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use kvik_backup::plan::PlanMode;
use kvik_log::content::Item;
use kvik_log::entries::Entry;
use kvik_log::fs::MemFs;
use kvik_log::reader::{LogReader, ReadEvent, ReaderConfig};
use kvik_log::store::StoreDir;
use kvik_log::writer::{
    Log, LogWriter, Position, StartOptions, StartRule, SystemClock, WriterConfig, init_generation,
};
use support::*;

#[test]
fn a_full_restore_opens_in_its_generation_at_its_first_position_and_reads_its_restored_log() {
    let mut src = source(ID, 0, false);
    src.segments = vec![sealed(1, 1, 3), sealed(2, 4, 2)];
    let sink = Arc::new(FaultSink::new(mem_with(&bucket(&mut src))));
    let fs = MemFs::new();
    let (p, _) = restore(&mut restorer(sink, &fs, PlanMode::Full, KEY)).unwrap();
    assert_eq!((p.record.generation, p.record.restored_end), (1, (0, 5)));
    let start = p.record.generation_start();
    let store = StoreDir::open(Arc::new(fs.clone()), Path::new(DIR), None).unwrap();
    init_generation(&store, &start, T0).unwrap();
    let w = LogWriter::open_with(
        store,
        WriterConfig::default(),
        Some([3; 16]),
        Duration::ZERO,
        T0,
        StartOptions {
            generation: Some(start),
            ..StartOptions::default()
        },
    )
    .unwrap();
    assert!(w.fault().is_none(), "{:?}", w.fault());
    assert_eq!(w.start_report().rule, StartRule::FirstStart);
    let log = Log::start(w, Arc::new(SystemClock::default())).unwrap();
    let alias = Item::from(Entry::Alias {
        id: 1,
        name: "hall".into(),
    });
    let ack = log.submit(vec![alias]).unwrap().wait().unwrap();
    assert_eq!(
        ack.first,
        Position {
            generation: 1,
            sequence: 1
        }
    );
    let mut cfg = ReaderConfig::new(
        DIR,
        Arc::new(fs.clone()),
        Arc::new(SystemClock::default()),
        Some([3; 16]),
        [9; 16],
    );
    cfg.set_aside = p.record.set_aside();
    let mut reader = LogReader::open(cfg).unwrap();
    let read: Vec<(u32, u64)> = reader
        .refresh()
        .unwrap()
        .events
        .into_iter()
        .filter_map(|e| match e {
            ReadEvent::Batch(b) => Some((b.first.generation, b.first.sequence)),
            _ => None,
        })
        .collect();
    assert_eq!(read, vec![(0, 1), (0, 2), (0, 3), (0, 4), (0, 5), (1, 1)]);
    reader.close().unwrap();
    log.shutdown().unwrap();
}
