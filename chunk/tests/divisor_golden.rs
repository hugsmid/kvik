//! Golden bodies of encoding 6, scaled delta (`docs/format-chunk.md` C.5a, C.12; `tests/golden/README.md`).
//! Regenerate only after a deliberate format change:
//! `KVIK_BLESS_GOLDEN=1 cargo test -p kvik-chunk --test divisor_golden`.

mod support;

use std::fs;
use std::path::PathBuf;

use kvik_chunk::ints::{delta_len, scaled_len};
use kvik_chunk::{Block, ColumnError, DecodeError, column, encoding, flag, value_type};
use support::*;

const T0: i64 = 1_767_225_600_000_000_000;
const SECOND: i64 = 1_000_000_000;
const MS: i64 = 1_000_000;

/// Deterministic jitter in −100 ..= 100.
fn jitter(i: usize) -> i64 {
    let x = (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32;
    (x % 201) as i64 - 100
}

fn row(i: usize, t: i64) -> Row {
    Row {
        t,
        generation: 1,
        sequence: 100 + i as u64,
        quality: 0,
        flags: 0,
        value_type: value_type::BOOL,
        value: (i / 50 % 2) as u64,
        text: None,
        changed_at: 0,
        scale: 0,
    }
}

fn ms_stamps(n: usize) -> Vec<i64> {
    (0..n)
        .map(|i| T0 + i as i64 * SECOND + jitter(i) * MS)
        .collect()
}

fn from_stamps(t: Vec<i64>) -> Block {
    block(t.into_iter().enumerate().map(|(i, t)| row(i, t)).collect())
}

fn millisecond() -> Block {
    from_stamps(ms_stamps(300))
}

/// One stamp in nanoseconds spoils its own frame only.
fn mixed_frame() -> Block {
    let mut t = ms_stamps(300);
    t[200] += 123;
    from_stamps(t)
}

/// A jump of 2^62 or more makes its frame's divisor 1, though every difference there is a multiple of 64.
fn limit() -> Block {
    let mut t = ms_stamps(300);
    t[140] += 1 << 62;
    from_stamps(t)
}

/// Differences 0, 2, 0, 2 …: scaled delta is exactly as long as delta, so delta stays.
fn tie() -> Block {
    let mut b = from_stamps(ms_stamps(9));
    b.sequence = (0..9).map(|i| 100 + 2 * (i / 2)).collect();
    b
}

/// Issue times stepping back a minute, in whole milliseconds: negative differences with `g > 1`.
fn changed_at() -> Block {
    block(
        (0..200)
            .map(|i| {
                let mut r = row(i, T0 + i as i64 * SECOND);
                r.flags = flag::HAS_CHANGED_AT;
                r.changed_at = (T0 - i as i64 * 60 * SECOND + jitter(i) * MS) as u64;
                r
            })
            .collect(),
    )
}

/// A frame in milliseconds, then a frame in whole seconds with gaps of 1 to 3 s.
fn two_frames() -> Block {
    let mut t = ms_stamps(129);
    for i in 0..128 {
        let last = t[t.len() - 1];
        t.push(last + (1 + (i * 7 % 3)) * SECOND);
    }
    from_stamps(t)
}

fn generated() -> Vec<(&'static str, Block)> {
    vec![
        ("divisor-millisecond.blk", millisecond()),
        ("divisor-mixed-frame.blk", mixed_frame()),
        ("divisor-limit.blk", limit()),
        ("divisor-tie.blk", tie()),
        ("divisor-changed-at.blk", changed_at()),
        ("divisor-two-frames.blk", two_frames()),
    ]
}

fn column_of(body: &[u8], id: u8) -> (u8, Vec<u8>) {
    let (_, enc, p) = columns(body).into_iter().find(|c| c.0 == id).unwrap();
    (enc, p.to_vec())
}

fn leb(p: &[u8], at: &mut usize) -> u64 {
    let mut v = 0u64;
    let mut shift = 0;
    loop {
        let b = p[*at];
        *at += 1;
        v |= u64::from(b & 0x7F) << shift;
        shift += 7;
        if b & 0x80 == 0 {
            return v;
        }
    }
}

/// The divisor and smallest quotient of each frame of an encoding 6 payload of `n` values.
fn frames(p: &[u8], n: usize) -> Vec<(u64, i64)> {
    let mut at = 8;
    let mut left = n - 1;
    let mut out = Vec::new();
    while left > 0 {
        let g = leb(p, &mut at);
        let z = leb(p, &mut at);
        let w = usize::from(p[at]);
        at += 1;
        let m = left.min(128);
        at += (m * w).div_ceil(8);
        out.push((g, ((z >> 1) as i64) ^ -((z & 1) as i64)));
        left -= m;
    }
    assert_eq!(at, p.len());
    out
}

fn proper_divisor() -> Vec<u8> {
    let b = millisecond();
    with_column_payload(
        &b.encode().unwrap(),
        column::T,
        encoding::SCALED_DELTA,
        &scaled_with(&b.t, |g| g / 2),
    )
}

fn zero_divisor() -> Vec<u8> {
    let b = millisecond();
    with_column_payload(
        &b.encode().unwrap(),
        column::T,
        encoding::SCALED_DELTA,
        &scaled_with(&b.t, |_| 0),
    )
}

fn hand_built() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("divisor-proper.blk", proper_divisor()),
        ("divisor-zero.blk", zero_divisor()),
    ]
}

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden")
}

fn read(name: &str) -> Vec<u8> {
    fs::read(dir().join(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
}

#[test]
fn divisor_golden_bodies_are_canonical_and_what_the_encoder_writes() {
    let bless = std::env::var_os("KVIK_BLESS_GOLDEN").is_some();
    if bless {
        for (name, b) in generated() {
            fs::write(dir().join(name), b.encode().unwrap()).unwrap();
        }
        for (name, bytes) in hand_built() {
            fs::write(dir().join(name), bytes).unwrap();
        }
    }
    for (name, b) in generated() {
        let file = read(name);
        assert_eq!(Block::decode(&file).as_ref(), Ok(&b), "{name}");
        assert_eq!(Block::decode_canonical(&file).as_ref(), Ok(&b), "{name}");
        assert_eq!(b.encode().unwrap(), file, "{name}");
    }
    for (name, bytes) in hand_built() {
        assert_eq!(read(name), bytes, "{name}");
    }
}

#[test]
fn millisecond_stamps_take_encoding_6_with_a_millisecond_divisor() {
    let body = read("divisor-millisecond.blk");
    let (enc, p) = column_of(&body, column::T);
    assert_eq!(enc, encoding::SCALED_DELTA);
    let f = frames(&p, 300);
    assert!(
        f.iter()
            .all(|&(g, m)| g == MS as u64 && (800..1_000).contains(&m)),
        "{f:?}"
    );
    assert_eq!(column_of(&body, column::SEQUENCE).0, encoding::DELTA);
}

#[test]
fn a_nanosecond_stamp_spoils_only_its_own_frame() {
    let (enc, p) = column_of(&read("divisor-mixed-frame.blk"), column::T);
    assert_eq!(enc, encoding::SCALED_DELTA);
    let g: Vec<u64> = frames(&p, 300).iter().map(|f| f.0).collect();
    assert_eq!(g, [MS as u64, 1, MS as u64]);
}

#[test]
fn a_difference_of_2_pow_62_makes_its_frame_divisor_1() {
    let b = limit();
    let d: Vec<i64> = b.t[129..257].windows(2).map(|w| w[1] - w[0]).collect();
    assert!(d.iter().all(|x| x % 64 == 0));
    let (enc, p) = column_of(&read("divisor-limit.blk"), column::T);
    assert_eq!(enc, encoding::SCALED_DELTA);
    let g: Vec<u64> = frames(&p, 300).iter().map(|f| f.0).collect();
    assert_eq!(g, [MS as u64, 1, MS as u64]);
}

#[test]
fn a_tie_between_delta_and_scaled_delta_stays_delta() {
    let b = tie();
    let seq: Vec<i64> = b.sequence.iter().map(|&s| s as i64).collect();
    assert_eq!(scaled_len(&seq), delta_len(&seq));
    assert!(delta_len(&seq) < seq.len() * 8);
    assert_eq!(
        column_of(&read("divisor-tie.blk"), column::SEQUENCE).0,
        encoding::DELTA
    );
}

#[test]
fn falling_changed_at_takes_a_negative_quotient_and_a_divisor_above_1() {
    let (enc, p) = column_of(&read("divisor-changed-at.blk"), column::CHANGED_AT);
    assert_eq!(enc, encoding::SCALED_DELTA);
    let f = frames(&p, 200);
    assert!(f.iter().all(|&(g, m)| g == MS as u64 && m < 0), "{f:?}");
}

#[test]
fn two_frames_carry_their_own_divisors() {
    let (enc, p) = column_of(&read("divisor-two-frames.blk"), column::T);
    assert_eq!(enc, encoding::SCALED_DELTA);
    let f = frames(&p, 257);
    assert_eq!((f[0].0, f[1]), (MS as u64, (SECOND as u64, 1)));
}

#[test]
fn a_proper_divisor_is_valid_and_not_canonical() {
    let file = read("divisor-proper.blk");
    let (_, p) = column_of(&file, column::T);
    assert!(frames(&p, 300).iter().all(|f| f.0 == MS as u64 / 2));
    assert_eq!(Block::decode(&file), Ok(millisecond()));
    assert_eq!(
        Block::decode_canonical(&file),
        Err(DecodeError::NonCanonical)
    );
}

#[test]
fn a_zero_divisor_is_refused() {
    assert_eq!(
        Block::decode(&read("divisor-zero.blk")),
        Err(DecodeError::Column {
            column: column::T,
            error: ColumnError::Divisor
        })
    );
}

#[test]
fn versioned_golden_takes_encoding_6_and_its_delta_body_stays_valid() {
    let now = read("versioned.blk");
    assert_eq!(column_of(&now, column::T).0, encoding::SCALED_DELTA);
    assert_eq!(
        column_of(&now, column::CHANGED_AT).0,
        encoding::SCALED_DELTA
    );
    let old = read("versioned-delta.blk");
    assert_eq!(column_of(&old, column::T).0, encoding::DELTA);
    assert_eq!(column_of(&old, column::CHANGED_AT).0, encoding::DELTA);
    let rows = Block::decode(&now).unwrap();
    assert_eq!(Block::decode(&old), Ok(rows));
    assert_eq!(
        Block::decode_canonical(&old),
        Err(DecodeError::NonCanonical)
    );
}

#[test]
fn nanosecond_stamps_keep_delta_byte_for_byte() {
    let b = from_stamps(
        (0..300)
            .map(|i| T0 + i as i64 * SECOND + jitter(i) * 1_009)
            .collect(),
    );
    let (enc, p) = column_of(&b.encode().unwrap(), column::T);
    assert_eq!(enc, encoding::DELTA);
    assert_eq!(p, kvik_chunk::ints::encode_delta(&b.t));
}

/// Wide even differences, so that a divisor of 2 saves one bit a value: values of `n` rows and the three lengths.
fn wide_even(n: usize, k: i64) -> (Block, [usize; 3]) {
    let t: Vec<i64> = (0..n as i64)
        .map(|i| {
            if i % 2 == 1 {
                (1 << 62) - 2 - 2 * i * k
            } else {
                2 * i
            }
        })
        .collect();
    let lens = [t.len() * 8, delta_len(&t), scaled_len(&t)];
    (from_stamps(t), lens)
}

#[test]
fn scaled_delta_shorter_than_delta_but_not_than_plain_leaves_plain() {
    let (b, [plain, delta, scaled]) = (2..200)
        .flat_map(|n| (1..50).map(move |k| wide_even(n, k)))
        .find(|(_, [p, d, s])| s < d && s > p)
        .expect("a shape exists");
    assert!(scaled < delta && scaled > plain);
    assert_eq!(
        column_of(&b.encode().unwrap(), column::T).0,
        encoding::PLAIN
    );
}

#[test]
fn scaled_delta_as_long_as_plain_leaves_plain() {
    let (b, [plain, delta, scaled]) = (2..200)
        .flat_map(|n| (1..50).map(move |k| wide_even(n, k)))
        .find(|(_, [p, d, s])| s < d && s == p)
        .expect("a shape exists");
    assert!(scaled < delta && scaled == plain);
    assert_eq!(
        column_of(&b.encode().unwrap(), column::T).0,
        encoding::PLAIN
    );
}
