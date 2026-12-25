//! What `record_file_lost` answers for a live file, against the rules of `docs/api.md` written out a second time
//! (Q-11303, Q-13022 to Q-13024).

use std::cell::RefCell;

use proptest::prelude::*;

use super::lost_back::on;
use super::*;
use crate::lost::RecordLost;

const SEC: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug)]
enum Op {
    Wait(u64),
    /// An attach that fails, and one that passes.
    Try,
    Attach,
    Bucket(Answer),
    Room(bool),
    Mark,
    /// A turn of the thread, the manifest held or not.
    Turn {
        held: bool,
    },
    End,
    Call {
        unreadable: bool,
        accept: bool,
    },
}

fn op() -> impl Strategy<Value = Op> {
    use Answer::*;
    let answers = vec![Copy, Torn, Unreachable, Mute, Retry, Lost];
    prop_oneof![
        4 => prop::sample::select(vec![1, 600, 1_800, 3_599, 3_600]).prop_map(Op::Wait),
        1 => Just(Op::Try),
        2 => Just(Op::Attach),
        3 => prop::sample::select(answers).prop_map(Op::Bucket),
        1 => any::<bool>().prop_map(Op::Room),
        2 => Just(Op::Mark),
        5 => prop::bool::weighted(0.15).prop_map(|held| Op::Turn { held }),
        1 => Just(Op::End),
        4 => (any::<bool>(), any::<bool>())
            .prop_map(|(unreadable, accept)| Op::Call { unreadable, accept }),
    ]
}

/// The tables' own state.
#[derive(Debug, Default)]
struct Model {
    copied: bool,
    now: Duration,
    tried: Option<Duration>,
    passed: Option<Duration>,
    marked: Option<Duration>,
    heard: Option<Duration>,
    held: Option<Duration>,
    ended: bool,
    torn: u32,
    no_copy: bool,
    whole: bool,
}

impl Model {
    /// Whether the loss is refused as `Backup`, `f` damaged from now if nothing marked it.
    fn refused(&self) -> bool {
        match (self.copied, self.tried, self.passed) {
            (false, _, None) => false,
            (true, None, None) => true,
            (_, _, Some(_)) if self.no_copy => false,
            (_, tried, passed) => {
                let mut from = passed.or(tried).unwrap();
                from = from.max(self.marked.unwrap_or(self.now));
                from = from.max(self.heard.unwrap_or_default());
                from = from.max(self.held.unwrap_or_default());
                self.now - from < COPY_WAIT
            }
        }
    }
}

fn refusal(r: &Result<crate::RecordedLoss, RecordLostError>) -> Option<&LostRefusal> {
    match r {
        Ok(_) => None,
        Err(RecordLostError::Refused(r)) => Some(r),
        Err(e) => panic!("{e}"),
    }
}

/// Runs `ops` over a copy of `r`, whose compacted file `f` is damaged unless `whole`.
fn run(
    r: &Rig,
    f: &FileDescription,
    plain: &[u8],
    (copied, whole): (bool, bool),
    ops: &[Op],
) -> Result<(), TestCaseError> {
    let r = on(r, r.fs.snapshot());
    if whole {
        r.fs.poke(&n_path(&r, f), 0, plain);
    }
    let source = Fake::new(plain.to_vec());
    let w = Writer::open(&r.config).unwrap();
    let key = (f.generation, f.file_id);
    let name = n_path(&r, f);
    let name = name.file_name().unwrap().to_str();
    let mut bucket = Answer::Copy;
    let mut room = true;
    let mut m = Model {
        copied,
        whole,
        now: w.mono(),
        ..Model::default()
    };
    for op in ops {
        match *op {
            Op::Wait(s) => {
                r.clock.advance(s as u32 * SEC);
                m.now += s as u32 * SEC;
            }
            Op::Try if m.passed.is_none() => {
                w.copy_shared().attach_tried(m.now);
                m.tried = m.tried.or(Some(m.now));
            }
            Op::Attach if m.passed.is_none() => {
                w.set_copy_source(source.clone(), COPY_WAIT);
                m.passed = Some(m.now);
            }
            Op::Bucket(a) => {
                source.set(a);
                bucket = a;
            }
            Op::Room(on) => room = on,
            Op::Mark => {
                w.latch.mark_damaged(key, "a read failed".into());
                m.marked = m.marked.or(Some(m.now));
            }
            Op::Turn { held } if m.passed.is_some() && !m.ended => {
                let free = if room {
                    u64::MAX / 2
                } else {
                    r.config.limits.disk_critical
                };
                r.fs.set_free_space(free);
                let asked = source.lookups.load(AtomicOrdering::SeqCst);
                let s = slot(&w);
                let driver = held.then(|| s.wait().unwrap());
                if held {
                    lock(&w.manifest.as_ref().unwrap().rebuilds).holds = true;
                }
                let did = step(&w);
                drop(driver);
                r.fs.set_free_space(u64::MAX / 2);
                let asked = source.lookups.load(AtomicOrdering::SeqCst) > asked;
                if held {
                    m.held = Some(m.now);
                    prop_assert!(!asked);
                }
                if asked {
                    match bucket {
                        Answer::Unreachable => {}
                        Answer::Mute if room => {}
                        _ => m.heard = Some(m.now),
                    }
                    m.torn += u32::from(bucket == Answer::Torn && room);
                    m.no_copy |= bucket == Answer::Lost || (room && m.torn >= 3);
                }
                if matches!(did, CopyStep::Swapped { .. }) {
                    (m.marked, m.heard, m.whole) = (None, None, true);
                }
            }
            Op::End if m.passed.is_some() => {
                w.repairer().end();
                m.ended = true;
            }
            Op::Call { unreadable, accept } => {
                let check = w.lost_check(call(f).file, false);
                let refused = check == Err(LostRefusal::Backup);
                prop_assert_eq!(refused, m.refused(), "{:?} {:?}", check, m);
                r.fs.fail_reads(name.filter(|_| unreadable));
                let got = w.record_file_lost(RecordLost {
                    accept_unreadable: accept,
                    ..call(f)
                });
                r.fs.fail_reads(None);
                let why = refusal(&got);
                let told = format!("{op:?} {why:?} {m:?}");
                if m.marked.is_some() && m.refused() {
                    prop_assert_eq!(why, Some(&LostRefusal::Backup), "{}", told);
                } else if unreadable && !accept {
                    prop_assert!(
                        matches!(why, Some(LostRefusal::Unreadable { .. })),
                        "{told}"
                    );
                } else if !unreadable && m.whole {
                    prop_assert!(
                        matches!(why, Some(LostRefusal::ReadsClean { .. })),
                        "{told}"
                    );
                    m.marked = None;
                } else if m.refused() {
                    prop_assert_eq!(why, Some(&LostRefusal::Backup), "{}", told);
                    prop_assert!(w.latch.damage(key).is_some());
                    m.marked = m.marked.or(Some(m.now));
                } else {
                    prop_assert!(why.is_none(), "{told}");
                    prop_assert_eq!(w.losses().len(), 1);
                    break;
                }
                prop_assert!(w.losses().is_empty(), "{told}");
            }
            _ => {}
        }
        if m.marked.is_some() && (m.copied || m.passed.is_some()) && !m.no_copy {
            let text = damage_text(&w, f).unwrap();
            prop_assert_eq!(text.contains("is refused"), m.refused(), "{} {:?}", text, m);
        }
    }
    w.shutdown().unwrap();
    Ok(())
}

/// Q-13022: the copy was fetched for a finding a clean read has lifted since, so dropping it is no answer.
#[test]
fn a_fetched_copy_dropped_as_stale_does_not_restart_the_wait() {
    let r = copy_store_with("table-stale", false);
    let call = |unreadable, accept| Op::Call { unreadable, accept };
    let turn = Op::Turn { held: false };
    let ops = [
        Op::Mark,
        Op::Attach,
        turn,
        Op::Wait(3_600),
        call(false, false),
        call(true, true),
        Op::Wait(3_600),
        turn,
    ];
    run(&r.0, &r.1, &r.2, (true, true), &ops).unwrap();
}

#[test]
fn a_loss_is_refused_exactly_as_the_tables_say() {
    let bare = {
        let r = released_store("table-bare");
        let w = Writer::open(&r.config).unwrap();
        let f = live_compacted(&w).remove(0);
        w.shutdown().unwrap();
        let plain = r.fs.read(&n_path(&r, &f)).unwrap();
        damage(&r, &f);
        (r, f, plain)
    };
    let stores = RefCell::new([bare, copy_store_with("table", false)]);
    proptest!(|(
        copied in prop::bool::weighted(0.85),
        whole in prop::bool::weighted(0.2),
        ops in prop::collection::vec(op(), 1..24),
    )| {
        let stores = stores.borrow();
        let (r, f, plain) = &stores[usize::from(copied)];
        run(r, f, plain, (copied, whole), &ops)?;
    });
}
