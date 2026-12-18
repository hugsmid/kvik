//! The residence record (`0x29`, `format.md` A.14): log segments released from the local log (`spec.md` §7
//! Release), as a typed view over `Body::Other`, and its codec.

use kvik_log::Element;

use crate::desc::{FileDescription, kind};
use crate::record::{Body, RecordError, record_type};

/// Field 2: released, with no copy elsewhere (Q-3578).
pub const RELEASED_NO_COPY: u8 = 1;
/// Field 2: released under a backup, with a verified deep copy (Q-10244).
pub const RELEASED_DEEP: u8 = 3;

/// A residence record: `segments` are released, with residence `residence`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Residence {
    /// Field 1, repeated: the segments, each a log segment of one generation, in ascending order of id.
    pub segments: Vec<FileDescription>,
    /// Field 2: the residence ([`RELEASED_NO_COPY`] or [`RELEASED_DEEP`]).
    pub residence: u8,
}

impl Residence {
    /// The record body, fields in ascending id order (`format.md` A.14 `0x29`).
    pub fn to_body(&self) -> Body {
        let mut fields: Vec<(u16, Vec<u8>)> =
            self.segments.iter().map(|d| (1, d.encode())).collect();
        fields.push((2, vec![self.residence]));
        Body::Other {
            record_type: record_type::RESIDENCE,
            skippable: false,
            fields,
        }
    }

    /// The residence record `b` holds; `None` if `b` is not a `0x29`. Fields from `0x8000` are ignorable.
    pub fn from_body(b: &Body) -> Option<Result<Self, RecordError>> {
        match b {
            Body::Other {
                record_type: record_type::RESIDENCE,
                fields,
                ..
            } => Some(decode(fields)),
            _ => None,
        }
    }
}

fn decode(fields: &[(u16, Vec<u8>)]) -> Result<Residence, RecordError> {
    let mut segments: Vec<FileDescription> = Vec::new();
    let mut residence = None;
    for (id, value) in fields {
        match id {
            1 => {
                let d = FileDescription::decode(value).map_err(RecordError::Invalid)?;
                if d.kind != kind::LOG_SEGMENT {
                    return Err(RecordError::Invalid(
                        "a released file that is not a log segment",
                    ));
                }
                if let Some(prev) = segments.last()
                    && (prev.generation != d.generation || prev.file_id >= d.file_id)
                {
                    return Err(RecordError::Invalid(
                        "released segments not of one generation in ascending order",
                    ));
                }
                segments.push(d);
            }
            2 => {
                if residence.is_some() {
                    return Err(RecordError::Invalid("a field appears twice"));
                }
                residence = Some(value);
            }
            0x8000.. => {}
            _ => {
                return Err(RecordError::Unsupported(Element::Field {
                    entry_type: record_type::RESIDENCE,
                    field: *id,
                }));
            }
        }
    }
    if segments.is_empty() {
        return Err(RecordError::Invalid("a residence record names no segment"));
    }
    let residence = match residence.map(Vec::as_slice) {
        Some([v @ (RELEASED_NO_COPY | RELEASED_DEEP)]) => *v,
        Some([_]) => return Err(RecordError::Invalid("a residence out of range")),
        Some(_) => return Err(RecordError::Invalid("a residence not 1 byte")),
        None => return Err(RecordError::Invalid("a required field is missing")),
    };
    Ok(Residence {
        segments,
        residence,
    })
}
