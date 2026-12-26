//! The quarantine record (`0x26`, `format.md` A.14; `spec.md` §8 Corrupt block, Self-repair) as a typed view over
//! `Body::Other`, and its codec.

use kvik_log::Element;

use crate::desc::FileDescription;
use crate::record::{Body, RecordError, record_type};

/// Why a file is quarantined (field 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Reason {
    /// Damaged on hot.
    DamagedOnHot = 1,
    /// Damaged on cold.
    DamagedOnCold = 2,
    /// Damaged in deep.
    DamagedInDeep = 3,
    /// Lost in the bucket.
    LostInBucket = 4,
}

/// The copy tried first (field 3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CopyTried {
    /// None.
    None = 0,
    /// Hot.
    Hot = 1,
    /// Cold.
    Cold = 2,
    /// Deep.
    Deep = 3,
    /// The mirror path.
    Mirror = 4,
}

/// A quarantine record: `file` was found damaged or judged lost; each record is one corruption.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Quarantine {
    /// The file, described in full.
    pub file: FileDescription,
    /// Why.
    pub reason: Reason,
    /// The copy tried first.
    pub copy_tried: CopyTried,
}

impl Quarantine {
    /// The record body, fields in ascending id order.
    pub fn to_body(&self) -> Body {
        Body::Other {
            record_type: record_type::QUARANTINE,
            skippable: false,
            fields: vec![
                (1, self.file.encode()),
                (2, vec![self.reason as u8]),
                (3, vec![self.copy_tried as u8]),
            ],
        }
    }

    /// The quarantine record `b` holds; `None` if `b` is not a `0x26`. Fields from `0x8000` are ignorable.
    pub fn from_body(b: &Body) -> Option<Result<Self, RecordError>> {
        match b {
            Body::Other {
                record_type: record_type::QUARANTINE,
                fields,
                ..
            } => Some(decode(fields)),
            _ => None,
        }
    }
}

/// The first critical field of a quarantine record that A.14 does not define: a version refusal, as the log's parser
/// makes it. Its other checks stay the view's (Q-13090).
pub(crate) fn undefined_field(b: &Body) -> Option<Element> {
    match b {
        Body::Other {
            record_type: t @ record_type::QUARANTINE,
            fields,
            ..
        } => fields
            .iter()
            .map(|(id, _)| *id)
            .find(|id| !matches!(id, 1..=3 | 0x8000..))
            .map(|field| Element::Field {
                entry_type: *t,
                field,
            }),
        _ => None,
    }
}

fn decode(fields: &[(u16, Vec<u8>)]) -> Result<Quarantine, RecordError> {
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
                    entry_type: record_type::QUARANTINE,
                    field: *id,
                }));
            }
        }
    }
    let [Some(file), Some(reason), Some(copy)] = v else {
        return Err(RecordError::Invalid("a required field is missing"));
    };
    let file = FileDescription::decode(file).map_err(RecordError::Invalid)?;
    let reason = match reason {
        [1] => Reason::DamagedOnHot,
        [2] => Reason::DamagedOnCold,
        [3] => Reason::DamagedInDeep,
        [4] => Reason::LostInBucket,
        _ => return Err(RecordError::Invalid("a reason out of range")),
    };
    let copy_tried = match copy {
        [0] => CopyTried::None,
        [1] => CopyTried::Hot,
        [2] => CopyTried::Cold,
        [3] => CopyTried::Deep,
        [4] => CopyTried::Mirror,
        _ => return Err(RecordError::Invalid("a copy tried out of range")),
    };
    Ok(Quarantine {
        file,
        reason,
        copy_tried,
    })
}
