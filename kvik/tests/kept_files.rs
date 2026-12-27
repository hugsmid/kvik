//! The kept single files of format version 1 (`format.md` A.3; Q-13276): read and written by the current code, byte
//! for byte. Nothing here writes to the tree; a file that is missing or differs fails with the bytes expected.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::PathBuf;

use kvik_backup::marker::{Marker, Summary};
use kvik_backup::uploaded::UploadedRecord;
use kvik_files::desc::{FileClass, FileDescription, FileRef, kind};
use kvik_files::layout::CompactedLayout;
use kvik_files::record::{Body, Publish, Record};
use kvik_log::cursor::{
    self, CHECKPOINT_BLOCK, Checkpoint, CheckpointFact, CheckpointInstance, CheckpointSeries,
    CheckpointState, CheckpointValue, CursorState, GateCursor, GateId, Latch, LatchState,
};
use kvik_log::lease::LeaseSlot;
use kvik_log::store::StoreDescriptor;
use kvik_log::writer::Position;
use sha2::{Digest, Sha256};

const STORE_ID: [u8; 16] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
const CREATED: i64 = 1_767_225_600_000_000_000;

const KEPT: [(&str, &str); 5] = [
    (
        "consumer.cur",
        "45fc6ede6cda563d61018e73227e4d1407436c126c8a926d225b1f2ae2d5d6c1",
    ),
    (
        "last-uploaded.marker",
        "1113cc483d124296fe0a04211f4a9e7c8869feb8aa8a2149893f08170068351e",
    ),
    (
        "reader.lease",
        "d99446ceadac3514c3843bc4dca759932a3d26eeb92981d4d57cea9426cee855",
    ),
    (
        "store.descriptor",
        "f3eafa2f6aae12f8d210cbdab35eedcd129db53e703a09cc7ad1464c5273a987",
    ),
    (
        "uploaded-record.bin",
        "b18168a9fca3b68eb910c1ccd47c38871468e3574738ae15fe5e3d4953090792",
    ),
];

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/kept")
}

fn hex(b: &[u8]) -> String {
    b.iter().fold(String::new(), |mut s, x| {
        write!(s, "{x:02x}").unwrap();
        s
    })
}

/// The bytes kept as `name`; a file that is missing or differs from `now` fails with `now` in hex.
fn kept(name: &str, now: &[u8]) -> Vec<u8> {
    let read = std::fs::read(dir().join(name)).unwrap_or_default();
    assert!(
        read == now,
        "{name}: {} bytes kept, {} encoded now, sha256 {}:\n{}",
        read.len(),
        now.len(),
        hex(&Sha256::digest(now)),
        hex(now)
    );
    read
}

fn p(sequence: u64) -> Position {
    Position {
        generation: 1,
        sequence,
    }
}

#[test]
fn every_kept_file_has_its_recorded_hash_and_no_other_file_is_there() {
    let there: BTreeSet<String> = std::fs::read_dir(dir())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    let expected = KEPT.iter().map(|(n, _)| *n).chain(["README.md"]);
    assert_eq!(there, expected.map(String::from).collect());
    for (name, hash) in KEPT {
        let b = std::fs::read(dir().join(name)).unwrap();
        assert_eq!(hex(&Sha256::digest(&b)), hash, "{name}");
    }
}

fn store_descriptor() {
    let d = StoreDescriptor {
        store_id: STORE_ID,
        created_at: CREATED,
        site_zone: "Etc/UTC".into(),
        tzdata: "2026a".into(),
        software: Some("kvik 0.1.0".into()),
    };
    let b = kept("store.descriptor", &d.encode().unwrap());
    assert_eq!(StoreDescriptor::decode(&b).unwrap(), d);
}

fn cursor_state(position: u64) -> CursorState {
    CursorState {
        consumer: "alarms".into(),
        position: p(position),
        latches: vec![
            Latch {
                funnel: 2,
                incarnation: p(3),
                emitted: p(9),
                state: LatchState::Active(true),
            },
            Latch {
                funnel: 4,
                incarnation: p(5),
                emitted: p(11),
                state: LatchState::Value(Some(2.5)),
            },
        ],
        reset: Some(p(7)),
        gate: Some(GateCursor::Transition(GateId {
            at: p(10),
            due: Some(CREATED + 60_000_000_000),
            gate: 6,
            series: 8,
        })),
    }
}

fn checkpoint() -> Checkpoint {
    Checkpoint {
        through: p(12),
        now: CREATED + 90_000_000_000,
        lost: 0,
        instances: vec![CheckpointInstance {
            gate: 6,
            series: 8,
            state: CheckpointState::Level(1),
            set_by: GateId {
                at: p(10),
                due: None,
                gate: 6,
                series: 8,
            },
            reseeded: false,
            crossed: 1,
            pending: vec![(1, CREATED + 70_000_000_000)],
            reference: Some(CheckpointValue::Num(21.5)),
            last_eval: CREATED + 80_000_000_000,
        }],
        series: vec![CheckpointSeries {
            series: 8,
            live: Some(CheckpointFact {
                t: CREATED + 30_000_000_000,
                position: p(12),
                value: CheckpointValue::Text("on".into()),
                usable: true,
                changed_at: Some(4),
            }),
            last_arrival: Some(CREATED + 31_000_000_000),
        }],
    }
}

fn consumer_cursor() {
    let mut now = cursor::encode_header(STORE_ID, 1, CREATED).to_vec();
    now.extend(cursor::encode_block(&cursor_state(12)).unwrap());
    let body = cursor::encode_checkpoint(&checkpoint()).unwrap();
    kvik_log::block::encode_block(CHECKPOINT_BLOCK, 0, &body, &mut now).unwrap();
    let first = now.len() as u64;
    now.extend(cursor::encode_block(&cursor_state(13)).unwrap());
    let b = kept("consumer.cur", &now);
    let f = cursor::decode(&b, &STORE_ID).unwrap();
    assert_eq!((f.generation, f.end), (1, b.len() as u64));
    assert_eq!(f.state, cursor_state(13));
    assert_eq!(f.checkpoint, Some(checkpoint()));
    let f = cursor::decode(&b[..first as usize], &STORE_ID).unwrap();
    assert_eq!((f.state, f.end), (cursor_state(12), first));
}

fn reader_lease() {
    let slot = LeaseSlot {
        epoch: 21,
        refresh_counter: 34,
        boot_id: [0xB0; 16],
        created_at: CREATED,
        highest_read: 55,
    };
    let b = kept("reader.lease", &slot.encode_file(STORE_ID, 1));
    assert_eq!(LeaseSlot::decode_file(&b, &STORE_ID), Some(slot));
}

fn last_uploaded_marker() {
    let m = Marker {
        generation: 1,
        sequence: 5,
        summary: Summary {
            epoch: 9,
            open: 4,
            read: Some((4, 8)),
        },
    };
    let b = kept("last-uploaded.marker", &m.encode());
    assert_eq!(Marker::decode(&b).unwrap(), m);
}

fn uploaded_record() {
    let desc = |kind, file_id, class, range, inputs| FileDescription {
        kind,
        class,
        generation: 1,
        file_id,
        range,
        hash: [file_id as u8; 32],
        inputs,
    };
    let input = FileRef {
        kind: kind::LOG_SEGMENT,
        file_id: 3,
    };
    let u = UploadedRecord {
        previous: 8,
        record: Record {
            epoch: 9,
            generation: 1,
            written_at: CREATED,
            old_epoch: None,
            body: Body::Publish(Publish {
                published: vec![desc(
                    kind::COMPACTED,
                    7,
                    FileClass::Current,
                    Some(((1, 1), (1, 40))),
                    vec![input],
                )],
                retired: vec![desc(
                    kind::COMPACTED,
                    5,
                    FileClass::Current,
                    Some(((1, 1), (1, 20))),
                    vec![input],
                )],
                layouts: vec![CompactedLayout {
                    file_id: 7,
                    level: 0,
                    period_start: CREATED,
                    period_len: 86_400_000_000_000,
                    run_id: 7,
                    run_count: 1,
                    min_t: CREATED,
                    max_reach: CREATED + 1,
                    first_commit_time: CREATED + 2,
                    last_commit_time: CREATED + 3,
                    fact_count: 39,
                    positions: vec![(1, 40)],
                    has_entries: true,
                    has_set_aside: false,
                    complete: true,
                    name_range: None,
                }],
                left_out: Vec::new(),
            }),
            ignorable: Vec::new(),
        },
    };
    let b = kept("uploaded-record.bin", &u.encode().unwrap());
    assert_eq!(UploadedRecord::decode(&b).unwrap(), u);
}

#[test]
fn each_kept_file_decodes_to_what_it_shows_and_encodes_to_the_same_bytes() {
    let checks = [
        store_descriptor,
        consumer_cursor,
        reader_lease,
        last_uploaded_marker,
        uploaded_record,
    ];
    let failed: Vec<String> = checks
        .into_iter()
        .filter_map(|c| std::panic::catch_unwind(c).err())
        .map(|e| e.downcast_ref::<String>().cloned().unwrap_or_default())
        .collect();
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}
