//! Crash and corruption corpus for open and recovery: a store is built on `MemFs`, damaged, then opened as a reader
//! and as the writer, and each side is held to the outcome `docs/spec.md` requires (`damage.rs` names the clause).
#![forbid(unsafe_code)]
#![allow(missing_docs, dead_code)]

mod damage;
mod store;

use std::collections::BTreeSet;

use damage::{Case, Exp, ExpLoss};
use store::Seen;

fn check(exp: &Exp, seen: &Seen, all: &BTreeSet<u32>) -> Result<&'static str, String> {
    match (exp, seen) {
        (
            Exp::Opens { survive, loss, .. },
            Seen::Opened {
                facts,
                losses,
                extra,
            },
        ) => {
            if *extra > 0 {
                return Err(format!("{extra} facts not written by the base"));
            }
            if facts != survive {
                let gone: Vec<_> = survive.difference(facts).collect();
                let kept: Vec<_> = facts.difference(survive).collect();
                return Err(format!(
                    "survivors differ: missing {gone:?}, unexpected {kept:?}"
                ));
            }
            let ok = match loss {
                ExpLoss::None => losses.is_empty(),
                ExpLoss::Possible => {
                    losses.iter().any(|l| l.kind == "PossibleLoss")
                        && !losses.iter().any(|l| l.kind == "DataLost")
                }
                ExpLoss::DataLost { first, last } => {
                    losses.len() == 1
                        && losses[0].kind == "DataLost"
                        && losses[0].first == Some(*first)
                        && last.is_none_or(|l| losses[0].last == Some(l))
                }
            };
            if ok {
                Ok("pass")
            } else {
                Err(format!("losses {losses:?}, expected {loss:?}"))
            }
        }
        (Exp::Opens { .. }, Seen::Refused(e)) => Err(format!("refused: {e}")),
        (Exp::Refuses { error, .. }, Seen::Refused(e)) if e.contains(error) => Ok("pass"),
        (Exp::Refuses { error, .. }, s) => Err(format!("expected refusal {error}, saw {s:?}")),
        (
            Exp::Gap { survive, .. },
            Seen::Opened {
                facts,
                losses,
                extra,
            },
        ) => {
            if *extra > 0 {
                return Err(format!("invariant: {extra} facts not written by the base"));
            }
            if facts != all && losses.is_empty() {
                let gone: Vec<_> = all.difference(facts).collect();
                return Err(format!(
                    "invariant: silent loss of {gone:?} with no loss reported"
                ));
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

/// The mismatches of one case, one line per side.
fn run_case(c: &Case) -> Vec<String> {
    let w = store::build(c.n, c.medium);
    let all: BTreeSet<u32> = (0..c.n).collect();
    let Some(exp) = damage::apply(&w, c) else {
        return Vec::new();
    };
    let r = store::open_reader(&w);
    let wr = store::open_writer(&w);
    [("reader", &exp.reader, &r), ("writer", &exp.writer, &wr)]
        .into_iter()
        .filter_map(|(side, e, s)| {
            check(e, s, &all)
                .err()
                .map(|d| format!("{} {side}: {d} | clause: {}", c.encode(), clause(e)))
        })
        .collect()
}

fn cases() -> Vec<Case> {
    let mut v = Vec::new();
    for (medium, n) in [(false, 10u32), (true, 60)] {
        let mut add = |class: &str, p: [u64; 3], new_boot: bool| {
            v.push(Case {
                medium,
                n,
                class: class.into(),
                p,
                new_boot,
            });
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
        for class in [
            "flip_registry",
            "flip_derived",
            "flip_descriptor",
            "flip_manifest",
        ] {
            for j in 0..16u64 {
                add(class, [j, j * 37 + 3, j], false);
            }
        }
        for j in 0..3u64 {
            add("registry_missing", [j, 0, 0], false);
            add("derived_missing", [j, 0, 0], false);
            add("seg_dup", [j, j, 0], false);
            add("seg_swap", [j, j, 0], false);
            add("seg_dup_flip", [j, 0, 0], false);
            add("seg_dup_of_misnamed", [j, 0, 0], false);
        }
    }
    v
}

fn assert_cases(cs: &[Case]) {
    let per = cs.len().div_ceil(4).max(1);
    let bad: Vec<String> = std::thread::scope(|sc| {
        let hs: Vec<_> = cs
            .chunks(per)
            .map(|ch| sc.spawn(move || ch.iter().flat_map(run_case).collect::<Vec<_>>()))
            .collect();
        hs.into_iter()
            .flat_map(|h| h.join().expect("case panicked"))
            .collect()
    });
    assert!(
        bad.is_empty(),
        "{} mismatches:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// About 200 cases drawn from the full sweep by a fixed seed, so every run checks the same ones.
#[test]
fn a_fixed_sample_of_damaged_stores_meets_the_spec() {
    let all = cases();
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut pick = Vec::new();
    for _ in 0..200 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        pick.push(all[(x % all.len() as u64) as usize].clone());
    }
    assert_cases(&pick);
}

#[test]
#[ignore = "the full sweep of about 2,200 cases; run with --ignored"]
fn every_damaged_store_meets_the_spec() {
    assert_cases(&cases());
}

#[test]
fn a_misnamed_sealed_segment_refuses_both_opens() {
    assert_cases(&[Case::decode("medium 60 seg_swap 0 0 0 sameboot")]);
}

#[test]
fn an_identical_duplicate_sealed_segment_is_set_aside_with_no_loss() {
    assert_cases(&[
        Case::decode("medium 60 seg_dup 0 0 0 sameboot"),
        Case::decode("medium 60 seg_dup 1 1 0 sameboot"),
    ]);
}

#[test]
fn a_mark_below_the_newest_sealed_trailer_on_a_new_boot_reports_possible_loss() {
    assert_cases(&[Case::decode("medium 60 mark_stale 0 0 0 newboot")]);
}

#[test]
fn a_copy_that_differs_from_its_namesake_refuses_both_opens() {
    assert_cases(&[Case::decode("medium 60 seg_dup_flip 0 0 0 sameboot")]);
}

#[test]
fn a_copy_whose_namesake_is_misnamed_refuses_both_opens() {
    assert_cases(&[Case::decode("medium 60 seg_dup_of_misnamed 0 0 0 sameboot")]);
}

#[test]
fn an_unreadable_sealed_segment_does_not_stop_either_open() {
    let w = store::build(60, true);
    let first = w
        .log_files()
        .into_iter()
        .find(|p| p.extension().is_some_and(|e| e == "kvl"))
        .expect("a sealed segment");
    w.fs.fail_reads(Some(&first.file_name().unwrap().to_string_lossy()));
    for (side, seen) in [
        ("reader", store::open_reader(&w)),
        ("writer", store::open_writer(&w)),
    ] {
        // A query may still fail on the unreadable file; the open itself must not.
        assert!(
            // Q-7871: a writer start that does not take the seed refuses by Q-7770 when the registry is not whole.
            !matches!(&seen, Seen::Refused(e)
                if !e.starts_with("query:") && !(side == "writer" && e.starts_with("RegistryMissing"))),
            "{side}: {seen:?}"
        );
    }
}

/// A store whose series directory reaches past its first sealed segment, so the writer's start is seeded over that
/// segment. Under load the background job may lag the build's last shutdown, leaving no directory or one whose
/// `through` lies inside the segment; the seeded pass then gives way to the unseeded start, which refuses (Q-7645).
fn build_seeded() -> store::World {
    use kvik_log::directory::series::SeriesDirectory;
    use kvik_log::directory::{Family, read_latest};
    use kvik_log::header::FileHeader;
    for _ in 0..50 {
        let w = store::build(60, true);
        let header = |p: &std::path::Path| FileHeader::decode(&w.fs.read(p).unwrap()).unwrap();
        let store_id = header(&std::path::Path::new(store::DIR).join("STORE")).store_id;
        let mut sealed: Vec<_> = w
            .log_files()
            .into_iter()
            .filter(|p| p.extension().is_some_and(|e| e == "kvl"))
            .collect();
        sealed.sort();
        let (Some(first), Some(next)) = (sealed.first(), sealed.get(1)) else {
            continue;
        };
        let (first, next) = (header(first), header(next));
        let dir = read_latest(
            &*w.fs,
            std::path::Path::new(store::DIR),
            Family::Series,
            |b| SeriesDirectory::decode(b, &store_id),
        )
        .unwrap();
        let newest = w
            .log_files()
            .iter()
            .filter_map(|p| kvik_log::name::SegmentName::parse(p.file_name()?.to_str()?))
            .map(|n| n.generation)
            .max()
            .unwrap();
        // The seed takes only a directory of the newest generation (`Seed::judge`); the build's mid reopen starts one.
        if dir.is_some_and(|(_, d)| {
            next.generation == first.generation
                && d.through.generation == newest
                && (d.through.generation, d.through.sequence)
                    >= (first.generation, next.base_sequence - 1)
        }) {
            return w;
        }
    }
    panic!(
        "no series directory of the newest generation past the first sealed segment in 50 builds"
    );
}

#[test]
fn a_sealed_segment_that_cannot_be_opened_does_not_stop_either_open() {
    let w = build_seeded();
    let first = w
        .log_files()
        .into_iter()
        .find(|p| p.extension().is_some_and(|e| e == "kvl"))
        .expect("a sealed segment");
    w.fs.fail_opens(Some(&first.file_name().unwrap().to_string_lossy()));
    for (side, seen) in [
        ("reader", store::open_reader(&w)),
        ("writer", store::open_writer(&w)),
    ] {
        assert!(
            // Q-7871: a writer start that does not take the seed refuses by Q-7770 when the registry is not whole.
            !matches!(&seen, Seen::Refused(e)
                if !e.starts_with("query:") && !(side == "writer" && e.starts_with("RegistryMissing"))),
            "{side}: {seen:?}"
        );
    }
}

/// Q-7525, Q-7645: with no series directory and no compacted files, a sealed segment that cannot be opened is a
/// torn prefix with nothing to stand in for its definitions, so the writer's start refuses.
#[test]
fn a_sealed_segment_that_cannot_be_opened_refuses_a_writer_open_with_no_series_directory_or_compacted_files()
 {
    use kvik::env::Fs as _;
    let w = store::build(60, true);
    for p in w.fs.paths() {
        if p.components().any(|c| c.as_os_str() == "derived") {
            w.fs.remove_file(&p).unwrap();
        }
    }
    let first = w
        .log_files()
        .into_iter()
        .find(|p| p.extension().is_some_and(|e| e == "kvl"))
        .expect("a sealed segment");
    w.fs.fail_opens(Some(&first.file_name().unwrap().to_string_lossy()));
    let seen = store::open_writer(&w);
    assert!(
        matches!(&seen, Seen::Refused(e) if e.starts_with("RegistryMissing")),
        "{seen:?}"
    );
}
