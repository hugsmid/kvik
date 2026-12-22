//! The `catch_up` example's two backlogs, small: what it times is delivered once, in order, and whole.

#![forbid(unsafe_code)]

#[allow(dead_code)]
#[path = "../examples/catch_up.rs"]
mod example;

use std::collections::BTreeSet;
use std::sync::mpsc;
use std::time::Duration;

use example::{Args, Mode, Report};

const CONSUMERS: usize = 3;

fn run(name: &str, mode: Mode) -> Report {
    let dir = std::env::temp_dir().join(format!("kvik-{name}-{}", std::process::id()));
    let a = Args {
        dir: dir.clone(),
        mode,
        consumers: CONSUMERS,
        callers: 2,
        seconds: 20,
        per_call: 1,
        interval_us: Some(0),
    };
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(example::run(&a));
    });
    let r = rx.recv_timeout(Duration::from_secs(120));
    let _ = std::fs::remove_dir_all(&dir);
    r.expect("the backlog was not delivered within two minutes")
}

fn delivered_once_in_order(r: &Report) {
    assert_eq!(r.consumers.len(), CONSUMERS);
    for (k, c) in r.consumers.iter().enumerate() {
        let distinct: BTreeSet<_> = c.positions.iter().collect();
        assert!(c.owed > 0);
        assert_eq!(distinct.len(), c.owed, "consumer {k}: readings owed");
        assert!(
            c.positions.is_sorted_by(|a, b| a < b),
            "consumer {k}: out of order or repeated"
        );
        assert!(
            c.positions.first().copied() > c.confirmed,
            "consumer {k}: a confirmed delivery came again"
        );
    }
}

#[test]
fn a_backlog_sent_after_a_restart_reaches_every_consumer_once_in_order() {
    delivered_once_in_order(&run("catch-up-sent", Mode::Sent));
}

#[test]
fn a_backlog_in_the_log_reaches_every_consumer_once_in_order() {
    let r = run("catch-up-log", Mode::Log);
    assert!(r.consumers.iter().all(|c| c.confirmed.is_some()));
    delivered_once_in_order(&r);
}
