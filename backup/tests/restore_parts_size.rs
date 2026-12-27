//! A restore of 150,000 log segments, more than one block's record lists (Q-292): the real limit gives two parts.

mod support;

use std::path::Path;
use std::sync::Arc;

use kvik_backup::fake::{MemSink, TestEnvelope, block_on};
use kvik_backup::keys::Keys;
use kvik_backup::marker::Summary;
use kvik_backup::plan::{PlanMode, plan};
use kvik_backup::restore::{Prepared, RestoreDriver, Restorer, local_restore};
use kvik_files::catalogue::{Catalogue, Tier};
use kvik_files::desc::{FileClass, FileDescription, kind};
use kvik_files::record::{Body, Record};
use kvik_files::restore::{PART_BODY_MAX, PartRecord, record_bytes};
use kvik_files::tier::{CopyVerified, DeepCopy};
use kvik_log::fs::MemFs;
use support::*;

const N: u64 = 150_000;

fn segment(file_id: u64) -> FileDescription {
    FileDescription {
        kind: kind::LOG_SEGMENT,
        class: FileClass::None,
        generation: 0,
        file_id,
        range: Some(((0, file_id), (0, file_id))),
        hash: sha256(&file_id.to_le_bytes()),
        inputs: Vec::new(),
    }
}

/// One sealed-segment record that lists every segment, then a copy-verified record for each.
fn records() -> Vec<Record> {
    let listed = Body::Sealed((1..=N).map(segment).collect());
    let copies = (1..=N).map(|i| {
        CopyVerified {
            file: segment(i),
            tier: Tier::Deep,
            copy: DeepCopy {
                size: i,
                sha256: [i as u8; 32],
                restatement: 0,
            },
        }
        .to_body()
    });
    (1..)
        .zip([Body::Empty, listed].into_iter().chain(copies))
        .map(|(e, b)| Record::new(e, 0, 10, b))
        .collect()
}

fn prepare(sink: &Arc<FaultSink>, fs: &MemFs) -> Prepared {
    let mut r = Restorer::new(
        sink.clone(),
        Box::new(|_| TestEnvelope::new(KEY)),
        local(fs),
        plan,
        Box::new(|| NONCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)),
        cfg(PlanMode::Full),
    );
    block_on(r.prepare(100)).unwrap()
}

/// Only descriptions, so no segment is fetched. Each pass over the files here is one the restore of a large backup
/// makes; one inside another would be 22 thousand million steps, minutes in place of seconds.
#[test]
fn a_restore_of_150000_segments_writes_two_parts_and_the_next_one_reads_them() {
    let sink = Arc::new(FaultSink::new(MemSink::new()));
    upload_files(&*sink, &mut source(ID, 0, false));
    let records = records();
    for r in &records {
        put_record(&*sink, ID, r.epoch - 1, r);
    }
    put_marker(&*sink, ID, 0, 1, Summary::of(&records));
    let bytes = record_bytes(&Catalogue::replay(&records).unwrap());
    let keys = Keys::new(ID);

    for g in 1..=2 {
        let calls = sink.log().len();
        let fs = MemFs::new();
        let p = prepare(&sink, &fs);
        assert_eq!(
            (p.record.generation, p.record.source_generation),
            (g, g - 1)
        );
        assert_eq!(p.record.files.len() as u64, N);
        assert_eq!(p.record.restored_end, (0, N));
        let (parts, _) = manifest(&fs);
        assert_eq!(parts.len(), 2);
        let files = |r: &Record| {
            let p = PartRecord::from_body(&r.body).unwrap().unwrap();
            p.record.files.len() as u64
        };
        // A part is 88 bytes and 128 for each file, and 40 are left for the findings.
        assert_eq!(files(&parts[0]), (PART_BODY_MAX as u64 - 128) / 128);
        assert_eq!(files(&parts[0]) + files(&parts[1]), N);
        for e in 1..=2 {
            assert_eq!(sink.count("put", &keys.record(g, e)), 1);
        }
        assert_eq!(sink.count("put", &keys.record(g, 3)), 0);
        let wrote = fs
            .read(&Path::new(DIR).join(kvik_files::MANIFEST))
            .unwrap()
            .len() as u64;
        assert!((wrote..wrote + 1_000).contains(&bytes), "{bytes} {wrote}");
        // The records of generation 0 once each, then the two parts; beside them a fixed number of calls and a page
        // of a listing for every 1,000 keys.
        let calls = sink.log().len() - calls;
        let read = if g == 1 { N as usize + 2 } else { 2 };
        assert!((read..read + 700).contains(&calls), "{calls} calls");
        assert_eq!(
            local_restore(&local(&fs)).unwrap().unwrap().record,
            p.record
        );
    }
}
