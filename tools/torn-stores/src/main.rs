//! Crash and corruption corpus for kvik's open and recovery. `torn-stores run <out>` runs every case, each in its
//! own process; `torn-stores one "<case>"` runs one and prints its verdict.
#![forbid(unsafe_code)]

mod damage;
mod store;

use std::collections::BTreeSet;
use std::io::Write;
use std::process::Command;
use std::sync::{Arc, Mutex};

use damage::{Case, Exp, ExpLoss};
use store::Seen;

fn check(exp: &Exp, seen: &Seen, all: &BTreeSet<u32>) -> Result<&'static str, String> {
    match (exp, seen) {
        (Exp::Opens { survive, loss, .. }, Seen::Opened { facts, losses, extra }) => {
            if *extra > 0 {
                return Err(format!("{extra} facts not written by the base"));
            }
            if facts != survive {
                let gone: Vec<_> = survive.difference(facts).collect();
                let kept: Vec<_> = facts.difference(survive).collect();
                return Err(format!("survivors differ: missing {gone:?}, unexpected {kept:?}"));
            }
            let ok = match loss {
                ExpLoss::None => losses.is_empty(),
                ExpLoss::Possible => {
                    losses.iter().any(|l| l.kind == "PossibleLoss") && !losses.iter().any(|l| l.kind == "DataLost")
                }
                ExpLoss::DataLost { first, last } => {
                    losses.len() == 1
                        && losses[0].kind == "DataLost"
                        && losses[0].first == Some(*first)
                        && last.is_none_or(|l| losses[0].last == Some(l))
                }
            };
            if ok { Ok("pass") } else { Err(format!("losses {losses:?}, expected {loss:?}")) }
        }
        (Exp::Opens { .. }, Seen::Refused(e)) => Err(format!("refused: {e}")),
        (Exp::Refuses { error, .. }, Seen::Refused(e)) if e.contains(error) => Ok("pass"),
        (Exp::Refuses { error, .. }, s) => Err(format!("expected refusal {error}, saw {s:?}")),
        (Exp::Gap { survive, .. }, Seen::Opened { facts, losses, extra }) => {
            if *extra > 0 {
                return Err(format!("invariant: {extra} facts not written by the base"));
            }
            if facts != all && losses.is_empty() {
                let gone: Vec<_> = all.difference(facts).collect();
                return Err(format!("invariant: silent loss of {gone:?} with no loss reported"));
            }
            if let Some(s) = survive
                && s != facts
            {
                return Err(format!("invariant: survivors differ from {s:?}: {facts:?}"));
            }
            Ok("gap")
        }
        (Exp::Gap { .. }, Seen::Refused(_)) => Ok("gap"),
    }
}

fn clause(e: &Exp) -> &'static str {
    match e {
        Exp::Opens { clause, .. } | Exp::Refuses { clause, .. } => clause,
        Exp::Gap { why, .. } => why,
    }
}

/// Prints `verdict<TAB>side<TAB>detail` lines: verdict is pass, gap, skip or mismatch.
fn one(case: &str) {
    let c = Case::decode(case);
    let w = store::build(c.n, c.medium);
    let all: BTreeSet<u32> = (0..c.n).collect();
    let Some(exp) = damage::apply(&w, &c) else {
        println!("skip\t-\tparameters do not fit this store");
        return;
    };
    let r = store::open_reader(&w);
    let wr = store::open_writer(&w);
    for (side, e, s) in [("reader", &exp.reader, &r), ("writer", &exp.writer, &wr)] {
        match check(e, s, &all) {
            Ok(v) => println!("{v}\t{side}\t{} | seen {s:?}", clause(e)),
            Err(d) => println!("mismatch\t{side}\t{d} | expected {e:?} | clause: {}", clause(e)),
        }
    }
}

/// `kvik verify` over the damaged store of `c`, before any open: the exit and the distinct
/// non-ok rows as `kind result clause`.
fn verify_case(c: &Case) -> Option<(u8, BTreeSet<String>)> {
    let w = store::build(c.n, c.medium);
    damage::apply(&w, c)?;
    let args: Vec<String> = ["verify", "--no-lease", "--format", "csv"]
        .map(String::from)
        .to_vec();
    let mut out = Vec::new();
    let res = kvik_cli::run(
        &args,
        Some(store::DIR.into()),
        w.env_on(w.fs.clone()),
        &mut out,
    );
    let out = String::from_utf8(out).unwrap();
    let rows: BTreeSet<String> = out
        .lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.splitn(5, ',').collect();
            (f.len() > 3 && f[2] != "ok").then(|| format!("{} {} {}", f[1], f[2], f[3]))
        })
        .collect();
    let exit = match res {
        Ok(()) => 0,
        Err(_) if rows.iter().any(|r| r.contains(" error ")) => 2,
        Err(_) => 1,
    };
    Some((exit, rows))
}

/// Runs `verify_case` over every case and prints one line per case.
fn verify_all(filter: Option<&str>) {
    for c in cases()
        .iter()
        .filter(|c| filter.is_none_or(|f| c.class == f))
    {
        match verify_case(c) {
            None => println!("{}\tskip", c.encode()),
            Some((exit, rows)) => {
                let rows: Vec<_> = rows.into_iter().collect();
                println!("{}\t{exit}\t{}", c.encode(), rows.join("; "));
            }
        }
    }
}

fn cases() -> Vec<Case> {
    let mut v = Vec::new();
    for (medium, n) in [(false, 10u32), (true, 60)] {
        let mut add = |class: &str, p: [u64; 3], new_boot: bool| {
            v.push(Case { medium, n, class: class.into(), p, new_boot });
        };
        let tail = if medium { 30 } else { 10 };
        for nb in [false, true] {
            add("trunc_end", [0; 3], nb);
            for k in 0..tail {
                add("trunc_boundary", [k, 0, 0], nb);
                for f in [0u64, 7, 15, 16, 31, 1_000_003] {
                    add("trunc_mid", [k, f, 0], nb);
                }
            }
            for len in [1u64, 7, 8, 15, 16, 17, 24, 40, 64, 100, 200, 4096] {
                add("torn_partial", [len, 0, 0], nb);
                add("torn_zero", [len, 0, 0], nb);
                add("torn_stale", [len, len * 31 + 7, 0], nb);
            }
            for slot in 0..2u64 {
                for b in [0u64, 8, 12, 16, 32, 48, 56, 64, 72, 80, 84, 92, 100, 124] {
                    add("flip_mark", [slot, b, b / 8], nb);
                }
            }
            add("mark_missing", [0; 3], nb);
            for b in [0u64, 20, 70] {
                add("mark_both", [0, b, 3], nb);
            }
            add("mark_stale", [0; 3], nb);
        }
        for k in 0..n as u64 {
            for j in 0..16u64 {
                add("flip_batch", [k, j * 7919 + k * 13, j], false);
            }
        }
        for seg in 0..2u64 {
            for b in (0..64u64).step_by(4) {
                add("flip_seg_header", [seg, b, b % 8], false);
            }
        }
        for class in ["flip_registry", "flip_derived", "flip_descriptor", "flip_manifest"] {
            for j in 0..16u64 {
                add(class, [j, j * 37 + 3, j], false);
            }
        }
        for j in 0..3u64 {
            add("registry_missing", [j, 0, 0], false);
            add("derived_missing", [j, 0, 0], false);
            add("seg_dup", [j, j, 0], false);
            add("seg_swap", [j, j, 0], false);
        }
    }
    v
}

fn run_child(exe: &str, case: &Case) -> String {
    let out = Command::new("timeout").args(["120", exe, "one", &case.encode()]).output().expect("spawn");
    let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let tail: String = err.lines().filter(|l| l.contains("panicked") || l.contains("error")).take(3).collect::<Vec<_>>().join(" / ");
        s.push_str(&format!("mismatch\tprocess\texit {:?}: {tail}\n", out.status.code()));
    }
    s
}

fn mismatched(out: &str) -> Vec<String> {
    out.lines().filter(|l| l.starts_with("mismatch")).map(|l| l.split('\t').nth(1).unwrap_or("").to_string()).collect()
}

/// Smallest store (small before medium, fewest batches) that still mismatches on the same sides.
fn shrink(exe: &str, c: &Case, sides: &[String]) -> (Case, String) {
    let mut best = (c.clone(), run_child(exe, c));
    for medium in [false, c.medium] {
        for n in [2u32, 3, 4, 6, 8, 12, 20, 30, 40] {
            if n >= best.0.n && medium == best.0.medium {
                break;
            }
            let t = Case { medium, n, ..c.clone() };
            let out = run_child(exe, &t);
            if mismatched(&out) == sides {
                best = (t, out);
                break;
            }
        }
    }
    best
}

fn run(outdir: &str, filter: Option<&str>) {
    let exe = std::env::current_exe().unwrap().to_string_lossy().into_owned();
    let all: Vec<Case> = cases().into_iter().filter(|c| filter.is_none_or(|f| c.class.contains(f))).collect();
    std::fs::create_dir_all(outdir).unwrap();
    let results = Arc::new(Mutex::new(Vec::new()));
    let next = Arc::new(Mutex::new(0usize));
    let all = Arc::new(all);
    let threads: Vec<_> = (0..4)
        .map(|_| {
            let (all, next, results, exe) = (all.clone(), next.clone(), results.clone(), exe.clone());
            std::thread::spawn(move || {
                loop {
                    let i = {
                        let mut n = next.lock().unwrap();
                        *n += 1;
                        *n - 1
                    };
                    let Some(c) = all.get(i) else { break };
                    let out = run_child(&exe, c);
                    results.lock().unwrap().push((i, c.encode(), out));
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    let mut res = results.lock().unwrap().clone();
    res.sort();
    let mut log = std::fs::File::create(format!("{outdir}/results.tsv")).unwrap();
    let mut seen_sig = BTreeSet::new();
    let mut repro = 0;
    for (_, case, out) in &res {
        for l in out.lines() {
            writeln!(log, "{case}\t{l}").unwrap();
        }
        let sides = mismatched(out);
        if sides.is_empty() {
            continue;
        }
        let c = Case::decode(case);
        let detail: String = out.lines().find(|l| l.starts_with("mismatch")).unwrap_or("").to_string();
        let sig = format!("{} {} {:?} {}", c.class, c.new_boot, sides, signature(&detail));
        if !seen_sig.insert(sig) {
            continue;
        }
        repro += 1;
        let (small, sout) = shrink(&exe, &c, &sides);
        let d = format!("{outdir}/repros/{repro:03}");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(format!("{d}/case.txt"), format!("{}\n", small.encode())).unwrap();
        std::fs::write(format!("{d}/original.txt"), format!("{case}\n")).unwrap();
        std::fs::write(format!("{d}/verdict.txt"), sout).unwrap();
        std::fs::write(
            format!("{d}/run.sh"),
            format!("#!/bin/sh\n# Rebuilds the store through kvik, applies the damage, opens it as reader and writer.\nexec cargo run --release --quiet --manifest-path \"$(dirname \"$0\")/../../Cargo.toml\" -- one \"{}\"\n", small.encode()),
        )
        .unwrap();
    }
    let count = |v: &str| res.iter().flat_map(|(_, _, o)| o.lines()).filter(|l| l.starts_with(v)).count();
    let stores = res.iter().filter(|(_, _, o)| !o.starts_with("skip")).count();
    let summary = format!(
        "cases {} damaged stores {stores} | side verdicts: pass {} gap {} mismatch {} skip {} | repros {repro}\n",
        res.len(),
        count("pass"),
        count("gap"),
        count("mismatch"),
        count("skip")
    );
    std::fs::write(format!("{outdir}/summary.txt"), &summary).unwrap();
    print!("{summary}");
}

/// The mismatch text with numbers dropped, to group repeats of one finding.
fn signature(d: &str) -> String {
    let head = d.split(" | ").next().unwrap_or("");
    head.chars().filter(|c| !c.is_ascii_digit()).collect::<String>().chars().take(90).collect()
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    match a.get(1).map(String::as_str) {
        Some("one") => one(&a[2]),
        Some("run") => run(&a[2], a.get(3).map(String::as_str)),
        Some("verify") => verify_all(a.get(2).map(String::as_str)),
        Some("count") => println!("{}", cases().len()),
        _ => eprintln!("usage: torn-stores run <out> [class-filter] | one \"<case>\" | verify [class] | count"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The first small case of each class that fits its store, verified before any open.
    #[test]
    fn verify_reports_on_the_first_small_case_of_each_class() {
        let mut seen = BTreeSet::new();
        let mut report = String::new();
        for c in cases().iter().filter(|c| !c.medium && !c.new_boot) {
            if seen.contains(&c.class) {
                continue;
            }
            let Some((exit, rows)) = verify_case(c) else {
                continue;
            };
            seen.insert(c.class.clone());
            let rows: Vec<_> = rows.into_iter().collect();
            report.push_str(&format!(
                "{}\n  exit {exit}: {}\n",
                c.encode(),
                rows.join("; ")
            ));
        }
        insta::assert_snapshot!(report);
    }
}
