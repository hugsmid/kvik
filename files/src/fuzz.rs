//! The entry point of the fuzz target (`files/fuzz`), also run over generated inputs by the stable test suite.

use crate::catalogue::{Catalogue, Tier};
use crate::desc::{FileClass, FileDescription, FileRef, kind};
use crate::image::read_with_stats;
use crate::record::{Body, Publish, Record, is_canonical, record_type};
use crate::residence::{RELEASED_NO_COPY, RESIDES_COLD, RESIDES_HOT, Residence};
use crate::tier::{CopyVerified, DeepCopy, TierGone};
use crate::withdrawn::SegmentWithdrawn;

/// Feeds `data` to the manifest reader and to each record decoder, and checks what they report. Panics only if a
/// check fails (a bug); never for any input.
///
/// The store id is taken from the bytes where the header holds it, so mutated valid manifests reach the records.
pub fn decode_all(data: &[u8]) {
    let mut store_id = [0u8; 16];
    if let Some(s) = data.get(40..56) {
        store_id.copy_from_slice(s);
    }
    let (img, stats) = read_with_stats(data, &store_id);
    assert!(
        stats.within_manifest_bound(data.len() as u64),
        "{stats:?} for {} bytes",
        data.len()
    );
    if let Ok(img) = img {
        let len = data.len() as u64;
        let mut at = 64u64;
        let mut last = 0u64;
        let mut spans = img.corrupt.iter().peekable();
        for p in &img.records {
            if let Some(s) = spans.next_if(|s| s.end == p.offset) {
                assert!(s.offset == at && s.offset < s.end && s.after_epoch == last);
                assert_eq!(s.before_epoch, Some(p.record.epoch));
                at = s.end;
            }
            assert_eq!(p.offset, at, "records and spans tile the file");
            assert!(p.record.epoch > last, "epochs rise");
            last = p.record.epoch;
            at = p.end;
            // A valid record encodes again and reads back as itself.
            let b = p.record.encode().expect("a valid record encodes");
            assert!(is_canonical(&b), "its encoding is canonical");
            let end = (p.end as usize).min(data.len());
            if is_canonical(&data[p.offset as usize..end]) {
                assert_eq!(&data[p.offset as usize..end], &b[..]);
            }
        }
        // A span with no later record holds the rest of the file (Q-650).
        let open = spans.next();
        if let Some(s) = open {
            assert!(
                s.before_epoch.is_none() && s.offset == at && s.end == len && s.after_epoch == last
            );
        }
        assert!(spans.next().is_none());
        assert_eq!(img.valid_end, at.min(len));
        assert_eq!(img.torn, open.is_none() && len > img.valid_end);
    }
    for t in [
        record_type::EMPTY,
        record_type::PUBLISH,
        record_type::SEALED,
        record_type::LOST_RANGE,
        record_type::ACKNOWLEDGEMENT,
        record_type::RESTORE,
        record_type::REBUILD,
        record_type::RESIDENCE,
        record_type::TIER_MOVE,
        record_type::TIER_GONE,
        record_type::SEGMENT_WITHDRAWN,
        0x50,
    ] {
        for skippable in [false, true] {
            if let Ok(r) = Record::decode(t, skippable, data)
                && let Ok(b) = r.encode()
            {
                let again =
                    Record::decode(t, skippable || b[1] & 1 != 0, &b[16..16 + data_len(&b)]);
                assert_eq!(again.as_ref(), Ok(&r), "a decoded record round-trips");
            }
        }
    }
    if let Ok(r) = Record::decode(record_type::RESIDENCE, false, data)
        && let Some(Ok(v)) = Residence::from_body(&r.body)
    {
        assert_eq!(
            Residence::from_body(&v.to_body()),
            Some(Ok(v)),
            "a residence record round-trips"
        );
    }
    if let Ok(r) = Record::decode(record_type::SEGMENT_WITHDRAWN, false, data)
        && let Some(Ok(w)) = SegmentWithdrawn::from_body(&r.body)
    {
        assert_eq!(
            SegmentWithdrawn::from_body(&w.to_body()),
            Some(Ok(w)),
            "a segment withdrawn record round-trips"
        );
    }
    if let Ok(d) = FileDescription::decode(data) {
        assert_eq!(FileDescription::decode(&d.encode()), Ok(d));
    }
}

/// Feeds `data` to the local tier records (`format.md` A.14 `0x27` tier 2, `0x29` values 2 and 3, `0x2A`): each
/// decoder as a record body, then, read as a stream of steps over five files, the catalogue fold. Panics only if a
/// check fails: a typed record that does not round-trip, a refused record that changed the catalogue, or an accepted
/// move that leaves a file elsewhere than it says.
pub fn cold_records(data: &[u8]) {
    for t in [
        record_type::TIER_MOVE,
        record_type::RESIDENCE,
        record_type::TIER_GONE,
    ] {
        let Ok(r) = Record::decode(t, false, data) else {
            continue;
        };
        if let Some(Ok(v)) = Residence::from_body(&r.body) {
            assert_eq!(Residence::from_body(&v.to_body()), Some(Ok(v)));
        }
        if let Some(Ok(g)) = TierGone::from_body(&r.body) {
            assert_eq!(TierGone::from_body(&g.to_body()), Some(Ok(g)));
        }
        if let Some(Ok(c)) = CopyVerified::from_body(&r.body) {
            assert_eq!(CopyVerified::from_body(&c.to_body()), Some(Ok(c)));
        }
    }
    let files: Vec<FileDescription> = (0u8..5).map(fuzz_file).collect();
    let mut c = Catalogue::new();
    let start = [
        Body::Sealed(files[..3].to_vec()),
        Body::Publish(Publish {
            published: files[3..].to_vec(),
            ..Publish::default()
        }),
    ];
    for (b, e) in start.into_iter().zip(1u64..) {
        c.apply(&Record::new(e, 0, 0, b))
            .expect("the fuzz start folds");
    }
    for (step, epoch) in data.chunks(2).zip(3u64..) {
        let [op, arg] = *step else { break };
        let named: Vec<FileDescription> = (0..5)
            .filter(|i| arg & (1 << i) != 0)
            .map(|i| files[i].clone())
            .collect();
        let one = files[usize::from(arg % 5)].clone();
        let body = match op % 6 {
            0 => CopyVerified {
                tier: Tier::Cold,
                copy: DeepCopy {
                    size: 1,
                    sha256: if arg & 0x80 == 0 { one.hash } else { [0; 32] },
                    restatement: 0,
                },
                file: one,
            }
            .to_body(),
            1 | 2 if !named.is_empty() => Residence {
                segments: named.clone(),
                residence: if op % 6 == 1 {
                    RESIDES_COLD
                } else {
                    RESIDES_HOT
                },
            }
            .to_body(),
            3 if one.kind == kind::LOG_SEGMENT => Residence {
                segments: vec![one],
                residence: RELEASED_NO_COPY,
            }
            .to_body(),
            4 => Body::Publish(Publish {
                retired: vec![one],
                ..Publish::default()
            }),
            5 => TierGone {
                tier: Tier::Cold,
                store_id: [0; 16],
                through: epoch - 1 + u64::from(arg >> 7),
            }
            .to_body(),
            _ => Body::Empty,
        };
        let mut r = Record::new(epoch, 0, 0, body);
        r.old_epoch = (op & 0x80 != 0).then_some(epoch);
        let before = c.clone();
        match c.apply(&r) {
            Err(_) => assert_eq!(c, before, "a refused record changes nothing"),
            Ok(()) => {
                if let Some(Ok(v)) = Residence::from_body(&r.body)
                    && v.residence != RELEASED_NO_COPY
                {
                    let to = if v.residence == RESIDES_COLD {
                        Tier::Cold
                    } else {
                        Tier::Hot
                    };
                    for d in &v.segments {
                        if let Some(e) = c.file(d.file_ref()) {
                            assert_eq!(e.tier, to, "a moved file resides where the record says");
                        }
                    }
                }
                if TierGone::from_body(&r.body).is_some() {
                    assert!(c.files().all(|e| !e.verified.contains(&Tier::Cold)));
                }
            }
        }
    }
}

fn fuzz_file(i: u8) -> FileDescription {
    let segment = i < 3;
    let file_id = u64::from(i) + 1;
    let mut hash = [0u8; 32];
    hash[0] = i + 1;
    FileDescription {
        kind: if segment {
            kind::LOG_SEGMENT
        } else {
            kind::COMPACTED
        },
        class: if segment {
            FileClass::None
        } else {
            FileClass::Current
        },
        generation: 0,
        file_id,
        range: Some(((0, file_id * 10), (0, file_id * 10 + 9))),
        hash,
        inputs: if segment {
            Vec::new()
        } else {
            vec![FileRef {
                kind: kind::LOG_SEGMENT,
                file_id: u64::from(i) - 2,
            }]
        },
    }
}

/// The body length of an encoded block.
fn data_len(block: &[u8]) -> usize {
    u32::from_le_bytes([block[4], block[5], block[6], block[7]]) as usize
}
