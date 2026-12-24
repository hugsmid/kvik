//! Codes of the known columns that A.5 does not define: a version refusal, looked for only once a body has failed a
//! check, so a body that passes pays nothing.

use super::{Col, MAX_SCALE, column, encoding};
use crate::content_error::BodyError;
use crate::error::Element;
use crate::rle;

/// The one-byte columns with the least and the greatest value A.5 defines.
const CODES: [(u8, u8, u8); 3] = [
    (column::VALUE_TYPE, 1, 5),
    (column::QUALITY, 0, 3),
    (column::SCALE, 0, MAX_SCALE),
];

/// `error`, or the refusal of an undefined encoding or code of `cols` when `error` calls the content invalid.
#[cold]
pub(super) fn refusal_first(error: BodyError, cols: &[Option<Col<'_>>], rows: u32) -> BodyError {
    match error {
        BodyError::Invalid(_) => undefined(cols, rows).map_or(error, BodyError::Unsupported),
        _ => error,
    }
}

fn undefined(cols: &[Option<Col<'_>>], rows: u32) -> Option<Element> {
    let known = || {
        (0u8..)
            .zip(cols)
            .filter_map(|(id, c)| Some((id, c.as_ref()?)))
    };
    if let Some((column, c)) = known().find(|(_, c)| c.encoding > encoding::RUN_LENGTH) {
        return Some(Element::FactEncoding {
            column,
            encoding: c.encoding,
        });
    }
    CODES.into_iter().find_map(|(column, least, greatest)| {
        let c = cols.get(usize::from(column))?.as_ref()?;
        let values = match c.encoding {
            encoding::PLAIN if c.payload.len() == rows as usize => c.payload.to_vec(),
            encoding::PLAIN => return None,
            _ => rle::decode::<u8>(c.payload, rows)?,
        };
        let value = values
            .into_iter()
            .find(|v| !(least..=greatest).contains(v))?;
        Some(Element::FactCode { column, value })
    })
}
