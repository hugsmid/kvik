//! What a restore found while it read the bucket: the ignorable fields of its record (`format.md` A.14 `0x25`;
//! Q-13170). A typed view beside [`RestoreRecord`](super::RestoreRecord), which skips them.

use crate::fields::{u32_of, u64_at, u64_of};
use crate::record::{Body, record_type};

const UNNAMED: u16 = 0x8001;
const MARKER: u16 = 0x8002;

/// The latest last-uploaded marker did not open, and an earlier one was checked (Q-614).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MarkerFallback {
    /// The generation read.
    pub generation: u32,
    /// The sequence of the marker checked.
    pub used: u64,
    /// The later markers passed over.
    pub passed_over: u64,
}

/// What a restore found, beside what its record rules on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RestoreFindings {
    /// Files of the source generation in the bucket that no record read names (Q-613).
    pub unnamed: u64,
    /// An earlier marker than the latest was checked.
    pub marker_fallback: Option<MarkerFallback>,
}

impl RestoreFindings {
    /// Adds the fields that have something to say to `body`, a restore record's.
    pub fn push(&self, body: &mut Body) {
        let Some(fields) = fields_of(body) else {
            return;
        };
        if self.unnamed > 0 {
            fields.push((UNNAMED, self.unnamed.to_le_bytes().to_vec()));
        }
        if let Some(m) = self.marker_fallback {
            let mut v = m.generation.to_le_bytes().to_vec();
            v.extend_from_slice(&[0; 4]);
            v.extend_from_slice(&m.used.to_le_bytes());
            v.extend_from_slice(&m.passed_over.to_le_bytes());
            fields.push((MARKER, v));
        }
        fields.sort_by_key(|(id, _)| *id);
    }

    /// The findings of `body`; a field that is absent, repeated or malformed says nothing.
    pub fn of(body: &Body) -> Self {
        let one = |id: u16| {
            let Body::Other {
                record_type: record_type::RESTORE,
                fields,
                ..
            } = body
            else {
                return None;
            };
            let mut all = fields.iter().filter(|(i, _)| *i == id).map(|(_, v)| v);
            all.next().filter(|_| all.next().is_none())
        };
        Self {
            unnamed: one(UNNAMED).and_then(|v| u64_of(v)).unwrap_or(0),
            marker_fallback: one(MARKER).filter(|v| v.len() == 24).and_then(|v| {
                Some(MarkerFallback {
                    generation: u32_of(&v[..4])?,
                    used: u64_at(v, 8),
                    passed_over: u64_at(v, 16),
                })
            }),
        }
    }
}

fn fields_of(body: &mut Body) -> Option<&mut Vec<(u16, Vec<u8>)>> {
    match body {
        Body::Other {
            record_type: record_type::RESTORE,
            fields,
            ..
        } => Some(fields),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use kvik_log::mark::ResetStamp;

    use super::*;
    use crate::record::Record;
    use crate::restore::RestoreRecord;

    fn record() -> RestoreRecord {
        RestoreRecord {
            generation: 2,
            stamp: ResetStamp {
                sequence: 1,
                nonce: 9,
            },
            source_generation: 1,
            restored_end: (1, 30),
            carried_ends: Vec::new(),
            losses: Vec::new(),
            acknowledgements: Vec::new(),
            entry_losses: Vec::new(),
            files: Vec::new(),
            file_losses: Vec::new(),
            file_loss_acks: Vec::new(),
            log_loss_acks: Vec::new(),
            drill: true,
        }
    }

    fn both() -> RestoreFindings {
        RestoreFindings {
            unnamed: 3,
            marker_fallback: Some(MarkerFallback {
                generation: 1,
                used: 7,
                passed_over: 2,
            }),
        }
    }

    fn body(f: &RestoreFindings) -> Body {
        let mut b = record().to_body();
        f.push(&mut b);
        b
    }

    fn read(b: &[u8]) -> Record {
        let len = u32::from_le_bytes(b[4..8].try_into().unwrap()) as usize;
        Record::decode(b[0], false, &b[16..16 + len]).unwrap()
    }

    #[test]
    fn findings_round_trip_each_alone_and_together() {
        let none = RestoreFindings::default();
        let fallback = RestoreFindings {
            unnamed: 0,
            ..both()
        };
        for f in [
            none,
            RestoreFindings { unnamed: 3, ..none },
            fallback,
            both(),
        ] {
            let b = body(&f);
            assert_eq!(RestoreFindings::of(&b), f);
            assert_eq!(RestoreRecord::from_body(&b), Some(Ok(record())));
        }
    }

    #[test]
    fn a_record_without_findings_keeps_its_bytes() {
        assert_eq!(body(&RestoreFindings::default()), record().to_body());
        let Body::Other { fields, .. } = body(&both()) else {
            unreachable!()
        };
        let ids: Vec<u16> = fields.iter().map(|(id, _)| *id).collect();
        assert!(ids.is_sorted(), "{ids:?}");
        assert_eq!(ids[ids.len() - 2..], [0x8001, 0x8002]);
    }

    /// Q-13863.
    #[test]
    fn a_seen_loss_is_named_beside_the_findings_and_one_that_names_no_carried_loss_is_passed_over()
    {
        let loss = |s: u64| kvik_log::manifest::LostRange {
            identity: (0, s),
            first: (0, s),
            last: (0, s),
            file_id: s,
            offset: 0,
            length: 1,
            cause: kvik_log::manifest::LossCause::Corruption,
            boot_id: [0; 16],
            id_floor: 0,
            time_before: None,
            time_after: None,
            extends: false,
            stamp: None,
            positions: None,
        };
        let r = RestoreRecord {
            losses: vec![loss(3), loss(9)],
            log_loss_acks: vec![(0, 3), (0, 9)],
            ..record()
        };
        let mut b = r.to_body();
        both().push(&mut b);
        assert_eq!(RestoreFindings::of(&b), both());
        assert_eq!(RestoreRecord::from_body(&b), Some(Ok(r.clone())));
        let fields = fields_of(&mut b).unwrap();
        assert!(fields.is_sorted_by_key(|(id, _)| *id));
        fields.retain(|(id, v)| *id != 0x8003 || v[4] == 9);
        fields.push((0x8003, vec![1; 12]));
        fields.push((0x8003, vec![1]));
        let want = RestoreRecord {
            log_loss_acks: vec![(0, 9)],
            ..r
        };
        assert_eq!(RestoreRecord::from_body(&b), Some(Ok(want.clone())));
        let wrong = RestoreRecord {
            log_loss_acks: vec![(0, 4)],
            ..want
        };
        assert!(wrong.check().is_err());
    }

    #[test]
    fn a_malformed_or_repeated_value_reads_as_absent() {
        let with = |fields: &[(u16, Vec<u8>)]| {
            let mut b = record().to_body();
            fields_of(&mut b).unwrap().extend_from_slice(fields);
            assert_eq!(RestoreRecord::from_body(&b), Some(Ok(record())));
            RestoreFindings::of(&b)
        };
        let none = RestoreFindings::default();
        for len in [0, 7, 9] {
            assert_eq!(with(&[(UNNAMED, vec![1; len])]), none, "{len}");
        }
        for len in [0, 23, 25] {
            assert_eq!(with(&[(MARKER, vec![1; len])]), none, "{len}");
        }
        assert_eq!(with(&[(UNNAMED, vec![1; 8]), (UNNAMED, vec![1; 8])]), none);
    }

    #[test]
    fn a_carried_record_keeps_its_findings() {
        let written = Record::new(1, 2, 0, body(&both()));
        let mut carried = read(&written.encode().unwrap());
        carried.epoch = 9;
        carried.old_epoch = Some(1);
        let back = read(&carried.encode().unwrap());
        assert_eq!(back, carried);
        assert_eq!(RestoreFindings::of(&back.body), both());
    }

    #[test]
    fn another_body_holds_no_findings() {
        let mut b = Body::Empty;
        both().push(&mut b);
        assert_eq!(b, Body::Empty);
        assert_eq!(RestoreFindings::of(&b), RestoreFindings::default());
    }
}
