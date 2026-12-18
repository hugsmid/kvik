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
    let chunks = Chunks::try_read(&*r.config.env.fs, &r.dir, &store_id, u64::MAX).unwrap();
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

#[test]
fn after_the_release_the_deliverers_key_lookup_finds_every_fact_the_whole_log_held_before() {
    let (r, store_id, id, gone) = compacted("keys-deliverer");
    let ks = keys(id);
    let before = log_body(&r).at(&ks);
    unlink(&r, &gone);
    let d = crate::durable::deliver::Deliverer::new(
        &r.dir,
        &r.config.env,
        store_id,
        4_096,
        64,
        usize::MAX,
        Arc::default(),
        None,
    )
    .unwrap();
    let after = d.read_keys(&ks);
    assert!(after.unreadable.is_empty(), "{:?}", after.unreadable);
    for k in &ks {
        assert_eq!(
            seen(after.facts.get(k).map_or(&[][..], |v| &v[..])),
            seen(before.facts.get(k).map_or(&[][..], |v| &v[..])),
            "key {k:?}"
        );
    }
}

#[test]
fn after_the_release_an_unreadable_manifest_makes_every_key_unreadable_never_absent() {
    let (r, store_id, id, gone) = compacted("keys-manifest");
    unlink(&r, &gone);
    let mut l = layered(&r, store_id);
    r.fs.poke(&r.dir.join(MANIFEST), 0, b"XXXXXXXX");
    let ks = keys(id);
    let found = l.at(&ks);
    for k in &ks {
        assert!(found.unreadable.contains(k), "key {k:?} taken as absent");
    }
    assert!(!l.read_between(id.0, 0, 2_000).1);
}

fn acked(e: crate::durable::completion::Emitted) -> crate::types::Ack {
    use crate::durable::completion::Emitted;
    match e {
        Emitted::Ready(a) => a,
        Emitted::Queued(mut q) => {
            let mut cx = Context::from_waker(Waker::noop());
            loop {
                if let Poll::Ready(r) = q.poll(&mut cx) {
                    return q.finish(r).unwrap();
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
}

/// A compacted store as [`compacted`] whose released segments also hold a versioned fact at `t` 5 with `changed_at`
/// 9, and whose kept log holds a later fact of that key with `changed_at` 7.
fn versioned(name: &str) -> (Rig, [u8; 16], SeriesId, SeriesId, Vec<FileDescription>) {
    super::super::super::super::LOG_ON_ENV_CLOCK.set(true);
    listing::LISTS.set(false);
    let r = rig(name, true);
    let w = Writer::open(&r.config).unwrap();
    let id = define(&w);
    let v = w
        .define(
            &SeriesSpec::new("a/b/v", Kind::Text, "")
                .versioned(crate::series::ChangedAtKind::Version),
        )
        .unwrap();
    let rv =
        |text: &str, c: u64| Reading::new(v, Timestamp(5), Value::Text(text.into())).changed_at(c);
    acked(w.emit(&[rv("HIGH", 9)], Intent::Normal, true).unwrap());
    for k in 0..3 {
        emit(&w, id, 10 * k as i64, &format!("SEG-{k}"));
        r.clock.advance(SEAL + Duration::from_secs(1));
        emit(&w, id, 10 * k as i64 + 1, &format!("NEXT-{k}"));
        until("a segment sealed", || {
            r.clock.advance(Duration::from_millis(100));
            w.log().as_ref().unwrap().stats().sealed_segments > k as u64
        });
    }
    let gone = compact_and_release(&r, &w, 2, true);
    acked(w.emit(&[rv("MID", 7)], Intent::Normal, true).unwrap());
    let store_id = w.store_id;
    w.shutdown().unwrap();
    drop(w);
    (r, store_id, id, v, gone)
}

#[test]
fn after_the_release_the_writer_decides_outranked_and_duplicate_against_facts_in_released_segments()
{
    let (r, store_id, id, v, gone) = versioned("keys-writer");
    let before = log_body(&r).at(&[(v.0, 5)]);
    assert_eq!(before.facts[&(v.0, 5)].len(), 2, "two facts on one key");
    unlink(&r, &gone);
    let after = layered(&r, store_id).at(&[(v.0, 5)]);
    assert_eq!(
        seen(&after.facts[&(v.0, 5)]),
        seen(&before.facts[&(v.0, 5)])
    );
    let w = Writer::open(&r.config).unwrap();
    let low = Reading::new(v, Timestamp(5), Value::Text("LOW".into())).changed_at(8);
    let again = Reading::new(id, Timestamp(0), Value::Text("SEG-0".into()));
    let ack = acked(w.emit(&[low, again], Intent::Normal, true).unwrap());
    assert!(
        matches!(
            ack.outcomes[0],
            crate::types::Outcome::Recorded {
                outranked: true,
                unchecked: false,
                ..
            }
        ),
        "{:?}",
        ack.outcomes
    );
    assert_eq!(ack.outcomes[1], crate::types::Outcome::Duplicate);
    w.shutdown().unwrap();
}

#[test]
fn an_absent_manifest_reads_as_no_compacted_files_and_a_damaged_one_as_unreadable() {
    let (r, store_id, _, _) = compacted("keys-absent");
    let fs = &*r.config.env.fs;
    let none = Chunks::try_read(fs, &r.dir.join("elsewhere"), &store_id, u64::MAX).unwrap();
    assert!(none.files().is_empty());
    assert!(Chunks::try_read(fs, &r.dir, &store_id, u64::MAX).is_ok());
    r.fs.poke(&r.dir.join(MANIFEST), 0, b"XXXXXXXX");
    assert!(Chunks::try_read(fs, &r.dir, &store_id, u64::MAX).is_err());
}

/// Three sealed segments with the lower two compacted and not released, closed, and the first data byte of segment
/// `n` damaged.
fn compacted_damaged(name: &str, n: usize) -> (Rig, [u8; 16], SeriesId) {
    let (r, w, id) = sealed_store(name, 3);
    compact_and_release(&r, &w, 2, false);
    let store_id = w.store_id;
    w.shutdown().unwrap();
    drop(w);
    let seg = r.dir.join(LOG_DIR).join(sealed_names(&r)[n].to_string());
    let bytes = r.fs.read(&seg).unwrap();
    let at = bytes
        .windows(4)
        .position(|x| x == b"SEG-" || x == b"NEXT")
        .unwrap();
    r.fs.poke(&seg, at, b"X");
    (r, store_id, id)
}

/// Q-10447: a range lookup over log damage in a segment wholly at or below C(g) is complete through the layered body.
#[test]
fn a_range_lookup_over_damage_compacted_files_serve_is_complete() {
    let (r, store_id, id) = compacted_damaged("keys-served-damage", 0);
    let (found, complete) = layered(&r, store_id).read_between(id.0, 0, 31);
    assert!(complete, "{:?}", seen(&found));
    assert!(layered(&r, store_id).at(&keys(id)).unreadable.is_empty());
}

/// Q-10447: damage in a listed segment above C(g) leaves lookups incomplete: no compacted file serves it.
#[test]
fn a_lookup_over_damage_in_a_listed_segment_above_c_g_is_incomplete() {
    let (r, store_id, id) = compacted_damaged("keys-listed-damage", 2);
    let (found, complete) = layered(&r, store_id).read_between(id.0, 0, 31);
    assert!(!complete, "{:?}", seen(&found));
    assert!(!layered(&r, store_id).at(&keys(id)).unreadable.is_empty());
}
