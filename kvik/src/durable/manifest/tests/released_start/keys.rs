//! Key history over chunks beside the log (chunk track design §6.2 C3d).

use super::*;
use crate::durable::keys::chunks::{ChunkFacts, Layered};
use crate::durable::keys::{LocalFacts, LogFacts};
use crate::durable::loss::{Latch, Regions};
use crate::durable::read::chunks::Chunks;

fn log_body(r: &Rig) -> LogFacts {
    LogFacts::new(
        log_reader(&r.dir, &r.config.env).unwrap(),
        Regions::default(),
        Arc::new(Latch::default()),
    )
}

fn chunk_body(r: &Rig, store_id: [u8; 16]) -> ChunkFacts {
    ChunkFacts::new(
        r.config.env.fs.clone(),
        r.dir.clone(),
        store_id,
        Arc::new(Latch::default()),
    )
}

fn layered(r: &Rig, store_id: [u8; 16]) -> Layered {
    Layered {
        log: Box::new(log_body(r)),
        chunks: chunk_body(r, store_id),
    }
}

type Seen = Vec<(u128, i64, String)>;

fn seen(fs: &[kvik_log::reader::FoundFact]) -> Seen {
    fs.iter()
        .map(|f| {
            (
                crate::durable::read::chunks::linear(f.position),
                f.received_at,
                format!("{:?}", f.row),
            )
        })
        .collect()
}

fn keys(id: SeriesId) -> Vec<(u32, i64)> {
    (0..=31).map(|t| (id.0, t)).collect()
}

/// A store of three sealed segments with the lower two compacted, recorded released and not yet unlinked, closed.
fn compacted(name: &str) -> (Rig, [u8; 16], SeriesId, Vec<FileDescription>) {
    let (r, w, id) = sealed_store(name, 3);
    let gone = compact_and_release(&r, &w, 2, true);
    let store_id = w.store_id;
    emit(&w, id, 1_000, "ABOVE");
    w.shutdown().unwrap();
    drop(w);
    (r, store_id, id, gone)
}

#[test]
fn the_chunk_body_finds_exactly_the_log_bodys_facts_at_compacted_positions_on_one_store() {
    let (r, store_id, id, _) = compacted("keys-agree");
    let chunks = Chunks::read(&*r.config.env.fs, &r.dir, &store_id, u64::MAX);
    let (mut log, mut ch) = (log_body(&r), chunk_body(&r, store_id));
    let ks = keys(id);
    let (a, b) = (log.at(&ks), ch.at(&ks));
    assert!(a.unreadable.is_empty() && b.unreadable.is_empty());
    let mut compared = 0;
    for k in &ks {
        let want: Vec<_> = a
            .facts
            .get(k)
            .into_iter()
            .flatten()
            .filter(|f| chunks.compacted(f.position))
            .cloned()
            .collect();
        let got = b.facts.get(k).cloned().unwrap_or_default();
        assert_eq!(seen(&got), seen(&want), "key {k:?}");
        compared += want.len();
    }
    assert!(
        compared >= 2,
        "the compacted segments hold facts of the keys asked"
    );
    let (la, lc) = log.read_between(id.0, 0, 2_000);
    let (ca, cc) = ch.read_between(id.0, 0, 2_000);
    assert!(lc && cc);
    let want: Vec<_> = la
        .into_iter()
        .filter(|f| chunks.compacted(f.position))
        .collect();
    assert_eq!(seen(&ca), seen(&want));
}

#[test]
fn after_the_release_the_layered_body_finds_every_fact_the_whole_log_held_before() {
    let (r, store_id, id, gone) = compacted("keys-after-release");
    let ks = keys(id);
    let before = log_body(&r).at(&ks);
    let between_before = log_body(&r).read_between(id.0, 0, 2_000);
    unlink(&r, &gone);
    let mut l = layered(&r, store_id);
    let after = l.at(&ks);
    assert!(after.unreadable.is_empty(), "{:?}", after.unreadable);
    for k in &ks {
        assert_eq!(
            seen(after.facts.get(k).map_or(&[][..], |v| &v[..])),
            seen(before.facts.get(k).map_or(&[][..], |v| &v[..])),
            "key {k:?}"
        );
    }
    let (fs, complete) = l.read_between(id.0, 0, 2_000);
    assert!(complete);
    assert_eq!(seen(&fs), seen(&between_before.0));
    assert_eq!(fs.len(), 7, "six below the release and one above");
}

#[test]
fn a_compacted_file_that_cannot_be_read_makes_its_keys_unreadable_never_absent() {
    let (r, store_id, id, gone) = compacted("keys-damaged");
    unlink(&r, &gone);
    let data = r.dir.join("data");
    for p in r.fs.paths() {
        if p.starts_with(&data) && p.extension().is_some_and(|e| e == "kvc") {
            r.fs.poke(&p, 0, b"XXXXXXXX");
        }
    }
    let mut l = layered(&r, store_id);
    let ks = keys(id);
    let found = l.at(&ks);
    for k in &ks {
        assert!(found.unreadable.contains(k), "key {k:?} taken as absent");
    }
    assert!(!l.read_between(id.0, 0, 2_000).1);
}

#[test]
fn a_fact_both_in_the_kept_log_and_in_a_compacted_file_is_found_once() {
    let (r, store_id, id, _) = compacted("keys-once");
    let ks = keys(id);
    let log = log_body(&r).at(&ks);
    let mut l = layered(&r, store_id);
    let both = l.at(&ks);
    for k in &ks {
        assert_eq!(
            seen(both.facts.get(k).map_or(&[][..], |v| &v[..])),
            seen(log.facts.get(k).map_or(&[][..], |v| &v[..])),
            "key {k:?}"
        );
    }
    let (fs, _) = l.read_between(id.0, 0, 2_000);
    assert_eq!(fs.len(), 7);
}
