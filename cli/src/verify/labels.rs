//! Strict decoder and checker for `A.19` label parts (`kind = 18`, `.lab`) and entry type `10`.

use kvik_log::block::{BLOCK_HEADER_LEN, BlockHeader, MAX_BODY_LEN, block_type};
use kvik_log::body::DataPrefix;
use kvik_log::crc::crc32c;
use kvik_log::header::HEADER_LEN;

use super::checks::check_header;

/// `A.19` file header kind for label parts.
pub(crate) const KIND_LABEL_PART: u8 = 18;
/// `A.19` summary block type.
const BLOCK_LABEL_SUMMARY: u8 = 0x40;
/// `A.6` / `A.19` entry type for label change.
const ENTRY_TYPE_LABEL_CHANGE: u8 = 10;
const DATA_PREFIX_LEN: usize = 24;
const SUMMARY_LEN: usize = 24;

/// A decoded label change entry (entry type `10`, `A.6` / `A.19`).
#[derive(Clone, Debug, PartialEq, Eq)]
struct LabelChangeEntry {
    sequence: u64,
}

/// Verified metadata of one `registry/labels/<gen>-<after>-<through>-<file_id>.lab` part.
#[derive(Clone, Debug)]
pub(crate) struct LabelPartData {
    pub path: String,
    pub generation: u32,
    pub after: u64,
    pub through: u64,
}

/// First failing check on a label part: `(format.md clause, detail)`.
#[derive(Clone, Debug)]
pub(crate) struct LabelFault {
    pub clause: &'static str,
    pub detail: String,
}

impl LabelFault {
    fn new(clause: &'static str, detail: impl Into<String>) -> Self {
        Self {
            clause,
            detail: detail.into(),
        }
    }
}

/// Parses `<8 hex>-<16 hex>-<16 hex>-<16 hex>.lab`.
pub(crate) fn parse_label_name(name: &str) -> Option<(u32, u64, u64, u64)> {
    let stem = name.strip_suffix(".lab")?;
    let mut parts = stem.split('-');
    let g = parts.next()?;
    let a = parts.next()?;
    let t = parts.next()?;
    let f = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    Some((
        parse_lower_hex_u32(g)?,
        parse_lower_hex_u64(a)?,
        parse_lower_hex_u64(t)?,
        parse_lower_hex_u64(f)?,
    ))
}

pub(crate) fn parse_lower_hex_u32(s: &str) -> Option<u32> {
    if s.len() != 8 || !s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    u32::from_str_radix(s, 16).ok()
}

pub(crate) fn parse_lower_hex_u64(s: &str) -> Option<u64> {
    if s.len() != 16 || !s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    u64::from_str_radix(s, 16).ok()
}

/// Verifies a label part against `A.1`, `A.2`, `A.3`, `A.6`, and `A.19`.
pub(crate) fn verify_label_part(
    path: &str,
    bytes: &[u8],
    expected_store_id: Option<[u8; 16]>,
    name_parts: (u32, u64, u64, u64),
) -> Result<LabelPartData, LabelFault> {
    let (name_gen, name_after, name_through, name_file_id) = name_parts;
    let hdr = check_header(
        bytes,
        KIND_LABEL_PART,
        expected_store_id,
        Some(name_gen),
        Some(name_file_id),
    )
    .map_err(|(clause, detail)| LabelFault::new(clause, detail))?;

    if hdr.base_sequence != 0 {
        return Err(LabelFault::new(
            "A.19",
            format!(
                "label part base_sequence is {} (expected 0)",
                hdr.base_sequence
            ),
        ));
    }

    let mut offset = HEADER_LEN;
    let mut entries = Vec::new();
    let mut entry_block_count = 0u32;
    let mut summary: Option<(u64, u64, u32, u32)> = None;
    let mut prev_seq: Option<u64> = None;

    while offset < bytes.len() {
        let (bh, body, next_offset) = decode_block(bytes, offset)?;
        if summary.is_some() {
            return Err(LabelFault::new(
                "A.19",
                format!("unexpected trailing block at offset {offset} after summary"),
            ));
        }
        match bh.block_type {
            block_type::ENTRIES => {
                entry_block_count = entry_block_count
                    .checked_add(1)
                    .ok_or_else(|| LabelFault::new("A.19", "too many entries blocks"))?;
                let decoded = decode_label_entries_block(body, offset)?;
                for e in decoded {
                    if let Some(prev) = prev_seq
                        && e.sequence <= prev
                    {
                        return Err(LabelFault::new(
                            "A.19",
                            format!(
                                "entry sequence {} is not above previous {}",
                                e.sequence, prev
                            ),
                        ));
                    }
                    prev_seq = Some(e.sequence);
                    entries.push(e);
                }
            }
            BLOCK_LABEL_SUMMARY => {
                summary = Some(decode_summary_block(body)?);
            }
            other => {
                if !bh.skippable() {
                    return Err(LabelFault::new(
                        "A.19",
                        format!("unsupported critical block type 0x{other:02x} in label part"),
                    ));
                }
            }
        }
        offset = next_offset;
    }

    let Some((after, through, entry_count, block_count)) = summary else {
        return Err(LabelFault::new("A.19", "missing summary block (0x40)"));
    };

    if after > through {
        return Err(LabelFault::new(
            "A.19",
            format!("summary after ({after}) exceeds through ({through})"),
        ));
    }
    if after != name_after {
        return Err(LabelFault::new(
            "A.19",
            format!("summary after ({after}) disagrees with file name ({name_after})"),
        ));
    }
    if through != name_through {
        return Err(LabelFault::new(
            "A.19",
            format!("summary through ({through}) disagrees with file name ({name_through})"),
        ));
    }
    if entry_count as usize != entries.len() {
        return Err(LabelFault::new(
            "A.19",
            format!(
                "summary entry_count ({entry_count}) disagrees with decoded entries ({})",
                entries.len()
            ),
        ));
    }
    if block_count != entry_block_count {
        return Err(LabelFault::new(
            "A.19",
            format!(
                "summary block_count ({block_count}) disagrees with entries blocks ({entry_block_count})"
            ),
        ));
    }
    for e in &entries {
        if e.sequence <= after || e.sequence > through {
            return Err(LabelFault::new(
                "A.19",
                format!(
                    "label entry sequence {} outside part range ({after}, {through}]",
                    e.sequence
                ),
            ));
        }
    }

    Ok(LabelPartData {
        path: path.to_owned(),
        generation: hdr.generation,
        after,
        through,
    })
}

fn decode_block(bytes: &[u8], offset: usize) -> Result<(BlockHeader, &[u8], usize), LabelFault> {
    if !offset.is_multiple_of(8) {
        return Err(LabelFault::new(
            "A.2",
            format!("block at offset {offset} is not 8-byte aligned"),
        ));
    }
    let Some(hdr_bytes) = bytes.get(offset..offset + BLOCK_HEADER_LEN) else {
        return Err(LabelFault::new(
            "A.2",
            format!("truncated block header at offset {offset}"),
        ));
    };
    let raw_hdr: [u8; BLOCK_HEADER_LEN] = hdr_bytes.try_into().expect("fixed slice length");
    let Some(bh) = BlockHeader::decode(&raw_hdr) else {
        return Err(LabelFault::new(
            "A.2",
            format!("invalid block header at offset {offset}"),
        ));
    };
    if bh.block_type == 0 {
        return Err(LabelFault::new(
            "A.2",
            format!("block header with block_type 0 at offset {offset}"),
        ));
    }
    if bh.body_len > MAX_BODY_LEN {
        return Err(LabelFault::new(
            "A.2",
            format!(
                "block body_len {} exceeds MAX_BODY_LEN at offset {offset}",
                bh.body_len
            ),
        ));
    }
    let body_start = offset + BLOCK_HEADER_LEN;
    let body_end = body_start
        .checked_add(bh.body_len as usize)
        .ok_or_else(|| LabelFault::new("A.2", "block length overflow"))?;
    let next_offset = body_end.div_ceil(8) * 8;
    let Some(body) = bytes.get(body_start..body_end) else {
        return Err(LabelFault::new(
            "A.2",
            format!("truncated block body at offset {offset}"),
        ));
    };
    let Some(pad) = bytes.get(body_end..next_offset) else {
        return Err(LabelFault::new(
            "A.2",
            format!("truncated block padding at offset {offset}"),
        ));
    };
    if pad.iter().any(|&b| b != 0) {
        return Err(LabelFault::new(
            "A.2",
            format!("non-zero block padding after offset {offset}"),
        ));
    }
    if crc32c(body) != bh.body_crc32c {
        return Err(LabelFault::new(
            "A.2",
            format!("block CRC32C mismatch at offset {offset}"),
        ));
    }
    Ok((bh, body, next_offset))
}

fn decode_summary_block(body: &[u8]) -> Result<(u64, u64, u32, u32), LabelFault> {
    if body.len() != SUMMARY_LEN {
        return Err(LabelFault::new(
            "A.19",
            format!(
                "summary block length {} (expected {SUMMARY_LEN})",
                body.len()
            ),
        ));
    }
    let after = u64_at(body, 0);
    let through = u64_at(body, 8);
    let entry_count = u32_at(body, 16);
    let block_count = u32_at(body, 20);
    Ok((after, through, entry_count, block_count))
}

fn decode_label_entries_block(
    body: &[u8],
    block_offset: usize,
) -> Result<Vec<LabelChangeEntry>, LabelFault> {
    let mut out = Vec::new();
    let end = walk_entries(body, block_offset, |seq, i, t, raw| {
        if t != ENTRY_TYPE_LABEL_CHANGE {
            return Err(LabelFault::new(
                "A.19",
                format!("non-label entry type {t} inside label part (entry {i})"),
            ));
        }
        out.push(decode_type10_fields(seq, raw)?);
        Ok(())
    })?;
    if end != body.len() {
        return Err(LabelFault::new(
            "A.19",
            format!(
                "non-canonical trailing bytes in label ENTRIES block ({end} != {})",
                body.len()
            ),
        ));
    }
    Ok(out)
}

/// What this module's own walk finds in a segment's ENTRIES block: whether it holds a label change, and the first
/// fault of each label change that fails A.6.
pub(crate) struct SegmentLabels {
    pub holds_label: bool,
    pub faults: Vec<LabelFault>,
}

/// Walks a segment ENTRIES block by its entry headers, independently of the log crate's decoder, and checks each
/// type 10 entry; a block whose framing fails stops the walk (the segment check reports the framing).
fn segment_entries_labels(body: &[u8]) -> SegmentLabels {
    let mut found = SegmentLabels {
        holds_label: false,
        faults: Vec::new(),
    };
    let _ = walk_entries(body, 0, |seq, _, t, raw| {
        if t == ENTRY_TYPE_LABEL_CHANGE {
            found.holds_label = true;
            if let Err(f) = decode_type10_fields(seq, raw) {
                found.faults.push(f);
            }
        }
        Ok(())
    });
    found
}

/// [`segment_entries_labels`] over every ENTRIES block body of a segment: the A.8 bit 1 its content calls for, by
/// this module's walk alone (never the log crate's decoder, which refuses a malformed label change outright). `verify`
/// feeds it only batches the log scan accepted, in sealed segments only (Q-10620).
pub(crate) fn segment_labels<'a>(bodies: impl IntoIterator<Item = &'a [u8]>) -> SegmentLabels {
    let mut all = SegmentLabels {
        holds_label: false,
        faults: Vec::new(),
    };
    for body in bodies {
        let found = segment_entries_labels(body);
        all.holds_label |= found.holds_label;
        all.faults.extend(found.faults);
    }
    all
}

/// Walks an ENTRIES block's entries (A.6 framing), handing each `(sequence, index, type, fields)` to `each`; returns
/// the offset just past the last entry's padding.
fn walk_entries(
    body: &[u8],
    block_offset: usize,
    mut each: impl FnMut(u64, u32, u8, &[u8]) -> Result<(), LabelFault>,
) -> Result<usize, LabelFault> {
    let prefix = DataPrefix::decode(block_type::ENTRIES, body).map_err(|_| {
        LabelFault::new(
            "A.6",
            format!("invalid ENTRIES prefix at offset {block_offset}"),
        )
    })?;
    if prefix.first_sequence == 0 {
        return Err(LabelFault::new(
            "A.6",
            format!("ENTRIES block at offset {block_offset} has first_sequence 0"),
        ));
    }

    let mut at = DATA_PREFIX_LEN;
    for i in 0..prefix.count {
        let Some(head) = body.get(at..at + 8) else {
            return Err(LabelFault::new(
                "A.6",
                format!("truncated entry header {i}"),
            ));
        };
        let t = head[0];
        let e_flags = head[1];
        let reserved = u16_at(head, 2);
        let len = u32_at(head, 4) as usize;
        if e_flags != 0 || reserved != 0 {
            return Err(LabelFault::new(
                "A.6",
                format!("non-zero entry header flags/reserved on entry {i}"),
            ));
        }
        let fields_at = at + 8;
        let Some(fields_end) = fields_at.checked_add(len) else {
            return Err(LabelFault::new("A.6", "entry length overflow"));
        };
        let Some(raw) = body.get(fields_at..fields_end) else {
            return Err(LabelFault::new("A.6", format!("truncated entry {i} body")));
        };
        let padded_end = fields_end.div_ceil(8) * 8;
        let Some(pad) = body.get(fields_end..padded_end) else {
            return Err(LabelFault::new(
                "A.6",
                format!("truncated entry {i} padding"),
            ));
        };
        if pad.iter().any(|&b| b != 0) {
            return Err(LabelFault::new(
                "A.6",
                format!("non-zero entry {i} padding bytes"),
            ));
        }
        at = padded_end;
        let seq = prefix
            .first_sequence
            .checked_add(u64::from(i))
            .ok_or_else(|| LabelFault::new("A.4", "sequence overflow in ENTRIES block"))?;
        each(seq, i, t, raw)?;
    }
    Ok(at)
}

fn decode_type10_fields(sequence: u64, raw: &[u8]) -> Result<LabelChangeEntry, LabelFault> {
    let mut at = 0usize;
    let mut prev: i32 = -1;
    let mut has_series_id = false;
    let mut item_count = 0usize;
    let mut keys: Vec<&[u8]> = Vec::new();

    while at < raw.len() {
        let Some(fh) = raw.get(at..at + 4) else {
            return Err(LabelFault::new("A.3", "truncated entry TLV header"));
        };
        let id = u16_at(fh, 0);
        let flen = usize::from(u16_at(fh, 2));
        let val_start = at + 4;
        let Some(val_end) = val_start.checked_add(flen) else {
            return Err(LabelFault::new("A.3", "entry field length overflow"));
        };
        let Some(val) = raw.get(val_start..val_end) else {
            return Err(LabelFault::new("A.3", format!("truncated field {id}")));
        };
        let padded_end = val_end.div_ceil(4) * 4;
        let Some(pad) = raw.get(val_end..padded_end) else {
            return Err(LabelFault::new(
                "A.3",
                format!("truncated padding on field {id}"),
            ));
        };
        if pad.iter().any(|&b| b != 0) {
            return Err(LabelFault::new(
                "A.3",
                format!("non-zero padding on field {id}"),
            ));
        }
        at = padded_end;

        if id >= 0x8000 {
            continue;
        }
        let id32 = i32::from(id);
        let repeatable = id == 70;
        if id32 < prev || (id32 == prev && !repeatable) {
            return Err(LabelFault::new(
                "A.3",
                format!("field {id} out of order or unexpectedly repeated"),
            ));
        }
        prev = id32;

        match id {
            1 => {
                if val.len() != 4 {
                    return Err(LabelFault::new(
                        "A.6",
                        "field 1 (series id) must be 4 bytes",
                    ));
                }
                let sid = u32_at(val, 0);
                if sid == 0 {
                    return Err(LabelFault::new("A.6", "series id 0 is invalid"));
                }
                has_series_id = true;
            }
            20 => {
                if val.len() != 8 {
                    return Err(LabelFault::new(
                        "A.6",
                        format!(
                            "field 20 (effective) has length {} (expected 8; absent means always)",
                            val.len()
                        ),
                    ));
                }
            }
            70 => {
                let key = decode_label_item(val)?;
                if keys.contains(&key) {
                    return Err(LabelFault::new(
                        "A.6",
                        format!(
                            "label key {:?} appears twice in one entry",
                            String::from_utf8_lossy(key)
                        ),
                    ));
                }
                keys.push(key);
                item_count += 1;
            }
            _ => {
                return Err(LabelFault::new(
                    "A.3",
                    format!("unknown critical field id {id} in label change entry"),
                ));
            }
        }
    }

    if !has_series_id {
        return Err(LabelFault::new(
            "A.6",
            "label change entry missing field 1 (series id)",
        ));
    }
    if item_count == 0 || item_count > 64 {
        return Err(LabelFault::new(
            "A.6",
            format!("label change entry has {item_count} items (must be 1..=64)"),
        ));
    }

    Ok(LabelChangeEntry { sequence })
}

/// Checks one field 70 item and returns its key.
fn decode_label_item(val: &[u8]) -> Result<&[u8], LabelFault> {
    if val.len() < 2 {
        return Err(LabelFault::new("A.6", "label item shorter than 2 bytes"));
    }
    let op = val[0];
    if !matches!(op, 1..=3) {
        return Err(LabelFault::new(
            "A.3",
            format!("unknown critical label op {op}"),
        ));
    }
    let key_len = usize::from(val[1]);
    if key_len == 0 || key_len > 63 || val.len() < 2 + key_len {
        return Err(LabelFault::new("A.6", "invalid label key length"));
    }
    let key_bytes = &val[2..2 + key_len];
    let key = std::str::from_utf8(key_bytes)
        .map_err(|_| LabelFault::new("A.6", "label key is not valid UTF-8"))?;
    if !valid_label_key(key) {
        return Err(LabelFault::new(
            "A.6",
            format!("invalid label key {key:?} (grammar [a-z][a-z0-9_]*)"),
        ));
    }
    let rest = &val[2 + key_len..];
    if op == 1 {
        if rest.is_empty() || rest.len() > 255 {
            return Err(LabelFault::new(
                "A.6",
                format!("label value length {} outside 1..=255", rest.len()),
            ));
        }
        let v = std::str::from_utf8(rest)
            .map_err(|_| LabelFault::new("A.6", "label value is not valid UTF-8"))?;
        if v.bytes().any(|b| b <= 0x1f || b == 0x7f) {
            return Err(LabelFault::new(
                "A.6",
                "label value contains ASCII control character",
            ));
        }
    } else if !rest.is_empty() {
        return Err(LabelFault::new(
            "A.6",
            format!("label op {op} must not carry a value"),
        ));
    }

    Ok(key_bytes)
}

fn valid_label_key(s: &str) -> bool {
    let mut b = s.bytes();
    let Some(first) = b.next() else {
        return false;
    };
    first.is_ascii_lowercase()
        && b.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
}

fn u16_at(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}

pub(crate) fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

pub(crate) fn u64_at(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes([
        b[i],
        b[i + 1],
        b[i + 2],
        b[i + 3],
        b[i + 4],
        b[i + 5],
        b[i + 6],
        b[i + 7],
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(out: &mut Vec<u8>, id: u16, v: &[u8]) {
        out.extend_from_slice(&id.to_le_bytes());
        out.extend_from_slice(&(v.len() as u16).to_le_bytes());
        out.extend_from_slice(v);
        out.resize(out.len().div_ceil(4) * 4, 0);
    }

    fn label_fields(keys: &[&str]) -> Vec<u8> {
        let mut f = Vec::new();
        field(&mut f, 1, &7u32.to_le_bytes());
        for k in keys {
            let mut item = vec![2, k.len() as u8];
            item.extend_from_slice(k.as_bytes());
            field(&mut f, 70, &item);
        }
        f
    }

    fn entries_body(entries: &[(u8, Vec<u8>)]) -> Vec<u8> {
        let mut b = vec![0u8; DATA_PREFIX_LEN];
        DataPrefix {
            first_sequence: 3,
            received_at: 1,
            count: entries.len() as u32,
        }
        .write(&mut b);
        for (t, fields) in entries {
            b.extend_from_slice(&[*t, 0, 0, 0]);
            b.extend_from_slice(&(fields.len() as u32).to_le_bytes());
            b.extend_from_slice(fields);
            b.resize(b.len().div_ceil(8) * 8, 0);
        }
        b
    }

    #[test]
    fn a_label_change_with_a_key_twice_is_an_a6_fault() {
        assert!(decode_type10_fields(1, &label_fields(&["a", "b"])).is_ok());
        let f = decode_type10_fields(1, &label_fields(&["a", "b", "a"])).unwrap_err();
        assert_eq!(f.clause, "A.6");
        assert!(f.detail.contains("twice"), "{}", f.detail);
    }

    #[test]
    fn the_segment_walk_finds_a_label_change_after_other_entries_and_checks_it() {
        let alias = {
            let mut f = Vec::new();
            field(&mut f, 1, &7u32.to_le_bytes());
            field(&mut f, 2, b"x");
            f
        };
        let none = segment_entries_labels(&entries_body(&[(3, alias.clone())]));
        assert!(!none.holds_label && none.faults.is_empty());
        let found = segment_entries_labels(&entries_body(&[
            (3, alias.clone()),
            (10, label_fields(&["a"])),
        ]));
        assert!(found.holds_label && found.faults.is_empty());
        let bad = segment_entries_labels(&entries_body(&[
            (3, alias),
            (10, label_fields(&["a", "a"])),
        ]));
        assert!(bad.holds_label);
        assert_eq!(bad.faults.len(), 1);
    }

    #[test]
    fn the_segment_walk_accepts_a_label_change_the_log_decoder_refuses_when_handed_its_body() {
        let good = entries_body(&[(10, label_fields(&["a"]))]);
        let twice = entries_body(&[(10, label_fields(&["a", "a"]))]);
        assert!(kvik_log::entries::EntriesBlock::decode(&twice).is_err());
        let found = segment_labels([good.as_slice(), twice.as_slice()]);
        assert!(found.holds_label);
        assert_eq!(found.faults.len(), 1);
        let only = segment_labels([twice.as_slice()]);
        assert!(
            only.holds_label,
            "the flag comes from this walk, not the log decoder"
        );
        assert!(!segment_labels([]).holds_label);
    }

    /// Q-11537: bit 1 follows the log decoder, which takes bytes A.6 does not check.
    #[test]
    fn a_label_change_after_bytes_the_log_decoder_accepts_is_found() {
        let alias = {
            let mut f = Vec::new();
            field(&mut f, 1, &7u32.to_le_bytes());
            field(&mut f, 2, b"abcde");
            f
        };
        let mut padded = entries_body(&[(3, alias.clone()), (10, label_fields(&["a"]))]);
        let pad_at = DATA_PREFIX_LEN + 8 + alias.len();
        assert_ne!(pad_at % 8, 0);
        padded[pad_at] = 0xff;
        let mut reserved = entries_body(&[(3, alias), (10, label_fields(&["a"]))]);
        reserved[DATA_PREFIX_LEN + 2] = 1;
        for body in [padded, reserved] {
            let eb = kvik_log::entries::EntriesBlock::decode(&body).unwrap();
            assert!(eb.entries.iter().any(|e| e.is_label()));
            assert!(segment_labels([body.as_slice()]).holds_label);
        }
    }
}
