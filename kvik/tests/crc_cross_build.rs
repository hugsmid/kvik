//! Files written with checksums by the tables read clean through the processor's instruction, and the reverse
//! (design invariant C-1, Q-3452). One test: the switch is process-wide.

mod common;

use common::block_on;
use common::durable::{World, damage, data_lost, gauge, history, note, num};
use kvik::{Fact, Kind, Reading, SeriesId, SeriesSpec, Store};
use kvik_log::crc::{long_checksums_by_tables as by_tables_count, set_tables_only};

fn readings(g: SeriesId, call: i64) -> Vec<Reading> {
    (0..200)
        .map(|i| num(g, call * 200 + i, (call * 7 + i) as f64 / 4.0))
        .collect()
}

fn write(w: &World) -> (SeriesId, SeriesId, Vec<Fact>) {
    let s: Store = w.open();
    let g = block_on(s.define_series(gauge("site/meter/power"))).unwrap();
    let t = block_on(s.define_series(SeriesSpec::new("site/door/note", Kind::Text, ""))).unwrap();
    for call in 0..20 {
        let mut batch = readings(g, call);
        if call == 10 {
            // In a long batch, so the damage is found by the long-slice path.
            batch.push(note(t, 5, "the-damaged-one"));
        }
        block_on(s.emit(&batch)).unwrap();
    }
    block_on(s.shutdown()).unwrap();
    let r = w.reader();
    let notes = history(&r, t).len();
    assert_eq!(notes, 1);
    (g, t, history(&r, g))
}

#[test]
fn a_store_written_by_either_checksum_path_has_the_same_bytes_and_reads_clean_through_the_other() {
    #[cfg(target_arch = "x86_64")]
    assert!(
        std::arch::is_x86_feature_detected!("sse4.2"),
        "this test needs the processor's CRC instruction"
    );
    let instruction = cfg!(any(target_arch = "x86_64", target_arch = "aarch64"));
    set_tables_only(true);
    let before = by_tables_count();
    let by_tables = World::new("by-tables");
    let (g, t, want) = write(&by_tables);
    assert_eq!(want.len(), 4_000);
    assert!(
        by_tables_count() > before,
        "the tables run took the tables path"
    );
    set_tables_only(false);
    let before = by_tables_count();
    let by_instruction = World::new("by-instruction");
    assert_eq!(write(&by_instruction), (g, t, want.clone()));
    if instruction {
        assert_eq!(
            by_tables_count(),
            before,
            "the instruction run took the tables path"
        );
    }
    let bytes = |w: &World| {
        let mut v: Vec<_> = w
            .segments()
            .into_iter()
            .map(|(p, b)| (p.strip_prefix(&w.dir).unwrap().to_owned(), b))
            .collect();
        v.sort();
        v
    };
    assert_eq!(bytes(&by_tables), bytes(&by_instruction));

    for (w, read_by_tables) in [(&by_tables, false), (&by_instruction, true)] {
        set_tables_only(read_by_tables);
        let before = by_tables_count();
        let r = w.reader();
        assert_eq!(history(&r, g), want, "{}", w.dir);
        assert_eq!(
            by_tables_count() > before,
            read_by_tables || !instruction,
            "{}",
            w.dir
        );
        assert!(data_lost(&r.losses()).is_empty(), "{}", w.dir);
        let s = w.open();
        assert!(data_lost(&s.losses()).is_empty(), "{}", w.dir);
        block_on(s.shutdown()).unwrap();
    }

    for (w, read_by_tables) in [(&by_tables, false), (&by_instruction, true)] {
        set_tables_only(read_by_tables);
        damage(w, b"the-damaged-one");
        let r = w.reader();
        assert!(history(&r, t).is_empty(), "{}", w.dir);
        assert!(!data_lost(&r.losses()).is_empty(), "{}", w.dir);
    }
    set_tables_only(false);
}
