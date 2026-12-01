//! The streaming part writer (design tree-memory section 5, the same-bytes invariant): for any part content its bytes and root record
//! equal `Part::encode`'s and `set::part_ref`'s, it refuses what `Part::encode` refuses, and a failing sink fails
//! the write at every point.

mod files;

use std::io::{self, Write};
use std::path::PathBuf;

use files::*;
use kvik_tree::part::{Entry, Part, PartWriter, Run, StreamError, TARGET_BODY, write_part};
use kvik_tree::set::part_ref;
use kvik_tree::{Kind, Level, MINUTE};
use proptest::prelude::*;

fn streamed(p: &Part) -> Result<(kvik_tree::root::PartRef, Vec<u8>), StreamError> {
    write_part(p, Vec::new())
}

/// The same-bytes invariant for one content: the same bytes and record, or both refuse.
fn same(p: &Part) -> Result<(), TestCaseError> {
    match (p.encode(), streamed(p)) {
        (Ok(want), Ok((r, have))) => {
            prop_assert!(want == have, "the streamed bytes differ");
            prop_assert_eq!(r, part_ref(p, &want));
        }
        (Err(_), Err(StreamError::Encode(_))) => {}
        (want, have) => prop_assert!(
            false,
            "encode {:?}, stream {:?}",
            want.map(|b| b.len()),
            have.map(|(_, b)| b.len())
        ),
    }
    Ok(())
}

fn assert_same(p: &Part) {
    same(p).unwrap();
}

fn assert_refused(p: &Part) {
    assert!(p.encode().is_err(), "the oracle accepts this part");
    assert!(
        matches!(streamed(p), Err(StreamError::Encode(_))),
        "the stream accepts what encode refuses"
    );
}

fn small_day_part() -> Part {
    let mut p = day_part();
    p.runs.remove(0);
    p
}

#[test]
fn fixed_parts_stream_to_the_encoders_bytes() {
    assert_same(&day_part());
    assert_same(&empty_part());
    assert_same(&small_day_part());
}

#[test]
fn golden_parts_stream_to_their_files() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    for name in ["part-day.kvt", "part-empty.kvt"] {
        let file = std::fs::read(dir.join(name)).unwrap();
        let p = Part::decode(&file).unwrap();
        let (r, bytes) = streamed(&p).unwrap();
        assert!(bytes == file, "{name}");
        assert_eq!(r, part_ref(&p, &file));
    }
}

#[test]
fn a_part_past_one_directory_block_streams_to_the_encoders_bytes() {
    let mut p = empty_part();
    p.runs = (0..3_000u64)
        .map(|s| Run {
            series: s * 1_000,
            level: 4,
            entries: vec![Entry {
                start: T0,
                stale: false,
                as_of: pos(3, s),
                node: Some(node(Kind::Gauge, T0, DAY, 3, s as u32)),
            }],
        })
        .collect();
    assert_same(&p);
}

#[test]
fn a_block_filled_to_exactly_the_target_streams_to_the_encoders_bytes() {
    let n = 13_103u64;
    let mut p = empty_part();
    p.period_len = n * MINUTE as u64;
    p.runs = vec![Run {
        series: 1,
        level: 1,
        entries: (0..n)
            .map(|i| Entry {
                start: T0 + i as i64 * MINUTE,
                stale: true,
                as_of: pos(3, if (1..5).contains(&i) { 200 } else { 0 }),
                node: None,
            })
            .collect(),
    }];
    assert_same(&p);
    let mut one_more = p.clone();
    one_more.runs[0].entries[0].as_of = pos(3, 1);
    assert_same(&one_more);
}

#[test]
fn the_stream_refuses_two_runs_of_one_series_and_level() {
    let mut p = day_part();
    let run = p.runs[0].clone();
    let (a, b) = run.entries.split_at(100);
    p.runs[0].entries = a.to_vec();
    p.runs.insert(
        1,
        Run {
            entries: b.to_vec(),
            ..run
        },
    );
    assert_refused(&p);
}

#[test]
fn the_stream_refuses_runs_out_of_order_and_an_empty_run() {
    let mut p = day_part();
    p.runs.swap(1, 2);
    assert_refused(&p);
    let mut p = empty_part();
    p.runs.push(Run {
        series: 1,
        level: 2,
        entries: Vec::new(),
    });
    assert_refused(&p);
}

#[test]
fn the_stream_refuses_entries_off_their_grid_outside_the_period_or_not_ascending() {
    let edits: [fn(&mut Part); 7] = [
        |p| p.runs[1].entries[3].start += MINUTE,
        |p| p.runs[1].entries[0].start -= width(2),
        |p| p.period_len -= MINUTE as u64,
        |p| p.runs[1].entries.swap(2, 3),
        |p| {
            let e = p.runs[1].entries[2].clone();
            p.runs[1].entries.insert(2, e);
        },
        |p| p.runs[0].entries[10].start += 30 * 1_000_000_000,
        |p| p.period_start += DAY,
    ];
    for edit in edits {
        let mut p = day_part();
        edit(&mut p);
        assert_refused(&p);
    }
}

#[test]
fn the_stream_refuses_nodes_that_do_not_fit_their_entry_or_series() {
    let edits: [fn(&mut Part); 5] = [
        |p| {
            p.runs[1].entries[0].node = Some(kvik_tree::Node::empty(Kind::Gauge, T0, T0 + width(2)))
        },
        |p| {
            let w = width(2);
            p.runs[1].entries[1].node = Some(node(Kind::Gauge, T0, w, 3, 1));
        },
        |p| {
            let w = width(2);
            p.runs[1].entries[1].node = Some(node(Kind::State, T0 + w, w, 3, 1));
        },
        // One form per series across its levels (T.9): series 7's minutes are gauges.
        |p| {
            let w = width(2);
            for (i, e) in p.runs[1].entries.iter_mut().enumerate() {
                if e.node.is_some() {
                    e.node = Some(node(Kind::Counter, e.start, w, 3, i as u32));
                }
            }
        },
        |p| p.runs[1].entries[1].node.as_mut().unwrap().coverage = -1,
    ];
    for edit in edits {
        let mut p = day_part();
        edit(&mut p);
        assert_refused(&p);
    }
}

#[test]
fn the_stream_refuses_a_head_a_reader_would_refuse() {
    let edits: [fn(&mut Part); 7] = [
        |p| p.header.kind = 5,
        |p| p.header.flags = 1,
        |p| p.period_len = 0,
        |p| p.period_start = i64::MAX - 10,
        |p| p.levels.clear(),
        |p| p.levels.swap(0, 1),
        |p| {
            p.levels[0] = Level {
                id: 1,
                width: MINUTE + 1,
            }
        },
    ];
    for edit in edits {
        let mut p = empty_part();
        edit(&mut p);
        assert_refused(&p);
        let mut q = day_part();
        edit(&mut q);
        assert_refused(&q);
    }
}

#[test]
fn a_run_pushed_after_a_higher_run_is_refused_and_the_writer_stays_failed() {
    let p = day_part();
    let mut w = PartWriter::new(p.head(), Vec::new()).unwrap();
    w.push(7, 2, &p.runs[1].entries[0]).unwrap();
    let e = &p.runs[0].entries[0];
    assert!(matches!(w.push(7, 1, e), Err(StreamError::Encode(_))));
    assert!(w.push(9, 3, &p.runs[2].entries[0]).is_err());
    assert!(w.finish().is_err());
}

#[test]
fn pushes_of_one_series_and_level_split_by_another_are_refused() {
    let p = day_part();
    let mut w = PartWriter::new(p.head(), Vec::new()).unwrap();
    w.push(7, 1, &p.runs[0].entries[0]).unwrap();
    w.push(7, 2, &p.runs[1].entries[0]).unwrap();
    assert!(w.push(7, 1, &p.runs[0].entries[1]).is_err());
}

/// A sink that fails its `fail_at`th write (counted from 1; 0 never).
struct Failing {
    out: Vec<u8>,
    writes: usize,
    fail_at: usize,
}

impl Write for Failing {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.writes += 1;
        if self.writes == self.fail_at {
            return Err(io::Error::other("injected"));
        }
        self.out.extend_from_slice(b);
        Ok(b.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_sink_failing_at_any_write_fails_the_part_with_an_io_error() {
    let p = day_part();
    let sink = |fail_at| Failing {
        out: Vec::new(),
        writes: 0,
        fail_at,
    };
    let (_, all) = write_part(&p, sink(0)).unwrap();
    assert!(all.writes > 8, "{} writes", all.writes);
    assert_eq!(all.out, p.encode().unwrap());
    for n in 1..=all.writes {
        match write_part(&p, sink(n)) {
            Err(StreamError::Io(_)) => {}
            other => panic!("write {n}: {:?}", other.map(|(r, _)| r)),
        }
    }
}

#[test]
fn the_writer_holds_one_run_not_the_part() {
    let mut p = empty_part();
    p.runs = (0..40u64).map(|s| minute_run(s * 3)).collect();
    let largest = p.runs[0].entries.len();
    let mut w = PartWriter::new(p.head(), io::sink()).unwrap();
    let mut peak = 0;
    for r in &p.runs {
        for e in &r.entries {
            w.push(r.series, r.level, e).unwrap();
            peak = peak.max(w.held());
        }
    }
    let one_run = streamed(&Part {
        runs: vec![p.runs[0].clone()],
        ..empty_part()
    })
    .unwrap()
    .1
    .len();
    let whole = p.encode().unwrap().len();
    // Twice a run's file bytes covers the entry index (one `Pending` per entry) and the vectors' growth.
    assert!(
        peak <= 2 * one_run + 3 * TARGET_BODY,
        "peak {peak}, a run's bytes {one_run}, {largest} entries, whole part {whole}"
    );
    assert!(
        peak * 8 < whole,
        "peak {peak} against the whole part {whole}"
    );
    w.finish().unwrap();
}

/// A one-entry change of a valid part: a refusal case or a still-valid part, either way the bytes must agree.
fn edited_part() -> impl Strategy<Value = Part> {
    (
        generated_part(),
        0usize..9,
        any::<prop::sample::Index>(),
        -3i64..4,
    )
        .prop_map(|(mut p, what, ix, d)| {
            let runs = p.runs.len();
            if runs == 0 {
                return p;
            }
            let r = ix.index(runs);
            let n = p.runs[r].entries.len();
            let i = ix.index(n);
            let w = width(p.runs[r].level);
            let e = &mut p.runs[r].entries[i];
            match what {
                0 => e.start += d * MINUTE,
                1 => e.start += d * w,
                2 => {
                    if let Some(nd) = e.node.as_mut() {
                        nd.end += d * MINUTE;
                    }
                }
                3 => p.runs[r].level = (p.runs[r].level as i64 + d).clamp(0, 255) as u8,
                4 => p.runs[r].series = p.runs[r].series.wrapping_add_signed(d),
                5 => {
                    let start = e.start;
                    e.node = Some(node(Kind::State, start, w, 2, 1));
                }
                6 => p.period_start += d * MINUTE,
                7 => {
                    let k = ix.index(runs);
                    let moved = p.runs.remove(k);
                    p.runs.insert(r.min(p.runs.len()), moved);
                }
                _ => {
                    let e = e.clone();
                    p.runs[r].entries.insert(i, e);
                }
            }
            p
        })
}

proptest! {
    #[test]
    fn generated_parts_stream_to_the_encoders_bytes(p in generated_part()) {
        same(&p)?;
    }

    #[test]
    fn edited_parts_stream_to_the_encoders_bytes_or_both_refuse(p in edited_part()) {
        same(&p)?;
    }
}
