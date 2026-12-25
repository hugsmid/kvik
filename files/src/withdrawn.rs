//! The segment-withdrawn record (`0x2B`, `format.md` A.14; Q-11576) as a typed view over `Body::Other`, and its codec.

use kvik_log::Element;

use crate::corruption::Corruption;
use crate::desc::{FileDescription, kind};
use crate::record::{Body, RecordError, record_type};

/// A segment-withdrawn record (`0x2B`): recorded losses hold every position of `file`, a listed log segment, which
/// leaves the live files; its file ref stays taken.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SegmentWithdrawn {
    /// Field 1: the segment, described in full, with a range in its own generation.
    pub file: FileDescription,
    /// Field 2: the finding about `file` that the record clears, where there is one.
    pub finding: Option<Corruption>,
}

impl SegmentWithdrawn {
    /// The record body, fields in ascending id order (`format.md` A.14 `0x2B`).
    pub fn to_body(&self) -> Body {
        Body::Other {
            record_type: record_type::SEGMENT_WITHDRAWN,
            skippable: false,
            fields: std::iter::once((1, self.file.encode()))
                .chain(self.finding.map(|c| (2, c.encode().to_vec())))
                .collect(),
        }
    }

    /// The segment-withdrawn record `b` holds; `None` if `b` is not a `0x2B`. Fields from `0x8000` are ignorable.
    pub fn from_body(b: &Body) -> Option<Result<Self, RecordError>> {
        match b {
            Body::Other {
                record_type: record_type::SEGMENT_WITHDRAWN,
                skippable,
                fields,
            } => Some(if *skippable {
                Err(RecordError::Invalid("a skippable segment withdrawn record"))
            } else {
                decode(fields)
            }),
            _ => None,
        }
    }
}

fn decode(fields: &[(u16, Vec<u8>)]) -> Result<SegmentWithdrawn, RecordError> {
    let mut v: [Option<&[u8]>; 2] = [None; 2];
    for (id, value) in fields {
        match id {
            1..=2 => {
                let slot = &mut v[usize::from(*id) - 1];
                if slot.is_some() {
                    return Err(RecordError::Invalid("a field appears twice"));
                }
                *slot = Some(value);
            }
            0x8000.. => {}
            _ => {
                return Err(RecordError::Unsupported(Element::Field {
                    entry_type: record_type::SEGMENT_WITHDRAWN,
                    field: *id,
                }));
            }
        }
    }
    let [Some(file), finding] = v else {
        return Err(RecordError::Invalid("a required field is missing"));
    };
    let file = FileDescription::decode(file).map_err(RecordError::Invalid)?;
    if file.kind != kind::LOG_SEGMENT {
        return Err(RecordError::Invalid("a withdrawn file not a log segment"));
    }
    if !file
        .range
        .is_some_and(|(a, b)| a.0 == file.generation && b.0 == file.generation)
    {
        return Err(RecordError::Invalid(
            "a withdrawn segment without a range in its generation",
        ));
    }
    let finding = finding
        .map(Corruption::decode)
        .transpose()
        .map_err(RecordError::Invalid)?;
    if finding
        .is_some_and(|c| !matches!(c, Corruption::File { file: f, .. } if f == file.file_ref()))
    {
        return Err(RecordError::Invalid(
            "a finding cleared that is not of the withdrawn segment",
        ));
    }
    Ok(SegmentWithdrawn { file, finding })
}
