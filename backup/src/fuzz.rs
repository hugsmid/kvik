//! The entry point of the `uploaded` fuzz target (`backup/fuzz`), also run by the stable test suite.

use kvik_files::desc::{FileClass, FileDescription, kind};
use kvik_log::block::encode_block;
use kvik_log::crc::crc32c;

use crate::keys::{ClaimMarker, Keys, ObjectName};
use crate::marker::Marker;
use crate::uploaded::{PREVIOUS_LEN, UploadedRecord};

/// The store id object keys are read under.
pub const STORE_ID: [u8; 16] = [0xa5; 16];

/// Feeds `data` to the decoders behind the envelope (`format.md` A.17): an uploaded record, a last-uploaded marker
/// and a claim marker, each as it is and with its checksums made valid, and an object key. Whatever decodes must
/// encode to bytes that decode to the same value. Panics only if a check fails; never for any input.
pub fn decode_uploaded(data: &[u8]) {
    record(data);
    if let (Some((head, body)), Some(previous)) =
        (data.split_first_chunk::<10>(), data.get(..PREVIOUS_LEN))
    {
        let mut framed = previous.to_vec();
        // Type 0 frames no block.
        if encode_block(head[8], head[9] & 1, body, &mut framed).is_ok() {
            record(&framed);
        }
    }
    marker(data);
    if let Some(b) = data.get(..56) {
        let mut b = b.to_vec();
        b.extend_from_slice(&crc32c(&b).to_le_bytes());
        marker(&b);
    }
    if let Some(c) = ClaimMarker::decode(data) {
        assert_eq!(c.encode(), data);
    }
    if let Ok(s) = std::str::from_utf8(data) {
        let _ = Keys::store_id_of(s);
        key(s);
        let k = Keys::new(STORE_ID);
        key(&format!("{}{s}", k.store().trim_end_matches("STORE")));
    }
}

fn record(b: &[u8]) {
    if let Ok(r) = UploadedRecord::decode(b)
        && let Ok(again) = r.encode()
    {
        assert_eq!(UploadedRecord::decode(&again), Ok(r));
    }
}

fn marker(b: &[u8]) {
    if let Ok(m) = Marker::decode(b) {
        assert_eq!(m.encode(), b);
    }
}

/// A key that names an object is the key of that object.
fn key(s: &str) {
    let k = Keys::new(STORE_ID);
    let again = match k.parse(s) {
        None => return,
        Some(ObjectName::Store) => k.store(),
        Some(ObjectName::Probe) => k.probe(),
        Some(ObjectName::ChecksumProbe(n)) => k.checksum_probe(n),
        Some(ObjectName::Claim(g)) => k.claim(g),
        Some(ObjectName::Record { generation, epoch }) => k.record(generation, epoch),
        Some(ObjectName::Marker {
            generation,
            sequence,
        }) => k.marker(generation, sequence),
        Some(ObjectName::File {
            file,
            generation,
            restatement,
        }) => {
            assert!(restatement == 0 || file.kind == kind::LOG_SEGMENT);
            let d = FileDescription {
                kind: file.kind,
                class: FileClass::None,
                generation,
                file_id: file.file_id,
                range: None,
                hash: [0; 32],
                inputs: Vec::new(),
            };
            k.file(&d, restatement)
        }
    };
    assert_eq!(again, s, "one key per object");
}
