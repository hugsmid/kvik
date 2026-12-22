//! What live compacted files serve of a `data_lost` report across merges (Q-10445, Q-11330).

use super::*;
use crate::durable::loss::unserved;
use crate::durable::read::chunks::Chunks;
use crate::health::{LossKind, LossReport};
use crate::types::Position;

fn lost(p: u64) -> LossReport {
    LossReport {
        identity: Position::new(0, p),
        kind: LossKind::DataLost,
        cause: crate::LossCause::Corruption,
        first: Some(Position::new(0, p)),
        last: Some(Position::new(0, p)),
        file_id: None,
        bytes: 0,
        readable_commit_blocks: 0,
        mark_state: crate::MarkState::Readable,
        boot_id: None,
        commit_time_before: None,
        commit_time_after: None,
        state: None,
        cursors_missing: Vec::new(),
        recorded: true,
        acknowledged: false,
        absorbed: Vec::new(),
    }
}

/// The positions of `1..=top` a report of each alone still names once `unserved` has judged it.
fn unserved_positions(ch: &Chunks, top: u64) -> Vec<u64> {
    (1..=top)
        .filter(|&p| {
            let mut v = vec![lost(p)];
            unserved(&mut v, ch, &|_| true);
            !v.is_empty()
        })
        .collect()
}

fn view(r: &Rig, id: &[u8; 16]) -> Chunks {
    Chunks::of(&r.catalogue(id), u64::MAX).unwrap()
}

/// Q-11330: a definition entry inside a run leaves the hour merge's files short of their ranges; every position
/// served before the merge is served after it.
#[test]
fn positions_served_before_an_hour_merge_over_an_interior_entry_stay_served() {
    let r = listed_store("served-interior-entry");
    let w = r.open(Job::On);
    let sid = w.store_id;
    r.until("caught up", || r.caught_up(&sid));
    let series = define(&w);
    let before = r.listed(&sid);
    r.seal(&w, series, 4);
    r.until("caught up again", || {
        r.listed(&sid) > before && r.caught_up(&sid)
    });
    let other = w
        .define(&SeriesSpec::new("a/b/other", Kind::Text, ""))
        .unwrap();
    for t in 5..=6 {
        let before = r.listed(&sid);
        r.seal(&w, other, t);
        r.until("caught up again", || {
            r.listed(&sid) > before && r.caught_up(&sid)
        });
    }
    w.shutdown().unwrap();
    let runs = view(&r, &sid);
    let top = runs
        .files()
        .iter()
        .map(|f| f.range.1.sequence)
        .max()
        .unwrap();
    assert_eq!(unserved_positions(&runs, top), Vec::<u64>::new(), "runs");
    let w = open_on_clock(&r).unwrap();
    let n = runs.files().len();
    r.until("merged", || {
        tick(&r);
        merged(&r, &sid) && view(&r, &sid).files().len() < n && r.caught_up(&sid)
    });
    w.shutdown().unwrap();
    assert_eq!(
        unserved_positions(&view(&r, &sid), top),
        Vec::<u64>::new(),
        "merged"
    );
}

/// The loss watch's catalogue view is read again only when the manifest it holds changed.
#[test]
fn the_watch_reads_its_catalogue_view_again_only_when_its_manifest_changed() {
    let r = listed_store("served-view-kept");
    let w = r.open(Job::On);
    let sid = w.store_id;
    r.until("caught up", || r.caught_up(&sid));
    let view = |w: &Writer| {
        let _ = w.losses();
        lock(&w.watch)
            .chunks(&*w.env.fs, &w.dir, &w.store_id)
            .unwrap()
    };
    let a = view(&w);
    assert!(Arc::ptr_eq(&a, &view(&w)), "unchanged manifest");
    let series = define(&w);
    let before = r.listed(&sid);
    r.seal(&w, series, 4);
    r.until("listed", || r.listed(&sid) > before);
    assert!(!Arc::ptr_eq(&a, &view(&w)), "changed manifest");
    w.shutdown().unwrap();
}
