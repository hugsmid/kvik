//! The losses a restore carries from its source are not findings of the storage it restored to (Q-247).

use kvik_log::reader::ReadEvent;

use super::*;
use crate::health::{Health, Reason};
use crate::types::Position;

fn open_long(r: &Rig, dir: &str) -> Store {
    let mut config = r.config(dir);
    config.log.seal_interval = Duration::from_secs(3_600);
    block_on(Store::open(config)).unwrap()
}

/// Damages the fourth batch from the end of `dir`'s log.
fn damage(r: &Rig, dir: &str) {
    let mut reader = crate::durable::start::log_reader(Path::new(dir), &r.env()).unwrap();
    let u = reader.refresh().unwrap();
    reader.close().unwrap();
    let batches: Vec<_> = u
        .events
        .iter()
        .filter_map(|e| match e {
            ReadEvent::Batch(b) => Some((b.first.generation, b.file_id, b.offset)),
            _ => None,
        })
        .collect();
    let (generation, file_id, offset) = batches[batches.len() - 4];
    let stem = format!("{generation:08x}-{file_id:016x}");
    let named = |p: &std::path::PathBuf| p.starts_with(dir) && p.to_string_lossy().contains(&stem);
    let path = r.fs.paths().into_iter().find(named).unwrap();
    r.fs.poke(&path, offset as usize + 40, &[0xff; 8]);
}

fn suspect(s: &Store) -> Option<u32> {
    let Health::Degraded { reasons } = s.health() else {
        return None;
    };
    reasons.iter().find_map(|r| match r {
        Reason::StorageSuspect { corruptions, .. } => Some(*corruptions),
        _ => None,
    })
}

/// Opens `dir` twice over new damage, `apart` between the two; returns the store and the losses' identities.
fn damaged_twice(r: &Rig, dir: &str, a: SeriesId, from: i64, apart: Duration) -> Store {
    for k in 0..2 {
        let s = open_long(r, dir);
        for i in 0..10 {
            emit(&s, a, from + 10 * k + i, i as f64);
        }
        shut(s);
        damage(r, dir);
        if k == 0 {
            shut(open_long(r, dir));
            r.clock.advance(apart);
        }
    }
    open_long(r, dir)
}

#[test]
fn losses_a_restore_carried_do_not_make_its_storage_suspect_and_new_ones_do() {
    const DAY: Duration = Duration::from_secs(86_400);
    let r = Rig::new();
    let s = open_long(&r, SRC);
    let a = block_on(s.define_series(gauge("site/a/power"))).unwrap();
    shut(s);
    let s = damaged_twice(&r, SRC, a, 0, 40 * DAY);
    let ids: Vec<Position> = s.losses().iter().map(|l| l.identity).collect();
    assert_eq!(ids.len(), 2);
    block_on(s.acknowledge_losses(&ids)).unwrap();
    r.clock.advance(60 * DAY);
    assert_eq!(suspect(&s), None);
    shut(s);
    let s = r.open(SRC).unwrap();
    emit(&s, a, 100, 1.0);
    r.seal(&s, SRC);
    shut(s);
    let sink = Arc::new(MemSink::new());
    r.upload(SRC, &sink);
    r.restore(DST, sink).unwrap();
    let d = r.open(DST).unwrap();
    assert_eq!(d.losses().len(), 2);
    assert_eq!(suspect(&d), None);
    shut(d);
    let d = damaged_twice(&r, DST, a, 200, DAY);
    assert_eq!(d.losses().len(), 4);
    assert_eq!(suspect(&d), Some(2), "its own two");
    shut(d);
}
