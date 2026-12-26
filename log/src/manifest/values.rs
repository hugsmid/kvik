//! The one-byte codes, reserved bytes and flag bits of `format.md` A.14 that this version does not define: a version
//! refusal, judged once for both manifest parsers (Q-7300, Q-12977).

use super::{
    RECORD_ACKNOWLEDGEMENT, RECORD_LOST_RANGE, RECORD_PUBLISH, RECORD_QUARANTINE, RECORD_RESIDENCE,
    RECORD_RESTORE, RECORD_SEALED, RECORD_SEGMENT_WITHDRAWN, RECORD_TIER_GONE, RECORD_TIER_MOVE,
    RESTORED_FILE_FIXED, fields, fields_fit,
};
use crate::error::Element;

/// The layout flag bits A.14 defines: entries, set-aside, complete, name range.
const LAYOUT_FLAGS: u8 = 0x0f;
/// The layout flag bit that adds a name range to its end.
const LAYOUT_NAME_RANGE: u8 = 0x08;
/// The greatest layout level A.14 defines (`format-compacted.md` B.1: sparse).
pub const LAYOUT_MAX_LEVEL: u8 = 4;
/// The bytes of a layout before its per-generation counts, and of one count.
const LAYOUT_FIXED: usize = 88;
const LAYOUT_COUNT: usize = 12;
/// The bytes of a file description before its inputs, and of one input.
const DESCRIPTION_FIXED: usize = 80;
const DESCRIPTION_INPUT: usize = 12;
/// The ignorable field of a publish record that names positions left out.
const FIELD_LEFT_OUT: u16 = 0x8001;

/// The first value in the field list `list` of a record of type `t` that the format does not define. `list` must fit
/// its fields; a value whose length is wrong is not judged, as it is invalid content.
pub fn undefined_value(t: u8, list: &[u8]) -> Option<Element> {
    match t {
        RECORD_ACKNOWLEDGEMENT if undefined_outcome(list) => {
            return Some(Element::Field {
                entry_type: t,
                field: 3,
            });
        }
        RECORD_PUBLISH => {
            if let Some(flags) = undefined_layout_flags(list) {
                return Some(Element::LayoutFlags(flags));
            }
        }
        _ => {}
    }
    fields(list).find_map(|(field, v)| {
        undefined_in(t, field, v).map(|value| Element::FieldValue {
            entry_type: t,
            field,
            value,
        })
    })
}

/// Whether the first field 3 of an acknowledgement is one byte holding an outcome A.14 `0x24` does not define.
fn undefined_outcome(list: &[u8]) -> bool {
    fields(list)
        .find(|(id, _)| *id == 3)
        .is_some_and(|(_, v)| code(v, 1..=6).is_some())
}

/// The undefined flag bits of the first layout (publish field 3) that has any.
fn undefined_layout_flags(list: &[u8]) -> Option<u8> {
    fields(list)
        .filter(|(id, _)| *id == 3)
        .filter_map(|(_, v)| v.get(2).map(|f| f & !LAYOUT_FLAGS))
        .find(|&f| f != 0)
}

/// The byte of a field's value that the format does not define.
fn undefined_in(t: u8, field: u16, v: &[u8]) -> Option<u8> {
    match (t, field) {
        (RECORD_PUBLISH, 1 | 2)
        | (RECORD_SEALED, 1)
        | (RECORD_QUARANTINE | RECORD_TIER_MOVE, 1)
        | (RECORD_RESIDENCE, 1 | 3 | 4)
        | (RECORD_SEGMENT_WITHDRAWN, 1) => description(v),
        (RECORD_PUBLISH, 3) => layout(v),
        (RECORD_PUBLISH, FIELD_LEFT_OUT) if v.len() == 24 => set(&v[4..8]),
        (RECORD_LOST_RANGE, _) => lost(field, v),
        (RECORD_ACKNOWLEDGEMENT, 5) | (RECORD_SEGMENT_WITHDRAWN, 2) => corruption_seen(v),
        (RECORD_ACKNOWLEDGEMENT, 6) => description(v.get(8..)?),
        (RECORD_RESTORE, 6 | 8 | 14) if fields_fit(v) => fields(v).find_map(|(id, n)| lost(id, n)),
        (RECORD_RESTORE, 9) => {
            let d = v
                .get(RESTORED_FILE_FIXED..)
                .filter(|d| description_fits(d))?;
            code(&v[..1], 1..=3).or_else(|| description(d))
        }
        (RECORD_QUARANTINE, 2) | (RECORD_RESIDENCE, 2) => code(v, 1..=4),
        (RECORD_QUARANTINE, 3) => code(v, 0..=4),
        (RECORD_TIER_MOVE, 2) => code(v, 1..=3),
        (RECORD_TIER_GONE, 1) => code(v, 2..=2),
        _ => None,
    }
}

/// A one-byte code outside `defined`.
fn code(v: &[u8], defined: std::ops::RangeInclusive<u8>) -> Option<u8> {
    match v {
        [c] if !defined.contains(c) => Some(*c),
        _ => None,
    }
}

/// The first byte of `reserved` that is not zero.
fn set(reserved: &[u8]) -> Option<u8> {
    reserved.iter().copied().find(|&b| b != 0)
}

/// A lost range's cause (field 7) and scope (field 14).
fn lost(field: u16, v: &[u8]) -> Option<u8> {
    match field {
        7 => code(v, 1..=5),
        14 => code(v, 2..=2),
        _ => None,
    }
}

fn u32_at(v: &[u8], at: usize) -> Option<usize> {
    let b = v.get(at..at + 4)?.try_into().ok()?;
    usize::try_from(u32::from_le_bytes(b)).ok()
}

fn description_fits(v: &[u8]) -> bool {
    u32_at(v, 72).and_then(|n| {
        n.checked_mul(DESCRIPTION_INPUT)?
            .checked_add(DESCRIPTION_FIXED)
    }) == Some(v.len())
}

/// A file description's kind, class and input kinds. Its flag bits other than bit 0 and its reserved bytes are not
/// read (A.14, File description).
fn description(v: &[u8]) -> Option<u8> {
    if !description_fits(v) {
        return None;
    }
    let (inputs, _) = v[DESCRIPTION_FIXED..].as_chunks::<DESCRIPTION_INPUT>();
    code(&v[..1], 1..=2)
        .or_else(|| code(&v[1..2], 0..=2))
        .or_else(|| inputs.iter().find_map(|i| code(&i[..1], 1..=2)))
}

fn layout_fits(v: &[u8]) -> bool {
    let end = || {
        let counts = u32_at(v, 80)?.checked_mul(LAYOUT_COUNT)?;
        let mut at = counts.checked_add(LAYOUT_FIXED)?;
        if v[2] & LAYOUT_NAME_RANGE != 0 {
            for _ in 0..2 {
                let len = v.get(at..at.checked_add(2)?)?;
                at += 2 + usize::from(u16::from_le_bytes([len[0], len[1]]));
            }
        }
        Some(at)
    };
    end() == Some(v.len())
}

/// A layout's kind, level and reserved bytes; its flags are judged first, over every layout of the record.
fn layout(v: &[u8]) -> Option<u8> {
    if !layout_fits(v) {
        return None;
    }
    code(&v[..1], 2..=2)
        .or_else(|| code(&v[1..2], 0..=LAYOUT_MAX_LEVEL))
        .or_else(|| set(&v[3..4]))
        .or_else(|| set(&v[84..88]))
}

/// A corruption seen: its kind, a file's kind, and the reserved bytes A.14 says are zero.
fn corruption_seen(v: &[u8]) -> Option<u8> {
    if v.len() != 24 {
        return None;
    }
    let rest = match v[0] {
        1 => code(&v[4..5], 1..=2).or_else(|| set(&v[5..8])),
        2 => set(&v[16..]),
        3 => set(&v[12..]),
        kind => return Some(kind),
    };
    set(&v[1..4]).or(rest)
}
