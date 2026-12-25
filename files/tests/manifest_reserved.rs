//! Record types and fields kept for a later version (`format.md` A.14, Kept for a later version; Q-13538): both parsers
//! refuse them by number, and a rebuild refuses a manifest that holds one instead of leaving the record out.

mod support;

use kvik_files::appender::{Appender, OpenError};
use kvik_files::desc::FileClass;
use kvik_files::image::{ReadError, read};
use kvik_files::rebuild::{Finality, RebuildManifestError, rebuild_manifest};
use kvik_files::record::{Body, Publish, Record, RecordError, record_type};
use kvik_files::restore::RestoreRecord;
use kvik_log::block::{BLOCK_HEADER_LEN, encode_block};
use kvik_log::manifest::{ManifestError, read_manifest};
use kvik_log::mark::ResetStamp;
use kvik_log::{Element, FormatError};
use support::rebuild::*;
use support::*;

const JOINED: u8 = 0x2C;
const SNAPSHOT: u8 = 0x2D;

const PUBLISH_FROM_LOG: Element = Element::Field {
    entry_type: record_type::PUBLISH,
    field: 4,
};
const RESTORE_PART: Element = Element::Field {
    entry_type: record_type::RESTORE,
    field: 19,
};

/// A record of type `t` at `epoch` with `fields`.
fn raw(t: u8, epoch: u64, fields: &[(u16, &[u8])]) -> Vec<u8> {
    let mut body = epoch.to_le_bytes().to_vec();
    body.resize(24, 0);
    push(&mut body, fields);
    block(t, &body)
}

fn block(t: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    encode_block(t, 0, body, &mut out).unwrap();
    out
}

fn push(body: &mut Vec<u8>, fields: &[(u16, &[u8])]) {
    for (id, v) in fields {
        body.resize(body.len().next_multiple_of(4), 0);
        body.extend_from_slice(&id.to_le_bytes());
        body.extend_from_slice(&u16::try_from(v.len()).unwrap().to_le_bytes());
        body.extend_from_slice(v);
    }
}

fn body_of(b: &[u8]) -> &[u8] {
    let len = u32::from_le_bytes(b[4..8].try_into().unwrap()) as usize;
    &b[BLOCK_HEADER_LEN..BLOCK_HEADER_LEN + len]
}

/// `r` with one more field, checksums included.
fn with_field(r: &Record, id: u16, v: &[u8]) -> Vec<u8> {
    let b = r.encode().unwrap();
    let mut body = body_of(&b).to_vec();
    push(&mut body, &[(id, v)]);
    block(b[0], &body)
}

fn files_verdict(b: &[u8]) -> Result<Record, RecordError> {
    Record::decode(b[0], false, body_of(b))
}

fn log_verdict(b: &[u8]) -> Option<Element> {
    let m = [manifest_bytes(&[]), b.to_vec()].concat();
    match read_manifest(&m, &STORE_ID) {
        Err(ManifestError::Unsupported(FormatError::Unsupported {
            element,
            offset: 64,
        })) => Some(element),
        _ => None,
    }
}

fn image_verdict(m: &[u8]) -> Option<Element> {
    match read(m, &STORE_ID) {
        Err(ReadError::Unsupported(FormatError::Unsupported { element, .. })) => Some(element),
        _ => None,
    }
}

fn publish(epoch: u64) -> Record {
    let body = Body::Publish(Publish {
        published: vec![compacted(90, FileClass::Current, (1, 10), &[seg_ref(1)])],
        ..Publish::default()
    });
    Record::new(epoch, 0, T0, body)
}

fn restore(epoch: u64) -> Record {
    let r = RestoreRecord {
        generation: 1,
        stamp: ResetStamp {
            sequence: 1,
            nonce: 9,
        },
        source_generation: 0,
        restored_end: (0, 10),
        carried_ends: vec![],
        losses: vec![],
        acknowledgements: vec![],
        entry_losses: vec![],
        files: vec![],
        file_losses: vec![],
        file_loss_acks: vec![],
        log_loss_acks: Vec::new(),
        drill: false,
    };
    Record::new(epoch, 1, T0, r.to_body())
}

/// The four shapes at `epoch`, each with the element both parsers name.
fn shapes(epoch: u64) -> [(Vec<u8>, Element); 4] {
    [
        (
            raw(JOINED, epoch, &[(1, &[0; 8])]),
            Element::BlockType(JOINED),
        ),
        (
            raw(SNAPSHOT, epoch, &[(1, &[0; 8])]),
            Element::BlockType(SNAPSHOT),
        ),
        (with_field(&publish(epoch), 4, &[0; 8]), PUBLISH_FROM_LOG),
        (with_field(&restore(epoch), 19, &[0; 8]), RESTORE_PART),
    ]
}

#[test]
fn the_record_types_0x2c_and_0x2d_are_a_version_refusal_in_both_parsers() {
    for t in [JOINED, SNAPSHOT] {
        let refused = Element::BlockType(t);
        for fields in [&[][..], &[(1, &[7; 12][..]), (0x8001, &[1][..])]] {
            let b = raw(t, 2, fields);
            assert_eq!(log_verdict(&b), Some(refused));
            assert_eq!(files_verdict(&b), Err(RecordError::Unsupported(refused)));
        }
        // A body that is no field list is still named by its type in the parser of whole records.
        for body in [&[0xFF; 40][..], &[]] {
            assert_eq!(
                Record::decode(t, false, body),
                Err(RecordError::Unsupported(refused))
            );
        }
    }
}

#[test]
fn field_4_of_a_publish_record_and_field_19_of_a_restore_record_are_a_version_refusal_in_both_parsers()
 {
    for (r, field, refused) in [
        (publish(2), 4, PUBLISH_FROM_LOG),
        (restore(2), 19, RESTORE_PART),
    ] {
        let whole = r.encode().unwrap();
        assert_eq!(log_verdict(&whole), None);
        assert_eq!(files_verdict(&whole).as_ref(), Ok(&r));
        for v in [&[][..], &[1, 0, 0, 0, 2, 0, 0, 0]] {
            let b = with_field(&r, field, v);
            assert_eq!(log_verdict(&b), Some(refused));
            assert_eq!(files_verdict(&b), Err(RecordError::Unsupported(refused)));
        }
    }
}

/// No byte or path changes, and neither a rebuild nor the appender takes the manifest.
fn assert_not_rebuilt(bytes: &[u8], h: &History, refused: Element) {
    let fs = fs_with(bytes);
    let paths = fs.paths();
    let r = rebuild_manifest(
        &fs,
        &dir(),
        STORE_ID,
        state(h),
        &FakeVerifier::default(),
        Finality::Final,
        NOW,
    );
    match r {
        Err(RebuildManifestError::Read(ReadError::Unsupported(FormatError::Unsupported {
            element,
            ..
        }))) => assert_eq!(element, refused),
        other => panic!("{refused}: {:?}", other.err()),
    }
    match Appender::open(&fs, &dir(), STORE_ID, 0) {
        Err(OpenError::Read(ReadError::Unsupported(FormatError::Unsupported {
            element, ..
        }))) => assert_eq!(element, refused),
        other => panic!("{refused}: {:?}", other.err()),
    }
    assert_eq!(fs.read(&manifest_path()).unwrap(), bytes);
    assert_eq!(fs.paths(), paths);
}

#[test]
fn rebuild_manifest_refuses_a_manifest_holding_a_reserved_record_and_writes_nothing() {
    let h = store();
    let next = h.records.last().unwrap().epoch + 1;
    for (b, refused) in shapes(next) {
        let clean = [manifest_bytes(&h.records), b].concat();
        let mut damaged = clean.clone();
        corrupt_record(&mut damaged, &h.records, 1);
        for bytes in [clean, damaged] {
            assert_not_rebuilt(&bytes, &h, refused);
        }
    }
}

/// Q-13539: the valid record of a run of two is what refuses.
#[test]
fn a_snapshot_run_with_one_record_damaged_is_still_refused() {
    let h = store();
    let part = |e| raw(SNAPSHOT, e, &[(1, &[0; 8])]);
    let first = part(1);
    let tail: Vec<u8> = (3..6)
        .flat_map(|e| Record::new(e, 0, T0, Body::Empty).encode().unwrap())
        .collect();
    let whole = [manifest_bytes(&[]), first.clone(), part(2), tail].concat();
    for at in [64, 64 + first.len()] {
        let mut m = whole.clone();
        // A bit of the body, under its checksum.
        m[at + BLOCK_HEADER_LEN + 9] ^= 1;
        assert_eq!(image_verdict(&m), Some(Element::BlockType(SNAPSHOT)));
        assert_not_rebuilt(&m, &h, Element::BlockType(SNAPSHOT));
    }
}
