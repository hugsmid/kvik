//! When the refusal of a loss ends in a store with a backup, by what became of its attach (Q-13022, Q-13024).

use super::*;
use crate::{CompactedFile, LostRefusal};

const SEC: Duration = Duration::from_secs(1);
const MIN: Duration = Duration::from_secs(60);
const WAIT: Duration = Duration::from_secs(1_800);

/// A backed-up store opened again without its bucket, its compacted file damaged and marked.
fn detached() -> Backed {
    let mut b = backed(|_| {});
    shut(b.s);
    b.s = open_with(&b.r, |c| c.repair(RepairConfig::default().copy_wait(WAIT)));
    b.damage();
    b
}

impl Backed {
    /// Whether the call would be refused as `Backup`.
    fn refused(&self) -> bool {
        let file = CompactedFile {
            generation: self.d.generation,
            file_id: self.d.file_id,
        };
        w(&self.s).lost_check(file, true) == Err(LostRefusal::Backup)
    }
}

#[test]
fn a_detached_store_with_a_backup_refuses_until_an_attach_is_tried() {
    let b = detached();
    b.r.clock.advance(1_000 * WAIT);
    assert!(b.refused());
    let text = b.status().unwrap();
    assert!(text.contains("attach the backup first"), "{text}");
    // Refused by its first checks it is no try.
    let s = &b.s;
    *lock(&w(s).own_fault) = Some(crate::durable::open::registry_fault(
        Path::new(SRC),
        &std::io::Error::other("a failed sync"),
    ));
    let e = attach(s, b.sink.clone());
    assert!(matches!(e, Err(BackupError::ReadOnly(_))), "{e:?}");
    *lock(&w(s).own_fault) = None;
    assert!(b.status().unwrap().contains("attach the backup first"));
    attach(s, b.sink.clone()).unwrap();
    b.repaired();
    shut(b.s);
}

/// The wait runs from the first try, and the attach that passes later still brings the file back.
fn starts_the_wait(fail: impl Fn(&Backed), mend: impl Fn(&Backed)) {
    let b = detached();
    b.r.clock.advance(1_000 * WAIT);
    fail(&b);
    b.r.clock.advance(WAIT - SEC);
    assert!(b.refused());
    let want = "no attach of the backup has passed in this run; \
                recording the file lost is refused for 1s more";
    assert_eq!(b.status().unwrap(), want);
    fail(&b);
    b.r.clock.advance(SEC);
    assert!(!b.refused(), "a second try does not start it again");
    mend(&b);
    attach(&b.s, b.sink.clone()).unwrap();
    b.repaired();
    shut(b.s);
}

#[test]
fn a_failed_attach_starts_the_wait() {
    let other = Keys::new([9; 16]).store();
    starts_the_wait(
        |b| {
            b.sink.mem.set(&other, b"x");
            let e = attach(&b.s, b.sink.clone());
            assert!(matches!(e, Err(BackupError::Refused(_))), "{e:?}");
        },
        |b| {
            b.sink.mem.remove(&other);
        },
    );
}

#[test]
fn an_attach_that_does_not_reach_the_bucket_starts_the_wait() {
    starts_the_wait(
        |b| {
            b.sink.refuse(Op::Put, "");
            let e = attach(&b.s, b.sink.clone());
            assert!(matches!(e, Err(BackupError::Sink(_))), "{e:?}");
        },
        |b| lock(&b.sink.refused).clear(),
    );
}

#[test]
fn a_dropped_attach_starts_the_wait() {
    starts_the_wait(
        |b| {
            for op in [Op::Stat, Op::Put, Op::List, Op::Get] {
                b.sink.hold(op, "");
            }
            {
                let mut f = std::pin::pin!(b.s.attach_backup(b.sink.clone(), KEY));
                let mut cx = Context::from_waker(Waker::noop());
                assert!(f.as_mut().poll(&mut cx).is_pending());
            }
            b.sink.free();
        },
        |_| {},
    );
}

/// The ask's answers count as the repair's do: the file has no copy record, and its object is absent.
#[test]
fn an_answer_to_the_ask_restarts_the_wait() {
    let r = Rig::new();
    let s = open_with(&r, compaction_on);
    let sink = Arc::new(Watch::default());
    ingest(&r, &s, 6, 2);
    until_published(&r, &s, 0);
    shut(s);
    let s = open(&r);
    sink.refuse(Op::Put, "/data/");
    let c = catalogue(&s);
    let compacted = |e: &&kvik_files::catalogue::FileEntry| e.description.kind == kind::COMPACTED;
    let d = c.live().find(compacted).unwrap().description.clone();
    damage(&r, &compacted_path(&d));
    append(&s, finding(&d, Found::DamagedOnHot));
    attach(&s, sink.clone()).unwrap();
    let shared = w(&s).copy_shared().clone();
    let heard = || shared.heard_for_test(d.file_ref());
    until("the ask was never answered", || heard().is_some());
    r.clock.advance(MIN);
    until("no later answer", || heard() == Some(w(&s).mono()));
    shut(s);
}

#[test]
fn a_copy_wait_below_its_bounds_is_refused_at_open() {
    let repair = RepairConfig::default;
    let over = |n| repair().lost_over(n * MIN);
    for (config, ok) in [
        (over(9).copy_wait(10 * MIN), true),
        (over(1).copy_wait(10 * MIN - SEC), false),
        (repair().copy_wait(10 * MIN), false),
        (over(59), true),
        (over(60), false),
        (over(60).copy_wait(61 * MIN), true),
    ] {
        let r = Rig::new();
        match block_on(Store::open(r.config(SRC).repair(config))) {
            Ok(s) => {
                assert!(ok, "{config:?}");
                shut(s);
            }
            Err(crate::OpenError::Config { key, .. }) => {
                assert!(!ok && key == "repair.copy_wait", "{config:?}: {key}");
            }
            Err(e) => panic!("{e}"),
        }
    }
}
