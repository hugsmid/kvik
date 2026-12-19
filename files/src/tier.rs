//! Copies in other tiers (`spec.md` §8 Hashes): the copy-verified record (`0x27`, `format.md` A.14) as a typed view
//! over `Body::Other`, and its codec.

use kvik_log::Element;

use crate::catalogue::Tier;
use crate::desc::FileDescription;
use crate::fields::u64_of;
use crate::record::{Body, RecordError, record_type};

/// A verified copy in the deep tier: the object's size and SHA-256 as the bucket reported them (ciphertext).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeepCopy {
    /// The object's size.
    pub size: u64,
    /// The object's SHA-256, as reported.
    pub sha256: [u8; 32],
    /// The restatement of the file the object holds (self-repair A2.11); 0 until a rebuild in place.
    pub restatement: u32,
}

/// A copy-verified record (`0x27`): `file` has a verified copy in `tier`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyVerified {
    /// The file, described in full as every record naming a file does (`spec.md` §7 Manifest; Q-281).
    pub file: FileDescription,
    /// The tier holding the copy.
    pub tier: Tier,
    /// The copy.
    pub copy: DeepCopy,
}

/// A tier's code in a record field (`format.md` A.14): 1 hot, 2 cold, 3 deep.
pub fn tier_code(t: Tier) -> u8 {
    match t {
        Tier::Hot => 1,
        Tier::Cold => 2,
        Tier::Deep => 3,
    }
}

/// The tier a record field's code names.
pub fn tier_of(code: u8) -> Option<Tier> {
    match code {
        1 => Some(Tier::Hot),
        2 => Some(Tier::Cold),
        3 => Some(Tier::Deep),
        _ => None,
    }
}

impl CopyVerified {
    /// The record body, fields in ascending id order (`format.md` A.14 `0x27`).
    pub fn to_body(&self) -> Body {
        Body::Other {
            record_type: record_type::TIER_MOVE,
            skippable: false,
            fields: [
                (1, self.file.encode()),
                (2, vec![tier_code(self.tier)]),
                (3, self.copy.size.to_le_bytes().to_vec()),
                (4, self.copy.sha256.to_vec()),
            ]
            .into_iter()
            // Field 5 present exactly when not zero and the tier is deep (Q-11842), so a record written before it is canonical as it stands (F-8).
            .chain(
                (self.copy.restatement != 0 && self.tier == Tier::Deep)
                    .then(|| (5, self.copy.restatement.to_le_bytes().to_vec())),
            )
            .collect(),
        }
    }

    /// The copy-verified record `b` holds; `None` if `b` is not a `0x27`. Fields from `0x8000` are ignorable.
    pub fn from_body(b: &Body) -> Option<Result<Self, RecordError>> {
        match b {
            Body::Other {
                record_type: record_type::TIER_MOVE,
                fields,
                ..
            } => Some(decode(fields)),
            _ => None,
        }
    }
}

fn decode(fields: &[(u16, Vec<u8>)]) -> Result<CopyVerified, RecordError> {
    let mut v: [Option<&[u8]>; 5] = [None; 5];
    for (id, value) in fields {
        match id {
            1..=5 => {
                let slot = &mut v[usize::from(*id) - 1];
                if slot.is_some() {
                    return Err(RecordError::Invalid("a field appears twice"));
                }
                *slot = Some(value);
            }
            0x8000.. => {}
            _ => {
                return Err(RecordError::Unsupported(Element::Field {
                    entry_type: record_type::TIER_MOVE,
                    field: *id,
                }));
            }
        }
    }
    let [Some(file), Some(tier), Some(size), Some(sha), restatement] = v else {
        return Err(RecordError::Invalid("a required field is missing"));
    };
    let file = FileDescription::decode(file).map_err(RecordError::Invalid)?;
    let tier = match tier {
        [c] => tier_of(*c).ok_or(RecordError::Invalid("a tier out of range"))?,
        _ => return Err(RecordError::Invalid("a tier not 1 byte")),
    };
    let size = u64_of(size).ok_or(RecordError::Invalid("a size not 8 bytes"))?;
    let sha256: [u8; 32] = sha
        .try_into()
        .map_err(|_| RecordError::Invalid("a hash not 32 bytes"))?;
    let restatement = match restatement {
        None => 0,
        Some(_) if tier != Tier::Deep => {
            return Err(RecordError::Invalid("a restatement on a copy not deep"));
        }
        Some(r) => match <[u8; 4]>::try_from(r).map(u32::from_le_bytes) {
            Ok(0) => return Err(RecordError::Invalid("a restatement field of 0")),
            Ok(n) => n,
            Err(_) => return Err(RecordError::Invalid("a restatement not 4 bytes")),
        },
    };
    Ok(CopyVerified {
        file,
        tier,
        copy: DeepCopy {
            size,
            sha256,
            restatement,
        },
    })
}

/// A TIER GONE record (`0x2A`, Q-8194): the operator declared a local tier's path gone (`replace_cold`, `spec.md` §8
/// Residence). Every file residing there is damaged with that tier failed, and no file keeps a copy there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TierGone {
    /// Field 1: the tier, only [`Tier::Cold`] so far.
    pub tier: Tier,
    /// Field 2: the store id the gone path's `STORE` held.
    pub store_id: [u8; 16],
    /// Field 3: the last epoch whose placements the declaration covers, below the record's own (Q-10001).
    pub through: u64,
}

impl TierGone {
    /// The record body, fields in ascending id order (`format.md` A.14 `0x2A`).
    pub fn to_body(&self) -> Body {
        Body::Other {
            record_type: record_type::TIER_GONE,
            skippable: false,
            fields: vec![
                (1, vec![tier_code(self.tier)]),
                (2, self.store_id.to_vec()),
                (3, self.through.to_le_bytes().to_vec()),
            ],
        }
    }

    /// The TIER GONE record `b` holds; `None` if `b` is not a `0x2A`. Fields from `0x8000` are ignorable.
    pub fn from_body(b: &Body) -> Option<Result<Self, RecordError>> {
        match b {
            Body::Other {
                record_type: record_type::TIER_GONE,
                fields,
                ..
            } => Some(decode_gone(fields)),
            _ => None,
        }
    }
}

fn decode_gone(fields: &[(u16, Vec<u8>)]) -> Result<TierGone, RecordError> {
    let mut v: [Option<&[u8]>; 3] = [None; 3];
    for (id, value) in fields {
        match id {
            1..=3 => {
                let slot = &mut v[usize::from(*id) - 1];
                if slot.is_some() {
                    return Err(RecordError::Invalid("a field appears twice"));
                }
                *slot = Some(value);
            }
            0x8000.. => {}
            _ => {
                return Err(RecordError::Unsupported(Element::Field {
                    entry_type: record_type::TIER_GONE,
                    field: *id,
                }));
            }
        }
    }
    let [Some(tier), Some(store_id), Some(through)] = v else {
        return Err(RecordError::Invalid("a required field is missing"));
    };
    let tier = match tier {
        [2] => Tier::Cold,
        [_] => return Err(RecordError::Invalid("a gone tier other than cold")),
        _ => return Err(RecordError::Invalid("a tier not 1 byte")),
    };
    let store_id: [u8; 16] = store_id
        .try_into()
        .map_err(|_| RecordError::Invalid("a store id not 16 bytes"))?;
    let through = u64_of(through).ok_or(RecordError::Invalid("an epoch not 8 bytes"))?;
    Ok(TierGone {
        tier,
        store_id,
        through,
    })
}
