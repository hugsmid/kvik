//! A corruption seen: the value of `0x24` field 5 and `0x25` fields 12 and 13 (`format.md` A.14).

use kvik_log::manifest::RecordPosition;

use crate::desc::FileRef;
use crate::fields::{position_bytes, position_of, u64_of};

/// One corruption, as an acknowledgement names it seen.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Corruption {
    /// A finding of a file: the file and the epoch of the quarantine record naming this finding.
    File {
        /// The file.
        file: FileRef,
        /// The quarantine record's epoch.
        epoch: u64,
    },
    /// A lost range, by its loss's identity.
    Loss(RecordPosition),
    /// A manifest record, by its epoch.
    Record(u64),
}

impl Corruption {
    /// Its 24 bytes.
    pub fn encode(&self) -> [u8; 24] {
        let mut v = [0u8; 24];
        match *self {
            Self::File { file, epoch } => {
                v[0] = 1;
                v[4] = file.kind;
                v[8..16].copy_from_slice(&file.file_id.to_le_bytes());
                v[16..].copy_from_slice(&epoch.to_le_bytes());
            }
            Self::Loss(p) => {
                v[0] = 2;
                v[4..16].copy_from_slice(&position_bytes(p));
            }
            Self::Record(e) => {
                v[0] = 3;
                v[4..12].copy_from_slice(&e.to_le_bytes());
            }
        }
        v
    }

    /// Decodes 24 bytes; reserved bytes must be zero.
    pub fn decode(v: &[u8]) -> Result<Self, &'static str> {
        if v.len() != 24 {
            return Err("a corruption seen not 24 bytes");
        }
        let zero = |r: std::ops::Range<usize>| v[r].iter().all(|b| *b == 0);
        if !zero(1..4) {
            return Err("reserved bytes of a corruption seen not zero");
        }
        let c = match v[0] {
            1 if zero(5..8) => Self::File {
                file: FileRef {
                    kind: v[4],
                    file_id: u64_of(&v[8..16]).unwrap_or_default(),
                },
                epoch: u64_of(&v[16..]).unwrap_or_default(),
            },
            2 if zero(16..24) => Self::Loss(position_of(&v[4..16]).unwrap_or_default()),
            3 if zero(12..24) => Self::Record(u64_of(&v[4..12]).unwrap_or_default()),
            1..=3 => return Err("reserved bytes of a corruption seen not zero"),
            _ => return Err("an unknown kind of corruption seen"),
        };
        Ok(c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_kind_of_corruption_round_trips_in_24_bytes() {
        for c in [
            Corruption::File {
                file: FileRef {
                    kind: 2,
                    file_id: 7,
                },
                epoch: 9,
            },
            Corruption::Loss((1, 5)),
            Corruption::Record(12),
        ] {
            assert_eq!(Corruption::decode(&c.encode()), Ok(c));
        }
        let mut b = Corruption::Record(1).encode();
        b[20] = 1;
        assert!(Corruption::decode(&b).is_err());
        b = Corruption::Record(1).encode();
        b[0] = 4;
        assert!(Corruption::decode(&b).is_err());
    }
}
