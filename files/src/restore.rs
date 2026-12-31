//! The restore record (`0x25`, `format.md` A.14) as a typed view over [`Body::Other`] (`spec.md` §8 Restore,
//! Generations).

use std::collections::{BTreeMap, BTreeSet};

use kvik_log::Element;
use kvik_log::manifest::{LostRange, RecordPosition};
use kvik_log::mark::ResetStamp;
use kvik_log::setaside::{RestoredEnd, SetAside};
use kvik_log::writer::GenerationStart;

use crate::catalogue::Tier;
use crate::desc::{FileDescription, kind};
use crate::fields::{self, position_bytes, position_of, u32_of, u64_at};
use crate::record::{
    AckedLoss, Body, FIELD_OLD_EPOCH, RecordError, decode_lost, lost_fields, optional, record_type,
    single,
};
use crate::tier::DeepCopy;

mod findings;
mod parts;
mod size;

pub use findings::{MarkerFallback, RestoreFindings};
pub use parts::{
    INTERRUPTED, Joined, Joining, PART_BODY_MAX, PartRecord, RestorePart, UNFINISHED, body_len,
    join, whole_restores,
};
pub use size::{record_bytes, record_bytes_with, segment_entry_bytes};

/// One file a restore lists, with the copy it is restored from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestoredFile {
    /// The file.
    pub description: FileDescription,
    /// The tier the restore places it on (`spec.md` §8 Restore step 3).
    pub tier: Tier,
    /// Its verified copy in the deep tier, which the restore fetches.
    pub copy: DeepCopy,
}

/// A restore record (`0x25`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestoreRecord {
    /// The generation the restore claimed.
    pub generation: u32,
    /// Its reset stamp: the sequence is the generation's first position; the nonce is fresh.
    pub stamp: ResetStamp,
    /// The generation of the records it read.
    pub source_generation: u32,
    /// The last position it restored.
    pub restored_end: RecordPosition,
    /// The ends carried from the restore record it read, each with its generation, in descending generation.
    pub carried_ends: Vec<RestoredEnd>,
    /// The lost ranges carried, ascending by identity.
    pub losses: Vec<LostRange>,
    /// The acknowledged ranges carried, ascending.
    pub acknowledgements: Vec<AckedLoss>,
    /// The recovery-entry loss reports carried (Q-291).
    pub entry_losses: Vec<LostRange>,
    /// The files, ascending by (kind, generation, id); set-aside segments included.
    pub files: Vec<RestoredFile>,
    /// The file-scoped lost-range records carried (fields 14 and 15 present), ascending by identity and `file_id`.
    pub file_losses: Vec<LostRange>,
    /// The carried file-scoped losses the source acknowledged, as (identity, `file_id`), ascending; each names a
    /// `file_losses` entry (Q-8963).
    pub file_loss_acks: Vec<(RecordPosition, u64)>,
    /// The identities in `losses` whose corruption the source names seen, ascending (Q-13863).
    pub log_loss_acks: Vec<RecordPosition>,
    /// A drill's record, which is never uploaded.
    pub drill: bool,
}

mod field {
    pub const GENERATION: u16 = 1;
    pub const STAMP: u16 = 2;
    pub const SOURCE: u16 = 3;
    pub const END: u16 = 4;
    pub const CARRIED: u16 = 5;
    pub const LOSS: u16 = 6;
    pub const ACK: u16 = 7;
    pub const ENTRY_LOSS: u16 = 8;
    pub const FILE: u16 = 9;
    pub const DRILL: u16 = 10;
    pub const FILE_LOSS: u16 = 14;
    pub const FILE_LOSS_ACK: u16 = 15;
    pub const RESTATED: u16 = 16;
    pub const PART: u16 = 19;
    /// Ignorable: an earlier build alerts of the loss again.
    pub const LOG_LOSS_ACK: u16 = 0x8003;
}

/// Bytes of a file field before its description: tier, 3 reserved, copy size, copy SHA-256.
const FILE_FIXED: usize = 44;

fn restated(rf: &RestoredFile) -> bool {
    rf.description.kind == kind::LOG_SEGMENT && rf.copy.restatement != 0
}

fn tier_code(t: Tier) -> u8 {
    match t {
        Tier::Hot => 1,
        Tier::Cold => 2,
        Tier::Deep => 3,
    }
}

fn tier_of(c: u8) -> Option<Tier> {
    Some(match c {
        1 => Tier::Hot,
        2 => Tier::Cold,
        3 => Tier::Deep,
        _ => return None,
    })
}

fn nested_loss(l: &LostRange) -> Vec<u8> {
    let mut out = Vec::with_capacity(160);
    for (id, v) in lost_fields(l) {
        fields::push(&mut out, id, &v).expect("a lost-range field holds at most 16 bytes");
    }
    out
}

fn decode_nested_loss(v: &[u8], field: u16) -> Result<LostRange, RecordError> {
    let list = fields::parse(v).ok_or(RecordError::Invalid(
        "a carried lost range whose fields do not fit",
    ))?;
    let last = if field == field::FILE_LOSS { 15 } else { 13 };
    if list.iter().any(|(id, _)| !(1..=last).contains(id)) {
        return Err(RecordError::Unsupported(Element::Field {
            entry_type: record_type::RESTORE,
            field,
        }));
    }
    decode_lost(&list)
}

fn position_field(v: &[u8]) -> Result<RecordPosition, RecordError> {
    position_of(v).ok_or(RecordError::Invalid("a position not 12 bytes"))
}

impl RestoreRecord {
    /// What it sets aside: its own end plus the carried ones (`spec.md` §8 Restore step 1).
    pub fn set_aside(&self) -> SetAside {
        let own = RestoredEnd {
            generation: self.generation,
            end: self.restored_end,
        };
        SetAside::new(
            std::iter::once(own)
                .chain(self.carried_ends.iter().cloned())
                .collect(),
        )
    }

    /// The start of its generation.
    pub fn generation_start(&self) -> GenerationStart {
        GenerationStart {
            generation: self.generation,
            stamp: self.stamp,
            set_aside: self.set_aside(),
            first_file_id: 0,
        }
    }

    /// Its body: the fields in ascending id order, each repeated field in its stated order (`format.md` A.14).
    pub fn to_body(&self) -> Body {
        let mut f: Vec<(u16, Vec<u8>)> = vec![
            (field::GENERATION, self.generation.to_le_bytes().to_vec()),
            (field::STAMP, self.stamp.encode().to_vec()),
            (field::SOURCE, self.source_generation.to_le_bytes().to_vec()),
            (field::END, position_bytes(self.restored_end).to_vec()),
        ];
        for e in &self.carried_ends {
            let mut v = e.generation.to_le_bytes().to_vec();
            v.extend_from_slice(&position_bytes(e.end));
            f.push((field::CARRIED, v));
        }
        f.extend(self.losses.iter().map(|l| (field::LOSS, nested_loss(l))));
        for a in &self.acknowledgements {
            let mut v = Vec::with_capacity(36);
            v.extend_from_slice(&position_bytes(a.identity));
            v.extend_from_slice(&position_bytes(a.first));
            v.extend_from_slice(&position_bytes(a.last));
            f.push((field::ACK, v));
        }
        f.extend(
            self.entry_losses
                .iter()
                .map(|l| (field::ENTRY_LOSS, nested_loss(l))),
        );
        for rf in &self.files {
            let mut v = vec![tier_code(rf.tier), 0, 0, 0];
            v.extend_from_slice(&rf.copy.size.to_le_bytes());
            v.extend_from_slice(&rf.copy.sha256);
            v.extend_from_slice(&rf.description.encode());
            f.push((field::FILE, v));
        }
        if self.drill {
            f.push((field::DRILL, Vec::new()));
        }
        f.extend(
            self.file_losses
                .iter()
                .map(|l| (field::FILE_LOSS, nested_loss(l))),
        );
        f.extend(self.file_loss_acks.iter().map(|(id, file_id)| {
            let mut v = position_bytes(*id).to_vec();
            v.extend_from_slice(&file_id.to_le_bytes());
            (field::FILE_LOSS_ACK, v)
        }));
        // F-9: present exactly for a restated log segment, in the files' order.
        for rf in self.files.iter().filter(|rf| restated(rf)) {
            let d = &rf.description;
            let mut v = d.generation.to_le_bytes().to_vec();
            v.extend_from_slice(&rf.copy.restatement.to_le_bytes());
            v.extend_from_slice(&d.file_id.to_le_bytes());
            f.push((field::RESTATED, v));
        }
        f.extend(
            self.log_loss_acks
                .iter()
                .map(|id| (field::LOG_LOSS_ACK, position_bytes(*id).to_vec())),
        );
        Body::Other {
            record_type: record_type::RESTORE,
            skippable: false,
            fields: f,
        }
    }

    /// The whole record a body holds, checked; `None` for a body that is not a `0x25`. Ignorable fields are skipped and
    /// an unknown critical field is a version refusal. One part of a record is invalid here ([`PartRecord`] reads it).
    pub fn from_body(b: &Body) -> Option<Result<Self, RecordError>> {
        PartRecord::from_body(b).map(|p| match p? {
            PartRecord { part: None, record } => Ok(record),
            _ => Err(RecordError::Invalid("one part of a restore record")),
        })
    }

    /// The rules of `format.md` A.14 for a restore record.
    pub fn check(&self) -> Result<(), &'static str> {
        if self.generation == 0 {
            return Err("a restore record of generation 0");
        }
        if self.source_generation >= self.generation {
            return Err("a source generation not below the restore's");
        }
        if self.stamp.sequence != 1 || self.stamp.nonce == 0 {
            return Err("a reset stamp not at sequence 1 or with a zero nonce");
        }
        if self.restored_end.0 >= self.generation {
            return Err("a restored end not below the restore's generation");
        }
        if self
            .carried_ends
            .iter()
            .any(|e| e.generation > self.source_generation || e.end.0 >= e.generation)
            || !self
                .carried_ends
                .windows(2)
                .all(|w| w[0].generation > w[1].generation)
        {
            return Err("carried ends out of order or not below their generations");
        }
        let range_ok = |l: &LostRange| l.first <= l.last;
        if !self.losses.iter().all(range_ok)
            || !self.entry_losses.iter().all(range_ok)
            || self.acknowledgements.iter().any(|a| a.first > a.last)
        {
            return Err("a range whose first position is above its last");
        }
        if !self
            .losses
            .windows(2)
            .all(|w| w[0].identity < w[1].identity)
        {
            return Err("carried losses not in strictly ascending order of identity");
        }
        if !self
            .file_losses
            .iter()
            .all(|l| range_ok(l) && l.positions.is_some())
        {
            return Err("a carried file loss without fields 14 and 15, or first above last");
        }
        if !self
            .file_losses
            .windows(2)
            .all(|w| (w[0].identity, w[0].file_id) < (w[1].identity, w[1].file_id))
        {
            return Err(
                "carried file losses not in strictly ascending order of identity and file_id",
            );
        }
        if !self.file_loss_acks.windows(2).all(|w| w[0] < w[1]) {
            return Err("carried file-loss acknowledgements not in strictly ascending order");
        }
        // Ascending, as checked above.
        if !self.file_loss_acks.iter().all(|a| {
            self.file_losses
                .binary_search_by_key(a, |l| (l.identity, l.file_id))
                .is_ok()
        }) {
            return Err("a carried file-loss acknowledgement naming no carried file loss");
        }
        if !self.log_loss_acks.windows(2).all(|w| w[0] < w[1])
            || !self
                .log_loss_acks
                .iter()
                .all(|id| self.losses.iter().any(|l| l.identity == *id))
        {
            return Err("seen losses not in strictly ascending order or naming no carried loss");
        }
        if !self.acknowledgements.windows(2).all(|w| w[0] < w[1]) {
            return Err("carried acknowledgements not in strictly ascending order");
        }
        for rf in &self.files {
            rf.description.check()?;
        }
        let key = |rf: &RestoredFile| {
            let d = &rf.description;
            (d.kind, d.generation, d.file_id)
        };
        if !self.files.windows(2).all(|w| key(&w[0]) < key(&w[1])) {
            return Err("files not in strictly ascending order of kind, generation and id");
        }
        let refs: BTreeSet<_> = self
            .files
            .iter()
            .map(|rf| rf.description.file_ref())
            .collect();
        if refs.len() != self.files.len() {
            return Err("a file listed twice");
        }
        if self
            .files
            .iter()
            .any(|rf| rf.copy.restatement != 0 && rf.description.kind != kind::LOG_SEGMENT)
        {
            return Err("a restatement on a file that is not a log segment");
        }
        Ok(())
    }
}

fn decode(list: &[(u16, Vec<u8>)]) -> Result<PartRecord, RecordError> {
    let mut own: Vec<(u16, &[u8])> = Vec::with_capacity(list.len());
    for (id, v) in list {
        match *id {
            FIELD_OLD_EPOCH => {
                return Err(RecordError::Invalid(
                    "field 100 held among a record's fields",
                ));
            }
            field::LOG_LOSS_ACK => own.push((*id, v)),
            0x8000.. => {}
            field::GENERATION..=field::DRILL
            | field::FILE_LOSS
            | field::FILE_LOSS_ACK
            | field::RESTATED
            | field::PART => own.push((*id, v)),
            _ => {
                return Err(RecordError::Unsupported(Element::Field {
                    entry_type: record_type::RESTORE,
                    field: *id,
                }));
            }
        }
    }
    let u32f = |id| {
        single(&own, id)
            .and_then(|v| u32_of(v).ok_or(RecordError::Invalid("a u32 field not 4 bytes")))
    };
    let all = |id: u16| own.iter().filter(move |(i, _)| *i == id).map(|(_, v)| *v);
    let stamp = ResetStamp::decode(single(&own, field::STAMP)?)
        .ok_or(RecordError::Invalid("a reset stamp not 16 bytes"))?;
    let carried_ends = all(field::CARRIED)
        .map(|v| {
            if v.len() != 16 {
                return Err(RecordError::Invalid("a carried end not 16 bytes"));
            }
            Ok(RestoredEnd {
                generation: u32_of(&v[..4]).unwrap_or_default(),
                end: position_field(&v[4..])?,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let losses = all(field::LOSS)
        .map(|v| decode_nested_loss(v, field::LOSS))
        .collect::<Result<Vec<_>, _>>()?;
    let acknowledgements = all(field::ACK)
        .map(|v| {
            if v.len() != 36 {
                return Err(RecordError::Invalid("an acknowledged range not 36 bytes"));
            }
            Ok(AckedLoss {
                identity: position_field(&v[..12])?,
                first: position_field(&v[12..24])?,
                last: position_field(&v[24..])?,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let entry_losses = all(field::ENTRY_LOSS)
        .map(|v| decode_nested_loss(v, field::ENTRY_LOSS))
        .collect::<Result<Vec<_>, _>>()?;
    let files = all(field::FILE)
        .map(|v| {
            if v.len() < FILE_FIXED {
                return Err(RecordError::Invalid(
                    "a restored file shorter than 44 bytes",
                ));
            }
            let tier = tier_of(v[0]).ok_or(RecordError::Invalid("an unknown tier"))?;
            let mut sha256 = [0u8; 32];
            sha256.copy_from_slice(&v[12..FILE_FIXED]);
            Ok(RestoredFile {
                description: FileDescription::decode(&v[FILE_FIXED..])
                    .map_err(RecordError::Invalid)?,
                tier,
                copy: DeepCopy {
                    size: u64_at(v, 4),
                    sha256,
                    restatement: 0,
                },
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut files = files;
    let mut segments = BTreeMap::new();
    if all(field::RESTATED).next().is_some() {
        for (i, rf) in files.iter().enumerate() {
            let d = &rf.description;
            if d.kind == kind::LOG_SEGMENT {
                segments.entry((d.generation, d.file_id)).or_insert(i);
            }
        }
    }
    let mut last = None;
    for v in all(field::RESTATED) {
        if v.len() != 16 {
            return Err(RecordError::Invalid("a restatement not 16 bytes"));
        }
        let generation = u32_of(&v[..4]).unwrap_or_default();
        let n = u32_of(&v[4..8]).unwrap_or_default();
        let file_id = u64_at(v, 8);
        if n == 0 {
            return Err(RecordError::Invalid("a restatement of 0 in field 16"));
        }
        if last.is_some_and(|l| l >= (generation, file_id)) {
            return Err(RecordError::Invalid(
                "restatements not in strictly ascending order of generation and file_id",
            ));
        }
        last = Some((generation, file_id));
        let i = segments
            .get(&(generation, file_id))
            .ok_or(RecordError::Invalid(
                "a restatement naming no restored log segment",
            ))?;
        files[*i].copy.restatement = n;
    }
    let file_losses = all(field::FILE_LOSS)
        .map(|v| decode_nested_loss(v, field::FILE_LOSS))
        .collect::<Result<Vec<_>, _>>()?;
    let file_loss_acks = all(field::FILE_LOSS_ACK)
        .map(|v| {
            if v.len() != 20 {
                return Err(RecordError::Invalid(
                    "a carried file-loss acknowledgement not 20 bytes",
                ));
            }
            Ok((position_field(&v[..12])?, u64_at(v, 12)))
        })
        .collect::<Result<Vec<_>, _>>()?;
    // Ignorable, so a value that says nothing here is passed over and the rest read in order.
    let seen: BTreeSet<_> = all(field::LOG_LOSS_ACK).filter_map(position_of).collect();
    let log_loss_acks = seen
        .into_iter()
        .filter(|id| losses.iter().any(|l| l.identity == *id))
        .collect();
    let drill = match optional(&own, field::DRILL)? {
        None => false,
        Some([]) => true,
        Some(_) => return Err(RecordError::Invalid("field 10 holds a value")),
    };
    let part = optional(&own, field::PART)?
        .map(RestorePart::decode)
        .transpose()?;
    let record = RestoreRecord {
        generation: u32f(field::GENERATION)?,
        stamp,
        source_generation: u32f(field::SOURCE)?,
        restored_end: position_field(single(&own, field::END)?)?,
        carried_ends,
        losses,
        acknowledgements,
        entry_losses,
        files,
        file_losses,
        file_loss_acks,
        log_loss_acks,
        drill,
    };
    record.check().map_err(RecordError::Invalid)?;
    Ok(PartRecord { part, record })
}

#[cfg(test)]
mod tests;
