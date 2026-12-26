//! A segment removed with no record while the compacted files serve it: what a start, the store's own reader, a reader
//! process and a replay see over it (Q-11599, Q-11661, Q-11662, Q-11920, Q-11922).

mod common;

use common::block_on;
use common::durable::{World, damage, data_lost, history, note, sealed_with, text};
use kvik::{Health, Kind, Reason, SeriesSpec, Store};

/// Waits, on the real clock the chunk job runs by, until its published files hold at least `n` facts.
fn compacted(s: &Store, n: u64) {
    for _ in 0..4_000 {
        if s.stats().maintenance.rows_compacted >= n {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("fewer than {n} facts compacted");
}

/// The history of series `id` as `r` reads it, or the error of the read.
fn history_of(r: &kvik::Reader, id: kvik::SeriesId) -> Result<usize, kvik::QueryError> {
    r.facts(
        id,
        common::at(-1_000_000)..common::at(1_000_000),
        kvik::View::History,
    )?
    .collect::<Result<Vec<_>, _>>()
    .map(|f| f.len())
}

/// A store with three notes, each sealed in a segment of its own and compacted; `read_between` runs after the second
/// note is written and before its segment seals. The segment holding the second note is then removed with no record.
fn removed_served_segment(
    w: &World,
    read_between: impl Fn(&Store, kvik::SeriesId),
) -> (Store, kvik::SeriesId, kvik::StoreConfig) {
    removed_segment(w, true, read_between, false)
}

/// [`removed_served_segment`], with compaction on or off; with `read_past`, the store's reader reads every note before
/// the removal.
fn removed_segment(
    w: &World,
    compaction: bool,
    read_between: impl Fn(&Store, kvik::SeriesId),
    read_past: bool,
) -> (Store, kvik::SeriesId, kvik::StoreConfig) {
    let mut config = w.config();
    config.log.seal_interval = std::time::Duration::from_millis(20);
    config.compaction.enabled = compaction;
    let s = block_on(Store::open(config.clone())).unwrap();
    let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    for k in 0..3 {
        block_on(s.emit(&[note(id, k as i64, &text(k))])).unwrap();
        if k == 1 {
            read_between(&s, id);
        }
        sealed_with(w, text(k).as_bytes());
    }
    if compaction {
        compacted(&s, 3);
    }
    if read_past {
        assert_eq!(history_of(&s.reader(), id).unwrap(), 3);
    }
    let (path, _) = w
        .segments()
        .into_iter()
        .find(|(_, b)| b.windows(8).any(|x| x == text(1).as_bytes()))
        .unwrap();
    kvik::env::Fs::remove_file(&*w.fs, &path).unwrap();
    (s, id, config)
}

/// Removes every series directory under `derived`, so the next start reads the kept log whole.
fn void_directories(w: &World) {
    let derived = std::path::Path::new(&w.dir).join("derived");
    for p in w.fs.paths() {
        if p.starts_with(&derived)
            && p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("series-"))
        {
            kvik::env::Fs::remove_file(&*w.fs, &p).unwrap();
        }
    }
}

/// Q-11599: a start that reads the whole log over a removed segment the compacted files serve opens and reads
/// every fact.
#[test]
fn an_unseeded_start_over_a_removed_served_segment_opens_and_reads_every_fact() {
    let w = World::new("loss-open-removed-served-unseeded");
    let (s, id, config) = removed_served_segment(&w, |_, _| ());
    block_on(s.shutdown()).unwrap();
    drop(s);
    void_directories(&w);
    let s = block_on(Store::open(config)).unwrap();
    common::scanned(&s);
    assert!(!s.stats().ingest.start_seeded);
    // The removed segment's id depends on whether the define sealed apart from the first note.
    let health = s.health();
    let unreadable = match &health {
        Health::Degraded { reasons } => match reasons[..] {
            [Reason::SegmentUnreadable { file_id }] => file_id,
            _ => panic!("{health:?}"),
        },
        _ => panic!("{health:?}"),
    };
    let on_disk = |f: u64| {
        w.segments().iter().any(|(p, _)| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().contains(&format!("-{f:016x}.")))
        })
    };
    assert!(
        !on_disk(unreadable) && on_disk(unreadable + 1),
        "{health:?}"
    );
    assert_eq!(data_lost(&s.losses()), []);
    assert_eq!(history_of(&s.reader(), id).unwrap(), 3);
    block_on(s.shutdown()).unwrap();
}

/// Q-11661: a store whose own reader had read from a removed segment the compacted files serve reads every fact
/// again at its next query, rather than failing every query until a restart.
#[test]
fn a_store_whose_reader_read_a_removed_served_segment_reads_every_fact() {
    let w = World::new("loss-open-removed-served-read");
    let (s, id, _) = removed_served_segment(&w, |s, id| {
        assert_eq!(history_of(&s.reader(), id).unwrap(), 2);
    });
    for _ in 0..2 {
        assert_eq!(history_of(&s.reader(), id).unwrap(), 3);
        assert_eq!(history_of(&w.reader(), id).unwrap(), 3);
        assert!(
            !degraded_by_loss_or_unknown(&s.health()),
            "{:?}",
            s.health()
        );
    }
    block_on(s.shutdown()).unwrap();
}

/// Q-951, Q-11661: a store whose own reader had read from a removed segment no compacted file covers still fails
/// its queries `NotAvailable`. The reason, and health, name the segment only where the reader had yet to read past it,
/// which a checkpoint of the tree may have made it do (Q-13899).
#[test]
fn a_store_whose_reader_read_a_removed_segment_no_compacted_file_covers_fails_its_queries() {
    for read_past in [false, true] {
        let w = World::new(&format!("loss-open-removed-uncovered-read-{read_past}"));
        let read = |s: &Store, id| assert_eq!(history_of(&s.reader(), id).unwrap(), 2);
        let (s, id, _) = removed_segment(&w, false, read, read_past);
        for _ in 0..2 {
            let got = history_of(&s.reader(), id);
            let Err(kvik::QueryError::NotAvailable { reason }) = &got else {
                panic!("{got:?}");
            };
            let past = reason == "a log segment that may hold the series cannot be read";
            assert!(
                past || !read_past && reason.contains("is missing"),
                "{got:?}"
            );
            assert!(past || losses_unknown(&s.health()), "{:?}", s.health());
        }
        block_on(s.shutdown()).unwrap();
    }
}

/// Q-11662: after a power loss, the start passes over a removed segment the compacted files serve, and the store's
/// and a reader process's key lookups read its facts from the compacted files.
#[test]
fn key_lookups_after_a_power_loss_read_a_removed_served_segment_from_the_compacted_files() {
    let mut w = World::new("loss-open-removed-served-power-loss");
    let (s, id, config) = removed_served_segment(&w, |_, _| ());
    block_on(s.shutdown()).unwrap();
    drop(s);
    let s = block_on(Store::open(config.clone())).unwrap();
    common::scanned(&s);
    assert_eq!(history_of(&s.reader(), id).unwrap(), 3);
    w.power_loss(s);
    let s = block_on(Store::open(config)).unwrap();
    common::scanned(&s);
    assert_eq!(history_of(&s.reader(), id).unwrap(), 3);
    assert_eq!(history_of(&w.reader(), id).unwrap(), 3);
    assert_eq!(data_lost(&s.losses()), []);
    block_on(s.shutdown()).unwrap();
}

fn live_t(r: &kvik::Reader, id: kvik::SeriesId) -> Option<kvik::Timestamp> {
    match r.live(id) {
        Ok(kvik::Live::Value(v)) => Some(v.fact.t),
        other => panic!("{other:?}"),
    }
}

/// Q-11920: after a pass-over of a removed segment the compacted files serve, live state is as before it, from the
/// store's own reader (which had read before the removal), a reader process and an unseeded restart.
#[test]
fn live_state_after_a_pass_over_of_a_removed_served_segment_is_as_before_the_removal() {
    let w = World::new("loss-open-removed-served-live");
    let (before, other) = (std::cell::Cell::new(None), std::cell::Cell::new(None));
    let (s, id, config) = removed_served_segment(&w, |s, id| {
        before.set(live_t(&s.reader(), id));
        // Written into the removed segment after the store's reader last read: only a reseed folds it.
        let b = block_on(s.define_series(SeriesSpec::new("a/b/other", Kind::Text, ""))).unwrap();
        block_on(s.emit(&[note(b, 0, "OTHER-00")])).unwrap();
        other.set(Some(b));
    });
    let (before, other) = (before.get(), other.get().unwrap());
    assert!(before.is_some());
    for _ in 0..2 {
        assert_eq!(live_t(&s.reader(), id), before, "store");
        assert_eq!(
            live_t(&s.reader(), other),
            Some(common::at(0)),
            "store, other"
        );
        assert_eq!(live_t(&w.reader(), id), before, "reader process");
    }
    block_on(s.shutdown()).unwrap();
    drop(s);
    void_directories(&w);
    let s = block_on(Store::open(config)).unwrap();
    assert!(!s.stats().ingest.start_seeded);
    assert_eq!(live_t(&s.reader(), id), before, "unseeded restart");
    block_on(s.shutdown()).unwrap();
}

/// Q-11922: an unseeded start that passes over a removed segment the compacted files serve takes their facts into
/// the duplicate rule: a replay of the removed note is a duplicate.
#[test]
fn a_replay_after_an_unseeded_start_over_a_removed_served_segment_is_a_duplicate() {
    let w = World::new("loss-open-removed-served-replay");
    let (s, id, config) = removed_served_segment(&w, |_, _| ());
    block_on(s.shutdown()).unwrap();
    drop(s);
    void_directories(&w);
    let s = block_on(Store::open(config)).unwrap();
    assert!(!s.stats().ingest.start_seeded);
    for k in 0..3 {
        let ack = block_on(s.emit(&[note(id, k, &text(k as usize))])).unwrap();
        assert_eq!(ack.recorded(), 0, "note {k}: {:?}", ack.outcomes);
    }
    assert_eq!(history_of(&s.reader(), id).unwrap(), 3);
    block_on(s.shutdown()).unwrap();
}

/// Q-11920, Q-12015: after an unseeded start passes over a removed segment the compacted files serve, live state is
/// as before the removal once the writer has sealed past the gap, and again after a further restart.
#[test]
fn live_state_after_a_pass_over_holds_once_the_writer_seals_past_the_gap_and_after_a_further_restart()
 {
    let w = World::new("loss-open-removed-served-live-sealed");
    let before = std::cell::Cell::new(None);
    let (s, id, config) = removed_served_segment(&w, |s, id| before.set(live_t(&s.reader(), id)));
    let before = before.get();
    assert!(before.is_some());
    block_on(s.shutdown()).unwrap();
    drop(s);
    void_directories(&w);
    let s = block_on(Store::open(config.clone())).unwrap();
    assert!(!s.stats().ingest.start_seeded);
    let pad = block_on(s.define_series(SeriesSpec::new("a/b/pad", Kind::Text, ""))).unwrap();
    for k in 0..20 {
        block_on(s.emit(&[note(pad, k, "PAD-PAD-PAD-PAD-PAD-PAD")])).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(live_t(&s.reader(), id), before, "store");
    assert_eq!(live_t(&w.reader(), id), before, "reader process");
    block_on(s.shutdown()).unwrap();
    drop(s);
    let s = block_on(Store::open(config)).unwrap();
    assert_eq!(live_t(&s.reader(), id), before, "further restart");
    assert_eq!(live_t(&w.reader(), id), before, "reader process after it");
    block_on(s.shutdown()).unwrap();
}

/// Q-11330: a position is served only while the file that holds it is usable, also when its run has other files (a
/// run split by day): with the log copy and that file both damaged the loss is reported, while open and after a
/// restart.
#[test]
fn a_damaged_file_of_a_multi_file_run_serves_no_position() {
    let w = World::new("loss-open-two-file-run");
    let mut config = w.config();
    config.log.seal_interval = std::time::Duration::from_millis(300);
    config.compaction.enabled = true;
    let s = block_on(Store::open(config.clone())).unwrap();
    let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    block_on(s.emit(&[note(id, 0, &text(0))])).unwrap();
    block_on(s.emit(&[note(id, 172_800, &text(1))])).unwrap();
    block_on(s.emit(&[note(id, 1, &text(2))])).unwrap();
    sealed_with(&w, text(2).as_bytes());
    block_on(s.emit(&[note(id, 2, &text(3))])).unwrap();
    sealed_with(&w, text(3).as_bytes());
    compacted(&s, 4);
    damage(&w, text(1).as_bytes());
    assert_eq!(data_lost(&s.losses()), [], "the copy serves it");
    damage_copies(&w, text(1).as_bytes());
    let lost = |s: &Store| {
        assert!(read_fails(&s.reader(), id), "no copy reads");
        assert_eq!(data_lost(&s.losses()).len(), 1, "{:?}", s.losses());
        assert!(degraded_by_loss(&s.health()), "{:?}", s.health());
    };
    lost(&s);
    block_on(s.shutdown()).unwrap();
    drop(s);
    let s = block_on(Store::open(config)).unwrap();
    common::scanned(&s);
    lost(&s);
    block_on(s.shutdown()).unwrap();
}

/// Q-11333, Q-11596: a sealed segment wholly at or below C(g), removed with no record, is served by live compacted
/// files: a reader process and the store after a restart read every fact and report no loss, and a replay is a
/// duplicate. The store reads every fact too.
#[test]
fn a_removed_segment_compacted_files_serve_is_no_loss_to_the_store_a_reader_or_a_restart() {
    let w = World::new("loss-open-removed-served");
    let (s, id, config) = removed_served_segment(&w, |_, _| ());
    let served = |s: &Store| {
        for _ in 0..2 {
            match store_history(s, id) {
                Ok(n) => {
                    assert_eq!(n, 3, "store reads");
                    assert_eq!(data_lost(&s.losses()), [], "store");
                    assert!(
                        !degraded_by_loss_or_unknown(&s.health()),
                        "{:?}",
                        s.health()
                    );
                }
                Err(e) => panic!("store {e:?}"),
            }
            let r = w.reader();
            match store_history_of(&r, id) {
                Ok(n) => {
                    assert_eq!(n, 3, "reader process reads");
                    assert_eq!(data_lost(&r.losses()), [], "reader process");
                    assert!(
                        !degraded_by_loss_or_unknown(&r.health()),
                        "{:?}",
                        r.health()
                    );
                }
                Err(e) => panic!("reader {e:?}"),
            }
        }
        let ack = block_on(s.emit(&[note(id, 1, &text(1))])).unwrap();
        assert_eq!(ack.recorded(), 0, "{:?}", ack.outcomes);
    };
    served(&s);
    block_on(s.shutdown()).unwrap();
    drop(s);
    let s = match block_on(Store::open(config)) {
        Ok(s) => s,
        Err(e) => panic!("open {e:?}"),
    };
    common::scanned(&s);
    assert_eq!(
        store_history(&s, id).unwrap(),
        3,
        "store reads after a restart"
    );
    served(&s);
    block_on(s.shutdown()).unwrap();
}

/// Q-10446: with its batch compacted before the damage, a key whose log batch was found lost while open and that a
/// restart then records again is in history once, not twice (spec §2.4 duplicate rule).
#[test]
fn a_replay_after_a_restart_over_a_found_loss_is_not_in_history_beside_its_compacted_copy() {
    let w = World::new("loss-open-compacted-replay");
    let mut config = w.config();
    config.log.seal_interval = std::time::Duration::from_millis(20);
    config.compaction.enabled = true;
    let s = block_on(Store::open(config.clone())).unwrap();
    let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    for k in 0..3 {
        block_on(s.emit(&[note(id, k as i64, &text(k))])).unwrap();
        sealed_with(&w, text(k).as_bytes());
    }
    compacted(&s, 3);
    damage(&w, text(0).as_bytes());
    assert_eq!(
        data_lost(&s.losses()),
        [],
        "Q-10445: the compacted copy serves it"
    );
    assert_eq!(
        history(&s.reader(), id).len(),
        3,
        "the compacted copy reads"
    );
    block_on(s.shutdown()).unwrap();
    drop(s);
    let s = block_on(Store::open(config)).unwrap();
    common::scanned(&s);
    for k in 0..3 {
        block_on(s.emit(&[note(id, k as i64, &text(k))])).unwrap();
    }
    let notes: Vec<_> = history(&s.reader(), id)
        .into_iter()
        .map(|f| format!("{:?}", f.value))
        .collect();
    let mut once = notes.clone();
    once.dedup();
    assert_eq!(notes, once, "each key once");
    block_on(s.shutdown()).unwrap();
}

/// Q-11334: an open whose read of the compacted copy over a found loss fails leaves the decision to the slow path, so
/// a replay once the copy reads again is in history once.
#[test]
fn a_replay_after_an_open_that_could_not_read_the_copy_is_not_in_history_twice() {
    let w = World::new("loss-open-copy-unread");
    let mut config = w.config();
    config.log.seal_interval = std::time::Duration::from_millis(20);
    config.compaction.enabled = true;
    let s = block_on(Store::open(config.clone())).unwrap();
    let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    for k in 0..3 {
        block_on(s.emit(&[note(id, k as i64, &text(k))])).unwrap();
        sealed_with(&w, text(k).as_bytes());
    }
    compacted(&s, 3);
    damage(&w, text(0).as_bytes());
    assert_eq!(history(&s.reader(), id).len(), 3);
    block_on(s.shutdown()).unwrap();
    drop(s);
    // A start that found the damage leaves no directory to seed the next, so the open below reads the whole log and
    // meets the damage before it notes the served facts.
    let s = block_on(Store::open(config.clone())).unwrap();
    common::scanned(&s);
    block_on(s.shutdown()).unwrap();
    drop(s);
    w.fs.fail_reads(Some(".kvc"));
    let s = block_on(Store::open(config));
    w.fs.fail_reads(None);
    let s = s.unwrap();
    common::scanned(&s);
    assert!(!s.stats().ingest.start_seeded);
    for k in 0..3 {
        block_on(s.emit(&[note(id, k as i64, &text(k))])).unwrap();
    }
    let notes: Vec<_> = history(&s.reader(), id)
        .into_iter()
        .map(|f| format!("{:?}", f.value))
        .collect();
    let mut once = notes.clone();
    once.dedup();
    assert_eq!(notes, once, "each key once");
    block_on(s.shutdown()).unwrap();
}

/// Damages the bytes of every compacted file that holds `text`.
fn damage_copies(w: &World, text: &[u8]) {
    for p in w.fs.paths() {
        if p.extension().is_none_or(|e| e != "kvc") {
            continue;
        }
        let Some(b) = w.fs.read(&p) else { continue };
        if let Some(at) = b.windows(text.len()).position(|x| x == text) {
            w.fs.poke(&p, at, b"X");
        }
    }
}

/// Whether `health` names a `DataLost`.
fn degraded_by_loss(health: &Health) -> bool {
    matches!(health, Health::Degraded { reasons } if reasons.iter().any(|r| matches!(r, Reason::DataLost(_))))
}

/// Whether `health` names a `DataLost` or `LossesUnknown`.
fn degraded_by_loss_or_unknown(health: &Health) -> bool {
    degraded_by_loss(health)
        || matches!(health, Health::Degraded { reasons } if reasons.iter().any(|r| matches!(r, Reason::LossesUnknown { .. })))
}

/// Q-10445: log damage whose positions a live compacted file serves is no data loss to the loss report, health or a
/// reader process, while open and after a restart.
#[test]
fn log_damage_a_live_compacted_copy_serves_is_not_reported_lost() {
    let w = World::new("loss-open-compacted-served");
    let mut config = w.config();
    config.log.seal_interval = std::time::Duration::from_millis(20);
    config.compaction.enabled = true;
    let s = block_on(Store::open(config.clone())).unwrap();
    let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    for k in 0..3 {
        block_on(s.emit(&[note(id, k as i64, &text(k))])).unwrap();
        sealed_with(&w, text(k).as_bytes());
    }
    compacted(&s, 3);
    damage(&w, text(0).as_bytes());
    let served = |s: &Store| {
        assert_eq!(
            history(&s.reader(), id).len(),
            3,
            "the compacted copy reads"
        );
        assert_eq!(data_lost(&s.losses()), [], "store");
        assert!(!degraded_by_loss(&s.health()), "{:?}", s.health());
        let r = w.reader();
        assert_eq!(history(&r, id).len(), 3, "a reader process reads the copy");
        assert_eq!(data_lost(&r.losses()), [], "reader process");
        assert!(!degraded_by_loss(&r.health()), "{:?}", r.health());
    };
    served(&s);
    block_on(s.shutdown()).unwrap();
    drop(s);
    let s = block_on(Store::open(config)).unwrap();
    common::scanned(&s);
    served(&s);
    block_on(s.shutdown()).unwrap();
}

/// Whether `health` names `LossesUnknown`.
fn losses_unknown(health: &Health) -> bool {
    matches!(health, Health::Degraded { reasons } if reasons.iter().any(|r| matches!(r, Reason::LossesUnknown { .. })))
}

/// Whether a full history read of `id` fails.
fn read_fails(r: &kvik::Reader, id: kvik::SeriesId) -> bool {
    match r.facts(
        id,
        common::at(-1_000_000)..common::at(1_000_000),
        kvik::View::History,
    ) {
        Ok(it) => it.collect::<Result<Vec<_>, _>>().is_err(),
        Err(_) => true,
    }
}

/// The history of series `id` as the store reads it, or the error of the read.
fn store_history(s: &Store, id: kvik::SeriesId) -> Result<usize, kvik::QueryError> {
    store_history_of(&s.reader(), id)
}

/// The history of series `id` as `r` reads it, or the error of the read.
fn store_history_of(r: &kvik::Reader, id: kvik::SeriesId) -> Result<usize, kvik::QueryError> {
    r.facts(
        id,
        common::at(-1_000_000)..common::at(1_000_000),
        kvik::View::History,
    )?
    .collect::<Result<Vec<_>, _>>()
    .map(|f| f.len())
}
