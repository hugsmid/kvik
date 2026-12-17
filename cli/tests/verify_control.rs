//! `kvik verify` on marks, leases, cursors and the registry (format.md A.10, A.15, A.16).

mod verify_support;

use verify_support::*;

#[test]
fn a10_corrupt_standby_mark_slot_is_an_a10_warning() {
    let g = GoldenStore::new();
    let mut mark = g.read("log/MARK");
    mark[4096..4104].copy_from_slice(b"BADMARK!");
    g.write("log/MARK", &mark);
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, "log/MARK", "warning", "A.10");
}

#[test]
fn a10_both_mark_slots_corrupt_is_an_a10_error() {
    let g = GoldenStore::new();
    let mut mark = g.read("log/MARK");
    mark[4096..4104].copy_from_slice(b"BADMARK!");
    mark[0] = b'X';
    g.write("log/MARK", &mark);
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, "log/MARK", "error", "A.10");
}

#[test]
fn a10_mark_pointing_past_segment_end_is_an_a10_error() {
    let g2 = GoldenStore::new();
    let bad_slot = MarkSlot {
        generation: 0,
        store_id: STORE_ID,
        boot_id: BOOT_ID,
        counter: 9,
        file_id: 3,
        offset: 999_999,
        last_sequence: 5,
        max_series_id: 1,
        stamp: ResetStamp::default(),
    };
    let mut slot_mark = vec![0u8; MARK_LEN];
    slot_mark[..128].copy_from_slice(&bad_slot.encode());
    g2.write("log/MARK", &slot_mark);
    let (out, res) = g2.run("verify --no-lease --format jsonl");
    assert_row(&out, res, "log/MARK", "error", "A.10");
}

#[test]
fn a15_lease_crc_mismatch_is_an_a15_error() {
    let g = GoldenStore::new();
    let lease_rel = format!("leases/{}", lease_name(&READER_ID));
    let mut lease = g.read(&lease_rel);
    lease[125] ^= 0xFF;
    g.write(&lease_rel, &lease);
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, &lease_rel, "error", "A.15");
}

#[test]
fn a15_cursor_ahead_of_mark_is_an_a15_error() {
    let g2 = GoldenStore::new();
    let ahead = CursorState {
        consumer: "alarms".into(),
        position: Position {
            generation: 0,
            sequence: 99,
        },
        latches: Vec::new(),
        reset: None,
        gate: None,
    };
    let mut cur = encode_cursor_header(STORE_ID, 0, T0).to_vec();
    cur.extend_from_slice(&encode_cursor_block(&ahead).unwrap());
    g2.write("cursors/alarms.cur", &cur);
    let (out, res) = g2.run("verify --no-lease --format jsonl");
    assert_row(&out, res, "cursors/alarms.cur", "error", "A.15");
}

#[test]
fn a16_corrupt_registry_block_is_an_a2_error() {
    let g = GoldenStore::new();
    let mut reg = g.read("registry/00000000-0000000000000001.reg");
    reg[HEADER_LEN + 8] ^= 0xFF;
    g.write("registry/00000000-0000000000000001.reg", &reg);
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(
        &out,
        res,
        "registry/00000000-0000000000000001.reg",
        "error",
        "A.2",
    );
}

#[test]
fn a16_registry_ahead_of_mark_is_an_a16_error() {
    let g2 = GoldenStore::new();
    let bad_reg = RegistryFile {
        generation: 0,
        through: 99,
        max_series_id: 1,
        entries: Vec::new(),
    };
    g2.write(
        "registry/00000000-0000000000000001.reg",
        &encode_registry(&bad_reg, STORE_ID, 1, T0).unwrap(),
    );
    let (out, res) = g2.run("verify --no-lease --format jsonl");
    assert_row(
        &out,
        res,
        "registry/00000000-0000000000000001.reg",
        "error",
        "A.16",
    );
}

#[test]
fn a10_mark_of_another_length_is_read_slot_by_slot_with_a_warning() {
    let g = GoldenStore::new();
    let mut mark = g.read("log/MARK");
    mark.extend_from_slice(&[0; 64]);
    g.write("log/MARK", &mark);
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, "log/MARK", "warning", "A.10");
}

#[test]
fn a10_short_mark_with_only_the_first_slot_still_reads_it() {
    let g = GoldenStore::new();
    let mut mark = g.read("log/MARK");
    mark.truncate(128);
    g.write("log/MARK", &mark);
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, "log/MARK", "warning", "A.10");
}

#[test]
fn a10_long_mark_with_both_slots_corrupt_is_still_an_a10_error() {
    let g = GoldenStore::new();
    let mut mark = g.read("log/MARK");
    mark[0] ^= 0xFF;
    mark[4096] ^= 0xFF;
    mark.extend_from_slice(&[0; 64]);
    g.write("log/MARK", &mark);
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, "log/MARK", "error", "A.10");
}

#[test]
fn a10_mark_with_no_sequence_past_segment_end_is_an_a10_error() {
    let g = GoldenStore::new();
    let slot = MarkSlot {
        generation: 0,
        store_id: STORE_ID,
        boot_id: BOOT_ID,
        counter: 9,
        file_id: 3,
        offset: 999_992,
        last_sequence: 0,
        max_series_id: 1,
        stamp: ResetStamp::default(),
    };
    let mut m = vec![0u8; MARK_LEN];
    m[..128].copy_from_slice(&slot.encode());
    g.write("log/MARK", &m);
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, "log/MARK", "error", "A.10");
    assert!(find_row(&out, "log/MARK").3.contains("exceeds"), "{out}");
}

#[test]
fn a12_slot_file_that_is_not_empty_is_an_a12_warning() {
    let g = GoldenStore::new();
    g.write("leases/slot-0.slot", b"x");
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, "leases/slot-0.slot", "warning", "A.12");
}

#[test]
fn a12_slot_file_that_cannot_be_opened_is_an_a12_warning() {
    let g = GoldenStore::new();
    g.write("leases/slot-0.slot", b"");
    g.fs.fail_opens(Some("slot-0.slot"));
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, "leases/slot-0.slot", "warning", "A.12");
}

#[test]
fn a12_slot_at_or_above_the_status_count_is_an_a12_note_and_below_it_is_clean() {
    let g = GoldenStore::new();
    let status = StatusFile {
        interval_ns: Some(S as u64),
        mark_synced: Position {
            generation: 0,
            sequence: 5,
        },
        slot_count: 2,
        ..StatusFile::default()
    };
    let frame = DerivedFrame {
        generation: 0,
        file_id: 2,
        written_at: T0 + 31 * S,
    };
    g.write(
        "derived/status-0000000000000002.stat",
        &status.encode(frame, STORE_ID).unwrap(),
    );
    for n in 0..4 {
        g.write(&format!("leases/slot-{n}.slot"), b"");
    }
    let (out, _) = g.run("verify --no-lease --format jsonl");
    for n in 0..2 {
        let (_, result, clause, detail) = find_row(&out, &format!("leases/slot-{n}.slot"));
        assert_eq!(
            (result.as_str(), detail.as_str()),
            ("ok", ""),
            "slot {n}: {clause}"
        );
    }
    for n in 2..4 {
        let (_, result, clause, detail) = find_row(&out, &format!("leases/slot-{n}.slot"));
        assert_eq!(
            (result.as_str(), clause.as_str()),
            ("ok", "A.12"),
            "slot {n}"
        );
        assert!(
            detail.contains("at or above the store's 2 slots"),
            "{detail}"
        );
    }
}
