//! A claim as a restore puts it, sealed under the test envelope.

use std::collections::BTreeMap;

use kvik_backup::claim;
use kvik_backup::fake::TestEnvelope;
use kvik_backup::keys::{ClaimMarker, Keys};

/// The object of generation `generation`'s claim in store `id` under `key`.
pub fn sealed_claim(id: [u8; 16], key: [u8; 32], generation: u32, nonce: u64) -> Vec<u8> {
    let marker = ClaimMarker { generation, nonce };
    claim::seal(&TestEnvelope::new(key), &Keys::new(id), &marker).unwrap()
}

/// The claim of `generation` in `objects`, opened.
pub fn claim_in(
    objects: &BTreeMap<String, Vec<u8>>,
    id: [u8; 16],
    key: [u8; 32],
    generation: u32,
) -> ClaimMarker {
    let keys = Keys::new(id);
    let object = &objects[&keys.claim(generation)];
    claim::open(&TestEnvelope::new(key), &keys, generation, object).expect("a claim that opens")
}
