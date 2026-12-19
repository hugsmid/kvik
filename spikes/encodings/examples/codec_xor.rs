//! Roadmap 6.5 (Q-150): pure-Rust codecs against zstd level 3 on the XOR streams of `f64` blocks.
//! Results in `docs/measurements/6.5-codec.md`.
//!
//! `cargo run --release -p encodings --example codec_xor [-- --runs N]`

use std::io::Read;
use std::time::Instant;

use encodings::data::{Generator, NON_DECIMAL_SHAPES};
use encodings::measure::DatasetSpec;
use encodings::{BLOCK_ROWS, FLAG_NO_VALUE, ValueKind};
use kvik_chunk::float::{ZSTD_LEVEL, encode_xor};

const CODECS: [&str; 4] = ["zstd 3 (C)", "ruzstd fastest", "lz4_flex", "raw XOR"];

fn compress(codec: usize, raw: &[u8]) -> Vec<u8> {
    match codec {
        0 => zstd::bulk::compress(raw, ZSTD_LEVEL).expect("zstd"),
        1 => ruzstd::encoding::compress_to_vec(raw, ruzstd::encoding::CompressionLevel::Fastest),
        2 => lz4_flex::block::compress(raw),
        _ => raw.to_vec(),
    }
}

fn decompress(codec: usize, frame: &[u8], raw_len: usize, out: &mut Vec<u8>) {
    out.clear();
    match codec {
        0 => {
            out.resize(raw_len, 0);
            let k = zstd::bulk::decompress_to_buffer(frame, &mut out[..]).expect("zstd");
            assert_eq!(k, raw_len);
        }
        1 => {
            let mut d = ruzstd::decoding::StreamingDecoder::new(frame).expect("ruzstd frame");
            out.resize(raw_len, 0);
            d.read_exact(out).expect("ruzstd");
        }
        2 => {
            out.resize(raw_len, 0);
            let k = lz4_flex::block::decompress_into(frame, out).expect("lz4");
            assert_eq!(k, raw_len);
        }
        _ => out.extend_from_slice(frame),
    }
}

struct Group {
    name: String,
    rows: u64,
    raw: Vec<Vec<u8>>,
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let runs: usize = match args.as_slice() {
        [flag, n] if flag == "--runs" => n.parse().expect("--runs takes a number"),
        [] => 9,
        _ => panic!("usage: codec_xor [--runs N]"),
    };
    let datasets = [
        DatasetSpec::decimal("1 day × 100 series", 1, 100, 1),
        DatasetSpec::decimal("30 days × 10 series", 2, 10, 30),
        DatasetSpec {
            name: "30 days × 4 series, non-decimal shapes",
            shapes: &NON_DECIMAL_SHAPES,
            ..DatasetSpec::decimal("", 3, 4, 30)
        },
    ];
    let mut groups: Vec<Group> = Vec::new();
    for spec in &datasets {
        let mut g = Generator::with_shapes(spec.seed, spec.series, spec.span_seconds, spec.shapes);
        for _ in 0..spec.spans {
            for s in g.next_span() {
                for c in [&s.current, &s.revisions] {
                    if c.is_empty() || c.kind != ValueKind::F64 {
                        continue;
                    }
                    let name = format!("{} / {}", spec.name, s.shape.name());
                    let at = match groups.iter().position(|x| x.name == name) {
                        Some(i) => i,
                        None => {
                            groups.push(Group {
                                name,
                                rows: 0,
                                raw: vec![],
                            });
                            groups.len() - 1
                        }
                    };
                    for a in (0..c.len()).step_by(BLOCK_ROWS) {
                        let b = a..(a + BLOCK_ROWS).min(c.len());
                        let vs: Vec<u64> = b
                            .clone()
                            .map(|i| {
                                if c.flags[i] & FLAG_NO_VALUE != 0 {
                                    0
                                } else {
                                    c.value[i]
                                }
                            })
                            .collect();
                        groups[at].rows += vs.len() as u64;
                        groups[at].raw.push(encode_xor(&vs));
                    }
                }
            }
        }
    }
    println!(
        "| Group | Blocks | XOR B/row | zstd 3 B/row | ruzstd B/row | ruzstd / zstd | lz4_flex B/row | lz4_flex / zstd | ruzstd decode / zstd (median, min–max) | lz4_flex decode / zstd (median, min–max) |"
    );
    println!("|---|---:|---:|---:|---:|---:|---:|---:|---|---|");
    let mut total = Group {
        name: "all f64 blocks".into(),
        rows: 0,
        raw: vec![],
    };
    for g in &groups {
        total.rows += g.rows;
        total.raw.extend(g.raw.iter().cloned());
    }
    groups.push(total);
    for g in &groups {
        let frames: Vec<Vec<Vec<u8>>> = (0..CODECS.len())
            .map(|k| g.raw.iter().map(|r| compress(k, r)).collect())
            .collect();
        let bytes: Vec<u64> = frames
            .iter()
            .map(|f| f.iter().map(|x| x.len() as u64).sum())
            .collect();
        let mut buf = Vec::new();
        for k in 0..3 {
            for (f, r) in frames[k].iter().zip(&g.raw) {
                decompress(k, f, r.len(), &mut buf);
                assert!(buf == *r, "{} round trip", CODECS[k]);
            }
        }
        let mut ratios = [Vec::new(), Vec::new()];
        for _ in 0..runs {
            let mut t = [0f64; 3];
            for k in 0..3 {
                let t0 = Instant::now();
                for (f, r) in frames[k].iter().zip(&g.raw) {
                    decompress(k, f, r.len(), &mut buf);
                }
                t[k] = t0.elapsed().as_secs_f64();
            }
            ratios[0].push(t[1] / t[0]);
            ratios[1].push(t[2] / t[0]);
        }
        let per = |b: u64| b as f64 / g.rows as f64;
        let cell = |r: &mut Vec<f64>| {
            let m = median(r);
            format!("{m:.2}× ({:.2}–{:.2})", r[0], r[r.len() - 1])
        };
        println!(
            "| {} | {} | {:.3} | {:.3} | {:.3} | {:.3} | {:.3} | {:.3} | {} | {} |",
            g.name,
            g.raw.len(),
            per(bytes[3]),
            per(bytes[0]),
            per(bytes[1]),
            bytes[1] as f64 / bytes[0] as f64,
            per(bytes[2]),
            bytes[2] as f64 / bytes[0] as f64,
            cell(&mut ratios[0]),
            cell(&mut ratios[1]),
        );
    }
}
