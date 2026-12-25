//! Q-12457: a root of another reset stamp at or below the start's reset is kept and republished.

use std::sync::Arc;
use std::time::Duration;

use kvik_log::fs::MemFs;
use kvik_log::mark::ResetStamp;
use kvik_log::writer::Position;

use super::tests::{World, id, pos};
use super::*;

pub(super) const TORN: ResetStamp = ResetStamp {
    sequence: 9,
    nonce: 5,
};
const AGAIN: ResetStamp = ResetStamp {
    sequence: 12,
    nonce: 6,
};

fn start(
    fs: &Arc<MemFs>,
    dir: &Path,
    reset: ResetStamp,
    reset_after: Option<PriorReset>,
) -> Result<(TreeFiles, StartReport), WriteError> {
    start_with(fs, dir, reset, reset_after, &LeftOut::default())
}

pub(super) fn start_with(
    fs: &Arc<MemFs>,
    dir: &Path,
    reset: ResetStamp,
    reset_after: Option<PriorReset>,
    lost: &LeftOut,
) -> Result<(TreeFiles, StartReport), WriteError> {
    TreeFiles::start(
        fs.clone(),
        dir,
        Identity { reset, ..id() },
        Opening {
            mark: pos(8),
            fresh: false,
            wall: 0,
            now: Duration::ZERO,
            reset_after,
            lost,
            released: false,
        },
        |_| false,
    )
}

pub(super) fn after(prior: ResetStamp, after: Position) -> Option<PriorReset> {
    Some(PriorReset { prior, after })
}

/// The root files on disk, by `seq`, decoded.
pub(super) fn roots(fs: &MemFs, dir: &Path) -> Vec<Root> {
    let mut v: Vec<Root> = fs
        .paths()
        .iter()
        .filter(|p| p.parent() == Some(&*dir.join(DIR)))
        .filter_map(|p| parse_root(p.file_name()?.to_str()?))
        .map(|s| Root::decode(&fs.read(&dir.join(DIR).join(root_name(s))).unwrap()).unwrap())
        .collect();
    v.sort_by_key(|r| r.seq);
    v
}

/// A settled tree under the default stamp: roots at K = 2 and K = 4.
pub(super) fn settled() -> World {
    let mut w = World::new();
    w.append(&[(0, 0, Some(1.0)), (1, 0, Some(2.0))]);
    w.sync();
    w.checkpoint().unwrap();
    w.append(&[(0, 60 * tests::S, Some(3.0)), (1, 60 * tests::S, Some(4.0))]);
    w.sync();
    w.checkpoint().unwrap();
    w.stop();
    w
}

#[test]
fn a_root_at_the_reset_is_kept_and_republished_under_the_new_stamp() {
    let w = settled();
    let before = roots(&w.fs, &w.dir).pop().unwrap();
    assert_eq!(before.checkpoint, pos(4));
    let (f, r) = start(&w.fs, &w.dir, TORN, after(ResetStamp::default(), pos(4))).unwrap();
    assert_eq!(r.continued, Some(before.seq));
    let root = f.root();
    assert_eq!(root.reset, TORN);
    assert_eq!(
        (root.checkpoint, &root.parts, &root.covered),
        (before.checkpoint, &before.parts, &before.covered)
    );
    let on_disk = roots(&w.fs, &w.dir);
    assert_eq!(
        on_disk,
        vec![root.clone()],
        "only the republished root is left, and it is the one in memory"
    );
    assert!(root.seq > before.seq);
    for p in &root.parts {
        assert!(
            w.fs.read(&w.dir.join(DIR).join(part_name(1, p.file_id)))
                .is_some()
        );
    }
    let (_, again) = start(&w.fs, &w.dir, TORN, None).unwrap();
    assert_eq!(
        again.continued,
        Some(root.seq),
        "a clean start under the new stamp continues the republished root"
    );
}

#[test]
fn a_root_above_the_reset_is_refused_and_the_one_at_or_below_it_is_continued() {
    let w = settled();
    let rs = roots(&w.fs, &w.dir);
    assert_eq!(
        rs.iter().map(|r| r.checkpoint).collect::<Vec<_>>(),
        vec![pos(2), pos(4)]
    );
    let (f, r) = start(&w.fs, &w.dir, TORN, after(ResetStamp::default(), pos(3))).unwrap();
    assert_eq!((r.continued, r.refused), (Some(rs[0].seq), 1));
    assert_eq!((f.root().checkpoint, f.root().reset), (pos(2), TORN));
    assert_eq!(roots(&w.fs, &w.dir), vec![f.root().clone()]);
    let listed: Vec<u64> = f.root().parts.iter().map(|p| p.file_id).collect();
    for p in &rs[1].parts {
        if !listed.contains(&p.file_id) {
            assert!(
                w.fs.read(&w.dir.join(DIR).join(part_name(1, p.file_id)))
                    .is_none(),
                "a part only the refused root lists is removed"
            );
        }
    }
}

/// A crash during the republish leaves the old root, both or the new one. At the next start, under another reset
/// (AGAIN, prior TORN) or none (TORN), the republished root is continued; the old one, of a stamp before TORN, never
/// is (Q-12526), so the tree starts empty instead (the decision's accepted limit).
#[test]
fn a_crash_at_each_step_of_the_republish_continues_the_new_root_or_starts_empty() {
    let w = settled();
    let k = pos(4);
    let parts = roots(&w.fs, &w.dir).pop().unwrap().parts;
    let mut finished = false;
    for n in 0..64 {
        let fs = Arc::new(w.fs.snapshot());
        fs.crash_after(n);
        let done =
            start(&fs, &w.dir, TORN, after(ResetStamp::default(), k)).is_ok() && !fs.crashed();
        for loss in [false, true] {
            for (stamp, reset) in [(AGAIN, after(TORN, k)), (TORN, None)] {
                let at = format!("crash after {n}, loss {loss}, restart under {stamp:?}");
                let restarted = Arc::new(fs.snapshot());
                restarted.restart();
                if loss {
                    restarted.power_loss();
                }
                let (f, r) =
                    start(&restarted, &w.dir, stamp, reset).unwrap_or_else(|e| panic!("{at}: {e}"));
                if r.continued.is_some() {
                    assert_eq!(
                        (f.root().checkpoint, f.root().reset, &f.root().parts),
                        (k, stamp, &parts),
                        "{at}"
                    );
                    assert_eq!(roots(&restarted, &w.dir), vec![f.root().clone()], "{at}");
                } else {
                    assert!(!done, "{at}: a finished republish is continued");
                    assert!(f.root().parts.is_empty(), "{at}");
                }
                assert!(
                    roots(&restarted, &w.dir)
                        .iter()
                        .all(|r| r.reset != ResetStamp::default()),
                    "{at}: the old root is not left behind"
                );
            }
        }
        if done {
            finished = true;
            break;
        }
    }
    assert!(finished, "the republish finishes within the steps tried");
}

/// Q-12526: a reset between the root's stamp and this start's may have discarded positions at or below K.
#[test]
fn a_root_of_a_stamp_before_an_intervening_reset_is_refused() {
    let w = settled();
    let (f, r) = start(&w.fs, &w.dir, AGAIN, after(TORN, pos(6))).unwrap();
    assert_eq!(r.continued, None);
    assert!(f.root().parts.is_empty());
    assert!(
        roots(&w.fs, &w.dir)
            .iter()
            .all(|r| r.reset != ResetStamp::default())
    );
}
