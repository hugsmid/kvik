//! The delivery benchmarks of `docs/benchmarks.md` (L2 and L6 on W1) and what they rest on.
//!
//! ```sh
//! cargo run --release -p kvik --example delivery -- latency|catch-up|alarms|routing --dir <scratch dir> \
//!     [--runs 5] [--seed 1] [--kills 200] [--raw <file.csv>]
//! ```
//!
//! `latency`: L2, from a reading's intended send time to its delivery. `catch-up`: facts a second handed to a consumer
//! that is behind. `alarms`: L6, conditions that became true while the consumer was down; ends with status 1 if one was
//! lost, doubled or wrongly flagged. `routing`: the cost of a fact against funnels and patterns in force. Every cell is
//! a fresh durable store under `--dir`, removed afterwards; `--raw` keeps each sample as CSV.

use std::path::PathBuf;
use std::process::{Command, ExitCode};

pub(crate) mod alarms;
pub(crate) mod catchup;
pub(crate) mod common;
pub(crate) mod journal;
pub(crate) mod latency;
pub(crate) mod routing;
pub(crate) mod score;
pub(crate) mod truth;

struct Args {
    what: String,
    dir: PathBuf,
    runs: usize,
    seed: u64,
    kills: usize,
    raw: Option<PathBuf>,
}

fn args() -> Args {
    let mut it = std::env::args().skip(1);
    let mut a = Args {
        what: it
            .next()
            .expect("one of latency, catch-up, alarms, routing"),
        dir: std::env::temp_dir(),
        runs: 5,
        seed: 1,
        kills: 200,
        raw: None,
    };
    while let Some(k) = it.next() {
        let v = it.next().expect("a value");
        match k.as_str() {
            "--dir" => a.dir = v.into(),
            "--runs" => a.runs = v.parse().unwrap(),
            "--seed" => a.seed = v.parse().unwrap(),
            "--kills" => a.kills = v.parse().unwrap(),
            "--raw" => a.raw = Some(v.into()),
            _ => panic!("unknown option {k}"),
        }
    }
    a
}

fn main() -> ExitCode {
    if let Ok(orders) = std::env::var(alarms::ORDERS) {
        alarms::child(&alarms::Orders::decode(&orders));
        return ExitCode::SUCCESS;
    }
    let a = args();
    std::fs::create_dir_all(&a.dir).unwrap();
    println!(
        "{}: {}\n",
        a.what,
        common::environment(&a.dir, a.seed, a.runs)
    );
    let raw = a.raw.as_deref();
    match a.what.as_str() {
        "latency" => latency::command(&a.dir, a.runs, a.seed, raw),
        "catch-up" => catchup::command(&a.dir, a.runs, a.seed, raw),
        "routing" => routing::command(&a.dir, a.runs, raw),
        "alarms" => {
            let spawn = || Command::new(std::env::current_exe().unwrap());
            if alarms::command(&a.dir, a.runs, a.kills, a.seed, raw, &spawn) > 0 {
                return ExitCode::FAILURE;
            }
        }
        other => panic!("unknown command {other}"),
    }
    ExitCode::SUCCESS
}
