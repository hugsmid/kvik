//! Sets of positions of one generation, as sorted ranges with both ends in.

pub(crate) type Ranges = Vec<(u64, u64)>;

/// The positions of `a` not in `b`; `b` in any order.
pub(crate) fn minus(a: Ranges, b: &[(u64, u64)]) -> Ranges {
    b.iter().fold(a, |a, &(lo, hi)| {
        let mut out = Vec::with_capacity(a.len() + 1);
        for (x, y) in a {
            if hi < x || y < lo {
                out.push((x, y));
                continue;
            }
            if x < lo {
                out.push((x, lo - 1));
            }
            if hi < y {
                out.push((hi + 1, y));
            }
        }
        out
    })
}

/// The positions of `a` that a range of `b`, disjoint, holds too.
pub(crate) fn within(a: &[(u64, u64)], b: &[(u64, u64)]) -> Ranges {
    let both = |&(x, y): &(u64, u64)| {
        b.iter()
            .map(move |&(lo, hi)| (x.max(lo), y.min(hi)))
            .filter(|(p, q)| p <= q)
    };
    a.iter().flat_map(both).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_difference_and_an_intersection_make_up_the_whole() {
        let a = vec![(1, 9), (12, 20)];
        let b = [(15, 30), (1, 1), (4, 6), (9, 12)];
        assert_eq!(minus(a.clone(), &b), [(2, 3), (7, 8), (13, 14)]);
        assert_eq!(within(&a, &b), [(1, 1), (4, 6), (9, 9), (15, 20), (12, 12)]);
        assert_eq!(minus(vec![(5, u64::MAX)], &[(0, u64::MAX)]), []);
    }
}
