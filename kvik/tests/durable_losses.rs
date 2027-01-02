//! Losses on the durable backend: found while the store is open or by a start that could not write, reported once
//! in every process, and loss reports that cannot be read (spec §3 Recovery rule 2, §11 Health; Q-200, Q-201).

mod common;

use std::path::Path;

use common::block_on;
use common::durable::{World, damage, data_lost, gauge, history, note, num};
use kvik::{
    Health, Kind, LossKind, Position, QueryError, Reason, Select, SeriesId, SeriesSpec, Start,
    Store, Value, View,
};

#[test]
fn a_batch_damaged_while_the_store_is_open_is_reported_at_once_and_its_replay_recorded() {
    let w = World::new("damaged-open");
    let s = w.open();
    let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    let mut lost_at = Position::ORIGIN;
    for (i, t) in ["NOTE-ONE", "NOTE-TWO", "NOTE-THREE"].iter().enumerate() {
        let ack = block_on(s.emit(&[note(id, i as i64, t)])).unwrap();
        if i == 1 {
            lost_at = ack.first().unwrap();
        }
    }
    damage(&w, b"NOTE-TWO");
    let found = vec![(lost_at, Some(lost_at), Some(lost_at), false)];

    // A reader process and the store's own process each report the loss when their reads find it.
    let r = w.reader();
    assert_eq!(history(&r, id).len(), 2);
    assert_eq!(data_lost(&r.losses()), found);
    assert!(matches!(r.health(), Health::Degraded { .. }));
    assert_eq!(history(&s.reader(), id).len(), 2);
    assert_eq!(data_lost(&s.losses()), found);
    assert!(
        matches!(&s.health(), Health::Degraded { reasons } if matches!(&reasons[..], [Reason::DataLost(l)] if l.identity == lost_at))
    );

    // The lost reading is no duplicate: its replay is recorded.
    let ack = block_on(s.emit(&[note(id, 1, "NOTE-TWO")])).unwrap();
    assert_eq!(ack.recorded(), 1, "{:?}", ack.outcomes);
    assert_eq!(history(&s.reader(), id).len(), 3);
    // Latched: still reported, until acknowledged.
    assert_eq!(data_lost(&s.losses()), found);
    block_on(s.shutdown()).unwrap();
    drop(s);

    // The next start records the loss under the same identity: one report, in every process.
    let s = w.open();
    let recorded = vec![(lost_at, Some(lost_at), Some(lost_at), true)];
    assert_eq!(data_lost(&s.losses()), recorded);
    assert_eq!(data_lost(&r.losses()), recorded);
    assert_eq!(data_lost(&w.reader().losses()), recorded);
    assert_eq!(history(&s.reader(), id).len(), 3);
    let ack = block_on(s.emit(&[note(id, 1, "NOTE-TWO")])).unwrap();
    assert_eq!(ack.duplicates_dropped(), 1);
    block_on(s.acknowledge_losses(&[lost_at])).unwrap();
    assert!(matches!(s.health(), Health::Ok));
    block_on(s.shutdown()).unwrap();
}

/// The deliverer as the only finder: nothing polls `losses()` or `health()`, nothing queries, before the replay.
#[test]
fn the_deliverer_alone_finds_damage_to_the_newest_batch_and_its_replay_is_recorded() {
    for consumer in [true, false] {
        let w = World::new(&format!("deliverer-finds-{consumer}"));
        let s = w.open();
        let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
        let c = consumer.then(|| block_on(s.consumer("c", Start::Now, Select::None)).unwrap());
        block_on(s.emit(&[note(id, 0, "DV-ONE")])).unwrap();
        block_on(s.emit(&[note(id, 1, "DV-TWO")])).unwrap();
        damage(&w, b"DV-TWO");
        block_on(s.emit(&[note(id, 2, "DV-THREE")])).unwrap();
        // With no consumer the `kvik-deliver` thread takes the batch within a second (Q-1490).
        std::thread::sleep(std::time::Duration::from_millis(1_300));
        let ack = block_on(s.emit(&[note(id, 1, "DV-TWO")])).unwrap();
        assert!(
            matches!(
                ack.outcomes[..],
                [kvik::Outcome::Recorded {
                    unchecked: false,
                    ..
                }]
            ),
            "consumer {consumer}: {:?}",
            ack.outcomes
        );
        assert_eq!(data_lost(&s.losses()).len(), 1);
        drop(c);
        block_on(s.shutdown()).unwrap();
    }
}

/// The kept log of three notes, written by one run; the store opened again and the second note's batch damaged.
fn damaged_kept_log(name: &str) -> (World, Store, SeriesId) {
    let w = World::new(name);
    let s = w.open();
    let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    for (i, t) in ["KEPT-ONE", "KEPT-TWO", "KEPT-THREE"].iter().enumerate() {
        block_on(s.emit(&[note(id, i as i64, t)])).unwrap();
    }
    block_on(s.shutdown()).unwrap();
    drop(s);
    let s = w.open();
    damage(&w, b"KEPT-TWO");
    (w, s, id)
}

/// Q-928: the store's own reader reads the kept log at its first query and finds the damage as any scanning reader
/// does.
#[test]
fn damage_to_the_kept_log_is_found_by_the_stores_first_read_of_it() {
    let (w, s, id) = damaged_kept_log("damaged-kept-query");
    assert_eq!(history(&s.reader(), id).len(), 2);
    let lost = data_lost(&s.losses());
    assert_eq!(lost.len(), 1);
    assert!(!lost[0].3);
    assert_eq!(data_lost(&w.reader().losses()), lost);
    let ack = block_on(s.emit(&[note(id, 1, "KEPT-TWO")])).unwrap();
    assert_eq!(ack.recorded(), 1, "{:?}", ack.outcomes);
    assert_eq!(history(&s.reader(), id).len(), 3);
    block_on(s.shutdown()).unwrap();
    drop(s);
    let s = w.open();
    let lost = data_lost(&s.losses());
    assert_eq!(lost.len(), 1);
    assert!(lost[0].3);
    assert_eq!(history(&s.reader(), id).len(), 3);
    block_on(s.shutdown()).unwrap();
}

/// Q-928: with no query, the store reads the kept log only at its start (Q-200), so `losses()` does not find the
/// damage, a reader process does, and a replay of a fact whose key is in the recent window is dropped until the next
/// start records the loss.
#[test]
fn a_replay_of_a_fact_of_the_damaged_kept_log_is_dropped_while_its_key_is_in_the_window() {
    let (w, s, id) = damaged_kept_log("damaged-kept-window");
    assert!(data_lost(&s.losses()).is_empty());
    assert_eq!(data_lost(&w.reader().losses()).len(), 1);
    assert_eq!(
        block_on(s.emit(&[note(id, 1, "KEPT-TWO")]))
            .unwrap()
            .duplicates_dropped(),
        1
    );
    block_on(s.shutdown()).unwrap();
    drop(s);
    let s = w.open();
    let lost = data_lost(&s.losses());
    assert_eq!(lost.len(), 1);
    assert!(lost[0].3);
    assert_eq!(history(&s.reader(), id).len(), 2);
    assert_eq!(
        block_on(s.emit(&[note(id, 1, "KEPT-TWO")]))
            .unwrap()
            .recorded(),
        1
    );
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_start_left_read_only_reports_the_losses_it_could_not_record() {
    let w = World::new("start-read-only");
    let s = w.open();
    let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    for (i, t) in ["RO-ONE", "RO-TWO", "RO-THREE"].iter().enumerate() {
        block_on(s.emit(&[note(id, i as i64, t)])).unwrap();
    }
    block_on(s.shutdown()).unwrap();
    drop(s);
    damage(&w, b"RO-TWO");
    // The start's sync of the segment holding the lost range fails.
    w.fs.fail_nth(
        kvik_log::fs::FaultOp::Sync,
        ".open",
        0,
        std::io::ErrorKind::Other,
    );
    let s = w.open();
    let lost = s.losses();
    assert_eq!(lost.len(), 1, "{lost:?}");
    // The start's own report, with its boot identity, not yet recorded.
    assert_eq!(
        (lost[0].kind, lost[0].recorded, lost[0].boot_id),
        (LossKind::DataLost, false, Some([1; 16]))
    );
    assert!(
        matches!(&s.health(), Health::ReadOnly { reasons, .. } if matches!(&reasons[..], [Reason::DataLost(l)] if l.identity == lost[0].identity))
    );
    drop(s);
    let s = w.open();
    let again = s.losses();
    assert_eq!(again.len(), 1);
    assert_eq!(
        (again[0].identity, again[0].recorded),
        (lost[0].identity, true)
    );
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_start_that_could_not_write_a_readable_mark_is_an_open_error() {
    let w = World::new("no-mark");
    w.fs.fail_nth(
        kvik_log::fs::FaultOp::Write,
        "MARK",
        0,
        std::io::ErrorKind::Other,
    );
    let r = block_on(Store::open(w.config()));
    assert!(
        matches!(r, Err(kvik::OpenError::MarkUnreadable)),
        "{:?}",
        r.map(|_| ())
    );
}

#[test]
fn unreadable_loss_reports_degrade_health() {
    let w = World::new("losses-unreadable");
    let s = w.open();
    let id = block_on(s.define_series(gauge("a/b/c"))).unwrap();
    block_on(s.emit(&[num(id, 0, 1.0)])).unwrap();
    let r = w.reader();
    assert!(matches!(r.health(), Health::Ok));
    assert!(matches!(s.health(), Health::Ok));
    let mark = Path::new(&w.dir).join("log").join("MARK");
    let len = w.fs.read(&mark).unwrap().len();
    w.fs.poke(&mark, 0, &vec![0xA5; len]);
    let unknown = |h: Health| matches!(&h, Health::Degraded { reasons } if reasons.iter().any(|x| matches!(x, Reason::LossesUnknown { .. })));
    assert!(unknown(s.health()), "{:?}", s.health());
    assert!(unknown(s.reader().health()));
    assert!(unknown(r.health()));
}

fn degraded_by(h: &Health, identity: Position) -> bool {
    matches!(h, Health::Degraded { reasons } if reasons.iter().any(|r| matches!(r, Reason::DataLost(l) if l.identity == identity)))
}

#[test]
fn damage_next_to_a_found_loss_extends_it_and_needs_a_new_acknowledgement() {
    let w = World::new("extend-found");
    let s = w.open();
    let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    let mut three = Position::ORIGIN;
    for (i, t) in ["EXT-ONE", "EXT-TWO", "EXT-THREE"].iter().enumerate() {
        three = block_on(s.emit(&[note(id, i as i64, t)]))
            .unwrap()
            .first()
            .unwrap();
    }
    damage(&w, b"EXT-THREE");
    let r = w.reader();
    let first = vec![(three, Some(three), Some(three), false)];
    assert_eq!(data_lost(&r.losses()), first);
    assert_eq!(data_lost(&s.losses()), first);
    block_on(s.acknowledge_losses(&[three])).unwrap();
    assert!(matches!(s.health(), Health::Ok));

    let four = block_on(s.emit(&[note(id, 3, "EXT-FOUR")]))
        .unwrap()
        .first()
        .unwrap();
    damage(&w, b"EXT-FOUR");
    // One loss under its first identity, grown to hold FOUR: no longer acknowledged (spec §8 Acknowledging a loss).
    let grown = vec![(three, Some(three), Some(four), false)];
    assert_eq!(history(&s.reader(), id).len(), 2);
    assert_eq!(history(&r, id).len(), 2);
    assert_eq!(data_lost(&s.losses()), grown);
    assert_eq!(data_lost(&r.losses()), grown);
    assert!(degraded_by(&s.health(), three), "{:?}", s.health());
    assert!(degraded_by(&r.health(), three));
    let ack = block_on(s.emit(&[note(id, 3, "EXT-FOUR")])).unwrap();
    assert_eq!(ack.recorded(), 1, "{:?}", ack.outcomes);
    block_on(s.acknowledge_losses(&[three])).unwrap();
    assert!(matches!(s.health(), Health::Ok));
    block_on(s.shutdown()).unwrap();
    drop(s);

    let s = w.open();
    assert_eq!(
        data_lost(&s.losses()),
        vec![(three, Some(three), Some(four), true)]
    );
    block_on(s.shutdown()).unwrap();
}

fn emit_notes(s: &Store, id: kvik::SeriesId, texts: &[&str]) -> Vec<Position> {
    texts
        .iter()
        .enumerate()
        .map(|(i, t)| {
            block_on(s.emit(&[note(id, i as i64, t)]))
                .unwrap()
                .first()
                .unwrap()
        })
        .collect()
}

#[test]
fn damage_next_to_a_recorded_loss_grows_it_unrecorded_until_the_next_start() {
    let w = World::new("extend-recorded");
    let s = w.open();
    let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    let three = emit_notes(&s, id, &["REC-ONE", "REC-TWO", "REC-THREE"])[2];
    damage(&w, b"REC-THREE");
    block_on(s.shutdown()).unwrap();
    drop(s);

    let s = w.open();
    assert_eq!(
        data_lost(&s.losses()),
        vec![(three, Some(three), Some(three), true)]
    );
    block_on(s.acknowledge_losses(&[three])).unwrap();
    assert!(matches!(s.health(), Health::Ok));
    let four = block_on(s.emit(&[note(id, 3, "REC-FOUR")]))
        .unwrap()
        .first()
        .unwrap();
    damage(&w, b"REC-FOUR");
    let r = w.reader();
    let grown = vec![(three, Some(three), Some(four), false)];
    assert_eq!(data_lost(&s.losses()), grown);
    assert_eq!(data_lost(&r.losses()), grown);
    assert!(degraded_by(&s.health(), three), "{:?}", s.health());
    let ack = block_on(s.emit(&[note(id, 3, "REC-FOUR")])).unwrap();
    assert_eq!(ack.recorded(), 1, "{:?}", ack.outcomes);
    block_on(s.shutdown()).unwrap();
    drop(s);

    let s = w.open();
    let recorded = vec![(three, Some(three), Some(four), true)];
    assert_eq!(data_lost(&s.losses()), recorded);
    assert_eq!(data_lost(&r.losses()), recorded);
    block_on(s.shutdown()).unwrap();
}

#[test]
fn losses_keep_the_grown_range_the_process_holds_when_the_reports_cannot_be_read() {
    let w = World::new("extend-unreadable");
    let s = w.open();
    let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    let three = emit_notes(&s, id, &["HELD-ONE", "HELD-TWO", "HELD-THREE"])[2];
    damage(&w, b"HELD-THREE");
    assert_eq!(s.losses().len(), 1);
    let four = block_on(s.emit(&[note(id, 3, "HELD-FOUR")]))
        .unwrap()
        .first()
        .unwrap();
    damage(&w, b"HELD-FOUR");
    let grown = vec![(three, Some(three), Some(four), false)];
    assert_eq!(data_lost(&s.losses()), grown);

    let mark = Path::new(&w.dir).join("log").join("MARK");
    let len = w.fs.read(&mark).unwrap().len();
    w.fs.poke(&mark, 0, &vec![0xA5; len]);
    assert_eq!(data_lost(&s.losses()), grown);
    assert!(
        matches!(&s.health(), Health::Degraded { reasons } if reasons.iter().any(|x| matches!(x, Reason::LossesUnknown { .. })) && reasons.iter().any(|x| matches!(x, Reason::DataLost(l) if l.last == Some(four))))
    );
}

#[test]
fn damage_below_a_found_loss_grows_it_downward_under_its_first_identity() {
    let w = World::new("extend-down");
    let s = w.open();
    let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    let mut at = Vec::new();
    for (i, t) in ["DOWN-ONE", "DOWN-TWO", "DOWN-THREE"].iter().enumerate() {
        w.clock.advance(std::time::Duration::from_secs(10));
        at.push(
            block_on(s.emit(&[note(id, i as i64, t)]))
                .unwrap()
                .first()
                .unwrap(),
        );
    }
    let (two, three) = (at[1], at[2]);
    damage(&w, b"DOWN-THREE");
    let r = w.reader();
    assert_eq!(data_lost(&r.losses()), data_lost(&s.losses()));
    let before_three = s.losses()[0].commit_time_before;
    damage(&w, b"DOWN-TWO");
    let grown = vec![(three, Some(two), Some(three), false)];
    assert_eq!(data_lost(&s.losses()), grown);
    assert_eq!(data_lost(&r.losses()), grown);
    assert_eq!(history(&s.reader(), id).len(), 1);
    assert_eq!(history(&r, id).len(), 1);
    let ack = block_on(s.emit(&[note(id, 1, "DOWN-TWO")])).unwrap();
    assert_eq!(ack.recorded(), 1, "{:?}", ack.outcomes);
    let open_side = s.losses()[0].clone();
    assert_ne!(open_side.commit_time_before, before_three);
    block_on(s.acknowledge_losses(&[three])).unwrap();
    let quiet = |s: &Store| {
        assert!(s.losses()[0].acknowledged, "{:?}", s.losses());
        assert!(matches!(s.health(), Health::Ok), "{:?}", s.health());
        assert!(s.attention().is_empty(), "{:?}", s.attention());
    };
    quiet(&s);
    block_on(s.shutdown()).unwrap();
    drop(s);

    // The next start records the grown range under its own first position, not the first-reported identity
    // (Q-203), which the acknowledgement names too (Q-13108).
    let s = w.open();
    let recorded = vec![(two, Some(two), Some(three), true)];
    assert_eq!(data_lost(&s.losses()), recorded);
    assert_eq!(data_lost(&r.losses()), recorded);
    assert_eq!(
        s.losses()[0].commit_time_before,
        open_side.commit_time_before
    );
    quiet(&s);
    block_on(s.shutdown()).unwrap();
}

#[test]
fn acknowledging_an_identity_that_has_no_loss_covers_no_later_loss_under_it() {
    let w = World::new("ack-none");
    let s = w.open();
    let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    let three = emit_notes(&s, id, &["NONE-ONE", "NONE-TWO", "NONE-THREE"])[2];
    assert!(s.losses().is_empty());
    block_on(s.acknowledge_losses(&[three])).unwrap();

    damage(&w, b"NONE-THREE");
    assert_eq!(
        data_lost(&s.losses()),
        vec![(three, Some(three), Some(three), false)]
    );
    assert!(!s.losses()[0].acknowledged);
    assert!(degraded_by(&s.health(), three), "{:?}", s.health());

    let four = block_on(s.emit(&[note(id, 3, "NONE-FOUR")]))
        .unwrap()
        .first()
        .unwrap();
    damage(&w, b"NONE-FOUR");
    assert_eq!(
        data_lost(&s.losses()),
        vec![(three, Some(three), Some(four), false)]
    );
    assert!(!s.losses()[0].acknowledged);
    assert!(degraded_by(&s.health(), three), "{:?}", s.health());

    block_on(s.acknowledge_losses(&[three])).unwrap();
    assert!(matches!(s.health(), Health::Ok), "{:?}", s.health());
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_fact_lost_after_the_stores_reader_read_it_is_shown_once_with_its_replay() {
    let w = World::new("lost-after-read");
    let s = w.open();
    let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    let two = emit_notes(&s, id, &["SEEN-ONE", "SEEN-TWO", "SEEN-THREE"])[1];
    assert_eq!(history(&s.reader(), id).len(), 3);
    damage(&w, b"SEEN-TWO");
    assert_eq!(
        data_lost(&s.losses()),
        vec![(two, Some(two), Some(two), false)]
    );
    let ack = block_on(s.emit(&[note(id, 1, "SEEN-TWO")])).unwrap();
    assert_eq!(ack.recorded(), 1, "{:?}", ack.outcomes);
    let shown = history(&s.reader(), id);
    assert_eq!(shown.len(), 3, "{shown:?}");
    assert!(shown.iter().all(|f| f.position != two));
    assert_eq!(history(&w.reader(), id), shown);
    block_on(s.shutdown()).unwrap();
}

#[test]
fn two_damaged_neighbours_are_one_loss_as_a_reader_process_reports_it_and_each_replay_is_recorded()
{
    let w = World::new("neighbours");
    let s = w.open();
    let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    let at = emit_notes(&s, id, &["NB-ONE", "NB-TWO", "NB-THREE", "NB-FOUR"]);
    damage(&w, b"NB-TWO");
    damage(&w, b"NB-THREE");
    let one = vec![(at[1], Some(at[1]), Some(at[2]), false)];
    assert_eq!(data_lost(&s.losses()), one);
    assert_eq!(data_lost(&w.reader().losses()), one);
    for (i, t) in [(1, "NB-TWO"), (2, "NB-THREE")] {
        let ack = block_on(s.emit(&[note(id, i, t)])).unwrap();
        assert_eq!(ack.recorded(), 1, "{t}: {:?}", ack.outcomes);
    }
    assert_eq!(data_lost(&s.losses()), one);
    assert_eq!(history(&s.reader(), id).len(), 4);
    let ack = block_on(s.emit(&[note(id, 3, "NB-FOUR")])).unwrap();
    assert_eq!(ack.duplicates_dropped(), 1);
    block_on(s.shutdown()).unwrap();
}

/// Waits until the segment holding `text` is sealed.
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

#[test]
fn damage_above_a_loss_at_a_segments_end_reaches_the_stores_reader_and_its_replay_is_recorded() {
    let w = World::new("inside-wide");
    // Log-only premise: a compacted copy would still hold the damaged or removed facts (spec §8 Corrupt block).
    let mut config = w.config();
    config.compaction.enabled = false;
    config.log.seal_interval = std::time::Duration::from_millis(20);
    let s = block_on(Store::open(config)).unwrap();
    let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    let two = emit_notes(&s, id, &["WIDE-ONE", "WIDE-TWO"])[1];
    sealed_with(&w, b"WIDE-TWO");
    block_on(s.emit(&[note(id, 2, "WIDE-THREE")])).unwrap();
    let four = block_on(s.emit(&[note(id, 3, "WIDE-FOUR")])).unwrap();
    let four = four.first().unwrap();
    sealed_with(&w, b"WIDE-FOUR");
    assert_eq!(history(&s.reader(), id).len(), 4);
    // Both are the last batch of a sealed segment: TWO's loss ends below the next segment's first batch (Q-12742).
    damage(&w, b"WIDE-TWO");
    damage(&w, b"WIDE-FOUR");
    assert_eq!(
        data_lost(&s.losses()),
        [
            (two, Some(two), Some(two), false),
            (four, Some(four), Some(four), false)
        ]
    );
    let ack = block_on(s.emit(&[note(id, 3, "WIDE-FOUR")])).unwrap();
    assert_eq!(ack.recorded(), 1, "{:?}", ack.outcomes);
    let shown: Vec<_> = history(&s.reader(), id)
        .into_iter()
        .map(|f| f.value)
        .collect();
    assert_eq!(shown.len(), 3, "{shown:?}");
    block_on(s.shutdown()).unwrap();
}

fn losses_unknown(h: &Health) -> bool {
    matches!(h, Health::Degraded { reasons } if reasons.iter().any(|x| matches!(x, Reason::LossesUnknown { .. })))
}

/// The segment a caught-up loss watch and the query reader stand in, holding the newest batch each returned, removed
/// with no record naming the removal: nothing removes such a segment yet, so the watch reports `LossesUnknown` and a
/// query fails as `NotAvailable` at every call rather than reading on as if nothing were lost (Q-951).
#[test]
fn a_watch_whose_segment_is_removed_reports_losses_unknown() {
    let w = World::new("unpolled-watch");
    // Log-only premise: a compacted copy would still hold the damaged or removed facts (spec §8 Corrupt block).
    let mut config = w.config();
    config.compaction.enabled = false;
    config.log.seal_interval = std::time::Duration::from_millis(20);
    let s = block_on(Store::open(config)).unwrap();
    let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    block_on(s.emit(&[note(id, 0, "UW-ZERO")])).unwrap();
    sealed_with(&w, b"UW-ZERO");
    block_on(s.emit(&[note(id, 1, "UW-ONE")])).unwrap();
    sealed_with(&w, b"UW-ONE");
    assert!(data_lost(&s.losses()).is_empty());
    assert_eq!(history(&s.reader(), id).len(), 2);
    block_on(s.emit(&[note(id, 2, "UW-TWO")])).unwrap();
    sealed_with(&w, b"UW-TWO");
    let (path, _) = w
        .segments()
        .into_iter()
        .find(|(_, b)| b.windows(6).any(|x| x == b"UW-ONE"))
        .unwrap();
    kvik::env::Fs::remove_file(&*w.fs, &path).unwrap();
    for _ in 0..2 {
        assert!(losses_unknown(&s.health()), "{:?}", s.health());
        let read = s
            .reader()
            .facts(
                id,
                common::at(-1_000_000)..common::at(1_000_000),
                View::History,
            )
            .and_then(|f| f.collect::<Result<Vec<_>, _>>());
        assert!(
            matches!(read, Err(QueryError::NotAvailable { .. })),
            "{read:?}"
        );
    }
    block_on(s.shutdown()).unwrap();
}

/// A reader whose `facts` took facts from a sealed segment, removed with no record naming the removal, fails every
/// later read though its newest batch lies in a later segment (Q-951, Q-1066).
#[test]
fn a_reader_that_took_facts_from_a_removed_segment_fails_every_read_after_reading_past_it() {
    let w = World::new("took-from-removed");
    // Log-only premise: a compacted copy would still hold the damaged or removed facts (spec §8 Corrupt block).
    let mut config = w.config();
    config.compaction.enabled = false;
    config.log.seal_interval = std::time::Duration::from_millis(20);
    let s = block_on(Store::open(config)).unwrap();
    let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    for (k, text) in ["TR-ZERO", "TR-ONE", "TR-TWO"].iter().enumerate() {
        block_on(s.emit(&[note(id, k as i64, text)])).unwrap();
        sealed_with(&w, text.as_bytes());
    }
    let r = w.reader();
    assert_eq!(history(&r, id).len(), 3);
    block_on(s.emit(&[note(id, 3, "TR-THREE")])).unwrap();
    sealed_with(&w, b"TR-THREE");
    assert_eq!(history(&r, id).len(), 4);
    let (path, _) = w
        .segments()
        .into_iter()
        .find(|(_, b)| b.windows(6).any(|x| x == b"TR-ONE"))
        .unwrap();
    kvik::env::Fs::remove_file(&*w.fs, &path).unwrap();
    for _ in 0..2 {
        let read = r
            .facts(id, common::at(-1_000)..common::at(1_000), View::History)
            .and_then(|f| f.collect::<Result<Vec<_>, _>>());
        assert!(
            matches!(read, Err(QueryError::NotAvailable { .. })),
            "{read:?}"
        );
    }
    block_on(s.shutdown()).unwrap();
}

/// The same once recorded losses hold every position of the removed segment: the open reader answers again, as one opened
/// anew does (Q-13151).
#[test]
fn a_reader_that_took_facts_from_a_segment_since_lost_and_removed_reads_on() {
    let w = World::new("took-from-lost");
    // Log-only premise: a compacted copy would still hold the damaged or removed facts (spec §8 Corrupt block).
    let mut config = w.config();
    config.compaction.enabled = false;
    config.log.seal_interval = std::time::Duration::from_millis(20);
    let s = block_on(Store::open(config)).unwrap();
    let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    for (k, text) in ["TL-ZERO", "TL-ONE", "TL-TWO"].iter().enumerate() {
        block_on(s.emit(&[note(id, k as i64, text)])).unwrap();
        sealed_with(&w, text.as_bytes());
    }
    let r = w.reader();
    assert_eq!(history(&r, id).len(), 3);
    block_on(s.shutdown()).unwrap();
    drop(s);
    let base = |b: &[u8]| {
        let head = kvik_log::header::FileHeader::decode(
            b[..kvik_log::header::HEADER_LEN].try_into().unwrap(),
        );
        head.unwrap().base_sequence
    };
    let mut segments = w.segments();
    segments.sort_by_key(|(_, b)| base(b));
    let k = segments
        .iter()
        .position(|(_, b)| b.windows(6).any(|x| x == b"TL-ONE"))
        .unwrap();
    let position = |sequence| Position {
        generation: 0,
        sequence,
    };
    let first = position(base(&segments[k].1));
    let last = position(base(&segments[k + 1].1) - 1);
    kvik::env::Fs::remove_file(&*w.fs, &segments[k].0).unwrap();
    let facts = |r: &kvik::Reader| {
        r.facts(id, common::at(-1_000)..common::at(1_000), View::History)
            .and_then(|f| f.collect::<Result<Vec<_>, _>>())
    };
    // The time of the fact that is gone.
    let at = |r: &kvik::Reader| r.at(id, common::at(1), View::Current);
    for _ in 0..2 {
        let read = facts(&r);
        assert!(
            matches!(read, Err(QueryError::NotAvailable { .. })),
            "{read:?}"
        );
        let read = at(&r);
        assert!(
            matches!(read, Err(QueryError::NotAvailable { .. })),
            "{read:?}"
        );
    }
    hand_record(&w, first, first, last);
    let new = w.reader();
    let texts: Vec<_> = facts(&new).unwrap().into_iter().map(|f| f.value).collect();
    assert_eq!(
        texts,
        [Value::Text("TL-ZERO".into()), Value::Text("TL-TWO".into())]
    );
    for _ in 0..2 {
        assert_eq!(facts(&r).unwrap(), facts(&new).unwrap());
        assert_eq!(at(&r).unwrap(), at(&new).unwrap());
    }
    assert_eq!(at(&r).unwrap().unwrap().value, texts[0]);
    let lost = vec![(first, Some(first), Some(last), true)];
    assert_eq!(data_lost(&r.losses()), lost);
    assert_eq!(data_lost(&new.losses()), lost);
}

/// A reader whose `facts` read a sealed segment and took nothing from it (its facts lie either side of the range
/// asked) does not stand in it: removed with no record while the lowest present, it is a hole all the same (Q-13020).
/// Retried until the definition shares that segment, so the hole is never interior (Q-8100).
#[test]
fn a_lowest_segment_a_read_took_nothing_from_is_not_available_once_removed() {
    for attempt in 0..50 {
        let w = World::new(&format!("read-took-nothing-{attempt}"));
        // Log-only premise: a compacted copy would still hold the damaged or removed facts (spec §8 Corrupt block).
        let mut config = w.config();
        config.compaction.enabled = false;
        config.log.seal_interval = std::time::Duration::from_millis(20);
        let s = block_on(Store::open(config)).unwrap();
        let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
        block_on(s.emit(&[note(id, 0, "RN-ZERO"), note(id, 10, "RN-TEN")])).unwrap();
        sealed_with(&w, b"RN-TEN");
        let (path, held) = w
            .segments()
            .into_iter()
            .find(|(_, b)| b.windows(6).any(|x| x == b"RN-TEN"))
            .unwrap();
        if !held.windows(8).any(|x| x == b"a/b/note") {
            block_on(s.shutdown()).unwrap();
            continue;
        }
        block_on(s.emit(&[note(id, 20, "RN-TWENTY")])).unwrap();
        sealed_with(&w, b"RN-TWENTY");
        let r = w.reader();
        let between = r
            .facts(id, common::at(4)..common::at(6), View::History)
            .and_then(|f| f.collect::<Result<Vec<_>, _>>())
            .unwrap();
        assert!(between.is_empty());
        kvik::env::Fs::remove_file(&*w.fs, &path).unwrap();
        for _ in 0..2 {
            let read = r
                .facts(id, common::at(-1_000)..common::at(1_000), View::History)
                .and_then(|f| f.collect::<Result<Vec<_>, _>>());
            assert!(
                matches!(read, Err(QueryError::NotAvailable { .. })),
                "{read:?}"
            );
        }
        block_on(s.shutdown()).unwrap();
        return;
    }
    panic!("the definition was sealed apart from the first facts on every attempt");
}

/// With the definition sealed apart, the removed segment lies between two present ones: an unexplained interior
/// hole makes the range read `NotAvailable` (RC-8, Q-8100), at every call.
#[test]
fn an_interior_segment_a_read_took_nothing_from_is_not_available_once_removed() {
    let w = World::new("read-took-nothing-apart");
    // Log-only premise: a compacted copy would still hold the damaged or removed facts (spec §8 Corrupt block).
    let mut config = w.config();
    config.compaction.enabled = false;
    config.log.seal_interval = std::time::Duration::from_millis(20);
    let s = block_on(Store::open(config)).unwrap();
    let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    sealed_with(&w, b"a/b/note");
    block_on(s.emit(&[note(id, 0, "RN-ZERO"), note(id, 10, "RN-TEN")])).unwrap();
    sealed_with(&w, b"RN-TEN");
    block_on(s.emit(&[note(id, 20, "RN-TWENTY")])).unwrap();
    sealed_with(&w, b"RN-TWENTY");
    let r = w.reader();
    let between = r
        .facts(id, common::at(4)..common::at(6), View::History)
        .and_then(|f| f.collect::<Result<Vec<_>, _>>())
        .unwrap();
    assert!(between.is_empty());
    let (path, _) = w
        .segments()
        .into_iter()
        .find(|(_, b)| b.windows(6).any(|x| x == b"RN-TEN"))
        .unwrap();
    kvik::env::Fs::remove_file(&*w.fs, &path).unwrap();
    for _ in 0..2 {
        let read = r
            .facts(id, common::at(-1_000)..common::at(1_000), View::History)
            .and_then(|f| f.collect::<Result<Vec<_>, _>>());
        assert!(
            matches!(read, Err(QueryError::NotAvailable { .. })),
            "{read:?}"
        );
    }
    block_on(s.shutdown()).unwrap();
}

/// A series whose only segment is removed between two present ones is `NotAvailable` to a reader that listed that
/// segment for another series and to a fresh reader alike (RC-8, Q-8100).
#[test]
fn a_range_read_over_a_removed_interior_segment_is_not_available_whatever_the_reader_listed() {
    let w = World::new("interior-whatever-listed");
    let mut config = w.config();
    // Log-only premise: a compacted copy would still hold the damaged or removed facts (spec §8 Corrupt block).
    config.compaction.enabled = false;
    config.log.seal_interval = std::time::Duration::from_millis(20);
    let s = block_on(Store::open(config)).unwrap();
    let a = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    let b = block_on(s.define_series(SeriesSpec::new("a/b/other", Kind::Text, ""))).unwrap();
    sealed_with(&w, b"a/b/other");
    block_on(s.emit(&[note(a, 0, "PA-ONE")])).unwrap();
    sealed_with(&w, b"PA-ONE");
    block_on(s.emit(&[note(b, 1, "PB-ONE")])).unwrap();
    sealed_with(&w, b"PB-ONE");
    block_on(s.emit(&[note(a, 2, "PA-TWO")])).unwrap();
    sealed_with(&w, b"PA-TWO");
    let standing = w.reader();
    assert_eq!(history(&standing, a).len(), 2);
    let (path, _) = w
        .segments()
        .into_iter()
        .find(|(_, b)| b.windows(6).any(|x| x == b"PB-ONE"))
        .unwrap();
    kvik::env::Fs::remove_file(&*w.fs, &path).unwrap();
    for r in [standing, w.reader()] {
        let read = r
            .facts(b, common::at(-1_000)..common::at(1_000), View::History)
            .and_then(|f| f.collect::<Result<Vec<_>, _>>());
        assert!(
            matches!(read, Err(QueryError::NotAvailable { .. })),
            "{read:?}"
        );
    }
    block_on(s.shutdown()).unwrap();
}

/// A segment no caught-up reader of the process stands in, removed with no record naming the removal: the watch reads on
/// past it and still finds damage written after it, and its positions are a recorded loss once the examination has
/// looked twice (Q-951, Q-13018).
#[test]
fn a_removed_segment_no_reader_stands_in_becomes_a_loss_and_later_damage_is_still_found() {
    let w = World::new("passed-over");
    // Log-only premise: a compacted copy would still hold the damaged or removed facts (spec §8 Corrupt block).
    let mut config = w.config();
    config.compaction.enabled = false;
    config.log.seal_interval = std::time::Duration::from_millis(20);
    let s = block_on(Store::open(config)).unwrap();
    let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    block_on(s.emit(&[note(id, 0, "UW-ZERO")])).unwrap();
    sealed_with(&w, b"UW-ZERO");
    assert!(data_lost(&s.losses()).is_empty());
    let one = block_on(s.emit(&[note(id, 1, "UW-ONE")])).unwrap();
    let one = one.first().unwrap();
    sealed_with(&w, b"UW-ONE");
    block_on(s.emit(&[note(id, 2, "UW-TWO")])).unwrap();
    sealed_with(&w, b"UW-TWO");
    let (path, _) = w
        .segments()
        .into_iter()
        .find(|(_, b)| b.windows(6).any(|x| x == b"UW-ONE"))
        .unwrap();
    kvik::env::Fs::remove_file(&*w.fs, &path).unwrap();
    // No loss before the examination has spoken.
    assert!(s.losses().is_empty());
    let four = block_on(s.emit(&[note(id, 4, "UW-FOUR")])).unwrap();
    let four = four.first().unwrap();
    // A seal writes the segment from the writer's own bytes: the damage is made once it is sealed.
    sealed_with(&w, b"UW-FOUR");
    damage(&w, b"UW-FOUR");
    let found: Vec<_> = data_lost(&s.losses()).iter().map(|l| l.0).collect();
    assert!(found.contains(&four), "{found:?}");
    let mut lost = Vec::new();
    for _ in 0..2_000 {
        w.clock.advance(std::time::Duration::from_secs(1));
        std::thread::sleep(std::time::Duration::from_millis(5));
        lost = data_lost(&s.losses());
        if lost.contains(&(one, Some(one), Some(one), true)) {
            break;
        }
    }
    assert!(
        lost.contains(&(one, Some(one), Some(one), true)),
        "{lost:?}"
    );
    block_on(s.shutdown()).unwrap();
}

/// After a removed segment the watch passed over, a damaged region at the head of the next segment takes its first
/// position from the last batch read before it, so the loss is reported from the removed segment's first position; it
/// ends below the intact batch that follows (Q-951, Q-12742).
#[test]
fn a_region_after_a_removed_segment_is_reported_from_the_removed_positions() {
    let w = World::new("removed-then-region");
    // Log-only premise: a compacted copy would still hold the damaged or removed facts (spec §8 Corrupt block).
    let mut config = w.config();
    config.compaction.enabled = false;
    config.log.seal_interval = std::time::Duration::from_millis(20);
    let s = block_on(Store::open(config)).unwrap();
    let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    let mut at = Vec::new();
    for (k, t) in ["RR-ZERO", "RR-ONE", "RR-TWO"].iter().enumerate() {
        at.push(
            block_on(s.emit(&[note(id, k as i64, t)]))
                .unwrap()
                .first()
                .unwrap(),
        );
        sealed_with(&w, t.as_bytes());
        if k == 0 {
            assert!(data_lost(&s.losses()).is_empty());
        }
    }
    block_on(s.emit(&[note(id, 3, "RR-THREE")])).unwrap();
    let (path, _) = w
        .segments()
        .into_iter()
        .find(|(_, b)| b.windows(6).any(|x| x == b"RR-ONE"))
        .unwrap();
    kvik::env::Fs::remove_file(&*w.fs, &path).unwrap();
    damage(&w, b"RR-TWO");
    assert_eq!(
        data_lost(&s.losses()),
        vec![(at[1], Some(at[1]), Some(at[2]), false)]
    );
    let texts: Vec<_> = history(&s.reader(), id)
        .into_iter()
        .map(|f| f.value)
        .collect();
    assert_eq!(
        texts,
        [
            Value::Text("RR-ZERO".into()),
            Value::Text("RR-THREE".into())
        ]
    );
    block_on(s.shutdown()).unwrap();
}

/// Appends a lost-range record for `first..=last` under `identity`, with no store open. The batches it names stay
/// intact: a hand-written record stands in for losses recorded by earlier starts.
fn hand_record(w: &World, identity: Position, first: Position, last: Position) {
    use kvik_log::manifest::{
        LossCause, LostRange, RECORD_LOST_RANGE, encode_record, read_manifest,
    };
    let dir = Path::new(&w.dir);
    let store_id = kvik_log::store::read_descriptor(&*w.fs, dir)
        .unwrap()
        .store_id;
    let path = dir.join("MANIFEST");
    let m = read_manifest(&w.fs.read(&path).unwrap(), &store_id).unwrap();
    let l = LostRange {
        positions: None,
        identity: (identity.generation, identity.sequence),
        first: (first.generation, first.sequence),
        last: (last.generation, last.sequence),
        file_id: 1,
        offset: 0,
        length: 0,
        cause: LossCause::Corruption,
        boot_id: [0; 16],
        id_floor: 0,
        time_before: None,
        time_after: None,
        extends: identity != first,
        stamp: None,
    };
    // Written now: a record at wall 0 is past its re-send wait, and the engine would close it at the open.
    let now = kvik::env::Clock::wall(&w.clock).0;
    let rec = encode_record(RECORD_LOST_RANGE, m.last_epoch() + 1, 0, now, Some(&l));
    w.fs.poke(&path, m.valid_end as usize, &rec);
}

/// A store whose recorded losses `a..=b` and `c..=d` touch, the texts of `b` and `c` named `TR-THREE` and `TR-FOUR`,
/// and its series; the store's first query reads the kept log (Q-928).
fn touching_recorded(name: &str) -> (World, Store, SeriesId, [Position; 4]) {
    let w = World::new(name);
    let s = w.open();
    let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    let at = emit_notes(
        &s,
        id,
        &[
            "TR-ONE", "TR-TWO", "TR-THREE", "TR-FOUR", "TR-FIVE", "TR-SIX",
        ],
    );
    block_on(s.shutdown()).unwrap();
    drop(s);
    let [a, b, c, d] = [at[1], at[2], at[3], at[4]];
    hand_record(&w, a, a, b);
    hand_record(&w, c, c, d);
    // Two corruptions in the window degrade health by themselves, seen or not (Q-247); these tests are of the losses.
    let repair = kvik::RepairConfig::default().suspect_after(3);
    let s = block_on(Store::open(w.config().repair(repair))).unwrap();
    assert_eq!(
        data_lost(&s.losses()),
        vec![(a, Some(a), Some(b), true), (c, Some(c), Some(d), true)]
    );
    (w, s, id, [a, b, c, d])
}

#[test]
fn acknowledgements_of_two_recorded_losses_carry_over_a_bridge_that_adds_no_position() {
    let (w, s, id, [a, _, c, d]) = touching_recorded("carry-over");
    block_on(s.acknowledge_losses(&[a, c])).unwrap();
    assert!(matches!(s.health(), Health::Ok));
    damage(&w, b"TR-THREE");
    damage(&w, b"TR-FOUR");
    history(&s.reader(), id);
    let losses = s.losses();
    assert_eq!(data_lost(&losses), vec![(a, Some(a), Some(d), false)]);
    assert_eq!(losses[0].absorbed, [c]);
    assert!(losses[0].acknowledged, "{losses:?}");
    assert!(matches!(s.health(), Health::Ok), "{:?}", s.health());
    block_on(s.acknowledge_losses(&[c])).unwrap();
    assert_eq!(s.losses(), losses);
    block_on(s.shutdown()).unwrap();
}

#[test]
fn an_absorbed_identity_given_to_acknowledge_losses_acknowledges_nothing() {
    let (w, s, id, [a, _, c, d]) = touching_recorded("absorbed-ack");
    block_on(s.acknowledge_losses(&[a])).unwrap();
    damage(&w, b"TR-THREE");
    damage(&w, b"TR-FOUR");
    history(&s.reader(), id);
    let losses = s.losses();
    assert_eq!(data_lost(&losses), vec![(a, Some(a), Some(d), false)]);
    assert!(!losses[0].acknowledged);
    block_on(s.acknowledge_losses(&[c])).unwrap();
    assert_eq!(s.losses(), losses);
    assert!(degraded_by(&s.health(), a), "{:?}", s.health());
    block_on(s.acknowledge_losses(&[a])).unwrap();
    assert!(s.losses()[0].acknowledged);
    block_on(s.shutdown()).unwrap();
}

#[test]
fn the_driver_closes_every_identity_of_a_loss_that_absorbed_another() {
    let (w, s, id, [a, _, c, d]) = touching_recorded("absorbed-driver");
    damage(&w, b"TR-THREE");
    damage(&w, b"TR-FOUR");
    history(&s.reader(), id);
    block_on(s.shutdown()).unwrap();
    drop(s);
    let s = w.open();
    let l = s.losses();
    assert!(
        l[0].recorded && l[0].absorbed == [c] && l[0].last == Some(d),
        "{l:?}"
    );
    w.clock.advance(std::time::Duration::from_secs(24 * 3600));
    s.tick().unwrap();
    assert!(s.losses()[0].acknowledged, "{:?}", s.losses());
    assert!(!degraded_by(&s.health(), a), "{:?}", s.health());
    block_on(s.shutdown()).unwrap();
}

#[test]
fn repairs_gives_each_open_request_once() {
    let (w, s, id) = damaged_kept_log("repairs-once");
    history(&s.reader(), id);
    block_on(s.shutdown()).unwrap();
    drop(s);
    let s = w.open();
    let mut it = s.repairs();
    let first = it.next().expect("the recorded loss's request");
    assert_eq!(Some(first.identity), s.losses().first().map(|l| l.identity));
    assert_eq!(it.next(), None);
    assert_eq!(s.repairs().next(), Some(first));
    block_on(s.shutdown()).unwrap();
}
