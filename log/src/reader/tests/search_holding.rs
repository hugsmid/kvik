//! `search_holding` against an oracle over every kind of file: readable, absent and unreadable (Q-10840).

use proptest::prelude::*;

use crate::reader::lookup_at::{search_holding, search_within};

#[derive(Clone, Copy, Debug, PartialEq)]
enum File {
    Readable,
    Absent,
    Unreadable,
}

/// The holder of `sequence` if no unreadable file might hold it, else the lowest such file.
fn oracle(sequence: u64, files: &[(File, u64)]) -> Result<Option<u64>, u64> {
    let ids = || (1u64..).zip(files);
    let holder = ids()
        .filter(|(_, (f, b))| *f == File::Readable && *b <= sequence)
        .map(|(k, _)| k)
        .last();
    let next = ids()
        .find(|(_, (f, b))| *f == File::Readable && *b > sequence)
        .map_or(u64::MAX, |(k, _)| k);
    match ids().find(|(k, (f, _))| *f == File::Unreadable && *k > holder.unwrap_or(0) && *k < next)
    {
        Some(_) => Err(0),
        None => Ok(holder),
    }
}

fn layout() -> impl Strategy<Value = Vec<(File, u64)>> {
    let file = prop_oneof![
        3 => Just(File::Readable),
        1 => Just(File::Absent),
        1 => Just(File::Unreadable),
    ];
    prop::collection::vec((file, 1u64..4), 0..12).prop_map(|v| {
        let mut base = 0;
        v.into_iter()
            .map(|(f, step)| {
                base += step;
                (f, base)
            })
            .collect()
    })
}

proptest! {
    #[test]
    fn search_holding_never_hides_a_file_that_might_hold_the_sequence_never_over_errors_and_probes_each_id_once(
        files in layout(),
        sequence in 0u64..50,
    ) {
        let mut probed = Vec::new();
        let got = search_holding(sequence, files.len() as u64, |k| {
            probed.push(k);
            match files[k as usize - 1] {
                (File::Readable, b) => Ok(Some(b)),
                (File::Absent, _) => Ok(None),
                (File::Unreadable, _) => Err(k),
            }
        });
        let want = oracle(sequence, &files);
        prop_assert_eq!(got.map_err(|_| 0), want, "{:?} probed {:?}", files, probed);
        let mut once = probed.clone();
        once.sort_unstable();
        once.dedup();
        prop_assert_eq!(once.len(), probed.len(), "{:?} probed {:?}", files, probed);
    }

    /// Q-13159: files below `low` are gone; a search given up is made again over the files a listing has.
    #[test]
    fn a_search_from_a_lower_bound_under_a_limit_answers_as_one_over_a_listing(
        files in layout(),
        gone in 0usize..6,
        limit in 0u64..12,
        sequence in 0u64..50,
    ) {
        let mut files = files;
        let gone = gone.min(files.len());
        for f in &mut files[..gone] {
            f.0 = File::Absent;
        }
        let (low, last) = (gone as u64 + 1, files.len() as u64);
        let base = |k: u64| match files[k as usize - 1] {
            (File::Readable, b) => Ok(Some(b)),
            (File::Absent, _) => Ok(None),
            (File::Unreadable, _) => Err(k),
        };
        let mut failed = 0;
        let got = search_within(sequence, (low, last), limit, |k| {
            assert!(k >= low, "{k} is below {low}");
            let b = base(k);
            failed += u64::from(!matches!(b, Ok(Some(_))));
            b
        });
        let listed: Vec<u64> = (1..=last)
            .filter(|&k| files[k as usize - 1].0 != File::Absent)
            .collect();
        let id = |i: u64| listed[i as usize - 1];
        let over_listing = search_holding(sequence, listed.len() as u64, |i| base(id(i)));
        let over_listing = over_listing.map(|k| k.map(id)).map_err(|_| 0);
        prop_assert_eq!(over_listing, oracle(sequence, &files), "{:?}", files);
        if let Ok(None) = got {
            prop_assert_eq!(failed, limit + 1, "{:?}", files);
        } else {
            prop_assert!(failed <= limit, "{:?}", files);
            let got = got.map(Option::flatten).map_err(|_| 0);
            prop_assert_eq!(got, over_listing, "{:?}", files);
        }
    }
}

#[test]
fn search_holding_fails_for_a_position_whose_next_file_up_is_unreadable_only() {
    use File::*;
    let files = [
        Readable, Readable, Readable, Readable, Unreadable, Readable, Readable, Readable,
    ];
    let files: Vec<_> = files
        .iter()
        .zip((10..).step_by(10))
        .map(|(&f, b)| (f, b))
        .collect();
    let search = |s| {
        search_holding(s, 8, |k| match files[k as usize - 1] {
            (Readable, b) => Ok(Some(b)),
            (Absent, _) => Ok(None),
            (Unreadable, _) => Err(k),
        })
    };
    assert_eq!(search(25), Ok(Some(2)));
    assert_eq!(search(45), Err(5));
    assert_eq!(search(65), Ok(Some(6)));
}
