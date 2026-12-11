//! Pins on hand-built store images (Q-7861): manifests a writer never leaves, over a released prefix.

use super::*;
use crate::durable::image_rig::{StoreImage, overwrite_manifest};
use crate::durable::reader::DurableReader;
use crate::error::QueryError;
use kvik_files::record::Body;

fn reader(r: &Rig) -> DurableReader {
    let ages = Duration::from_secs(60);
    DurableReader::open(&r.dir, &r.config.env, ages, ages).unwrap()
}

fn store_image(r: &Rig) -> StoreImage {
    StoreImage::read(&*r.config.env.fs, &r.dir)
}

#[test]
fn the_image_of_a_written_manifest_is_its_bytes() {
    let r = released_store("image-roundtrip");
    let image = store_image(&r).file("extra", b"chunk".to_vec());
    assert_eq!(image.manifest(), manifest_bytes(&r.fs, &r.dir));
    image.write(&*r.config.env.fs, &r.dir);
    assert_eq!(r.fs.read(&r.dir.join("extra")).unwrap(), b"chunk");
    assert_eq!(image.manifest(), manifest_bytes(&r.fs, &r.dir));
}

/// RC-6, review mutant 19 (`read/chunks.rs` `at_cut` mapping a failed replay to the origin): a manifest the log reader
/// takes whose catalogue replay refuses is judged, never served as the origin.
#[test]
fn a_manifest_the_log_reader_takes_and_the_catalogue_replay_refuses_is_never_served() {
    let r = released_store("image-replay-refused");
    let image = store_image(&r);
    let last = image.records.last().unwrap().clone();
    let again = image
        .records
        .iter()
        .rev()
        .find(|x| matches!(&x.body, Body::Publish(p) if !p.layouts.is_empty()))
        .expect("a publish of compacted files")
        .clone();
    let Body::Publish(p) = &again.body else {
        unreachable!()
    };
    let retire = Body::Publish(kvik_files::record::Publish {
        retired: p.published.clone(),
        ..Default::default()
    });
    let image = image
        .push(kvik_files::record::Record {
            epoch: last.epoch + 1,
            body: retire,
            ..again.clone()
        })
        .push(kvik_files::record::Record {
            epoch: last.epoch + 2,
            ..again
        });
    assert!(kvik_files::catalogue::Catalogue::replay(image.records.iter()).is_err());
    image.write(&*r.config.env.fs, &r.dir);
    let d = reader(&r);
    let got = d.catalogue_round(&mut None);
    assert!(
        got.as_ref()
            .is_err_and(|e| matches!(**e, QueryError::Corrupt { .. })),
        "{:?}",
        got.map(|(c, w)| (c.files().len(), w.epoch))
    );
}

/// Reader-cuts design 3.1, Q-7440, guarding the `covered` arm of `read/chunks.rs` `live_files`: a live compacted file
/// without a layout under C(g) is unreadable, not a dropped file.
#[test]
fn a_live_compacted_file_without_a_layout_under_c_g_is_unreadable() {
    let r = released_store("image-no-layout");
    let mut image = store_image(&r);
    let mut stripped = 0;
    for x in &mut image.records {
        if let Body::Publish(p) = &mut x.body {
            stripped += p.layouts.len();
            p.layouts.clear();
        }
    }
    assert!(stripped > 0);
    image.write(&*r.config.env.fs, &r.dir);
    let got = reader(&r).catalogue_round(&mut None);
    assert!(
        got.as_ref()
            .is_err_and(|e| matches!(**e, QueryError::Corrupt { .. })),
        "{:?}",
        got.map(|(c, _)| c.files().len())
    );
}

/// Q-7093, review mutant 16 (the witness dropped from the cache key in `reader/catalogue.rs`): a manifest whose last
/// epoch a crash lost, then written again at that epoch, is read again, not served from the cache.
#[test]
fn a_manifest_rewritten_at_the_same_epoch_is_read_again_not_served_from_the_cache() {
    let r = released_store("image-same-epoch");
    let d = reader(&r);
    let mut cached = None;
    let (first, held) = d.catalogue_round(&mut cached).unwrap();
    assert_eq!(first.witness(), Some(&held));
    let mut image = store_image(&r);
    let mut lost = image.records.pop().unwrap();
    let before = lost.encode().unwrap();
    lost.written_at += 1;
    assert_ne!(before, lost.encode().unwrap());
    let epoch = lost.epoch;
    overwrite_manifest(&image.push(lost), &*r.config.env.fs, &r.dir);
    d.retake_manifest();
    let (again, now) = d.catalogue_round(&mut cached).unwrap();
    assert_eq!((now.epoch, held.epoch), (epoch, epoch));
    assert_ne!(now, held);
    assert_eq!(again.witness(), Some(&now));
}
