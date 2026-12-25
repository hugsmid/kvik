use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use super::{FaultOp, LogWriter, WriterConfig, create_segment};
use crate::fs::MemFs;
use crate::store::{NewStore, StoreDir};

#[test]
fn the_writer_faults_by_name_when_ids_run_out() {
    let fs = MemFs::new();
    let new = NewStore {
        store_id: [7; 16],
        created_at: 0,
        site_zone: "Etc/UTC".into(),
        tzdata: "2026a".into(),
        software: "test".into(),
    };
    let store = StoreDir::open(Arc::new(fs.clone()), Path::new("s"), Some(&new)).unwrap();
    let cfg = WriterConfig {
        segment_size: 4 << 10,
        max_batch_bytes: 2 << 10,
        relaxed_limits: true,
        ..WriterConfig::default()
    };
    let mut w = LogWriter::open(store, cfg, Some([1; 16]), Duration::ZERO, 0).unwrap();
    w.next_file_id = u64::MAX - 1;
    let req = w.segment_request(0).unwrap();
    assert_eq!(req.id.file_id, u64::MAX - 1);
    w.segment_created(create_segment(&fs, &req, &w.halt()));
    w.ahead = None;
    assert_eq!(w.segment_request(0), None);
    let f = w.fault().expect("a fault");
    assert_eq!(f.op, FaultOp::Create);
    assert!(f.path.ends_with("00000000-ffffffffffffffff.open"));
    assert_eq!(f.message, "no file id is left for a new segment");
    assert_eq!(w.segment_request(0), None);
}
