//! A region lost between a lookup that returned its facts and the scan that notes them is in no node (Q-13775 item 5).

use std::sync::atomic::AtomicUsize;

use super::again::{assert_day, seeded_above, settle};
use super::queries::{open_unscanned, two_lost};
use super::*;
use crate::durable::tree::tests::a_find;

/// Runs `then` after the first lookup of `r` from now on, before the facts it returned are noted. Gives the count of
/// lookups.
fn after_first(r: &DurableReader, then: impl Fn() + Send + 'static) -> Arc<AtomicUsize> {
    let calls = Arc::new(AtomicUsize::new(0));
    let n = calls.clone();
    *r.after_lookup.0.lock().unwrap() = Some(Box::new(move || {
        if n.fetch_add(1, Ordering::SeqCst) == 0 {
            then();
        }
    }));
    calls
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Scan {
    /// The region reads whole throughout.
    Whole,
    MeetsTheLoss,
    Fails,
}

#[test]
fn a_region_lost_before_the_jobs_lookup_of_it_is_noted_is_in_no_node_and_costs_no_discard() {
    for scan in [Scan::Whole, Scan::MeetsTheLoss, Scan::Fails] {
        let (mut st, region, boot) = seeded_above(&format!("doubted-{scan:?}"));
        let old = root(&st);
        open_unscanned(&mut st, boot);
        let r = st.w.reader().unwrap();
        let (fs, dir) = (st.fs.clone(), st.dir.clone());
        let lookups = after_first(&r, move || {
            if scan != Scan::Whole {
                region.lost(&fs, &dir);
            }
            if scan == Scan::Fails {
                fs.fail_opens(Some(kvik_log::store::MARK));
            }
        });
        // The quarter-hour of the region's first fact.
        st.emit(Intent::Normal, &[(4 * 3_600 - 60, Some(6.0))]);
        let first = st.w.settle_store();
        assert!(first.is_ok() || scan == Scan::Fails, "{first:?}");
        st.fs.fail_opens(None);
        settle(&st);
        *r.after_lookup.0.lock().unwrap() = None;
        assert!(lookups.load(Ordering::SeqCst) > 1, "{scan:?}: read again");
        let now = root(&st);
        if scan == Scan::Whole {
            // The first lookup did return the region's facts.
            assert!(now.floor > old.floor && now.lost == 0, "{now:?}");
        } else {
            assert_eq!((now.floor, now.lost), (old.floor, old.lost), "{scan:?}");
            assert!(now.checkpoint > old.checkpoint);
        }
        let count = if scan == Scan::Whole { "104" } else { "102" };
        let count = format!("count: {count}");
        let facts = assert_day(&st, true, &format!("{scan:?}"));
        assert!(facts[0].contains(&count), "{scan:?}: {}", facts[0]);
        st.w.shutdown().unwrap();
        st.w = open(&st, boot);
        step(&st, Duration::ZERO);
        settle(&st);
        let facts = assert_day(&st, true, &format!("{scan:?}, the next start"));
        assert!(facts[0].contains(&count), "{scan:?}: {}", facts[0]);
        st.w.shutdown().unwrap();
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Lost {
    Never,
    BeforeTheLookup,
    AfterIt,
}

/// The first fact not noted lies in a batch the scan finds, whose hold is no change: a withdrawal told of it.
#[test]
fn a_lookup_is_doubted_for_any_fact_of_the_range_that_was_lost_before_the_scan() {
    for lost in [Lost::Never, Lost::BeforeTheLookup, Lost::AfterIt] {
        let (st, [later, earlier], _) = two_lost(&format!("doubted-told-{lost:?}"));
        for region in [&later, &earlier] {
            region.reads_whole(&st.fs, &st.dir);
        }
        let r = reader(&st);
        let v = r.snapshot().unwrap();
        let latch = r.latch();
        let (first, last) = earlier.of_batch;
        latch.note(&[a_find(first.generation, first.sequence, last.sequence)]);
        latch.withdraw(1);
        if lost == Lost::BeforeTheLookup {
            later.lost(&st.fs, &st.dir);
        }
        let (fs, dir) = (st.fs.clone(), st.dir.clone());
        let position = later.of_batch.0;
        after_first(&r, move || {
            if lost == Lost::AfterIt {
                later.lost(&fs, &dir);
            }
        });
        let doubted = latch.reads_doubted();
        let wanted = [kvik_log::reader::Wanted {
            series_id: st.id.0,
            from: i64::MIN,
            to: i64::MAX,
        }];
        let got = r.lookup_within(&v, &wanted, Default::default()).unwrap();
        let has = |p| got.0.iter().flatten().any(|f| f.position == p);
        assert!(has(first) && has(last));
        assert_eq!(has(position), lost != Lost::BeforeTheLookup);
        let doubts = latch.reads_doubted() - doubted;
        assert_eq!(doubts, u64::from(lost == Lost::AfterIt), "{lost:?}");
        r.end(v).unwrap();
    }
}
