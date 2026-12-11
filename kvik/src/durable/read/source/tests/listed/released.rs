//! A planned read whose segment is released and unlinked after planning (Q-7881).

use std::path::Path;

use kvik_files::appender::{Appender, Opened};
use kvik_files::desc::{FileClass, FileDescription, kind};
use kvik_files::residence::{RELEASED_NO_COPY, Residence};
use kvik_log::batch::SegmentIdentity;
use kvik_log::fs::Fs;
use kvik_log::name::SegmentName;
use kvik_log::reader::{Wanted, Within};

use super::listed_store;
use crate::durable::read::cache::{LEAST_MEMORY, Sizes};
use crate::durable::read::source::tests::reader_with;
use crate::env::MemFs;
use crate::error::QueryError;

/// Records `victims` released and unlinks them, as a release does after a planned read has planned over them.
fn release(fs: &MemFs, dir: &Path, victims: &[SegmentName]) {
    let log = dir.join("log");
    let store_id = kvik_log::store::read_descriptor(fs, dir).unwrap().store_id;
    let segments: Vec<_> = victims
        .iter()
        .map(|n| {
            let id = SegmentIdentity {
                store_id,
                generation: n.generation,
                file_id: n.file_id,
            };
            let file = kvik_log::writer::describe_sealed(fs, &log, &id).unwrap();
            let (first, last) = file.sequences.unwrap();
            FileDescription {
                kind: kind::LOG_SEGMENT,
                class: FileClass::None,
                generation: n.generation,
                file_id: n.file_id,
                range: Some(((n.generation, first), (n.generation, last))),
                hash: file.sha256,
                inputs: Vec::new(),
            }
        })
        .collect();
    let Opened::Ready(mut a) = Appender::open(fs, dir, store_id, 0).unwrap() else {
        panic!("a corrupt manifest");
    };
    let residence = Residence {
        segments,
        residence: RELEASED_NO_COPY,
    };
    a.append(residence.to_body(), 12).unwrap();
    for n in victims {
        fs.remove_file(&log.join(n.to_string())).unwrap();
    }
}

#[test]
fn a_planned_read_whose_segment_is_released_after_planning_ends_cut_expired() {
    let (mut rig, ids) = listed_store("listed-released");
    rig.shut();
    let mut sealed: Vec<SegmentName> = rig
        .fs
        .read_dir(&rig.dir.join("log"))
        .unwrap()
        .into_iter()
        .filter_map(|e| SegmentName::parse(&e.name).filter(|n| n.sealed))
        .collect();
    sealed.sort_by_key(|n| n.file_id);

    let reader = reader_with(&rig.env, &rig.dir, Sizes::of(LEAST_MEMORY));
    let (fs, dir, victims) = (rig.fs.clone(), rig.dir.clone(), sealed.clone());
    *reader.after_plan.0.lock().unwrap() = Some(Box::new(move || release(&fs, &dir, &victims)));
    let v = reader.snapshot().unwrap();
    let wanted = [Wanted {
        series_id: ids[0].0,
        from: i64::MIN,
        to: i64::MAX,
    }];
    let got = reader.log_within(&v, &wanted, Within::default());
    assert!(matches!(got, Err(QueryError::CutExpired)), "{got:?}");
}
