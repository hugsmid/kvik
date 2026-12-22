//! The residence record (`0x29`, `format.md` A.14): log segments released from the local log (`spec.md` §7
//! Release), and files moved between the local tiers (`spec.md` §8 Residence), as a typed view over `Body::Other`,
//! and its codec.

use kvik_log::Element;

use crate::desc::{FileDescription, kind};
use crate::record::{Body, RecordError, record_type};

/// Field 2 value 1: released, with no copy elsewhere (Q-3578); the segments are in field 1.
pub const RELEASED_NO_COPY: u8 = 1;
/// Field 2 value 2: resides on cold, its copy there verified; the files are in field 3 (Q-10000).
pub const RESIDES_COLD: u8 = 2;
/// Field 2 value 3: resides on hot again, its hot copy read back; the files are in field 3 (Q-10000).
pub const RESIDES_HOT: u8 = 3;
/// Field 2 value 4: released under a backup, with a verified deep copy; the segments are in field 4 (Q-10244, Q-12310, Q-12345).
pub const RELEASED_DEEP: u8 = 4;

/// Field 1: the segments a value 1 record releases.
const FIELD_RELEASED: u16 = 1;
/// Field 3: the files a value 2 or 3 record moves. Critical and unknown to a binary that knows only value 1, which so
/// refuses the record by version rather than reading it as invalid (Q-10000).
const FIELD_MOVED: u16 = 3;
/// Field 4: the segments a value 4 record releases. Critical and unknown to a binary that knows fields 1 to 3, which
/// so refuses the record by version (Q-12345).
const FIELD_RELEASED_DEEP: u16 = 4;

/// A residence record: `segments` take residence `residence`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Residence {
    /// The files, repeated in field 1 for [`RELEASED_NO_COPY`] or field 4 for [`RELEASED_DEEP`] (log segments of one generation in ascending order of
    /// id) or in field 3 for [`RESIDES_COLD`] and [`RESIDES_HOT`] (log segments and compacted files in ascending order
    /// of kind and id).
    pub segments: Vec<FileDescription>,
    /// Field 2: the residence.
    pub residence: u8,
}

impl Residence {
    /// The record body, fields in ascending id order (`format.md` A.14 `0x29`).
    pub fn to_body(&self) -> Body {
        let id = match self.residence {
            RELEASED_NO_COPY => FIELD_RELEASED,
            RELEASED_DEEP => FIELD_RELEASED_DEEP,
            _ => FIELD_MOVED,
        };
        let files = self.segments.iter().map(|d| (id, d.encode()));
        let residence = std::iter::once((2, vec![self.residence]));
        let fields = if id < 2 {
            files.chain(residence).collect()
        } else {
            residence.chain(files).collect()
        };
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
    let mut released: Vec<FileDescription> = Vec::new();
    let mut moved: Vec<FileDescription> = Vec::new();
    let mut deep = false;
    let mut residence = None;
    for (id, value) in fields {
        match *id {
            FIELD_RELEASED | FIELD_RELEASED_DEEP => {
                if !released.is_empty() && deep != (*id == FIELD_RELEASED_DEEP) {
                    return Err(RecordError::Invalid(
                        "a residence record naming its files in the other value's field",
                    ));
                }
                deep = *id == FIELD_RELEASED_DEEP;
                let d = FileDescription::decode(value).map_err(RecordError::Invalid)?;
                if d.kind != kind::LOG_SEGMENT {
                    return Err(RecordError::Invalid(
                        "a released file that is not a log segment",
                    ));
                }
                if let Some(prev) = released.last()
                    && (prev.generation != d.generation || prev.file_id >= d.file_id)
                {
                    return Err(RecordError::Invalid(
                        "released segments not of one generation in ascending order",
                    ));
                }
                released.push(d);
            }
            2 => {
                if residence.is_some() {
                    return Err(RecordError::Invalid("a field appears twice"));
                }
                residence = Some(value);
            }
            FIELD_MOVED => {
                let d = FileDescription::decode(value).map_err(RecordError::Invalid)?;
                if !matches!(d.kind, kind::LOG_SEGMENT | kind::COMPACTED) {
                    return Err(RecordError::Invalid("a moved file of an unknown kind"));
                }
                if moved.last().is_some_and(|p| p.file_ref() >= d.file_ref()) {
                    return Err(RecordError::Invalid(
                        "moved files not in ascending order of kind and id",
                    ));
                }
                moved.push(d);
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
    let residence = match residence.map(Vec::as_slice) {
        Some([v @ (RELEASED_NO_COPY | RESIDES_COLD | RESIDES_HOT | RELEASED_DEEP)]) => *v,
        Some([_]) => return Err(RecordError::Invalid("a residence out of range")),
        Some(_) => return Err(RecordError::Invalid("a residence not 1 byte")),
        None => return Err(RecordError::Invalid("a required field is missing")),
    };
    let segments = match (residence, released.is_empty(), moved.is_empty()) {
        (RELEASED_NO_COPY, false, true) if !deep => released,
        (RELEASED_DEEP, false, true) if deep => released,
        (RESIDES_COLD | RESIDES_HOT, true, false) => moved,
        (_, true, true) => return Err(RecordError::Invalid("a residence record names no segment")),
        _ => {
            return Err(RecordError::Invalid(
                "a residence record naming its files in the other value's field",
            ));
        }
    };
    Ok(Residence {
        segments,
        residence,
    })
}
