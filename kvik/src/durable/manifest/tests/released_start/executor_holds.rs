//! The executor feeds the check its real inputs (Q-4533): one case per precondition, each leaving the segment
//! present and naming the hold.

use super::executor::{appender, compacted, drive, later, present, releaser, step};
use super::*;
use crate::durable::release_executor::Did;
use kvik_files::release::Held;

fn assert_held(did: &[Did], want: &Held) {
    assert!(
        !did.iter().any(|d| matches!(d, Did::Unlinked(_))),
        "{did:?}"
    );
    assert_eq!(did.last(), Some(&Did::Held(want.clone())), "{did:?}");
}

#[test]
fn a_live_lease_older_than_the_record_holds_the_unlink() {
    let (r, _, descs, _) = compacted("hold-lease");
    let leases = r.dir.join(kvik_log::store::LEASES_DIR);
    let name = kvik_log::lease::lease_name(&[7; 16]);
    let f = r.fs.open(&leases.join(name), OpenMode::CreateNew).unwrap();
    f.write_at(b"not a lease", 0).unwrap();
    f.sync_all().unwrap();
    drop(f);
    let mut a = appender(&r);
    let mut rel = releaser();
    let did = drive(&mut rel, &mut a, &r, &later(&r));
    assert_held(&did, &Held::Order);
    assert!(did.contains(&Did::Recorded((descs[0].generation, descs[0].file_id))));
    assert_eq!(rel.stats().awaiting_why.as_deref(), Some("Leases"));
    assert!(present(&r, &descs[0]));
}

#[test]
fn a_lost_range_over_the_segment_holds_it() {
    let (r, _, descs, _) = compacted("hold-lost");
    let (first, last) = descs[0].range.unwrap();
    let mut a = appender(&r);
    a.append(
        Body::LostRange(kvik_log::manifest::LostRange {
            positions: None,
            identity: first,
            first,
            last,
            file_id: descs[0].file_id,
            offset: 0,
            length: 1,
            cause: kvik_log::manifest::LossCause::Corruption,
            boot_id: [0; 16],
            id_floor: 0,
            time_before: None,
            time_after: None,
            extends: false,
            stamp: None,
        }),
        r.clock.wall().0,
    )
    .unwrap();
    let did = drive(&mut releaser(), &mut a, &r, &later(&r));
    assert_held(&did, &Held::LossOpen((0, 1)));
    assert!(present(&r, &descs[0]));
}

#[test]
fn a_missing_registry_seed_holds_the_segment() {
    let (r, _, descs, _) = compacted("hold-seed");
    let reg = r.dir.join(kvik_log::registry::REGISTRY_DIR);
    for p in r.fs.paths().into_iter().filter(|p| p.starts_with(&reg)) {
        r.fs.remove_file(&p).unwrap();
    }
    let did = drive(&mut releaser(), &mut appender(&r), &r, &later(&r));
    assert_held(&did, &Held::NoSeed);
    assert!(present(&r, &descs[0]));
}

#[test]
fn an_unreadable_trailer_holds_the_segment_for_ever() {
    let (r, _, descs, _) = compacted("hold-trailer");
    let path = r.dir.join(LOG_DIR).join(
        SegmentName {
            generation: descs[0].generation,
            file_id: descs[0].file_id,
            sealed: true,
        }
        .to_string(),
    );
    let len = r.fs.read(&path).unwrap().len();
    r.fs.poke(&path, len - 16, &[0xAA; 16]);
    let far = super::executor::At {
        now: r.clock.wall().0 + 10_000 * 24 * 3_600 * 1_000_000_000,
        ..later(&r)
    };
    let did = drive(&mut releaser(), &mut appender(&r), &r, &far);
    assert_held(&did, &Held::Hold);
    assert!(present(&r, &descs[0]));
}

#[test]
fn a_provisional_rebuild_holds_the_segment_before_any_record() {
    let (r, _, descs, _) = compacted("hold-provisional");
    let mut a = appender(&r);
    a.append(
        Body::Rebuild(kvik_files::record::Rebuild {
            presumed_epoch: 1,
            ..Default::default()
        }),
        r.clock.wall().0,
    )
    .unwrap();
    drop(a);
    let mut a = appender(&r);
    assert!(a.holds());
    let did = drive(&mut releaser(), &mut a, &r, &later(&r));
    assert_eq!(did, vec![Did::Held(Held::Manifest)]);
    assert!(present(&r, &descs[0]));
}

#[test]
fn a_record_that_cannot_be_settled_unlinks_nothing() {
    let (r, _, descs, _) = compacted("hold-unsettled");
    let mut a = appender(&r);
    let mut rel = releaser();
    let at = later(&r);
    loop {
        if let Did::Recorded(_) = step(&mut rel, &mut a, &r, &at, &BTreeSet::new()).unwrap() {
            break;
        }
    }
    r.fs.fail_syncs(true);
    let next = step(&mut rel, &mut a, &r, &at, &BTreeSet::new());
    r.fs.fail_syncs(false);
    assert!(
        !matches!(next, Ok(Did::Unlinked(_))),
        "6.4 row 3: an unsettled record unlinks nothing: {next:?}"
    );
    assert!(present(&r, &descs[0]));
}

/// Q-7210, row 9 of the reader cuts caller table: every other lease listing fails with `NotFound`, as one lease
/// file removed during the listing made `StdFs` do; the live lease is still seen at each unlink.
#[test]
fn a_release_whose_lease_listing_fails_unlinks_nothing() {
    let (r, _, descs, _) = compacted("hold-lease-listing");
    let leases = r.dir.join(kvik_log::store::LEASES_DIR);
    let f =
        r.fs.open(
            &leases.join(kvik_log::lease::lease_name(&[7; 16])),
            OpenMode::CreateNew,
        )
        .unwrap();
    f.write_at(b"not a lease", 0).unwrap();
    f.sync_all().unwrap();
    drop(f);
    r.fs.fail_nth(
        kvik_log::fs::FaultOp::ReadDir,
        "leases",
        0,
        io::ErrorKind::NotFound,
    );
    for _ in 0..10_000 {
        r.fs.fail_nth(
            kvik_log::fs::FaultOp::ReadDir,
            "leases",
            1,
            io::ErrorKind::NotFound,
        );
    }
    let mut a = appender(&r);
    let mut rel = releaser();
    let did = drive(&mut rel, &mut a, &r, &later(&r));
    assert_held(&did, &Held::Order);
    assert!(present(&r, &descs[0]) && present(&r, &descs[1]));
}

fn sealed_segment_path(r: &Rig, d: &FileDescription) -> std::path::PathBuf {
    r.dir.join(LOG_DIR).join(
        SegmentName {
            generation: d.generation,
            file_id: d.file_id,
            sealed: true,
        }
        .to_string(),
    )
}

#[test]
fn a_segment_whose_index_carries_has_labels_is_held_for_its_label_part_and_holds_all_above_it() {
    use kvik_log::block::{BLOCK_HEADER_LEN, BlockHeader};
    let (r, _, descs, _) = compacted("hold-label");
    let path = sealed_segment_path(&r, &descs[0]);
    let bytes = r.fs.read(&path).unwrap();
    let (_, t) = kvik_log::directory::catalogue::read_trailer(&r.fs, &path).unwrap();
    let at = t.index_offset as usize;
    let head: [u8; BLOCK_HEADER_LEN] = bytes[at..at + BLOCK_HEADER_LEN].try_into().unwrap();
    let h = BlockHeader::decode(&head).unwrap();
    let mut body =
        bytes[at + BLOCK_HEADER_LEN..at + BLOCK_HEADER_LEN + h.body_len as usize].to_vec();
    body[6] |= 3;
    let flagged = BlockHeader::for_body(h.block_type, h.flags, &body).unwrap();
    r.fs.poke(&path, at, &flagged.encode());
    r.fs.poke(&path, at + BLOCK_HEADER_LEN, &body);
    let did = drive(&mut releaser(), &mut appender(&r), &r, &later(&r));
    assert_held(&did, &Held::NoLabelPart);
    assert!(present(&r, &descs[0]) && present(&r, &descs[1]));
}

#[test]
fn a_segment_whose_index_cannot_be_read_is_held_for_its_label_part() {
    let (r, _, descs, _) = compacted("hold-label-index");
    let path = sealed_segment_path(&r, &descs[0]);
    let (_, t) = kvik_log::directory::catalogue::read_trailer(&r.fs, &path).unwrap();
    r.fs.poke(
        &path,
        t.index_offset as usize + kvik_log::block::BLOCK_HEADER_LEN,
        &[0xAA; 4],
    );
    let did = drive(&mut releaser(), &mut appender(&r), &r, &later(&r));
    assert_held(&did, &Held::NoLabelPart);
    assert!(present(&r, &descs[0]));
}

/// Spec §7 Release, Q-4331, Q-4531, Q-12447: bytes awaiting a device read-back carry the reason from the step that
/// starts it, not only once a later check finds the evidence wanting.
#[test]
fn a_step_that_starts_a_device_read_back_names_it_as_the_reason_bytes_await() {
    let (r, _, _, _) = compacted("hold-reading");
    let mut a = appender(&r);
    let mut rel = releaser();
    let did = step(&mut rel, &mut a, &r, &later(&r), &BTreeSet::new()).unwrap();
    assert_eq!(did, Did::Read);
    let s = rel.stats();
    assert!(s.awaiting_bytes > 0, "{s:?}");
    assert!(
        s.awaiting_why
            .as_deref()
            .is_some_and(|w| w.starts_with("NoDeviceReadBack")),
        "{s:?}"
    );
}
