//! Losses grown by damage next to a found one while the store is open: what each process serves and reports in the
//! same call (spec §3 Recovery rule 2, §1 principle 5; Q-7526, Q-7790, Q-1101).

mod common;

use common::durable::{World, damage, data_lost, history, note};
use common::{at, block_on};
use kvik::{Health, Kind, Position, QueryError, Reader, Reason, SeriesId, SeriesSpec, View};

fn degraded_by(h: &Health, identity: Position) -> bool {
    matches!(h, Health::Degraded { reasons } if reasons.iter().any(|r| matches!(r, Reason::DataLost(l) if l.identity == identity)))
}

#[test]
fn damage_to_a_batch_read_after_a_found_loss_extends_it_in_every_process() {
    let w = World::new("void-after-loss");
    let s = w.open();
    let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    let mut at = Vec::new();
    for (i, t) in ["VOID-ONE", "VOID-TWO", "VOID-THREE"].iter().enumerate() {
        at.push(
            block_on(s.emit(&[note(id, i as i64, t)]))
                .unwrap()
                .first()
                .unwrap(),
        );
    }
    let (two, three) = (at[1], at[2]);
    damage(&w, b"VOID-TWO");
    let r = w.reader();
    let first = vec![(two, Some(two), Some(two), false)];
    assert_eq!(data_lost(&r.losses()), first);
    assert_eq!(data_lost(&s.losses()), first);
    assert_eq!(history(&r, id).len(), 2);
    assert_eq!(history(&s.reader(), id).len(), 2);

    damage(&w, b"VOID-THREE");
    let grown = vec![(two, Some(two), Some(three), false)];
    for reader in [&r, &s.reader()] {
        assert_eq!(history(reader, id).len(), 1);
        let losses = reader.losses();
        assert_eq!(data_lost(&losses), grown);
        assert_eq!(losses[0].commit_time_after, None);
        assert!(degraded_by(&reader.health(), two), "{:?}", reader.health());
    }
    assert_eq!(data_lost(&s.losses()), grown);
    for (i, t) in [(1, "VOID-TWO"), (2, "VOID-THREE")] {
        let ack = block_on(s.emit(&[note(id, i, t)])).unwrap();
        assert_eq!(ack.recorded(), 1, "{t}: {:?}", ack.outcomes);
    }
    let ack = block_on(s.emit(&[note(id, 0, "VOID-ONE")])).unwrap();
    assert_eq!(ack.duplicates_dropped(), 1);
    block_on(s.shutdown()).unwrap();
    drop(s);

    let s = w.open();
    assert_eq!(
        data_lost(&s.losses()),
        vec![(two, Some(two), Some(three), true)]
    );
    block_on(s.shutdown()).unwrap();
}

#[test]
fn the_stores_reader_reads_on_when_both_batches_it_read_are_damaged_in_turn() {
    let w = World::new("void-read-first");
    let s = w.open();
    let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    let mut at = Vec::new();
    for (i, t) in ["VOID-ONE", "VOID-TWO", "VOID-THREE"].iter().enumerate() {
        at.push(
            block_on(s.emit(&[note(id, i as i64, t)]))
                .unwrap()
                .first()
                .unwrap(),
        );
    }
    let (two, three) = (at[1], at[2]);
    // Q-7526: the store's reader takes THREE before TWO is damaged, as a loaded run's background read does.
    assert_eq!(history(&s.reader(), id).len(), 3);
    damage(&w, b"VOID-TWO");
    let r = w.reader();
    let first = vec![(two, Some(two), Some(two), false)];
    assert_eq!(data_lost(&r.losses()), first);
    assert_eq!(data_lost(&s.losses()), first);
    assert_eq!(history(&r, id).len(), 2);
    assert_eq!(history(&s.reader(), id).len(), 2);

    damage(&w, b"VOID-THREE");
    let grown = vec![(two, Some(two), Some(three), false)];
    for reader in [&r, &s.reader()] {
        assert_eq!(history(reader, id).len(), 1);
        let losses = reader.losses();
        assert_eq!(data_lost(&losses), grown);
        assert_eq!(losses[0].commit_time_after, None);
        assert!(degraded_by(&reader.health(), two), "{:?}", reader.health());
    }
    assert_eq!(data_lost(&s.losses()), grown);
    for (i, t) in [(1, "VOID-TWO"), (2, "VOID-THREE")] {
        let ack = block_on(s.emit(&[note(id, i, t)])).unwrap();
        assert_eq!(ack.recorded(), 1, "{t}: {:?}", ack.outcomes);
    }
    let ack = block_on(s.emit(&[note(id, 0, "VOID-ONE")])).unwrap();
    assert_eq!(ack.duplicates_dropped(), 1);
    block_on(s.shutdown()).unwrap();
    drop(s);

    let s = w.open();
    assert_eq!(
        data_lost(&s.losses()),
        vec![(two, Some(two), Some(three), true)]
    );
    block_on(s.shutdown()).unwrap();
}

fn served(r: &Reader, id: SeriesId) -> Result<usize, QueryError> {
    let facts = r.facts(id, at(-1_000_000)..at(1_000_000), View::History)?;
    Ok(facts.collect::<Result<Vec<_>, _>>()?.len())
}

/// Damages TWO then THREE of five notes, THREE not the newest, and checks that no process serves history without
/// THREE while its report still ends below it (Q-7790).
fn grown_below_the_newest(name: &str, read_first: bool) {
    let w = World::new(name);
    let s = w.open();
    let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    let texts = [
        "GROW-ONE",
        "GROW-TWO",
        "GROW-THREE",
        "GROW-FOUR",
        "GROW-FIVE",
    ];
    let mut at = Vec::new();
    for (i, t) in texts.iter().enumerate() {
        at.push(
            block_on(s.emit(&[note(id, i as i64, t)]))
                .unwrap()
                .first()
                .unwrap(),
        );
    }
    let (two, three) = (at[1], at[2]);
    let r = w.reader();
    if read_first {
        assert_eq!(history(&s.reader(), id).len(), 5);
        assert_eq!(history(&r, id).len(), 5);
    }
    damage(&w, b"GROW-TWO");
    assert_eq!(history(&s.reader(), id).len(), 4);
    assert_eq!(history(&r, id).len(), 4);
    damage(&w, b"GROW-THREE");
    for round in 0..2 {
        for (who, reader) in [("store", &s.reader()), ("reader", &r)] {
            match served(reader, id) {
                Err(QueryError::NotAvailable { .. }) => {}
                Ok(n) => {
                    let losses = data_lost(&reader.losses());
                    assert!(
                        losses
                            .iter()
                            .any(|l| l.1 <= Some(three) && Some(three) <= l.2),
                        "{who} #{round}: served {n} facts without THREE while its losses are {losses:?}"
                    );
                }
                Err(e) => panic!("{who} #{round}: {e:?}"),
            }
        }
    }
    let fresh = w.reader();
    assert_eq!(history(&fresh, id).len(), 3);
    assert_eq!(
        data_lost(&fresh.losses()),
        vec![(two, Some(two), Some(three), false)]
    );
    block_on(s.shutdown()).unwrap();
}

#[test]
fn damage_above_a_found_loss_below_the_newest_is_never_served_short_after_a_read() {
    grown_below_the_newest("grow-read", true);
}

#[test]
fn damage_above_a_found_loss_below_the_newest_is_never_served_short_with_no_read_before() {
    grown_below_the_newest("grow-noread", false);
}
