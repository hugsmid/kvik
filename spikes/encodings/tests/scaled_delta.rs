//! The size check of encoding 6, scaled delta (`docs/format-chunk.md` C.5a, Q-3614): `kvik-chunk` blocks of
//! one-second series with ±100 ms jitter in whole milliseconds, in whole seconds and in nanoseconds. Prints bytes a
//! row with `cargo test -p encodings --test scaled_delta -- --nocapture`.

use kvik_chunk::{Block, column, encoding, value_type};

const START: i64 = 1_767_225_600_000_000_000;
const SECOND: i64 = 1_000_000_000;
const SERIES: usize = 38;
const SECONDS: usize = 6 * 3600;
const ROWS: usize = 4096;
/// Block header and directory record per block, as `docs/measurements/6.1-encodings.md` counts them.
const PER_BLOCK: usize = 48;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> i64 {
        (self.next() % n) as i64
    }
}

/// One reading: series, stamp, value word.
type Reading = (usize, i64, u64);

/// `SERIES` one-second series, each with its own phase; the jitter of each stamp is `jitter(rng)`.
fn readings(jitter: impl Fn(&mut Rng) -> i64) -> Vec<Reading> {
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    let mut out = Vec::with_capacity(SERIES * SECONDS);
    for s in 0..SERIES {
        let phase = rng.below(1_000) * 1_000_000;
        let mut centi = 2_000i64;
        for i in 0..SECONDS {
            if rng.below(10) == 0 {
                centi += rng.below(3) - 1;
            }
            let t = START + i as i64 * SECOND + phase + jitter(&mut rng);
            out.push((s, t, (centi as f64 / 100.0).to_bits()));
        }
    }
    out
}

struct Sizes {
    rows: usize,
    t: usize,
    total: usize,
    t_encodings: Vec<u8>,
    any_scaled: bool,
}

fn column_of(body: &[u8], id: u8) -> Option<(u8, usize)> {
    let mut at = 3;
    for _ in 0..body[2] {
        let (c, enc) = (body[at], body[at + 1]);
        at += 2;
        let (mut len, mut shift) = (0usize, 0);
        loop {
            let b = body[at];
            at += 1;
            len |= usize::from(b & 0x7F) << shift;
            shift += 7;
            if b & 0x80 == 0 {
                break;
            }
        }
        if c == id {
            return Some((enc, len));
        }
    }
    None
}

/// Sequence is the arrival order over all series; each series' rows are sorted by `t` and cut into blocks.
fn measure(mut all: Vec<Reading>) -> Sizes {
    all.sort_by_key(|r| r.1);
    let mut per: Vec<Vec<(i64, u64, u64)>> = vec![Vec::new(); SERIES];
    for (seq, (s, t, v)) in all.into_iter().enumerate() {
        per[s].push((t, seq as u64, v));
    }
    let mut z = Sizes {
        rows: 0,
        t: 0,
        total: 0,
        t_encodings: Vec::new(),
        any_scaled: false,
    };
    for rows in &per {
        for chunk in rows.chunks(ROWS) {
            let n = chunk.len();
            let b = Block {
                t: chunk.iter().map(|r| r.0).collect(),
                generation: vec![1; n],
                sequence: chunk.iter().map(|r| r.1).collect(),
                quality: vec![0; n],
                flags: vec![0; n],
                value_type: vec![value_type::F64; n],
                value: chunk.iter().map(|r| r.2).collect(),
                heap: Vec::new(),
                changed_at: vec![0; n],
                scale: vec![0; n],
            };
            let body = b.encode().unwrap();
            let (enc, t) = column_of(&body, column::T).unwrap();
            z.rows += n;
            z.t += t;
            z.total += body.len() + PER_BLOCK;
            z.t_encodings.push(enc);
            z.any_scaled |= [column::T, column::SEQUENCE]
                .iter()
                .any(|&c| column_of(&body, c).unwrap().0 == encoding::SCALED_DELTA);
        }
    }
    z.t_encodings.sort_unstable();
    z.t_encodings.dedup();
    z
}

fn report(name: &str, z: &Sizes) {
    println!(
        "{name}: {} rows, t {:.3} bytes a row, whole block {:.3} bytes a row, t encodings {:?}",
        z.rows,
        z.t as f64 / z.rows as f64,
        z.total as f64 / z.rows as f64,
        z.t_encodings
    );
}

#[test]
fn millisecond_stamps_take_scaled_delta_at_most_1_21_bytes_a_row() {
    let z = measure(readings(|r| (r.below(201) - 100) * 1_000_000));
    report("milliseconds, ±100 ms", &z);
    assert_eq!(z.t_encodings, [encoding::SCALED_DELTA]);
    assert!(z.t as f64 / z.rows as f64 <= 1.21);
}

#[test]
fn nanosecond_stamps_keep_today_s_encodings() {
    let z = measure(readings(|r| r.below(200_000_001) - 100_000_000));
    report("nanoseconds, ±100 ms", &z);
    assert_eq!(z.t_encodings, [encoding::DELTA]);
    assert!(!z.any_scaled);
}

#[test]
fn whole_second_stamps_are_on_record() {
    let z = measure(readings(|_| 0));
    report("whole seconds, regular", &z);
    assert_eq!(z.t_encodings, [encoding::DELTA]);
}
