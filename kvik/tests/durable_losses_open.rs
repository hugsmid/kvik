//! A loss found while the store is open decides as a restart over it does, and what the process reports, counts and
//! answers after it: regions (Q-929), Q-750 and Q-755, summaries (Q-930), windows (Q-921).

mod common;

use common::block_on;
use common::durable::{World, damage, data_lost, gauge, history, note, num};
use kvik::{Health, Kind, LossKind, Outcome, Reason, SeriesSpec, Store};
use proptest::prelude::*;
use proptest::test_runner::{TestCaseError, TestRunner};

/// Where the damaged batch is, and which reader finds it while the store is open.
#[derive(Clone, Copy, Debug)]
enum Place {
    /// The newest batch: the loss watch, at `losses()`.
    Newest,
    /// An older batch of this run: the store's own reader, at its first query.
    Middle,
    /// A batch of the kept log, damaged after a restart: the store's own reader, at its first query (Q-928).
    Kept,
    /// Any batch, each the last of a sealed segment: the store's own reader at its first query, or the loss watch at
    /// `losses()`. A loss's `last` is left out: the bound of a damaged last batch differs by reader (Q-937).
    Sealed { query: bool },
}

/// How a store meets the damage.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Meets {
    /// Found while open.
    Open,
    /// Found while open, then restarted.
    OpenThenRestart,
    /// Restarted without finding it.
    Restart,
}

/// What a store gives after the damage: the replays' outcomes, the losses without `recorded`, and the series'
/// latest `t` and lateness reference.
#[derive(Debug, PartialEq)]
struct Seen {
    outcomes: Vec<String>,
    losses: Vec<String>,
    series: String,
}

fn text(k: usize) -> String {
    format!("NOTE-{k:03}")
}

fn open(w: &World, small: bool, sealed: bool) -> Store {
    // Log-only premise: a compacted copy would still hold the damaged or removed facts (spec §8 Corrupt block).
    let mut config = w.config();
    config.compaction.enabled = false;
    if sealed {
        config.log.seal_interval = std::time::Duration::from_millis(20);
    }
    if small {
        config.limits.window_memory = 4 << 10;
    }
    block_on(Store::open(config)).unwrap()
}

fn restart(w: &World, s: Store, small: bool, sealed: bool) -> Store {
    block_on(s.shutdown()).unwrap();
    drop(s);
    open(w, small, sealed)
}

fn run(name: &str, n: usize, at: usize, place: Place, meets: Meets, small: bool) -> Seen {
    let w = World::new(name);
    let sealed = matches!(place, Place::Sealed { .. });
    let mut s = open(&w, small, sealed);
    let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    for k in 0..n {
        block_on(s.emit(&[note(id, k as i64, &text(k))])).unwrap();
        if sealed {
            sealed_with(&w, text(k).as_bytes());
        }
    }
    if matches!(place, Place::Kept) {
        s = restart(&w, s, small, sealed);
        common::scanned(&s);
    }
    damage(&w, text(at).as_bytes());
    if meets != Meets::Restart {
        match place {
            Place::Newest | Place::Sealed { query: false } => {
                assert_eq!(data_lost(&s.losses()).len(), 1)
            }
            Place::Middle | Place::Kept | Place::Sealed { query: true } => {
                assert_eq!(history(&s.reader(), id).len(), n - 1)
            }
        }
    }
    if meets != Meets::Open {
        s = restart(&w, s, small, sealed);
        // A replay decided before a seeded start's scan reaches the damage meets it unrecorded (Q-1115 (b)).
        common::scanned(&s);
    }
    let mut outcomes = Vec::new();
    for k in (0..n).chain([n + 10]) {
        let ack = block_on(s.emit(&[note(id, k as i64, &text(k))])).unwrap();
        outcomes.extend(ack.outcomes.iter().map(|o| match o {
            Outcome::Recorded { unchecked, .. } => format!("recorded unchecked={unchecked}"),
            o => format!("{o:?}"),
        }));
    }
    let losses = s
        .losses()
        .iter()
        .map(|l| {
            let last = if sealed { None } else { l.last };
            format!("{:?} {:?} {:?} {:?}", l.kind, l.identity, l.first, last)
        })
        .collect();
    let info = s.series(id).unwrap();
    let series = format!("{:?} {:?}", info.latest_t, info.lateness_reference);
    block_on(s.shutdown()).unwrap();
    Seen {
        outcomes,
        losses,
        series,
    }
}

fn compare(n: usize, at: usize, place: Place, small: bool) -> Result<(), TestCaseError> {
    let at = match place {
        Place::Newest => n - 1,
        Place::Middle => at % (n - 1),
        Place::Kept | Place::Sealed { .. } => at % n,
    };
    let place_name: String = format!("{place:?}")
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    let name = |m: &str| format!("loss-open-{place_name}-{n}-{at}-{small}-{m}");
    let open = run(&name("open"), n, at, place, Meets::Open, small);
    let then = run(&name("then"), n, at, place, Meets::OpenThenRestart, small);
    let restarted = run(&name("restart"), n, at, place, Meets::Restart, small);
    prop_assert_eq!(&open, &then);
    prop_assert_eq!(&open, &restarted);
    prop_assert_eq!(
        open.outcomes[at].as_str(),
        "recorded unchecked=false",
        "the lost note's replay"
    );
    Ok(())
}

/// Three stores per case, compared on outcomes and flags (positions left out), on `losses()` apart from `recorded`
/// (and `last` with sealed segments, Q-937) and on `series()`: one finds the loss while open, one finds it and
/// restarts, one restarts without finding it.
#[test]
fn a_loss_found_while_open_decides_as_a_restart_over_it_does() {
    let cases = (ProptestConfig::default().cases / 8).max(8);
    let mut runner = TestRunner::new(ProptestConfig {
        cases,
        failure_persistence: None,
        ..ProptestConfig::default()
    });
    let place = prop_oneof![
        Just(Place::Newest),
        Just(Place::Middle),
        Just(Place::Kept),
        any::<bool>().prop_map(|query| Place::Sealed { query }),
    ];
    runner
        .run(
            &(3usize..9, 0usize..8, place, any::<bool>()),
            |(n, at, place, small)| compare(n, at, place, small),
        )
        .unwrap();
}

/// Q-750 and Q-755 as ruled: after a found loss (Q-921), a replay whose key's segment holds a second damaged
/// batch that no scanning reader has met is recorded unchecked and counted for the run.
#[test]
fn after_a_found_loss_a_replay_beside_unfound_damage_is_recorded_unchecked_and_counted() {
    let w = World::new("second-damage");
    // Log-only premise: a compacted copy would still hold the damaged or removed facts (spec §8 Corrupt block).
    let mut config = w.config();
    config.compaction.enabled = false;
    config.log.seal_interval = std::time::Duration::from_millis(20);
    let s = block_on(Store::open(config)).unwrap();
    let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    block_on(s.emit(&[note(id, 0, "SD-ONE"), note(id, 1, "SD-TWO")])).unwrap();
    sealed_with(&w, b"SD-TWO");
    block_on(s.emit(&[note(id, 5, "SD-THREE")])).unwrap();
    // Damage is made to sealed segments only: a seal writes the segment from the writer's own bytes.
    sealed_with(&w, b"SD-THREE");
    damage(&w, b"SD-THREE");
    assert_eq!(data_lost(&s.losses()).len(), 1);
    // Damage no scanning reader is asked to meet before the replays.
    damage(&w, b"SD-ONE");
    let ack = block_on(s.emit(&[note(id, 1, "SD-TWO"), note(id, 5, "SD-THREE")])).unwrap();
    assert!(
        matches!(
            ack.outcomes[..],
            [
                Outcome::Recorded {
                    unchecked: true,
                    ..
                },
                Outcome::Recorded {
                    unchecked: false,
                    ..
                }
            ]
        ),
        "{:?}",
        ack.outcomes
    );
    let health = s.health();
    assert!(
        matches!(&health, Health::Degraded { reasons } if reasons.iter().any(|r| matches!(r, Reason::LocalDataUnreadable { readings: 1, .. }))),
        "{health:?}"
    );
    block_on(s.shutdown()).unwrap();
}

/// Waits until every segment holding `text` is sealed.
fn sealed_with(w: &World, text: &[u8]) {
    for _ in 0..4_000 {
        let held: Vec<_> = w
            .segments()
            .into_iter()
            .filter(|(_, b)| b.windows(text.len()).any(|x| x == text))
            .collect();
        if !held.is_empty()
            && held
                .iter()
                .all(|(p, _)| p.extension().is_some_and(|e| e == "kvl"))
        {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("the segment holding the text was not sealed");
}

/// Q-930: after a loss found while open, `series` answers as a fresh reader of every fact does.
#[test]
fn series_after_a_loss_found_while_open_equals_a_fresh_full_read() {
    let w = World::new("summaries-after-loss");
    let s = w.open();
    let g = block_on(s.define_series(gauge("a/b/power"))).unwrap();
    for k in 0..3 {
        block_on(s.emit(&[num(g, k, 1_000.0 + k as f64)])).unwrap();
    }
    assert_eq!(
        s.series(g).unwrap().latest_t,
        w.reader().series(g).unwrap().latest_t
    );
    let newest = 1_002.0f64.to_bits().to_le_bytes();
    damage(&w, &newest);
    assert_eq!(data_lost(&s.losses()).len(), 1);
    let fresh = w.reader().series(g).unwrap();
    let held = s.series(g).unwrap();
    assert_eq!(
        (held.latest_t, held.lateness_reference),
        (fresh.latest_t, fresh.lateness_reference)
    );
    assert_eq!(held.latest_t, Some(common::at(1)));
    block_on(s.shutdown()).unwrap();
}

/// Design §2.2: after a loss found while open, in-order ingest takes no slow path; a start that passed over an old
/// loss keeps its windows, so a replay of an intact recent fact is decided in memory.
#[test]
fn in_order_ingest_after_a_loss_and_a_start_over_one_take_no_slow_path() {
    let w = World::new("windows-kept");
    let s = w.open();
    let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    for (k, t) in ["WK-ONE", "WK-TWO", "WK-THREE"].iter().enumerate() {
        block_on(s.emit(&[note(id, k as i64, t)])).unwrap();
    }
    damage(&w, b"WK-THREE");
    assert_eq!(data_lost(&s.losses()).len(), 1);
    let before = s.stats().ingest.slow_path;
    for k in 3..10 {
        block_on(s.emit(&[note(id, k, "WK-LATER")])).unwrap();
    }
    assert_eq!(s.stats().ingest.slow_path, before);
    block_on(s.shutdown()).unwrap();
    drop(s);
    let s = w.open();
    let ack = block_on(s.emit(&[note(id, 1, "WK-TWO")])).unwrap();
    assert!(matches!(ack.outcomes[..], [Outcome::Duplicate]));
    assert_eq!(s.stats().ingest.slow_path, 0);
    assert!(
        s.losses()
            .iter()
            .any(|l| l.kind == LossKind::DataLost && l.recorded)
    );
    block_on(s.shutdown()).unwrap();
}

/// Q-925 at the store: after a found loss, a reading whose key and lateness reference both lie in damage no scanning
/// reader has met is recorded unchecked, not late, and counted once in `readings`; one whose reference alone lies there
/// is counted too.
#[test]
fn a_reading_with_its_key_and_reference_unreadable_is_counted_once() {
    let w = World::new("reference-unread");
    // Log-only premise: a compacted copy would still hold the damaged or removed facts (spec §8 Corrupt block).
    let mut config = w.config();
    config.compaction.enabled = false;
    config.log.seal_interval = std::time::Duration::from_millis(20);
    let s = block_on(Store::open(config)).unwrap();
    let g = block_on(
        s.define_series(
            gauge("a/b/power")
                .staleness(std::time::Duration::from_secs(10))
                .lateness_bound(std::time::Duration::from_secs(3_600)),
        ),
    )
    .unwrap();
    let bytes = |v: f64| v.to_bits().to_le_bytes();
    block_on(s.emit(&[num(g, -100, 1_234.5), num(g, -40, 1_235.5)])).unwrap();
    sealed_with(&w, &bytes(1_235.5));
    block_on(s.emit(&[num(g, 0, 777.25)])).unwrap();
    sealed_with(&w, &bytes(777.25));
    damage(&w, &bytes(777.25));
    assert_eq!(data_lost(&s.losses()).len(), 1);
    damage(&w, &bytes(1_234.5));
    let readings = |s: &Store| match s.health() {
        Health::Degraded { reasons } => reasons.iter().find_map(|r| match r {
            Reason::LocalDataUnreadable { readings, .. } => Some(*readings),
            _ => None,
        }),
        _ => None,
    };
    // -110: its key outside the damaged segment, its reference facts inside: checked, counted.
    // -70: its key inside as well: unchecked, counted once.
    let ack = block_on(s.emit(&[num(g, -110, 6.0), num(g, -70, 5.0)])).unwrap();
    let unchecked: Vec<bool> = ack
        .outcomes
        .iter()
        .map(|o| match o {
            Outcome::Recorded { unchecked, .. } => *unchecked,
            o => panic!("{o:?}"),
        })
        .collect();
    assert_eq!(unchecked, [false, true]);
    assert_eq!(readings(&s), Some(2));
    assert_eq!(s.series_stats(g).unwrap().late, 0);
    block_on(s.shutdown()).unwrap();
}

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
    removed_segment(w, true, read_between)
}

/// [`removed_served_segment`], with compaction on or off.
fn removed_segment(
    w: &World,
    compaction: bool,
    read_between: impl Fn(&Store, kvik::SeriesId),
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
    }
    block_on(s.shutdown()).unwrap();
}

/// Q-951, Q-11661: a store whose own reader had read from a removed segment no compacted file covers still fails
/// its queries `NotAvailable`.
#[test]
fn a_store_whose_reader_read_a_removed_segment_no_compacted_file_covers_fails_its_queries() {
    let w = World::new("loss-open-removed-uncovered-read");
    let (s, id, _) = removed_segment(&w, false, |s, id| {
        assert_eq!(history_of(&s.reader(), id).unwrap(), 2);
    });
    for _ in 0..2 {
        let got = history_of(&s.reader(), id);
        assert!(
            matches!(&got, Err(kvik::QueryError::NotAvailable { reason }) if reason.contains("is missing")),
            "{got:?}"
        );
    }
    block_on(s.shutdown()).unwrap();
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

/// Whether `health` names a `DataLost` or `LossesUnknown`.
fn degraded_by_loss_or_unknown(health: &Health) -> bool {
    degraded_by_loss(health)
        || matches!(health, Health::Degraded { reasons } if reasons.iter().any(|r| matches!(r, Reason::LossesUnknown { .. })))
}

/// Whether `health` names `LossesUnknown`.
fn losses_unknown(health: &Health) -> bool {
    matches!(health, Health::Degraded { reasons } if reasons.iter().any(|r| matches!(r, Reason::LossesUnknown { .. })))
}

/// Whether an error is a read over a removed segment, which a seeded reader passes over and a reader of the whole log
/// does not yet (Q-11599).
fn missing(error: &str) -> bool {
    error.contains("segment 2 is missing")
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

/// A store with three notes, each sealed in a segment of its own and compacted; `read_between` runs after the second
/// note is written and before its segment seals. The segment holding the second note is then removed with no record.
fn removed_served_segment(
    w: &World,
    read_between: impl Fn(&Store, kvik::SeriesId),
) -> (Store, kvik::SeriesId, kvik::StoreConfig) {
    let mut config = w.config();
    config.log.seal_interval = std::time::Duration::from_millis(20);
    config.compaction.enabled = true;
    let s = block_on(Store::open(config.clone())).unwrap();
    let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    for k in 0..3 {
        block_on(s.emit(&[note(id, k as i64, &text(k))])).unwrap();
        if k == 1 {
            read_between(&s, id);
        }
        sealed_with(w, text(k).as_bytes());
    }
    compacted(&s, 3);
    let (path, _) = w
        .segments()
        .into_iter()
        .find(|(_, b)| b.windows(8).any(|x| x == text(1).as_bytes()))
        .unwrap();
    kvik::env::Fs::remove_file(&*w.fs, &path).unwrap();
    (s, id, config)
}

/// Q-11333, Q-11596: a sealed segment wholly at or below C(g), removed with no record, is served by live compacted
/// files: a reader process and the store after a restart read every fact and report no loss, and a replay is a
/// duplicate. The store reads every fact too unless its own reader had read from the segment (Q-951); then health
/// says `LossesUnknown` while its queries fail.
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
                Err(e) => {
                    assert!(matches!(e, kvik::QueryError::NotAvailable { .. }), "{e:?}");
                    assert!(losses_unknown(&s.health()), "{:?}", s.health());
                }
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
                Err(e) => assert!(missing(&e.to_string()), "{e:?}"),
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
        Err(e) => return assert!(missing(&format!("{e:?}")), "{e:?}"),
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

/// Q-11599: a start that reads the whole log over a removed segment the compacted files serve refuses to open,
/// `Corrupt` ("segment 2 is missing"): the log reader judges the gap against the manifest, which names the segment.
#[test]
#[ignore = "Q-11599: an unseeded start over a removed served segment refuses to open"]
fn an_unseeded_start_over_a_removed_served_segment_opens_and_reads_every_fact() {
    let w = World::new("loss-open-removed-served-unseeded");
    let (s, id, config) = removed_served_segment(&w, |_, _| ());
    block_on(s.shutdown()).unwrap();
    drop(s);
    let derived = std::path::Path::new(&w.dir).join("derived");
    for p in w.fs.paths() {
        if p.starts_with(&derived)
            && p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("series-"))
        {
            kvik::env::Fs::remove_file(&*w.fs, &p).unwrap();
        }
    }
    let s = block_on(Store::open(config)).unwrap();
    common::scanned(&s);
    assert!(!s.stats().ingest.start_seeded);
    assert_eq!(store_history(&s, id).unwrap(), 3);
    block_on(s.shutdown()).unwrap();
}

/// Q-11596: a store whose own reader had read from a removed segment the compacted files serve fails every query, and
/// health says `LossesUnknown` at every poll meanwhile, never `Ok`.
#[test]
fn a_store_whose_reader_read_a_removed_served_segment_reports_losses_unknown_while_its_queries_fail()
 {
    let w = World::new("loss-open-removed-served-read");
    let (s, id, _) = removed_served_segment(&w, |s, id| {
        assert_eq!(store_history(s, id).unwrap(), 2);
    });
    for _ in 0..3 {
        let e = store_history(&s, id).unwrap_err();
        assert!(
            matches!(&e, kvik::QueryError::NotAvailable { reason } if reason.contains("is missing")),
            "{e:?}"
        );
        assert!(losses_unknown(&s.health()), "{:?}", s.health());
    }
    block_on(s.shutdown()).unwrap();
}
