//! The length a segment is created at ahead of use (`format.md` A.4 Creation, Q-3523, Q-3600): four times what the
//! last segment taken out of use received over one `seal_interval`, at least [`SEGMENT_FLOOR`] and at most
//! `segment_size`, a multiple of 4,096.

use std::time::Duration;

/// The shortest segment created ahead of use, where `segment_size` is not shorter (Q-3523).
pub const SEGMENT_FLOOR: u64 = 4 << 20;

/// What the segment last taken out of use received: its bytes after the header, and how long it was in use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Filled {
    /// Bytes written after its header.
    pub bytes: u64,
    /// Its time in use.
    pub in_use: Duration,
}

/// The created length for the next segment (Q-3600 (a)); with nothing measured, `segment_size`.
pub fn created_len(segment_size: u64, seal_interval: Duration, filled: Option<Filled>) -> u64 {
    let Some(f) = filled.filter(|f| !f.in_use.is_zero()) else {
        return segment_size;
    };
    let floor = SEGMENT_FLOOR.min(segment_size);
    let need = (u128::from(f.bytes) * 4 * seal_interval.as_nanos()) / f.in_use.as_nanos();
    let need = u64::try_from(need).unwrap_or(u64::MAX).max(floor);
    // A multiple of 4,096 unless `segment_size` itself is not (relaxed test limits only).
    need.checked_next_multiple_of(4096)
        .unwrap_or(u64::MAX)
        .min(segment_size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const MIB: u64 = 1 << 20;
    const S: Duration = Duration::from_secs(300);

    fn f(bytes: u64, secs: u64) -> Option<Filled> {
        Some(Filled {
            bytes,
            in_use: Duration::from_secs(secs),
        })
    }

    #[test]
    fn nothing_measured_or_no_time_in_use_gives_segment_size() {
        assert_eq!(created_len(64 * MIB, S, None), 64 * MIB);
        assert_eq!(created_len(64 * MIB, S, f(MIB, 0)), 64 * MIB);
    }

    #[test]
    fn the_home_load_gets_the_floor_and_a_bulk_load_segment_size() {
        assert_eq!(
            created_len(64 * MIB, S, f(2 * MIB + 100_000, 300)),
            8_790_016
        );
        assert_eq!(created_len(64 * MIB, S, f(MIB / 2, 300)), 4 * MIB);
        assert_eq!(created_len(64 * MIB, S, f(0, 300)), 4 * MIB);
        assert_eq!(created_len(64 * MIB, S, f(64 * MIB, 10)), 64 * MIB);
    }

    #[test]
    fn four_times_the_rate_scaled_to_the_seal_interval_rounded_up_to_4096() {
        assert_eq!(created_len(64 * MIB, S, f(3 * MIB, 600)), 6 * MIB);
        assert_eq!(created_len(64 * MIB, S, f(2 * MIB, 150)), 16 * MIB);
        assert_eq!(created_len(64 * MIB, S, f(MIB + 1, 300)), 4 * MIB + 4096);
    }

    #[test]
    fn a_segment_size_below_the_floor_is_the_length() {
        assert_eq!(created_len(64 << 10, S, f(0, 300)), 64 << 10);
        assert_eq!(created_len(4104, S, f(0, 300)), 4104);
    }

    proptest! {
        // Within [floor, segment_size], a multiple of 4,096, and at most four times
        // the measured bytes (scaled to one seal interval) plus two floors.
        #[test]
        fn created_len_is_within_its_bounds(
            pages in 4096u64..=262_144,
            bytes in prop_oneof![0u64..=4 * MIB, 0u64..=u64::MAX / 2],
            in_use_ms in 1u64..=4_000_000,
            seal_ms in 1u64..=4_000_000,
        ) {
            let segment_size = pages * 4096;
            let seal = Duration::from_millis(seal_ms);
            let in_use = Duration::from_millis(in_use_ms);
            let len = created_len(segment_size, seal, Some(Filled { bytes, in_use }));
            let floor = SEGMENT_FLOOR.min(segment_size);
            prop_assert!(len >= floor && len <= segment_size);
            prop_assert_eq!(len % 4096, 0);
            let scaled = u128::from(bytes) * 4 * u128::from(seal_ms) / u128::from(in_use_ms);
            prop_assert!(u128::from(len) <= scaled + 2 * u128::from(floor));
        }
    }
}
