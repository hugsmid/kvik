//! I-1 and I-2 over generated file lists, sizes, stops and retirements (deep shard `kvik-scrub`).

use proptest::prelude::*;

use super::*;

fn files() -> impl Strategy<Value = Vec<(bool, usize)>> {
    prop::collection::vec((any::<bool>(), 1usize..3 * PIECE), 1..7)
}

/// Points in the period, in nanoseconds from the pass start, each with whether the store restarts before it.
fn points() -> impl Strategy<Value = Vec<(u64, bool)>> {
    let day = DAY.as_nanos() as u64;
    prop::collection::vec((0..day, any::<bool>()), 1..12).prop_map(|mut v| {
        v.sort_unstable();
        v
    })
}

fn keys(r: &Rig, f: &[(bool, usize)]) -> Vec<(Key, u64)> {
    let mut out: Vec<(Key, u64)> = f
        .iter()
        .enumerate()
        .map(|(i, &(c, len))| {
            let k = if c {
                compacted(i as u64 + 1)
            } else {
                seg(i as u64 + 1)
            };
            r.add(k, len);
            (k, len as u64)
        })
        .collect();
    out.sort_unstable();
    out
}

/// Each listed file's due time, in key order.
fn dues(k: &[(Key, u64)]) -> Vec<i64> {
    let total = k.iter().map(|(_, l)| l).sum();
    let mut before = 0;
    k.iter()
        .map(|(_, l)| {
            let d = due(T0, DAY, before, total);
            before += l;
            d
        })
        .collect()
}

proptest! {
    #[test]
    fn a_pass_reads_each_live_file_once_and_none_before_it_is_due(
        f in files(),
        at in points(),
        retire in proptest::option::of((0usize..7, 0usize..12)),
    ) {
        let mut r = Rig::new("i1");
        let k = keys(&r, &f);
        let dues = dues(&k);
        let mut s = r.scrub();
        r.run(&mut s, 1_000);
        let mut retired = None;
        for (i, (t, _)) in at.iter().enumerate() {
            r.clock.advance(Duration::from_nanos((T0 + *t as i64 - r.clock.wall().0) as u64));
            if let Some((which, when)) = retire && when == i && which < k.len() {
                r.cat.0.lock().unwrap().live.remove(&k[which].0);
                retired = Some(k[which].0);
            }
            r.run(&mut s, 1_000);
        }
        r.clock.advance(Duration::from_nanos((T0 + DAY.as_nanos() as i64 - 1 - r.clock.wall().0) as u64));
        r.run(&mut s, 1_000);
        for (i, (key, _)) in k.iter().enumerate() {
            let n = r.read_count(*key);
            if Some(*key) == retired {
                prop_assert!(n <= 1);
            } else {
                prop_assert_eq!(n, 1, "file {:?} read {} times", key, n);
            }
            for (_, at) in r.reads.iter().filter(|(x, _)| x == key) {
                prop_assert!(*at >= dues[i], "file {:?} read at {} before its due time {}", key, at, dues[i]);
            }
        }
    }

    #[test]
    fn overdue_files_are_read_in_order_after_a_stop(f in files(), at in points()) {
        let mut r = Rig::new("i2");
        let k = keys(&r, &f);
        let dues = dues(&k);
        let mut s = r.scrub();
        r.run(&mut s, 1_000);
        for (t, restart) in &at {
            r.clock.advance(Duration::from_nanos((T0 + *t as i64 - r.clock.wall().0) as u64));
            if *restart {
                drop(s);
                s = r.scrub();
            }
            r.run(&mut s, 1_000);
        }
        r.clock.advance(Duration::from_nanos((T0 + DAY.as_nanos() as i64 - 1 - r.clock.wall().0) as u64));
        r.run(&mut s, 1_000);
        let order: Vec<Key> = r.reads.iter().map(|(k, _)| *k).collect();
        let want: Vec<Key> = k.iter().map(|(k, _)| *k).collect();
        prop_assert_eq!(order, want, "each file once, in key order");
        for (i, (_, at)) in r.reads.iter().enumerate() {
            prop_assert!(*at >= dues[i]);
        }
    }
}

#[test]
fn a_restart_resumes_the_pass_at_its_stored_cursor() {
    let mut r = Rig::new("resume");
    let k = keys(&r, &[(false, 1_000), (false, 1_000), (true, 2_000)]);
    let mut s = r.scrub();
    r.run(&mut s, 100);
    r.clock.advance(DAY / 4);
    r.run(&mut s, 100);
    assert_eq!(r.stored().unwrap().next, k[2].0);
    drop(s);
    r.clock.advance(DAY / 2);
    let mut s = r.scrub();
    r.run(&mut s, 100);
    let order: Vec<Key> = r.reads.iter().map(|(k, _)| *k).collect();
    assert_eq!(order, vec![k[0].0, k[1].0, k[2].0]);
    assert_eq!(r.stored().unwrap().pass_start, T0, "the same pass");
}

#[test]
fn overdue_files_are_read_at_the_share_rate() {
    use kvik_log::writer::share::{Governor, ShareConfig, Verdict, WriterState};
    let mut r = Rig::new("rate");
    keys(
        &r,
        &[
            (false, 3 * PIECE),
            (true, 5 * PIECE + 7),
            (false, 2 * PIECE),
        ],
    );
    let mut s = r.scrub();
    r.run(&mut s, 100);
    r.clock.advance(DAY - Duration::from_secs(1));
    let rate = 1u64 << 20;
    let cfg = ShareConfig {
        cpu_share: 1.0,
        io_rate: rate,
    };
    let mut g = Governor::new(cfg, Duration::ZERO);
    let w = WriterState::default();
    let mut now = Duration::ZERO;
    let mut bytes = 0u64;
    loop {
        let piece = match s.next() {
            Next::Idle => break,
            Next::Cpu => None,
            Next::Device(b) => Some(b),
        };
        if let Verdict::Wait { until, .. } = g.admit(now, piece, &w) {
            now = until;
            continue;
        }
        s.step();
        g.worked(now, now, piece, &w);
        bytes += piece.unwrap_or(0);
    }
    let total = (7 * PIECE + 7) as u64;
    assert!(bytes >= total);
    let floor = Duration::from_secs_f64((total - PIECE as u64) as f64 / rate as f64);
    assert!(
        now >= floor,
        "{total} bytes read in {now:?}, under the {floor:?} the rate allows"
    );
    assert_eq!(r.handle.stats(r.clock.wall()).files_checked, 3);
}
