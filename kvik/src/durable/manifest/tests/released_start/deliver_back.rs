//! The deliverer's search back and position reads over a released prefix (chunk track design §6.2 C3d, C3e1).

use super::*;
use crate::durable::deliver::Deliverer;
use crate::durable::history::WINDOW_SPAN;

const TOP: i64 = WINDOW_SPAN + 100;

/// A store as [`released_store`] whose top fact is far enough above the rest that the deliverer's window floor lies
/// above every fact below it; closed, the released segments still on disk.
fn spread(name: &str) -> (Rig, [u8; 16], SeriesId, Vec<FileDescription>) {
    let (r, w, id) = sealed_store(name, 3);
    let gone = compact_and_release(&r, &w, 2, true);
    let store_id = w.store_id;
    emit(&w, id, TOP, "TOP");
    w.shutdown().unwrap();
    drop(w);
    (r, store_id, id, gone)
}

fn opened(r: &Rig, store_id: [u8; 16]) -> Deliverer {
    let clocks = crate::durable::clock::Clocks::new(r.config.env.clock.clone());
    Deliverer::open(
        &r.dir,
        &r.config.env,
        &clocks,
        store_id,
        4_096,
        64,
        usize::MAX,
        Arc::default(),
        None,
        0,
        None,
        Default::default(),
    )
    .unwrap()
}

fn ts(fs: &[crate::durable::index::Stored]) -> Vec<(i64, String)> {
    fs.iter()
        .map(|f| (f.row.t, format!("{:?}", f.row.value)))
        .collect()
}

#[test]
fn after_the_release_the_deliverers_search_back_past_its_window_finds_the_facts_of_released_segments()
 {
    let (r, store_id, id, gone) = spread("back-released");
    let (before, incomplete) = opened(&r, store_id).back_all(id.0, i64::MAX);
    assert!(!incomplete);
    assert_eq!(before.len(), 7, "{:?}", ts(&before));
    unlink(&r, &gone);
    let (after, incomplete) = opened(&r, store_id).back_all(id.0, i64::MAX);
    assert!(!incomplete);
    assert_eq!(ts(&after), ts(&before));
}

#[test]
fn after_the_release_a_search_back_below_the_kept_log_finds_only_released_facts() {
    let (r, store_id, id, gone) = spread("back-below");
    unlink(&r, &gone);
    let (found, incomplete) = opened(&r, store_id).back_all(id.0, 11);
    assert!(!incomplete);
    assert_eq!(
        found.iter().map(|f| f.row.t).collect::<Vec<_>>(),
        [11, 10, 1, 0]
    );
}

#[test]
fn a_manifest_damaged_after_the_open_fails_a_position_read_from_a_released_position() {
    let (r, store_id, _, gone) = spread("between-manifest");
    unlink(&r, &gone);
    let d = opened(&r, store_id);
    let low = kvik_log::writer::Position {
        generation: gone[0].generation,
        sequence: 1,
    };
    assert_eq!(
        d.facts_from(low, &r.dir, &r.config.env)
            .map_err(|e| e.contains("Below")),
        Err(true),
        "an intact manifest says the position was released"
    );
    r.fs.poke(&r.dir.join(MANIFEST), 0, b"XXXXXXXX");
    assert_eq!(
        d.facts_from(low, &r.dir, &r.config.env).map(|f| f.len()),
        Err("Failed(None)".to_string())
    );
}

#[test]
fn a_manifest_read_failing_after_the_log_reader_opens_fails_a_position_read_never_reads_the_log_alone()
 {
    let (r, store_id, _, gone) = spread("between-read");
    unlink(&r, &gone);
    let d = opened(&r, store_id);
    let low = kvik_log::writer::Position {
        generation: gone[0].generation,
        sequence: 1,
    };
    r.fs.fail_nth(FaultOp::Read, MANIFEST, 1, std::io::ErrorKind::Other);
    assert_eq!(
        d.facts_from(low, &r.dir, &r.config.env).map(|f| f.len()),
        Err("Failed(None)".to_string())
    );
    r.fs.restart();
    assert_eq!(
        d.facts_from(low, &r.dir, &r.config.env)
            .map_err(|e| e.contains("Below")),
        Err(true)
    );
}

/// X-7: also where the search for the segment to start in is what fails.
#[test]
fn a_position_read_from_a_released_position_returns_no_fact_whichever_read_fails() {
    let (r, store_id, _, gone) = spread("between-search");
    unlink(&r, &gone);
    let d = opened(&r, store_id);
    let low = kvik_log::writer::Position {
        generation: gone[0].generation,
        sequence: 1,
    };
    let mut below = 0;
    for op in [FaultOp::Read, FaultOp::ReadDir] {
        for skip in 0..32 {
            r.fs.restart();
            r.fs.fail_nth(op, "", skip, std::io::ErrorKind::Other);
            let got = d
                .facts_from(low, &r.dir, &r.config.env)
                .map(|f| ts(&f))
                .expect_err("no fact above a released position");
            below += usize::from(got == "Below");
        }
    }
    assert!(below > 0);
    r.fs.restart();
}
