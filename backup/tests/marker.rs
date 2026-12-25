//! Properties of the last-uploaded marker (`format.md` A.17; Q-614): the summary built record by record reads what
//! `plan::records_to_read` reads over the same records, every summary of a record list round-trips through the
//! format, no bytes make decoding panic, and the latest marker is found whatever the listing shows and however it
//! pages.

use std::collections::BTreeSet;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use kvik_backup::envelope::Envelope;
use kvik_backup::fake::{MemSink, TestEnvelope, block_on};
use kvik_backup::keys::Keys;
use kvik_backup::marker::{Latest, MARKER_LEN, Marker, Summary, latest};
use kvik_backup::plan::records_to_read;
use kvik_files::record::{Body, Rebuild, Record};
use kvik_sink_api::{BackupSink, ListPage, SinkFuture, Stored};
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;

/// What one record of a generation's uploaded list is.
#[derive(Clone, Copy, Debug)]
enum Kind {
    Plain,
    Empty,
    Opens,
    Carried,
}

fn records() -> impl Strategy<Value = Vec<Record>> {
    let kind = prop_oneof![
        3 => Just(Kind::Plain),
        2 => Just(Kind::Empty),
        1 => Just(Kind::Opens),
        2 => Just(Kind::Carried),
    ];
    prop::collection::vec((1u64..5, kind), 1..40).prop_map(|v| {
        let mut epoch = 0;
        v.into_iter()
            .map(|(step, k)| {
                epoch += step;
                let r = Record::new(epoch, 0, 1, Body::Empty);
                match k {
                    Kind::Plain => Record {
                        body: Body::Rebuild(Rebuild::default()),
                        old_epoch: Some(1),
                        ..r
                    },
                    Kind::Empty => r,
                    Kind::Opens => Record {
                        body: Body::Rebuild(Rebuild::default()),
                        ..r
                    },
                    Kind::Carried => Record {
                        old_epoch: Some(1),
                        ..r
                    },
                }
            })
            .collect()
    })
}

/// A bucket whose listings leave out `hidden` and return at most `page` keys at a time, and which counts its calls.
struct Paged {
    inner: MemSink,
    hidden: BTreeSet<String>,
    page: usize,
    gets: AtomicU64,
    stats: AtomicU64,
}

impl BackupSink for Paged {
    fn put<'a>(&'a self, key: &'a str, b: Arc<[u8]>, sha: [u8; 32]) -> SinkFuture<'a, Stored> {
        self.inner.put(key, b, sha)
    }
    fn stat<'a>(&'a self, key: &'a str) -> SinkFuture<'a, Option<Stored>> {
        self.stats.fetch_add(1, Ordering::Relaxed);
        self.inner.stat(key)
    }
    fn get<'a>(&'a self, key: &'a str, r: Option<Range<u64>>) -> SinkFuture<'a, Vec<u8>> {
        self.gets.fetch_add(1, Ordering::Relaxed);
        self.inner.get(key, r)
    }
    fn list<'a>(&'a self, prefix: &'a str, after: Option<&'a str>) -> SinkFuture<'a, ListPage> {
        let r = block_on(self.inner.list(prefix, None)).map(|p| {
            let keys: Vec<String> = p
                .keys
                .into_iter()
                .filter(|k| !self.hidden.contains(k) && after.is_none_or(|a| k.as_str() > a))
                .collect();
            let more = keys.len() > self.page;
            ListPage::new(keys.into_iter().take(self.page).collect(), more)
        });
        Box::pin(async move { r })
    }
}

const ID: [u8; 16] = [3; 16];
const KEY: [u8; 32] = [7; 32];

fn put_marker(sink: &MemSink, generation: u32, sequence: u64) {
    let key = Keys::new(ID).marker(generation, sequence);
    let summary = Summary {
        epoch: sequence,
        open: 1,
        read: None,
    };
    let m = Marker {
        generation,
        sequence,
        summary,
    };
    let sealed = TestEnvelope::new(KEY).seal(&key, &m.encode()).unwrap();
    sink.set(&key, &sealed);
}

/// `n` markers of generation 1, with objects that do not open at `unreadable`, and one marker of generation 2.
fn markers(n: u64, unreadable: &BTreeSet<u64>, hidden: impl Fn(u64) -> bool, page: usize) -> Paged {
    let keys = Keys::new(ID);
    let inner = MemSink::new();
    for s in 1..=n {
        put_marker(&inner, 1, s);
    }
    for s in unreadable {
        inner.set(&keys.marker(1, *s), b"m");
    }
    put_marker(&inner, 2, n + 5);
    let hidden = (1..=n)
        .filter(|s| hidden(*s))
        .map(|s| keys.marker(1, s))
        .collect();
    Paged {
        inner,
        hidden,
        page,
        gets: AtomicU64::new(0),
        stats: AtomicU64::new(0),
    }
}

fn found(sink: &Paged) -> Latest {
    block_on(latest(sink, &TestEnvelope::new(KEY), &Keys::new(ID), 1)).unwrap()
}

/// What `latest` returns for `n` markers that all open: the last, found with one `get` for the latest listed and one
/// for the latest hidden above it.
fn is_the_last(sink: &Paged, n: u64) -> Result<(), TestCaseError> {
    let l = found(sink);
    prop_assert_eq!(l.readable.map_or(0, |m| m.sequence), n);
    prop_assert_eq!((l.passed_over, l.next), (vec![], n + 1));
    prop_assert!(sink.gets.load(Ordering::Relaxed) <= 2);
    prop_assert!(sink.stats.load(Ordering::Relaxed) <= n + 1);
    Ok(())
}

#[test]
fn the_latest_of_many_markers_is_found_across_listing_pages_of_a_thousand() {
    let none = BTreeSet::new();
    for (n, hide_from) in [
        (2_500, u64::MAX),
        (2_500, 1_001),
        (1_000, 1),
        (1_001, 990),
        (0, 1),
    ] {
        let sink = markers(n, &none, |s| s >= hide_from, 1_000);
        is_the_last(&sink, n).unwrap_or_else(|e| panic!("{n} {hide_from}: {e}"));
    }
}

/// Sequences near the series, anywhere, and at the end of the range.
fn sequences() -> impl Strategy<Value = BTreeSet<u64>> {
    let one = prop_oneof![3 => 1u64..=320, 1 => 1u64.., 1 => u64::MAX - 3..=u64::MAX];
    prop::collection::btree_set(one, 0..12)
}

proptest! {
    #[test]
    fn the_latest_marker_is_found_whatever_the_listing_hides_and_however_it_pages(
        n in 0u64..300,
        hidden in prop::collection::vec(any::<bool>(), 300),
        page in 1usize..20,
    ) {
        is_the_last(&markers(n, &BTreeSet::new(), |s| hidden[s as usize - 1], page), n)?;
    }

    /// Q-13037, Q-13166.
    #[test]
    fn unreadable_objects_at_any_sequence_cost_one_get_each_and_the_latest_readable_marker_is_found(
        n in 0u64..300,
        unreadable in sequences(),
        hidden in prop::collection::vec(any::<bool>(), 300),
        page in 1usize..20,
    ) {
        let hides = |s: u64| s <= n && hidden[s as usize - 1];
        let sink = markers(n, &unreadable, hides, page);
        let l = found(&sink);
        let want = (1..=n).rev().find(|s| !unreadable.contains(s));
        prop_assert_eq!(l.readable.map(|m| m.sequence), want);
        let want = want.unwrap_or(0);
        let above: Vec<u64> = unreadable.iter().rev().copied().filter(|s| *s > want).collect();
        let over: Vec<u64> = l.passed_over.iter().map(|(s, _)| *s).collect();
        prop_assert_eq!(&over, &above);
        let free = (want + 1..).find(|s| !unreadable.contains(s));
        prop_assert_eq!(Some(l.next), free);
        let objects = (1..=n).chain(unreadable.iter().copied()).collect::<BTreeSet<_>>().len() as u64;
        prop_assert!(sink.gets.load(Ordering::Relaxed) <= objects);
        prop_assert!(sink.stats.load(Ordering::Relaxed) <= objects + 1);
    }

    #[test]
    fn the_summary_record_by_record_reads_what_records_to_read_reads(v in records()) {
        let read = records_to_read(&v);
        let want = read.first().zip(read.last()).map(|(f, l)| (f.epoch, l.epoch));
        let s = Summary::of(&v);
        prop_assert_eq!(s.read, want);
        prop_assert_eq!(s.epoch, v.last().unwrap().epoch);
        for i in 0..v.len() {
            let mut again = Summary::of(&v[..i]);
            for r in &v[..i] {
                again.apply(r);
            }
            prop_assert_eq!(again, Summary::of(&v[..i]));
        }
    }

    #[test]
    fn every_summary_of_a_record_list_round_trips_through_the_format(
        v in records(),
        generation in any::<u32>(),
        sequence in 1u64..,
    ) {
        let m = Marker { generation, sequence, summary: Summary::of(&v) };
        let b = m.encode();
        prop_assert_eq!(b.len(), MARKER_LEN);
        prop_assert_eq!(Marker::decode(&b), Ok(m));
    }

    #[test]
    fn decoding_any_bytes_or_a_mutated_marker_never_panics(
        bytes in prop::collection::vec(any::<u8>(), 0..80),
        v in records(),
        at in 0usize..MARKER_LEN,
        bit in 0u8..8,
    ) {
        let _ = Marker::decode(&bytes);
        let mut b = Marker { generation: 1, sequence: 1, summary: Summary::of(&v) }.encode();
        b[at] ^= 1 << bit;
        prop_assert!(Marker::decode(&b).is_err());
    }
}
