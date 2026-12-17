//! Publish record `0x21` field `0x8001`, positions left out (K-3 end-the-hold design §2.1; Q-9683): ignorable, so a
//! binary without it holds the release on the count instead of refusing the manifest.

use std::collections::BTreeSet;

use crate::desc::kind;
use crate::fields;

use super::{Publish, RecordError};

/// The field id.
pub const FIELD_LEFT_OUT: u16 = 0x8001;

/// One log segment a compaction took with a gap: the positions of its seal it left out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LeftOut {
    /// The segment's generation.
    pub generation: u32,
    /// The segment's `file_id`.
    pub file_id: u64,
    /// Positions left out, at least 1.
    pub positions: u64,
}

impl LeftOut {
    /// The 24-byte field value.
    pub fn encode(&self) -> Vec<u8> {
        let mut v = Vec::with_capacity(24);
        v.extend_from_slice(&self.generation.to_le_bytes());
        v.extend_from_slice(&0u32.to_le_bytes());
        v.extend_from_slice(&self.file_id.to_le_bytes());
        v.extend_from_slice(&self.positions.to_le_bytes());
        v
    }

    fn decode(v: &[u8]) -> Result<Self, RecordError> {
        if v.len() != 24 {
            return Err(RecordError::Invalid("a left-out entry not 24 bytes"));
        }
        if fields::u32_at(v, 4) != 0 {
            return Err(RecordError::Invalid(
                "a left-out entry's reserved bytes not 0",
            ));
        }
        Ok(Self {
            generation: fields::u32_at(v, 0),
            file_id: fields::u64_at(v, 8),
            positions: fields::u64_at(v, 16),
        })
    }
}

/// Every field `0x8001` of a publish record's field list, in order.
pub(super) fn decode_all(list: &[u8]) -> Result<Vec<LeftOut>, RecordError> {
    fields::iter(list)
        .filter(|(id, _)| *id == FIELD_LEFT_OUT)
        .map(|(_, v)| LeftOut::decode(v))
        .collect()
}

/// §2.1's rules: each count at least 1, strictly ascending, each segment an input of a file of field 1.
pub(super) fn check(p: &Publish) -> Result<(), &'static str> {
    if p.left_out.iter().any(|e| e.positions == 0) {
        return Err("a left-out entry of no position");
    }
    if p.left_out
        .windows(2)
        .any(|w| (w[0].generation, w[0].file_id) >= (w[1].generation, w[1].file_id))
    {
        return Err("left-out entries not in strictly ascending order");
    }
    let inputs = segment_inputs(p);
    if p.left_out.iter().any(|e| !inputs.contains(&e.file_id)) {
        return Err("a left-out entry naming no input of a published file");
    }
    Ok(())
}

/// The `file_id`s of the log segments the published files name as inputs, gathered once (Q-651: `n log n` a record).
pub(crate) fn segment_inputs(p: &Publish) -> BTreeSet<u64> {
    p.published
        .iter()
        .flat_map(|d| &d.inputs)
        .filter(|r| r.kind == kind::LOG_SEGMENT)
        .map(|r| r.file_id)
        .collect()
}
