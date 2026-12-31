//! What `live` costs and answers on a state a loss broke, over compacted files (Q-1006, Q-13608).

use super::*;
use crate::durable::index::log_pos;
use crate::durable::loss::Find;
use crate::health::LossReport;

/// Lookups and searches made by `f`.
fn made(reader: &Reader, f: impl FnOnce()) -> [u64; 2] {
    let d = durable(reader);
    let was = [d.lookups(), d.searches()];
    f();
    [d.lookups() - was[0], d.searches() - was[1]]
}

fn broken_by(r: &Rig, reader: &Reader, text: &str) {
    damage_log(r, text);
    durable(reader).find_losses().unwrap();
    reader.refresh().unwrap();
    assert!(durable(reader).footprint().1, "a fact index");
}

#[test]
fn a_broken_reader_looks_a_quiet_series_up_once_until_it_has_a_new_fact() {
    for released in [false, true] {
        let (r, w, main, ids) = quiet_store(&format!("live-broken-cost-{released}"), 3);
        let mut want = before(&r, &ids);
        let gone = compact_and_release(&r, &w, 2, released);
        emit(&w, main, 1_000, "ABOVE");
        if released {
            unlink(&r, &gone);
        }
        let reader = open_reader(&r);
        same("whole", &answers(&reader, &ids), &want);
        broken_by(&r, &reader, "SEG-2");
        let pass = |want: &Answers| made(&reader, || same("broken", &answers(&reader, &ids), want));
        let costs = [pass(&want), pass(&want), pass(&want)];
        assert_eq!(costs, [[1, 0], [0; 2], [0; 2]], "released {released}");

        // A fact at the time of the one found, so that the bound still holds.
        let next = Reading::new(ids[1], Timestamp(1), Value::Text("AGAIN".into()));
        wait(w.emit(&[next], Intent::Revise, true).unwrap());
        reader.refresh().unwrap();
        want[1] = reader.live(ids[1]);
        assert_eq!(value(&want[1]), note(1, "AGAIN"), "released {released}");
        pass(&want);
        assert_eq!(pass(&want), [0; 2], "released {released}");
        w.shutdown().unwrap();
    }
}

/// The loss changes neither the facts folded nor the bounds.
#[test]
fn a_broken_reader_drops_what_it_found_when_a_later_loss_takes_it() {
    let (r, w, main, ids) = quiet_store("live-broken-later", 1);
    let again = Reading::new(ids[0], Timestamp(0), Value::Text("AGAIN".into()));
    ticking(&r, || {
        wait(w.emit(&[again], Intent::Revise, true).unwrap());
    });
    seal_one(&r, &w, main, 3);
    compact_and_release(&r, &w, 2, false);
    let reader = w.reader().unwrap();
    reader.refresh().unwrap();
    damage_log(&r, "SEG-2");
    reader.find_losses().unwrap();
    reader.refresh().unwrap();
    for _ in 0..2 {
        assert_eq!(value(&live(&reader, ids[0])), note(0, "AGAIN"));
    }
    let taken = history(&r, ids[0]).last().unwrap().position;
    damage_log(&r, "AGAIN");
    // As another reader of the process finds it.
    let report = LossReport {
        first: Some(taken),
        last: Some(taken),
        ..w.losses().remove(0)
    };
    w.latch.note(&[Find {
        report,
        file_id: sealed_names(&r).last().unwrap().file_id,
        span: (0, u64::MAX - 1),
        closed: (log_pos(taken), log_pos(taken)),
        open: false,
    }]);
    reader.refresh().unwrap();
    assert_eq!(value(&live(&reader, ids[0])), note(0, "QUIET-0"));
    w.shutdown().unwrap();
}
