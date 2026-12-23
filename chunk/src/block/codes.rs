//! Encodings and codes of the known columns that this version does not define: a version refusal (C.11), looked for
//! only once a body has failed a check, so a body that passes pays nothing.

use super::directory;
use crate::error::{DecodeError, Element};
use crate::ints::{decode_plain, decode_run_length};
use crate::{MAX_ROWS, column, encoding, value_type};

/// `error`, or the refusal of an undefined encoding or code in `body` when `error` calls the content invalid.
#[cold]
pub(super) fn refusal_first(error: DecodeError, body: &[u8]) -> DecodeError {
    match error {
        DecodeError::Unsupported(_) => error,
        _ => undefined(body).map_or(error, DecodeError::Unsupported),
    }
}

fn undefined(body: &[u8]) -> Option<Element> {
    let cols = directory(body)?;
    let known = |id: &u8| (column::T..=column::SEQUENCE).contains(id);
    if let Some(&(column, encoding, _)) = cols
        .iter()
        .find(|(id, enc, _)| known(id) && *enc > encoding::SCALED_DELTA)
    {
        return Some(Element::Encoding { column, encoding });
    }
    let rows = usize::from(u16::from_le_bytes([*body.first()?, *body.get(1)?]));
    let bytes = |id: u8, n: usize| -> Option<Vec<u8>> {
        let &(_, enc, payload) = cols.iter().find(|c| c.0 == id)?;
        match enc {
            encoding::PLAIN => decode_plain(payload, n).ok(),
            encoding::RUN_LENGTH => decode_run_length(payload, n).ok(),
            _ => None,
        }
    };
    if rows > MAX_ROWS {
        return None;
    }
    let outside = |column: u8, values: Option<&[u8]>, least: u8, greatest: u8| {
        let value = *values?.iter().find(|v| !(least..=greatest).contains(*v))?;
        Some(Element::Code { column, value })
    };
    let types = bytes(column::VALUE_TYPE, rows);
    let decimals = |t: &Vec<u8>| t.iter().filter(|&&v| v == value_type::DECIMAL).count();
    outside(
        column::VALUE_TYPE,
        types.as_deref(),
        value_type::F64,
        value_type::TEXT,
    )
    .or_else(|| {
        outside(
            column::QUALITY,
            bytes(column::QUALITY, rows).as_deref(),
            0,
            3,
        )
    })
    .or_else(|| {
        let scales = bytes(column::SCALE, types.as_ref().map(decimals)?);
        outside(column::SCALE, scales.as_deref(), 0, 18)
    })
}
