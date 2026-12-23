//! How large the restore record of a restore from a catalogue's records grows (Q-13746).

use kvik_log::block::BLOCK_HEADER_LEN;
use kvik_log::header::HEADER_LEN;

use super::parts::{FINDINGS_LEN, PART_BODY_MAX, field_len};
use super::{FILE_FIXED, RestoreRecord, nested_loss};
use crate::catalogue::Catalogue;
use crate::desc::kind;
use crate::record::RECORD_PREFIX;

/// What a part takes beside the entries of its repeated fields: its block's header and padding, the prefix, fields 1 to
/// 4, 10 and 19, and the findings.
const PART_FIXED: usize = BLOCK_HEADER_LEN
    + 8
    + RECORD_PREFIX
    + field_len(4)
    + field_len(16)
    + field_len(4)
    + field_len(12)
    + field_len(0)
    + field_len(8)
    + FINDINGS_LEN;

/// At least the bytes of the `MANIFEST` that a restore from the records of `c` writes: its header and its restore
/// record, in as many parts as that takes. Every live log segment counts, copied to the bucket yet or not.
pub fn record_bytes(c: &Catalogue) -> u64 {
    let read = c.restores().last();
    let ends = read.map_or(0, |r: &RestoreRecord| r.carried_ends.len() + 1);
    let entry_losses = read.into_iter().flat_map(|r| &r.entry_losses);
    let losses = c.losses().filter_map(|l| l.log.as_ref());
    let file_losses = c.losses().flat_map(|l| c.still_lost(l));
    let files = c
        .live()
        .filter(|e| e.description.kind == kind::LOG_SEGMENT)
        .map(|e| {
            let copy = e.deep.as_ref().map_or(0, |d| d.restatement);
            let restated = match e.restatement.max(copy) {
                0 => 0,
                _ => field_len(16),
            };
            field_len(FILE_FIXED + e.description.encoded_len()) + restated
        });
    let entries: u64 = files
        .chain(
            entry_losses
                .chain(losses)
                .map(|l| field_len(nested_loss(l).len())),
        )
        .chain(file_losses.map(|f| field_len(nested_loss(&f.record).len()) + field_len(20)))
        .chain(c.closings().map(|_| field_len(36)))
        .chain((0..ends).map(|_| field_len(16)))
        .map(|n| n as u64)
        .sum();
    // Any two parts that follow each other hold more than one part's entries, since the second was begun for want of
    // room.
    let parts = 1 + 2 * entries / (PART_BODY_MAX - PART_FIXED) as u64;
    HEADER_LEN as u64 + entries + parts * PART_FIXED as u64
}
