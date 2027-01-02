//! How large the restore record of a restore from a catalogue's records grows (Q-13746).

use kvik_log::block::BLOCK_HEADER_LEN;
use kvik_log::header::HEADER_LEN;

use super::parts::{FINDINGS_LEN, PART_BODY_MAX, field_len};
use super::{FILE_FIXED, RestoreRecord, nested_loss};
use crate::catalogue::{Catalogue, FileEntry};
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

/// What the loss a restore writes for a run of a segment with no copy takes (Q-13889): fields 1 to 9 and 13.
const RUN_LOSS: usize =
    field_len(3 * field_len(12) + 4 * field_len(8) + field_len(1) + 2 * field_len(16));

/// The most bytes the live log segment `e` takes in a restore record: as a file, or with no copy as one loss.
pub fn segment_entry_bytes(e: &FileEntry) -> u64 {
    let copy = e.deep.as_ref().map_or(0, |d| d.restatement);
    let restated = match e.restatement.max(copy) {
        0 => 0,
        _ => field_len(16),
    };
    let entry = field_len(FILE_FIXED + e.description.encoded_len()) + restated;
    match e.deep {
        None => entry.max(RUN_LOSS) as u64,
        Some(_) => entry as u64,
    }
}

/// At least the bytes of the `MANIFEST` that a restore from the records of `c` writes: its header and its restore
/// record, in as many parts as that takes. Every live log segment counts, copied to the bucket yet or not, and each
/// recorded loss counts one run more of a segment with no copy: a run no loss holds starts its segment or goes on past
/// the end of a loss.
pub fn record_bytes(c: &Catalogue) -> u64 {
    let live = c.live();
    let segments = live.filter(|e| e.description.kind == kind::LOG_SEGMENT);
    record_bytes_with(c, segments.map(segment_entry_bytes).sum())
}

/// [`record_bytes`], with `segments` the sum of [`segment_entry_bytes`] over the live log segments of `c`.
pub fn record_bytes_with(c: &Catalogue, segments: u64) -> u64 {
    let read = c.restores().last();
    let ends = read.map_or(0, |r: &RestoreRecord| r.carried_ends.len() + 1);
    let entry_losses = read.into_iter().flat_map(|r| &r.entry_losses);
    let losses = c.losses().filter_map(|l| l.log.as_ref());
    let file_losses = c.losses().flat_map(|l| c.still_lost(l));
    let others: u64 = entry_losses
        .map(|l| field_len(nested_loss(l).len()))
        .chain(losses.map(|l| field_len(nested_loss(l).len()) + field_len(12) + RUN_LOSS))
        .chain(file_losses.map(|f| field_len(nested_loss(&f.record).len()) + field_len(20)))
        .chain(c.closings().map(|_| field_len(36)))
        .chain((0..ends).map(|_| field_len(16)))
        .map(|n| n as u64)
        .sum();
    HEADER_LEN as u64 + in_parts(segments + others, PART_BODY_MAX)
}

/// At least the bytes of the records that hold `entries` bytes of entries, each body at most `max`.
fn in_parts(entries: u64, max: usize) -> u64 {
    // Any two parts that follow each other hold more than one part's entries, since the second was begun for want of
    // room.
    let parts = 1 + 2 * entries / (max - PART_FIXED) as u64;
    entries + parts * PART_FIXED as u64
}

#[cfg(test)]
mod tests {
    use kvik_log::mark::ResetStamp;
    use kvik_log::setaside::RestoredEnd;

    use super::*;
    use crate::catalogue::Tier;
    use crate::desc::{FileClass, FileDescription, FileRef};
    use crate::record::{Body, Record};
    use crate::restore::RestoredFile;
    use crate::tier::DeepCopy;

    /// `files` compacted files of 40 inputs each, so that an entry is long beside what a part takes for itself.
    fn restored(ends: u32, files: u64) -> RestoreRecord {
        let file = |i: u64| RestoredFile {
            description: FileDescription {
                kind: kind::COMPACTED,
                class: FileClass::Current,
                generation: 0,
                file_id: 1_000 + i,
                range: Some(((0, i), (0, i))),
                hash: [7; 32],
                inputs: (0..40)
                    .map(|n| FileRef {
                        kind: kind::LOG_SEGMENT,
                        file_id: i * 40 + n,
                    })
                    .collect(),
            },
            tier: Tier::Hot,
            copy: DeepCopy {
                size: 1,
                sha256: [8; 32],
                restatement: 0,
            },
        };
        RestoreRecord {
            generation: ends + 1,
            stamp: ResetStamp {
                sequence: 1,
                nonce: 9,
            },
            source_generation: ends,
            restored_end: (ends, files.max(1)),
            carried_ends: (1..=ends)
                .rev()
                .map(|generation| RestoredEnd {
                    generation,
                    end: (generation - 1, 1),
                })
                .collect(),
            losses: Vec::new(),
            acknowledgements: Vec::new(),
            entry_losses: Vec::new(),
            files: (1..=files).map(file).collect(),
            file_losses: Vec::new(),
            file_loss_acks: Vec::new(),
            log_loss_acks: Vec::new(),
            drill: false,
        }
    }

    #[test]
    fn the_next_restore_carries_the_ends_of_the_last_one_and_its_own() {
        let bytes = |r: Option<RestoreRecord>| {
            let records = r.map(|r| Record::new(1, r.generation, 0, r.to_body()));
            record_bytes(&Catalogue::replay(&records).unwrap())
        };
        let none = bytes(None);
        assert_eq!(none, (HEADER_LEN + PART_FIXED) as u64);
        for ends in 0..4 {
            let carried = (u64::from(ends) + 1) * field_len(16) as u64;
            assert_eq!(bytes(Some(restored(ends, 0))), none + carried, "{ends}");
        }
    }

    /// Parts little more than half full, the most there can be, included.
    #[test]
    fn the_bytes_of_many_parts_are_never_below_what_they_take_whatever_room_a_part_has() {
        let r = restored(0, 20);
        let entry = field_len(FILE_FIXED + r.files[0].description.encoded_len());
        let mut most = 0;
        for max in (PART_FIXED + entry..PART_FIXED + 4 * entry).step_by(4) {
            let bodies = r.to_bodies(max);
            most = most.max(bodies.len());
            let written: usize = (1..)
                .zip(bodies)
                .map(|(e, b)| Record::new(e, 1, 0, b).encode().unwrap().len())
                .sum();
            let bound = in_parts(20 * entry as u64, max);
            assert!(bound >= written as u64, "{bound} for {written} at {max}");
        }
        assert_eq!(most, 20, "one entry a part");
    }

    /// By the entry's own restatement or by its copy's, whichever a restore writes.
    #[test]
    fn a_restated_segment_takes_its_restatement_beside_its_entry() {
        let d = FileDescription {
            kind: kind::LOG_SEGMENT,
            class: FileClass::None,
            inputs: Vec::new(),
            ..restored(0, 1).files[0].description.clone()
        };
        let records = [Record::new(1, 0, 0, Body::Sealed(vec![d.clone()]))];
        let c = Catalogue::replay(&records).unwrap();
        let mut e = c.file(d.file_ref()).unwrap().clone();
        assert_eq!(segment_entry_bytes(&e), RUN_LOSS as u64);
        let copy = |restatement| DeepCopy {
            size: 1,
            sha256: [8; 32],
            restatement,
        };
        e.deep = Some(copy(0));
        let plain = segment_entry_bytes(&e);
        assert!(plain < RUN_LOSS as u64);
        e.restatement = 1;
        assert_eq!(segment_entry_bytes(&e), plain + field_len(16) as u64);
        e.restatement = 0;
        e.deep = Some(copy(1));
        assert_eq!(segment_entry_bytes(&e), plain + field_len(16) as u64);
    }
}
