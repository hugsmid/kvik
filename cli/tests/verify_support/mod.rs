//! A golden store built with the crates' own encoders, damaged per test, and the verify run against it.

#![allow(dead_code, unused_imports)]
pub use std::collections::BTreeMap;
pub use std::path::PathBuf;
pub use std::process::Command;
pub use std::sync::Arc;

pub use kvik::Timestamp;
pub use kvik::env::{Env, Fs, ManualClock, MemFs, OpenMode};
pub use kvik_chunk::file::{
    Batch as ChunkBatch, Class as ChunkClass, CompactedFile, Description as ChunkDesc,
    Fact as ChunkFact, FileWriter, Identity as ChunkId, Input as ChunkInput, Level as ChunkLevel,
    Reach, Series as ChunkSeries, extract as extract_chunk_index,
};
pub use kvik_files::desc::{FileClass, FileDescription, FileRef, kind as man_kind};
pub use kvik_files::record::{Body as ManBody, Publish, Record as ManRecord};
pub use kvik_log::batch::SegmentIdentity;
pub use kvik_log::block::{BlockHeader, block_type, encode_block};
pub use kvik_log::body::{DataPrefix, IndexRecord, decode_end_marker};
pub use kvik_log::content::{BatchContent, Item};
pub use kvik_log::crc::crc32c;
pub use kvik_log::cursor::{
    CursorState, encode_block as encode_cursor_block, encode_header as encode_cursor_header,
};
pub use kvik_log::directory::{
    Frame as DerivedFrame,
    logdir::{Group as LogDirGroup, Root as LogDirRoot, SegmentRecord},
    series::{SeriesDirectory, SeriesEntry},
    status::StatusFile,
};
pub use kvik_log::entries::{Definition, Entry, Kind as LogKind, Retention, Timing, Versioning};
pub use kvik_log::facts::{FactFlags, FactRow, Quality, Value as LogValue, ValueType};
pub use kvik_log::header::{FileHeader, HEADER_LEN};
pub use kvik_log::lease::{LeaseSlot, lease_name};
pub use kvik_log::manifest::{LossCause, LostRange, encode_initial};
pub use kvik_log::mark::{MARK_LEN, MarkSlot, ResetStamp};
pub use kvik_log::registry::{RegistryFile, encode as encode_registry};
pub use kvik_log::scan::{ScanLimit, scan};
pub use kvik_log::segment::SegmentImage;
pub use kvik_log::series_batches::{BatchRef, SeriesBatches};
pub use kvik_log::store::StoreDescriptor;
pub use kvik_log::writer::Position;
pub use kvik_tree::part::{
    Class as TreeClass, Entry as TreeEntry, KIND as KIND_TREE_PART, Part as TreePart,
    Run as TreeRun,
};
pub use kvik_tree::root::{Covered, KIND as KIND_TREE_ROOT, Root as TreeRoot};
pub use kvik_tree::set::part_ref;
pub use kvik_tree::{
    Kind as TreeKind, LEVELS, MINUTE, Params as TreeParams, Value as TreeValue,
    encode as encode_tree_node, fold as fold_tree_node,
};
pub use sha2::{Digest, Sha256};

pub const STORE_ID: [u8; 16] = [0x11; 16];
pub const BOOT_ID: [u8; 16] = [0x22; 16];
pub const READER_ID: [u8; 16] = [0x33; 16];
// UTC 2026-01-01T00:00:00Z, exact multiple of MINUTE and DAY.
pub const T0: i64 = 1_767_225_600_000_000_000;
pub const S: i64 = 1_000_000_000;

pub struct GoldenStore {
    pub fs: Arc<MemFs>,
    pub dir: PathBuf,
    pub env: Env,
    pub kvl1_hash: [u8; 32],
    pub kvc1_hash: [u8; 32],
    pub kvc1_layout: kvik_files::layout::CompactedLayout,
    pub tree_node_bytes: Vec<u8>,
    pub manifest_end_epoch2: u64,
    pub manifest_crc_epoch2: u32,
}

impl GoldenStore {
    pub fn new() -> Self {
        let fs = Arc::new(MemFs::new());
        let dir = PathBuf::from("store");
        for sub in [
            "",
            "log",
            "data",
            "tree",
            "cursors",
            "leases",
            "registry",
            "registry/labels",
            "derived",
        ] {
            let p = if sub.is_empty() {
                dir.clone()
            } else {
                dir.join(sub)
            };
            fs.create_dir_all(&p).unwrap();
        }

        let put = |rel: &str, bytes: &[u8]| {
            let p = dir.join(rel);
            let f = fs.open(&p, OpenMode::CreateNew).unwrap();
            f.write_at(bytes, 0).unwrap();
        };

        // 1. STORE & LOCK
        let desc = StoreDescriptor {
            store_id: STORE_ID,
            created_at: T0,
            site_zone: "Etc/UTC".into(),
            tzdata: "2025b".into(),
            software: None,
        };
        put("STORE", &desc.encode().unwrap());
        put("LOCK", b"");

        // Series definition entry at sequence 1.
        let def = Definition {
            id: 1,
            name: "site/meter/power".into(),
            kind: LogKind::Gauge,
            value_type: ValueType::F64,
            scale: None,
            unit: "W".into(),
            expected_interval: None,
            staleness: None,
            record_on_change: false,
            counter: None,
            lateness_bound: 0,
            state_names: Vec::new(),
            versioning: Versioning::None,
            timing: Timing::Observed,
            interval: None,
            retention: Retention::default(),
            excess_precision: None,
            staleness_set: false,
        };
        let def_entry = Entry::Definition(Box::new(def));

        let fact_at = |t: i64, v: f64| {
            Item::Fact(FactRow {
                series_id: 1,
                t,
                quality: Quality::Good,
                flags: FactFlags::default(),
                value: LogValue::F64(v.to_bits()),
                changed_at: None,
            })
        };

        // 2. Sealed segment 1: seq 1 (Definition) + seq 2..=3 (Facts).
        let kvl1_bytes = build_sealed_segment(
            0,
            1,
            &[
                (1, T0, T0, vec![Item::Entry(Box::new(def_entry.clone()))]),
                (
                    2,
                    T0 + 10 * S,
                    T0 + 10 * S,
                    vec![fact_at(T0, 100.0), fact_at(T0 + 10 * S, 105.0)],
                ),
            ],
        );
        let kvl1_rel = "log/00000000-0000000000000001.kvl";
        put(kvl1_rel, &kvl1_bytes);
        let kvl1_hash: [u8; 32] = Sha256::digest(&kvl1_bytes).into();

        // 3. Sealed segment 2: seq 4 (Fact).
        let kvl2_bytes = build_sealed_segment(
            0,
            2,
            &[(
                4,
                T0 + 20 * S,
                T0 + 20 * S,
                vec![fact_at(T0 + 20 * S, 110.0)],
            )],
        );
        let kvl2_rel = "log/00000000-0000000000000002.kvl";
        put(kvl2_rel, &kvl2_bytes);
        let kvl2_hash: [u8; 32] = Sha256::digest(&kvl2_bytes).into();

        // 4. Open segment 3: seq 5 (Fact), padded with trailing zeros to 4096 bytes.
        let (open_bytes, mark_offset) = build_open_segment(
            0,
            3,
            5,
            T0 + 30 * S,
            T0 + 30 * S,
            vec![fact_at(T0 + 30 * S, 115.0)],
            4096,
        );
        put("log/00000000-0000000000000003.open", &open_bytes);

        // 5. log/MARK pointing to open segment 3 commit end.
        let mark_slot = MarkSlot {
            generation: 0,
            store_id: STORE_ID,
            boot_id: BOOT_ID,
            counter: 1,
            file_id: 3,
            offset: mark_offset,
            last_sequence: 5,
            max_series_id: 1,
            stamp: ResetStamp::default(),
        };
        let mut mark_bytes = vec![0u8; MARK_LEN];
        mark_bytes[..128].copy_from_slice(&mark_slot.encode());
        put("log/MARK", &mark_bytes);

        // 6. Compacted .kvc and .kvi covering seqs 2..=3 from segment 1.
        let chunk_desc = ChunkDesc {
            class: ChunkClass::Current,
            level: ChunkLevel::L0,
            period_start: T0,
            period_len: 1_440 * MINUTE,
            run_id: 1,
            run_count: 1,
            inputs: vec![ChunkInput {
                kind: 1,
                file_id: 1,
            }],
            name_range: Some(("site/meter/power".into(), "site/meter/power".into())),
            positions: vec![(0, 2)],
            has_entries: false,
            has_set_aside: false,
            complete: true,
        };
        let mut kvc_buf = Vec::new();
        let mut cw = FileWriter::new(
            &mut kvc_buf,
            ChunkId {
                store_id: STORE_ID,
                generation: 0,
                file_id: 1,
            },
            T0 + 15 * S,
            &chunk_desc,
            vec![ChunkBatch {
                generation: 0,
                first_sequence: 2,
                last_sequence: 3,
                received_at: T0 + 10 * S,
                commit_time: T0 + 10 * S,
            }],
        )
        .unwrap();
        cw.series(ChunkSeries {
            series_id: 1,
            name: Some("site/meter/power".into()),
            reach: Reach::Point,
            facts: vec![
                ChunkFact::value(1, (0, 2), T0, 1, 100.0f64.to_bits()),
                ChunkFact::value(1, (0, 3), T0 + 10 * S, 1, 105.0f64.to_bits()),
            ],
            set_aside: Vec::new(),
        })
        .unwrap();
        let (_, written) = cw.finish().unwrap();
        let kvc1_hash: [u8; 32] = Sha256::digest(&kvc_buf).into();
        put("data/00000000-0000000000000001.kvc", &kvc_buf);

        let cf = CompactedFile::open(
            kvc_buf.as_slice(),
            &ChunkId {
                store_id: STORE_ID,
                generation: 0,
                file_id: 1,
            },
            None,
        )
        .unwrap();
        let kvi_buf = extract_chunk_index(&cf, kvc1_hash).unwrap();
        put("data/00000000-0000000000000001.kvi", &kvi_buf);

        // 7. MANIFEST: initial empty + 0x22 Sealed (.kvl 1 & 2) + 0x21 Publish (.kvc 1).
        let mut manifest = encode_initial(STORE_ID, T0);
        let rec2_bytes = ManRecord::new(
            2,
            0,
            T0 + 25 * S,
            ManBody::Sealed(vec![
                FileDescription {
                    kind: man_kind::LOG_SEGMENT,
                    class: FileClass::None,
                    generation: 0,
                    file_id: 1,
                    range: Some(((0, 1), (0, 3))),
                    hash: kvl1_hash,
                    inputs: Vec::new(),
                },
                FileDescription {
                    kind: man_kind::LOG_SEGMENT,
                    class: FileClass::None,
                    generation: 0,
                    file_id: 2,
                    range: Some(((0, 4), (0, 4))),
                    hash: kvl2_hash,
                    inputs: Vec::new(),
                },
            ]),
        )
        .encode()
        .unwrap();
        let rec2_start = manifest.len();
        manifest.extend_from_slice(&rec2_bytes);
        let manifest_end_epoch2 = manifest.len() as u64;
        let manifest_crc_epoch2 = crc32c(&manifest[rec2_start..]);

        let rec3_bytes = ManRecord::new(
            3,
            0,
            T0 + 26 * S,
            ManBody::Publish(Publish {
                left_out: Vec::new(),
                published: vec![FileDescription {
                    kind: man_kind::COMPACTED,
                    class: FileClass::Current,
                    generation: 0,
                    file_id: 1,
                    range: Some(written.layout.range),
                    hash: kvc1_hash,
                    inputs: vec![FileRef {
                        kind: man_kind::LOG_SEGMENT,
                        file_id: 1,
                    }],
                }],
                retired: Vec::new(),
                layouts: vec![to_man_layout(&written.layout)],
            }),
        )
        .encode()
        .unwrap();
        manifest.extend_from_slice(&rec3_bytes);
        put("MANIFEST", &manifest);

        // 8. Cursor file & Lease file.
        let cursor_state = CursorState {
            consumer: "alarms".into(),
            position: Position {
                generation: 0,
                sequence: 4,
            },
            latches: Vec::new(),
            reset: None,
            gate: None,
        };
        let mut cur_bytes = encode_cursor_header(STORE_ID, 0, T0).to_vec();
        cur_bytes.extend_from_slice(&encode_cursor_block(&cursor_state).unwrap());
        put("cursors/alarms.cur", &cur_bytes);

        let lease_slot = LeaseSlot {
            epoch: 2,
            refresh_counter: 1,
            boot_id: BOOT_ID,
            created_at: T0,
            highest_read: 3,
        };
        put(
            &format!("leases/{}", lease_name(&READER_ID)),
            &lease_slot.encode_file(STORE_ID, 0),
        );

        // 9. Registry file.
        let reg = RegistryFile {
            generation: 0,
            through: 5,
            max_series_id: 1,
            entries: vec![(1, T0, def_entry)],
        };
        put(
            "registry/00000000-0000000000000001.reg",
            &encode_registry(&reg, STORE_ID, 1, T0).unwrap(),
        );

        // 10. Derived files (logdir group + root, series directory, status file).
        let sr1 = SegmentRecord::of_segment(
            &kvl1_bytes,
            &SegmentIdentity {
                store_id: STORE_ID,
                generation: 0,
                file_id: 1,
            },
        )
        .unwrap();
        let sr2 = SegmentRecord::of_segment(
            &kvl2_bytes,
            &SegmentIdentity {
                store_id: STORE_ID,
                generation: 0,
                file_id: 2,
            },
        )
        .unwrap();
        let grp = LogDirGroup {
            number: 0,
            segments: vec![sr1, sr2],
        };
        let frame = DerivedFrame {
            generation: 0,
            file_id: 1,
            written_at: T0 + 30 * S,
        };
        put(
            "derived/logdir-00000000-0000000000000001.grp",
            &grp.encode(frame, STORE_ID).unwrap(),
        );
        let logdir_root = LogDirRoot {
            epoch: 2,
            manifest_end: manifest_end_epoch2,
            manifest_crc32c: manifest_crc_epoch2,
            through: Position {
                generation: 0,
                sequence: 4,
            },
            segment_count: 2,
            stamp: None,
            compacted_through: None,
            groups: vec![grp.entry()],
            lost: Vec::new(),
            quarantined: Vec::new(),
            restored: Vec::new(),
        };
        put(
            "derived/logdir-0000000000000001.root",
            &logdir_root.encode(frame, STORE_ID).unwrap(),
        );
        let sdir = SeriesDirectory {
            through: Position {
                generation: 0,
                sequence: 5,
            },
            lost: 0,
            stamp: None,
            judged_at: T0 + 30 * S,
            complete: true,
            entries: vec![SeriesEntry {
                series_id: 1,
                latest_t: Some(T0 + 30 * S),
                lateness_reference: Some(T0 + 30 * S),
                fact_count: 4,
                ..SeriesEntry::default()
            }],
        };
        put(
            "derived/series-0000000000000001.sdir",
            &sdir.encode(frame, STORE_ID).unwrap(),
        );
        let status = StatusFile {
            interval_ns: Some(S as u64),
            mark_synced: Position {
                generation: 0,
                sequence: 5,
            },
            ..StatusFile::default()
        };
        put(
            "derived/status-0000000000000001.stat",
            &status.encode(frame, STORE_ID).unwrap(),
        );

        // 11. Tree part (.kvt) & Tree root (root-*.kvr).
        let tree_node = fold_tree_node(
            &TreeParams::new(TreeKind::Gauge, None),
            T0,
            T0 + MINUTE,
            &[
                (T0, TreeValue::F64(100.0)),
                (T0 + 10 * S, TreeValue::F64(105.0)),
            ],
        );
        let tree_node_bytes = encode_tree_node(&tree_node).unwrap();
        let part = TreePart {
            header: FileHeader::new(KIND_TREE_PART, 0, 1, T0 + 30 * S, STORE_ID),
            seq: 1,
            class: TreeClass::Delta,
            period_start: T0,
            period_len: 1_440 * MINUTE as u64,
            through: Position {
                generation: 0,
                sequence: 5,
            },
            levels: LEVELS.to_vec(),
            runs: vec![TreeRun {
                series: 1,
                level: 1,
                entries: vec![TreeEntry {
                    start: T0,
                    stale: false,
                    as_of: Position {
                        generation: 0,
                        sequence: 5,
                    },
                    node: Some(tree_node),
                }],
            }],
        };
        let part_bytes = part.encode().unwrap();
        put("tree/00000000-0000000000000001.kvt", &part_bytes);
        let tree_root = TreeRoot {
            header: FileHeader::new(KIND_TREE_ROOT, 0, 1, T0 + 30 * S, STORE_ID),
            seq: 1,
            checkpoint: Position {
                generation: 0,
                sequence: 5,
            },
            lost: 0,
            reset: ResetStamp::default(),
            next_file_id: 2,
            floor: 1,
            levels: LEVELS.to_vec(),
            parts: vec![part_ref(&part, &part_bytes)],
            covered: vec![Covered {
                level: 1,
                from: T0,
                to: T0 + MINUTE,
            }],
            floors: Vec::new(),
            retired: Vec::new(),
        };
        put(
            "tree/root-0000000000000001.kvr",
            &tree_root.encode().unwrap(),
        );

        // 12. Label part (A.19, kind = 18).
        let lab_bytes = build_valid_label_part(0, 0, 5, 1, 5, 1, "unit", Some("W"));
        put(
            "registry/labels/00000000-0000000000000000-0000000000000005-0000000000000001.lab",
            &lab_bytes,
        );

        let mut env = Env::test(ManualClock::new(Timestamp(T0 + 30 * S)));
        env.fs = fs.clone();
        env.background_timers = false;

        Self {
            fs,
            dir,
            env,
            kvl1_hash,
            kvc1_hash,
            kvc1_layout: to_man_layout(&written.layout),
            tree_node_bytes,
            manifest_end_epoch2,
            manifest_crc_epoch2,
        }
    }

    pub fn run(&self, args: &str) -> (String, Result<(), kvik_cli::Error>) {
        let v: Vec<String> = args.split_whitespace().map(String::from).collect();
        let mut out = Vec::new();
        let res = kvik_cli::run(&v, Some(self.dir.clone()), self.env.clone(), &mut out);
        (String::from_utf8(out).unwrap(), res)
    }

    pub fn write(&self, rel: &str, bytes: &[u8]) {
        let p = self.dir.join(rel);
        let _ = self.fs.remove_file(&p);
        let f = self.fs.open(&p, OpenMode::CreateNew).unwrap();
        f.write_at(bytes, 0).unwrap();
    }

    pub fn read(&self, rel: &str) -> Vec<u8> {
        let p = self.dir.join(rel);
        self.fs.read(&p).unwrap()
    }

    pub fn remove(&self, rel: &str) {
        self.fs.remove_file(&self.dir.join(rel)).unwrap();
    }
}

pub fn to_man_layout(l: &kvik_chunk::file::Layout) -> kvik_files::layout::CompactedLayout {
    kvik_files::layout::CompactedLayout {
        file_id: l.file_id,
        level: l.level as u8,
        period_start: l.period_start,
        period_len: l.period_len,
        run_id: l.run_id,
        run_count: l.run_count,
        min_t: l.min_t,
        max_reach: l.max_reach,
        first_commit_time: l.first_commit_time,
        last_commit_time: l.last_commit_time,
        fact_count: l.fact_count,
        positions: l.positions.clone(),
        has_entries: l.has_entries,
        has_set_aside: l.has_set_aside,
        complete: l.complete,
        name_range: l.name_range.clone(),
    }
}

pub fn build_sealed_segment(
    generation: u32,
    file_id: u64,
    batches: &[(u64, i64, i64, Vec<Item>)],
) -> Vec<u8> {
    build_sealed_segment_with_block(generation, file_id, batches, None)
}

/// As `build_sealed_segment`, with `extra` (an unknown block: type, flags, body) added to every batch.
pub fn build_sealed_segment_with_block(
    generation: u32,
    file_id: u64,
    batches: &[(u64, i64, i64, Vec<Item>)],
    extra: Option<(u8, u8, Vec<u8>)>,
) -> Vec<u8> {
    let id = SegmentIdentity {
        store_id: STORE_ID,
        file_id,
        generation,
    };
    let mut img = SegmentImage::create_ahead(id, 1, 1 << 20).unwrap();
    img.take_into_use(batches[0].0).unwrap();
    let mut index: BTreeMap<u32, IndexRecord> = BTreeMap::new();
    let mut batch_series: Vec<Vec<u32>> = Vec::new();
    for (first, received_at, commit_time, items) in batches {
        let c = BatchContent {
            first_sequence: *first,
            received_at: *received_at,
            items: items.clone(),
        };
        let mut bld = c.builder().unwrap();
        if let Some((t, f, body)) = &extra {
            bld.push_unknown(*t, *f, body.clone()).unwrap();
        }
        img.append(&bld, *commit_time).unwrap();
        let mut sids = Vec::new();
        for it in items {
            if let Item::Fact(r) = it {
                sids.push(r.series_id);
                let rec = index.entry(r.series_id).or_insert(IndexRecord {
                    series_id: r.series_id,
                    fact_count: 0,
                    min_t: r.t,
                    max_t: r.t,
                });
                rec.fact_count += 1;
                rec.min_t = rec.min_t.min(r.t);
                rec.max_t = rec.max_t.max(r.t);
            }
        }
        sids.sort_unstable();
        sids.dedup();
        batch_series.push(sids);
    }

    let rep = scan(img.bytes(), &id, ScanLimit::End).unwrap();
    let mut pairs = Vec::new();
    for (rb, sids) in rep.batches.iter().zip(batch_series.iter()) {
        let bref = BatchRef {
            offset: rb.offset as u32,
            length: (rb.end() - rb.offset) as u32,
        };
        for &sid in sids {
            pairs.push((sid, bref));
        }
    }
    let lists = (!pairs.is_empty()).then(|| SeriesBatches::from_pairs(pairs));
    let end = img
        .write_seal_blocks_listed(index.into_values().collect(), lists.as_ref())
        .unwrap();
    img.set_len(end);
    img.into_bytes()
}

pub fn build_open_segment(
    generation: u32,
    file_id: u64,
    first: u64,
    received_at: i64,
    commit_time: i64,
    items: Vec<Item>,
    size: u64,
) -> (Vec<u8>, u64) {
    let id = SegmentIdentity {
        store_id: STORE_ID,
        file_id,
        generation,
    };
    let mut img = SegmentImage::create_ahead(id, 1, size).unwrap();
    img.take_into_use(first).unwrap();
    let c = BatchContent {
        first_sequence: first,
        received_at,
        items,
    };
    img.append(&c.builder().unwrap(), commit_time).unwrap();
    let bytes = img.into_bytes();
    let end = scan(&bytes, &id, ScanLimit::End).unwrap().batches[0].end();
    (bytes, end)
}

#[allow(clippy::too_many_arguments)]
pub fn build_valid_label_part(
    generation: u32,
    after: u64,
    through: u64,
    file_id: u64,
    entry_seq: u64,
    series_id: u32,
    key: &str,
    val: Option<&str>,
) -> Vec<u8> {
    let mut out = FileHeader::new(18, generation, file_id, T0, STORE_ID)
        .encode()
        .to_vec();

    // Encode type 10 entry TLV payload: field 1 (series_id) and field 70 (label item).
    let mut fields = Vec::new();
    fields.extend_from_slice(&1u16.to_le_bytes());
    fields.extend_from_slice(&4u16.to_le_bytes());
    fields.extend_from_slice(&series_id.to_le_bytes());

    let mut item = Vec::new();
    item.push(if val.is_some() { 1 } else { 2 });
    item.push(key.len() as u8);
    item.extend_from_slice(key.as_bytes());
    if let Some(v) = val {
        item.extend_from_slice(v.as_bytes());
    }
    fields.extend_from_slice(&70u16.to_le_bytes());
    fields.extend_from_slice(&(item.len() as u16).to_le_bytes());
    fields.extend_from_slice(&item);
    fields.resize(fields.len().div_ceil(4) * 4, 0);

    let mut entries_body = vec![0u8; 24];
    DataPrefix {
        first_sequence: entry_seq,
        received_at: T0,
        count: 1,
    }
    .write(&mut entries_body);
    entries_body.push(10); // entry type 10
    entries_body.push(0);
    entries_body.extend_from_slice(&0u16.to_le_bytes());
    entries_body.extend_from_slice(&(fields.len() as u32).to_le_bytes());
    entries_body.extend_from_slice(&fields);
    entries_body.resize(entries_body.len().div_ceil(8) * 8, 0);
    encode_block(0x02, 0, &entries_body, &mut out).unwrap();

    let mut summary = Vec::with_capacity(24);
    summary.extend_from_slice(&after.to_le_bytes());
    summary.extend_from_slice(&through.to_le_bytes());
    summary.extend_from_slice(&1u32.to_le_bytes());
    summary.extend_from_slice(&1u32.to_le_bytes());
    encode_block(0x40, 0, &summary, &mut out).unwrap();
    out
}

pub fn find_row(jsonl: &str, path: &str) -> (String, String, String, String) {
    for line in jsonl.lines() {
        if let Some(p) = json_str_field(line, "path")
            && p == path
        {
            return (
                json_str_field(line, "kind").unwrap_or_default(),
                json_str_field(line, "result").unwrap_or_default(),
                json_str_field(line, "clause").unwrap_or_default(),
                json_str_field(line, "detail").unwrap_or_default(),
            );
        }
    }
    panic!("missing row for path {path:?} in output:\n{jsonl}");
}

pub fn json_str_field(line: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":\"");
    let start = line.find(&needle)? + needle.len();
    let rest = &line[start..];
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next() {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some('n') => out.push('\n'),
                Some(o) => out.push(o),
                None => break,
            },
            other => out.push(other),
        }
    }
    None
}

pub fn assert_row(
    out: &str,
    res: Result<(), kvik_cli::Error>,
    path: &str,
    want_result: &str,
    want_clause: &str,
) {
    assert!(res.is_err(), "expected verification failure for {path}");
    let (_kind, got_result, got_clause, detail) = find_row(out, path);
    assert_eq!(got_result, want_result, "{path}: detail={detail}");
    assert_eq!(got_clause, want_clause, "{path}: detail={detail}");
}
