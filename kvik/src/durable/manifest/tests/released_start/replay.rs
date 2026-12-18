//! A replay of a key whose segment was released, decided at the next start (spec §2.4, §3 Seeded start; Q-11597).

use super::executor::{appender, drive, later, releaser};
use super::executor_loss::one_compacted;
use super::*;

/// Opens, replays the lowest segment's first fact, shuts down; returns whether the start was seeded and whether the
/// replay was recorded.
fn replay_first_fact(r: &Rig) -> (bool, usize) {
    let w = Writer::open(&r.config).unwrap();
    let id = define(&w);
    let seeded = w.stats().ingest.start_seeded;
    let r0 = Reading::new(id, Timestamp(0), Value::Text("SEG-0".into()));
    let ack = match w.emit(&[r0], Intent::Normal, true).unwrap() {
        Emitted::Ready(a) => a,
        Emitted::Queued(mut q) => {
            let mut cx = Context::from_waker(Waker::noop());
            loop {
                if let Poll::Ready(x) = q.poll(&mut cx) {
                    break q.finish(x).unwrap();
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    };
    w.shutdown().unwrap();
    (seeded, ack.recorded())
}

/// The lowest segment compacted, then released by the executor.
fn released(name: &str) -> Rig {
    let (r, _) = one_compacted(name);
    let mut a = appender(&r);
    drive(&mut releaser(), &mut a, &r, &later(&r));
    r
}

#[test]
fn an_unseeded_start_after_a_release_drops_a_replay_of_a_key_only_the_compacted_copy_holds() {
    let r = released("replay-unseeded");
    kvik_log::directory::void_series(&*r.config.env.fs, &r.dir).unwrap();
    assert_eq!(replay_first_fact(&r), (false, 0));
}

#[test]
fn a_seeded_start_after_a_release_drops_a_replay_of_a_key_only_the_compacted_copy_holds() {
    let r = released("replay-seeded");
    assert_eq!(replay_first_fact(&r), (true, 0));
}
