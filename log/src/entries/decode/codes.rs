//! Codes that A.6 does not define: a version refusal, looked for only once an entry has failed a check, so an entry
//! that passes pays nothing.

use super::*;

/// How a field holds its code.
enum Form {
    /// The code is the whole value.
    Whole,
    /// The code is the first byte and says what follows.
    Tag,
}

/// The code of field `id` of entry type `t`: its form and the least and the greatest value A.6 defines.
fn code(t: u8, id: u16) -> Option<(Form, u8, u8)> {
    use Form::*;
    Some(match (t, id) {
        (entry_type::DEFINITION, 3 | 4) => (Whole, 1, 5),
        (entry_type::DEFINITION, 14..=16) => (Whole, 0, 2),
        (entry_type::DEFINITION | entry_type::SCALE_RAISE, 5) => (Whole, 0, MAX_SCALE),
        (entry_type::DEFINITION | entry_type::PARAMETER_CHANGE, 9 | 23 | 27) => (Whole, 0, 1),
        (entry_type::DEFINITION | entry_type::PARAMETER_CHANGE, 25) => (Whole, 0, 2),
        (entry_type::DEFINITION | entry_type::PARAMETER_CHANGE, 26) => (Whole, 0, MAX_SCALE),
        (entry_type::RECOVERY, 45) => (Whole, 0, 3),
        (entry_type::ROUTING, 51) => (Whole, 1, 5),
        (entry_type::ROUTING, 53 | 60) => (Whole, 0, 3),
        (entry_type::ROUTING, 56 | 79) => (Whole, 1, 10),
        (entry_type::ROUTING, 58 | 80) => (Tag, 0, 1),
        (entry_type::ROUTING, 63) => (Whole, 1, 4),
        (entry_type::ROUTING, 69 | 71) => (Whole, 1, 2),
        (entry_type::ROUTING, 72) => (Whole, 1, 3),
        (entry_type::ROUTING, 74) => (Tag, 1, 5),
        (entry_type::LABEL, 70) => (Tag, 1, 3),
        _ => return None,
    })
}

/// The first undefined code of an entry's field list `raw`; `None` when the list does not frame.
pub(in crate::entries) fn undefined(t: u8, raw: &[u8]) -> Option<Element> {
    let (mut at, mut found) = (0, None);
    while at < raw.len() {
        let h = raw.get(at..at + 4)?;
        let (id, len) = (u16_at(h, 0), usize::from(u16_at(h, 2)));
        let v = raw.get(at + 4..at + 4 + len)?;
        at = (at + 4 + len).div_ceil(4) * 4;
        let value = match (code(t, id), v) {
            (Some((Form::Whole, least, greatest)), &[c])
            | (Some((Form::Tag, least, greatest)), &[c, ..])
                if !(least..=greatest).contains(&c) =>
            {
                c
            }
            _ => continue,
        };
        found = found.or(Some(Element::FieldValue {
            entry_type: t,
            field: id,
            value,
        }));
    }
    found.filter(|_| at == raw.len())
}

/// `error`, or the refusal of an undefined code of the entry when `error` calls its content invalid.
#[cold]
pub(super) fn refusal_first(error: BodyError, t: u8, raw: &[u8]) -> BodyError {
    match error {
        BodyError::Invalid(_) => undefined(t, raw).map_or(error, BodyError::Unsupported),
        _ => error,
    }
}
