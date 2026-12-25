//! A restore record in parts: several consecutive `0x25` records of one restore, read as one (`format.md` A.14 `0x25`
//! field 19; Q-13743).

use std::collections::BTreeSet;

use kvik_log::block::MAX_BODY_LEN;

use super::{FILE_FIXED, RestoreRecord, decode, field, nested_loss, restated};
use crate::fields::u32_at;
use crate::record::{Body, RECORD_PREFIX, Record, RecordError, record_type};

/// The longest body to give [`RestoreRecord::to_bodies`]: a rebuild adds field 100 to a record it carries (Q-13744).
pub const PART_BODY_MAX: usize = MAX_BODY_LEN as usize - 64;

/// What [`RestoreFindings::push`](super::RestoreFindings::push) adds at most, to the first body.
pub(super) const FINDINGS_LEN: usize = field_len(8) + field_len(24);

/// Why a manifest or a set of records that ends inside a restore record is refused.
pub const UNFINISHED: RecordError = RecordError::Invalid("a restore record without all its parts");

/// Why a record of another kind inside a restore record in parts is refused.
pub const INTERRUPTED: RecordError =
    RecordError::Invalid("a record between the parts of a restore record");

/// Field 19: part `number` of `of`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RestorePart {
    /// From 1.
    pub number: u32,
    /// At least 2.
    pub of: u32,
}

impl RestorePart {
    pub(super) fn decode(v: &[u8]) -> Result<Self, RecordError> {
        if v.len() != 8 {
            return Err(RecordError::Invalid("a part number not 8 bytes"));
        }
        let (number, of) = (u32_at(v, 0), u32_at(v, 4));
        if of < 2 || number == 0 || number > of {
            return Err(RecordError::Invalid("a part number out of range"));
        }
        Ok(Self { number, of })
    }

    fn encode(self) -> Vec<u8> {
        [self.number.to_le_bytes(), self.of.to_le_bytes()].concat()
    }
}

/// One `0x25` record: a whole restore record, or one part of one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartRecord {
    /// Which part it is; `None` for a whole record.
    pub part: Option<RestorePart>,
    /// What this record holds: of a part, the repeated fields it lists.
    pub record: RestoreRecord,
}

impl PartRecord {
    /// The record a body holds, checked; `None` for a body that is not a `0x25`.
    pub fn from_body(b: &Body) -> Option<Result<Self, RecordError>> {
        fields_of(b).map(decode)
    }

    /// [`PartRecord::from_body`] without what the repeated fields list.
    fn head(b: &Body) -> Option<Result<Self, RecordError>> {
        let kept = |id: u16| {
            !matches!(
                id,
                field::CARRIED
                    ..=field::FILE
                        | field::FILE_LOSS
                        | field::FILE_LOSS_ACK
                        | field::RESTATED
                        | field::LOG_LOSS_ACK
            )
        };
        fields_of(b).map(|f| {
            let head: Vec<_> = f.iter().filter(|(id, _)| kept(*id)).cloned().collect();
            decode(&head)
        })
    }

    /// Its body.
    pub fn to_body(&self) -> Body {
        let mut b = self.record.to_body();
        if let (Some(p), Body::Other { fields, .. }) = (self.part, &mut b) {
            fields.push((field::PART, p.encode()));
        }
        b
    }
}

fn fields_of(b: &Body) -> Option<&[(u16, Vec<u8>)]> {
    match b {
        Body::Other {
            record_type: record_type::RESTORE,
            fields,
            ..
        } => Some(fields),
        _ => None,
    }
}

/// A field of `len` bytes with its header and padding.
pub(super) const fn field_len(len: usize) -> usize {
    (4 + len).next_multiple_of(4)
}

/// The length of a restore record's body as written; of another body, the prefix alone.
pub fn body_len(b: &Body) -> usize {
    let fields = fields_of(b).unwrap_or_default();
    RECORD_PREFIX
        + fields
            .iter()
            .map(|(_, v)| field_len(v.len()))
            .sum::<usize>()
}

/// The parts of a record being split: each item goes in the last one, or in a new one where it does not fit.
struct Split {
    head: RestoreRecord,
    base: usize,
    max: usize,
    len: usize,
    empty: bool,
    parts: Vec<RestoreRecord>,
}

impl Split {
    fn new(r: &RestoreRecord, max: usize) -> Self {
        let head = RestoreRecord {
            generation: r.generation,
            stamp: r.stamp,
            source_generation: r.source_generation,
            restored_end: r.restored_end,
            carried_ends: Vec::new(),
            losses: Vec::new(),
            acknowledgements: Vec::new(),
            entry_losses: Vec::new(),
            files: Vec::new(),
            file_losses: Vec::new(),
            file_loss_acks: Vec::new(),
            log_loss_acks: Vec::new(),
            drill: r.drill,
        };
        let base = body_len(&head.to_body()) + field_len(8);
        Self {
            base,
            max,
            len: base + FINDINGS_LEN,
            empty: true,
            parts: vec![head.clone()],
            head,
        }
    }

    /// The part an item of `len` bytes, field headers included, goes in.
    fn room(&mut self, len: usize) -> &mut RestoreRecord {
        if !self.empty && self.len + len > self.max {
            self.parts.push(self.head.clone());
            self.len = self.base;
        }
        self.empty = false;
        self.len += len;
        self.parts.last_mut().expect("the first part is there")
    }
}

impl RestoreRecord {
    /// Its bodies, each at most `max_body` bytes with room in the first for the restore's findings: one, without field
    /// 19, where it fits, else its parts in order. An item too long for a body of its own makes one that is longer.
    pub fn to_bodies(&self, max_body: usize) -> Vec<Body> {
        let whole = self.to_body();
        if body_len(&whole) + FINDINGS_LEN <= max_body {
            return vec![whole];
        }
        let parts = self.split(max_body);
        let of = u32::try_from(parts.len()).expect("fewer parts than bytes in a manifest");
        if of < 2 {
            return vec![whole];
        }
        (1..)
            .zip(parts)
            .map(|(number, record)| {
                PartRecord {
                    part: Some(RestorePart { number, of }),
                    record,
                }
                .to_body()
            })
            .collect()
    }

    fn split(&self, max: usize) -> Vec<RestoreRecord> {
        let mut s = Split::new(self, max);
        for e in &self.carried_ends {
            s.room(field_len(16)).carried_ends.push(e.clone());
        }
        for l in &self.losses {
            let seen = self.log_loss_acks.binary_search(&l.identity).is_ok();
            let mut len = field_len(nested_loss(l).len());
            if seen {
                len += field_len(12);
            }
            let p = s.room(len);
            p.losses.push(l.clone());
            if seen {
                p.log_loss_acks.push(l.identity);
            }
        }
        for a in &self.acknowledgements {
            s.room(field_len(36)).acknowledgements.push(*a);
        }
        for l in &self.entry_losses {
            s.room(field_len(nested_loss(l).len()))
                .entry_losses
                .push(l.clone());
        }
        for f in &self.files {
            let mut len = field_len(FILE_FIXED + f.description.encoded_len());
            if restated(f) {
                len += field_len(16);
            }
            s.room(len).files.push(f.clone());
        }
        for l in &self.file_losses {
            let key = (l.identity, l.file_id);
            let acked = self.file_loss_acks.binary_search(&key).is_ok();
            let mut len = field_len(nested_loss(l).len());
            if acked {
                len += field_len(20);
            }
            let p = s.room(len);
            p.file_losses.push(l.clone());
            if acked {
                p.file_loss_acks.push(key);
            }
        }
        s.parts
    }
}

/// The parts of a restore record read so far, some still to come.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Joining {
    /// The number of the last part taken.
    last: RestorePart,
    /// What the parts taken hold.
    record: RestoreRecord,
}

/// A restore record after one more `0x25` record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Joined {
    /// All of it is read.
    Whole(RestoreRecord),
    /// Parts are still to come.
    Open(Joining),
}

/// Takes the next `0x25` record: `open` is what the ones before it left unfinished.
pub fn join(open: Option<Joining>, p: PartRecord) -> Result<Joined, RecordError> {
    let Some(mut j) = open else {
        return match p.part {
            None => Ok(Joined::Whole(p.record)),
            Some(last) if last.number == 1 => Ok(Joined::Open(Joining {
                last,
                record: p.record,
            })),
            Some(_) => Err(RecordError::Invalid(
                "a restore record without its first part",
            )),
        };
    };
    j.last = j.check(&p)?;
    let (to, from) = (&mut j.record, p.record);
    to.carried_ends.extend(from.carried_ends);
    to.losses.extend(from.losses);
    to.acknowledgements.extend(from.acknowledgements);
    to.entry_losses.extend(from.entry_losses);
    to.files.extend(from.files);
    to.file_losses.extend(from.file_losses);
    to.file_loss_acks.extend(from.file_loss_acks);
    to.log_loss_acks.extend(from.log_loss_acks);
    if j.last.number < j.last.of {
        return Ok(Joined::Open(j));
    }
    j.record.check().map_err(RecordError::Invalid)?;
    Ok(Joined::Whole(j.record))
}

impl Joining {
    /// The generation the record is of.
    pub fn generation(&self) -> u32 {
        self.record.generation
    }

    /// Whether `p` is the next part of the same record: its place, when it is.
    pub fn check(&self, p: &PartRecord) -> Result<RestorePart, RecordError> {
        let Some(part) = p.part else {
            return Err(RecordError::Invalid(
                "a whole restore record among the parts of another",
            ));
        };
        if part.of != self.last.of || part.number != self.last.number + 1 {
            return Err(RecordError::Invalid(
                "a part of a restore record missing, repeated or out of order",
            ));
        }
        let (a, b) = (&self.record, &p.record);
        if a.stamp != b.stamp
            || a.generation != b.generation
            || a.source_generation != b.source_generation
            || a.restored_end != b.restored_end
            || a.drill != b.drill
        {
            return Err(RecordError::Invalid("parts of two restore records"));
        }
        Ok(part)
    }
}

/// The generations of `records` that have a whole restore record: one record, or every part of it in order with no
/// other record between them.
pub fn whole_restores<'a>(records: impl IntoIterator<Item = &'a Record>) -> BTreeSet<u32> {
    let mut whole = BTreeSet::new();
    let mut open = None;
    for r in records {
        let before = open.take();
        match PartRecord::head(&r.body).map(|p| p.and_then(|p| join(before, p))) {
            Some(Ok(Joined::Whole(_))) => {
                whole.insert(r.generation);
            }
            Some(Ok(Joined::Open(j))) => open = Some(j),
            Some(Err(_)) | None => {}
        }
    }
    whole
}
