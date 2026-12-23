//! The entry point of the fuzz targets (`log/fuzz`), also run over generated inputs by the stable test suite.

use crate::batch::SegmentIdentity;
use crate::block::{BLOCK_HEADER_LEN, block_type};
use crate::body::{Commit, DataPrefix, SegmentIndex, Trailer, decode_end_marker};
use crate::bytes::{u32_at, u64_at};
use crate::content::BatchContent;
use crate::entries::EntriesBlock;
use crate::facts::FactsBlock;
use crate::header::{FileHeader, HEADER_LEN};
use crate::lease::LeaseSlot;
use crate::mark::read_mark;
use crate::scan::{Found, ScanLimit, ScanReport, Scanner, Tail, scan_with_stats};

/// A scan that keeps the content its checks decoded finds what one that does not finds, and that content is what
/// [`BatchContent::decode`] gives, with the same work counted (Q-990).
fn same_with_kept_content(data: &[u8], id: &SegmentIdentity, limit: ScanLimit) {
    let (Ok(plain), Ok(kept)) = (
        Scanner::new(data, id, limit),
        Scanner::new(data, id, limit).map(Scanner::keeping_content),
    ) else {
        return;
    };
    let mut plain_scanner = plain;
    let plain: Vec<_> = plain_scanner.by_ref().collect();
    let mut kept_scanner = kept;
    let mut found = Vec::new();
    while let Some(f) = kept_scanner.next() {
        if let Ok(Found::Batch(b)) = &f {
            let content = kept_scanner.take_content();
            assert_eq!(
                content.as_ref().ok_or(()),
                BatchContent::decode(b).as_ref().map_err(|_| ())
            );
        }
        found.push(f);
    }
    assert_eq!(
        plain, found,
        "a scan keeping content finds what one without does"
    );
    assert_eq!(plain_scanner.stats(), kept_scanner.stats());
}

/// Feeds `data` to every decoder of this crate as a log segment, a mark file, a lease file, a registry file and each
/// body type, and
/// checks what a scan reports. Panics only if a check fails (a bug); never for any input.
///
/// The segment identity is taken from the bytes where the header would be, so mutated valid segments reach the
/// batch checks.
pub fn decode_all(data: &[u8]) {
    let id = if data.len() >= HEADER_LEN {
        let mut store_id = [0u8; 16];
        store_id.copy_from_slice(&data[40..56]);
        SegmentIdentity {
            store_id,
            file_id: u64_at(data, 16),
            generation: u32_at(data, 12),
        }
    } else {
        SegmentIdentity {
            store_id: [0; 16],
            file_id: 0,
            generation: 0,
        }
    };
    let len = data.len() as u64;
    let marks = [
        len & !7,
        (len / 2) & !7,
        data.get(..8).map_or(0, |_| u64_at(data, 0) % (len + 64)) & !7,
    ];
    let (end, stats) = scan_with_stats(data, &id, ScanLimit::End);
    assert!(stats.within_bound(len), "{stats:?} for {len} bytes");
    // The chain ends read ahead find the candidates the walked chains find (Q-873).
    let walked = crate::scan::legacy::scan_with_walked_links(data, &id, ScanLimit::End).0;
    assert!(
        end == walked,
        "the chain ends and the walked chains disagree"
    );
    if let Ok(r) = end {
        check(&r, len, true);
        if let Some(s) = &r.seal {
            assert!(s.end <= len && s.trailer_offset < s.end && s.start <= s.trailer_offset);
            let _ = s.file_crc_matches(data);
        }
        for b in &r.batches {
            // The reader applied the body checks, so the content decodes; canonical content encodes again.
            assert!(
                BatchContent::decode(b).is_ok(),
                "accepted batch at {} does not decode",
                b.offset
            );
            if let Ok(c) = BatchContent::decode_canonical(b) {
                assert!(
                    c.encode(&id, b.offset, b.commit.commit_time).is_ok(),
                    "batch at {}",
                    b.offset
                );
            }
        }
    }
    for m in marks {
        let (r, stats) = scan_with_stats(data, &id, ScanLimit::Mark(m));
        assert!(stats.within_bound(len), "{stats:?} for {len} bytes");
        let walked = crate::scan::legacy::scan_with_walked_links(data, &id, ScanLimit::Mark(m)).0;
        assert!(
            r == walked,
            "the chain ends and the walked chains disagree below {m}"
        );
        if let Ok(r) = r {
            check(&r, m, false);
        }
    }
    let (_, stats) = crate::scan::legacy::scan_ignoring_seal(data, &id, false);
    assert!(stats.within_bound(len), "{stats:?} for {len} bytes");
    // As a manifest (A.14), read by the start's reader for the store its header names.
    let (_, stats) = crate::manifest::read_manifest_with_stats(data, &id.store_id);
    assert!(
        stats.within_manifest_bound(len),
        "{stats:?} for {len} bytes"
    );
    for limit in [ScanLimit::End, ScanLimit::Mark(marks[0])] {
        same_with_kept_content(data, &id, limit);
    }
    let _ = FileHeader::decode(data);
    let _ = read_mark(data, &id.store_id);
    // As a mark file: the store id where slot 0 holds it.
    if let Some(store) = data.get(16..32) {
        let mut store_id = [0u8; 16];
        store_id.copy_from_slice(store);
        let _ = read_mark(data, &store_id);
    }
    // As a lease file (A.15), judged for the store its header names.
    if let Some(l) = LeaseSlot::decode_file(data, &id.store_id) {
        assert_eq!(
            LeaseSlot::decode_file(&l.encode_file(id.store_id, id.generation), &id.store_id),
            Some(l)
        );
    }
    let body = data.get(BLOCK_HEADER_LEN.min(data.len())..).unwrap_or(&[]);
    let _ = DataPrefix::decode(block_type::FACTS, body);
    let _ = DataPrefix::decode(block_type::ENTRIES, body);
    let _ = Commit::decode(body);
    let _ = SegmentIndex::decode(body);
    let _ = Trailer::decode(body);
    let _ = decode_end_marker(body);
    // Every block body by its declared length, without the checksum gate, so the body decoders see the real bodies
    // of mutated segments.
    let mut at = HEADER_LEN;
    for _ in 0..256 {
        let Some(h) = data.get(at..at + BLOCK_HEADER_LEN) else {
            break;
        };
        let len = u32_at(h, 4) as usize;
        let start = at + BLOCK_HEADER_LEN;
        let b = &data[start..start.saturating_add(len).min(data.len())];
        let _ = FactsBlock::decode(b);
        let _ = EntriesBlock::decode(b);
        at = start.saturating_add(len.div_ceil(8) * 8);
    }
    for d in [data, body] {
        let _ = FactsBlock::decode(d);
        let _ = FactsBlock::decode_canonical(d);
        let _ = EntriesBlock::decode(d);
        let _ = EntriesBlock::decode_canonical(d);
    }
    // As a registry file (A.16), judged for the store its header names: what decodes encodes again to a file that
    // decodes to the same content.
    if let Ok(f) = crate::registry::decode(data, &id.store_id)
        && let Ok(again) = crate::registry::encode(&f, id.store_id, id.file_id, 0)
    {
        assert_eq!(
            crate::registry::decode(&again, &id.store_id).ok(),
            Some(f),
            "a registry file does not survive encoding again"
        );
    }
}

/// Batches and regions are in file order, do not overlap and lie below `limit`; sequences increase.
fn check(r: &ScanReport<'_>, limit: u64, to_end: bool) {
    let mut spans: Vec<(u64, u64)> = r.batches.iter().map(|b| (b.offset, b.end())).collect();
    spans.extend(r.regions.iter().map(|g| (g.start, g.end)));
    spans.sort_unstable();
    let mut at = HEADER_LEN as u64;
    for (s, e) in spans {
        assert!(
            s >= at && s < e && e <= limit.max(HEADER_LEN as u64),
            "span {s}..{e} after {at}, limit {limit}"
        );
        at = e;
    }
    for w in r.batches.windows(2) {
        assert!(w[1].commit.first_sequence > w[0].commit.last_sequence);
    }
    for b in &r.batches {
        assert_eq!(b.end() % 8, b.offset % 8);
        assert_eq!(
            b.commit.last_sequence + 1 - b.commit.first_sequence,
            b.entry_count()
        );
    }
    match (&r.tail, to_end) {
        (Some(Tail::Torn { start, end, .. }), true) => assert!(start < end && *end <= limit),
        (Some(Tail::Clean { offset }), true) => assert!(*offset <= limit.max(HEADER_LEN as u64)),
        (None, _) | (Some(_), false) => {}
    }
}

/// Feeds `data` to the derived-file decoders (`format.md` A.18), with the store id taken from where the header would
/// hold it, and checks that whatever decodes encodes to bytes that decode to the same value. Panics only if a check
/// fails; never for any input.
pub fn decode_derived(data: &[u8]) {
    use crate::directory::logdir::{Group, Root};
    use crate::directory::series::SeriesDirectory;
    use crate::directory::status::StatusFile;
    let mut store_id = [0u8; 16];
    if let Some(s) = data.get(40..56) {
        store_id.copy_from_slice(s);
    }
    if let Ok((f, r)) = Root::decode(data, &store_id) {
        let again = r.encode(f, store_id).expect("a decoded root encodes");
        assert_eq!(Root::decode(&again, &store_id).expect("again"), (f, r));
    }
    if let Ok((f, (g, _))) = Group::decode(data, &store_id) {
        let again = g.encode(f, store_id).expect("a decoded group encodes");
        assert_eq!(Group::decode(&again, &store_id).expect("again").1.0, g);
    }
    if let Ok((f, d)) = SeriesDirectory::decode(data, &store_id) {
        let again = d
            .encode(f, store_id)
            .expect("a decoded series directory encodes");
        assert_eq!(
            SeriesDirectory::decode(&again, &store_id).expect("again"),
            (f, d)
        );
    }
    if let Ok((f, s)) = StatusFile::decode(data, &store_id) {
        let again = s
            .encode(f, store_id)
            .expect("a decoded status file encodes");
        assert_eq!(
            StatusFile::decode(&again, &store_id).expect("again"),
            (f, s)
        );
    }
}

/// Feeds `data` as the fields of one label change (`format.md` A.6 type 10) to the keeping decoder and to `check`:
/// their verdicts agree, and a decoded entry encodes to the canonical bytes, which decode to it again. Panics only if
/// a check fails; never for any input.
pub fn decode_label(data: &[u8]) {
    use crate::entries::entry_type;
    let mut body = vec![0u8; crate::body::DATA_PREFIX_LEN];
    DataPrefix {
        first_sequence: 1,
        received_at: 0,
        count: 1,
    }
    .write(&mut body);
    let len = data.len().min(u16::MAX as usize);
    body.extend_from_slice(&[entry_type::LABEL, 0, 0, 0]);
    body.extend_from_slice(&(len as u32).to_le_bytes());
    body.extend_from_slice(&data[..len]);
    body.resize(body.len().div_ceil(8) * 8, 0);
    let kept = EntriesBlock::decode(&body);
    assert_eq!(
        EntriesBlock::check(&body),
        kept.as_ref().map(|_| ()).map_err(Clone::clone),
        "check and decode agree"
    );
    if let Ok(b) = kept {
        let again = b.encode().expect("a decoded label change encodes");
        assert_eq!(
            EntriesBlock::decode_canonical(&again).expect("canonical"),
            b
        );
    }
}

/// Feeds `data` to the cursor file and store descriptor decoders (`format.md` A.15, A.12), as a whole file and as the
/// body of a checksum-valid block of each type; whatever decodes must encode to bytes that decode to the same value.
/// Panics only if a check fails; never for any input.
pub fn decode_control(data: &[u8]) {
    use crate::cursor;
    use crate::header::kind;
    let mut id = [0u8; 16];
    if let Some(s) = data.get(40..56) {
        id.copy_from_slice(s);
    }
    let framed = |k: u8, t: u8| {
        let mut f = FileHeader::new(k, 0, 0, 0, id).encode().to_vec();
        crate::block::encode_block(t, 0, data, &mut f).expect("a fuzz input fits a block");
        f
    };
    for f in [data.to_vec(), framed(kind::CURSOR, 0x30)] {
        if let Ok(c) = cursor::decode(&f, &id) {
            let mut again = cursor::encode_header(id, c.generation, 0).to_vec();
            again.extend(cursor::encode_block(&c.state).expect("a decoded cursor encodes"));
            assert_eq!(
                cursor::decode(&again, &id).expect("again").state,
                c.state,
                "a cursor round-trips"
            );
        }
    }
    if let Some(c) = cursor::decode_checkpoint(data) {
        let again = cursor::encode_checkpoint(&c).expect("a decoded checkpoint encodes");
        assert_eq!(cursor::decode_checkpoint(&again), Some(c));
    }
    for f in [data.to_vec(), framed(kind::STORE, 0x01)] {
        if let Ok(d) = crate::store::StoreDescriptor::decode(&f)
            // `encode` cuts a longer software version.
            && d.software.as_ref().is_none_or(|s| s.len() <= 255)
            && let Ok(again) = d.encode()
        {
            assert_eq!(
                crate::store::StoreDescriptor::decode(&again).expect("again"),
                d
            );
        }
    }
}
