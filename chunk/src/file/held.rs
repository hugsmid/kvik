//! Which positions of a batch a canonical check has seen, in memory bounded by the rows of the file and not by the
//! range of sequences a commit-times row names (Q-13042).

use std::collections::HashSet;

/// The widest batch held as bits: 128 KiB of them, 16 times the entries one call may emit.
const BITS: u64 = 1 << 20;

/// The sequences of one batch held so far, by distance from its first.
#[derive(Clone, Debug)]
pub(super) enum Held {
    /// A bit for each sequence; allocated at the first.
    Bits(Vec<u64>),
    /// A batch wider than [`BITS`].
    Few(HashSet<u64>),
}

impl Held {
    /// Nothing held of a batch whose last sequence is `span` above its first.
    pub(super) fn new(span: u64) -> Self {
        if span < BITS {
            Held::Bits(Vec::new())
        } else {
            Held::Few(HashSet::new())
        }
    }

    /// Holds the sequence `k` above the first of a batch of `span`; `false` if it is held already.
    pub(super) fn insert(&mut self, k: u64, span: u64) -> bool {
        match self {
            Held::Bits(b) => {
                if b.is_empty() {
                    *b = vec![0; (span / 64) as usize + 1];
                }
                let (word, bit) = (&mut b[(k / 64) as usize], 1u64 << (k % 64));
                let free = *word & bit == 0;
                *word |= bit;
                free
            }
            Held::Few(s) => s.insert(k),
        }
    }

    /// Bytes it holds in memory.
    pub(super) fn bytes(&self) -> u64 {
        match self {
            Held::Bits(b) => 8 * b.capacity() as u64,
            // A table of 8-byte keys at 7/8 load with a control byte each.
            Held::Few(s) => 11 * s.capacity() as u64,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_batch_of_any_span_holds_each_sequence_once_in_memory_its_rows_bound() {
        for span in [0, 63, 64, BITS - 1, BITS, 1 << 50, u64::MAX] {
            let mut h = Held::new(span);
            let mut ks = vec![0, span / 2, span];
            ks.dedup();
            for k in &ks {
                assert!(h.insert(*k, span), "{k} of {span}");
            }
            for k in &ks {
                assert!(!h.insert(*k, span), "{k} of {span} is held twice");
            }
            assert!(h.bytes() <= BITS / 8, "{span}: {} bytes", h.bytes());
        }
    }
}
