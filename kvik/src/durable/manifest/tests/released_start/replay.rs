//! A replay of a key whose segment was released, decided at the next start (spec §2.4, §3 Seeded start; Q-11597).

use super::executor::{appender, drive, later, releaser};
use super::executor_loss::{compact, one_compacted};
use super::*;

/// Opens, replays the fact `text` at `t`, shuts down; returns whether the start was seeded and how many facts the
/// replay recorded.
fn replay(r: &Rig, t: i64, text: &str) -> (bool, usize) {
    let w = Writer::open(&r.config).unwrap();
    let id = define(&w);
    let seeded = w.stats().ingest.start_seeded;
    let r0 = Reading::new(id, Timestamp(t), Value::Text(text.into()));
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

/// The lowest segment compacted (with the second when `both`), then released by the executor.
fn released(name: &str, both: bool) -> Rig {
    let (r, descs) = one_compacted(name);
    let mut a = appender(&r);
    if both {
        compact(&r, &mut a, &descs[1], 1);
    }
    drive(&mut releaser(), &mut a, &r, &later(&r));
    r
}

#[test]
fn an_unseeded_start_after_a_release_drops_a_replay_of_a_key_only_the_compacted_copy_holds() {
    let r = released("replay-unseeded", false);
    kvik_log::directory::void_series(&*r.config.env.fs, &r.dir).unwrap();
    assert_eq!(replay(&r, 0, "SEG-0"), (false, 0));
}

#[test]
fn a_seeded_start_after_a_release_drops_a_replay_of_a_key_only_the_compacted_copy_holds() {
    let r = released("replay-seeded", false);
    assert_eq!(replay(&r, 0, "SEG-0"), (true, 0));
}

#[test]
fn an_unseeded_start_claims_through_the_greatest_t_over_every_compacted_file_of_a_series() {
    let r = released("replay-unseeded-two", true);
    kvik_log::directory::void_series(&*r.config.env.fs, &r.dir).unwrap();
    assert_eq!(replay(&r, 10, "SEG-1"), (false, 0));
}
