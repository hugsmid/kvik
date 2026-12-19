//! The release check's test rig: segments 1 to 3 compacted into one holder, every precondition met for segment 1.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use kvik_files::catalogue::Catalogue;
use kvik_files::damage::Damaged;
use kvik_files::desc::{FileClass, FileRef};
use kvik_files::record::{Body, Publish, Record};
use kvik_files::release::{
    Clocks, Evidence, Facts, Held, ReadBack, Release, Rules, open_log_loss, release_check,
};

use super::*;

pub const DAY: i64 = 86_400_000_000_000;
pub const WEEK: Duration = Duration::from_secs(7 * 86_400);
pub const PUBLISHED_AT: i64 = 10 * DAY;

pub struct Case {
    pub c: Catalogue,
    pub local: BTreeSet<u64>,
    pub written_at: BTreeMap<u64, i64>,
    pub damaged: BTreeSet<FileRef>,
    pub evidence: Evidence,
    pub clocks: Clocks,
    pub rules: Rules,
    pub expected: u64,
    pub manifest_held: bool,
    pub seed: Option<u64>,
    pub has_labels: bool,
    pub labels_through: Option<u64>,
    pub backup: Option<kvik_files::release::Backup>,
}

pub fn holder() -> kvik_files::desc::FileDescription {
    compacted(100, FileClass::Current, (1, 20), &[seg_ref(1), seg_ref(2)])
}

/// Segments 1 to 3 of generation 0, 1 and 2 compacted into one file; every precondition met for segment 1.
pub fn case() -> Case {
    let segs = vec![segment(1, 1, 10), segment(2, 11, 20), segment(3, 21, 30)];
    let h = holder();
    let publish = Publish {
        left_out: Vec::new(),
        published: vec![h.clone()],
        retired: vec![],
        layouts: vec![layout_of(&h)],
    };
    let c = Catalogue::replay(&[
        Record::new(1, 0, DAY, Body::Sealed(segs)),
        Record::new(2, 0, PUBLISHED_AT, Body::Publish(publish)),
    ])
    .unwrap();
    let key = (h.file_ref(), h.hash);
    let now = PUBLISHED_AT + 8 * DAY;
    let mut evidence = Evidence::default();
    evidence.at_publish.insert(key);
    evidence.device.insert(
        key,
        ReadBack {
            started_at: now - DAY / 2,
            cache_dropped: true,
            matched: true,
        },
    );
    Case {
        c,
        local: BTreeSet::from([1, 2, 3]),
        written_at: BTreeMap::from([(2, PUBLISHED_AT)]),
        damaged: BTreeSet::new(),
        evidence,
        clocks: Clocks {
            now,
            synchronised: true,
            since_start: Duration::from_secs(7200),
        },
        rules: Rules {
            release_after: Some(WEEK),
            grace: Duration::from_secs(3600),
        },
        expected: 20,
        manifest_held: false,
        seed: Some(30),
        backup: None,
        has_labels: false,
        labels_through: None,
    }
}

pub fn check(k: &Case, segment: u64) -> Result<(u32, u64), Held> {
    check_in(k, 0, segment)
}

pub fn check_in(k: &Case, generation: u32, segment: u64) -> Result<(u32, u64), Held> {
    release_in(k, generation, segment).map(|r| r.segment())
}

pub fn release_in(k: &Case, generation: u32, segment: u64) -> Result<Release, Held> {
    let damaged = Damaged::of(k.damaged.iter().copied(), &k.c);
    let seg = FileRef {
        kind: kvik_files::desc::kind::LOG_SEGMENT,
        file_id: segment,
    };
    let open_loss =
        k.c.file(seg)
            .and_then(|s| s.description.range)
            .and_then(|r| open_log_loss(&k.c, segment, r));
    let f = Facts {
        segment: (generation, segment),
        last_commit: DAY,
        local: &k.local,
        written_at: &k.written_at,
        expected_positions: k.expected,
        damaged: &damaged,
        manifest_held: k.manifest_held,
        open_loss,
        seed_through: k.seed,
        backup: k.backup,
        has_labels: k.has_labels,
        labels_through: k.labels_through,
    };
    release_check(&k.c, &f, &k.evidence, k.clocks, k.rules)
}

pub fn device(k: &mut Case) -> &mut ReadBack {
    k.evidence
        .device
        .get_mut(&(holder().file_ref(), holder().hash))
        .unwrap()
}

pub const LOST_AT: i64 = PUBLISHED_AT + 2 * DAY;

pub fn file_lost(d: &kvik_files::desc::FileDescription) -> kvik_log::manifest::LostRange {
    let ((_, first), (_, last)) = d.range.unwrap();
    kvik_log::manifest::LostRange {
        positions: Some(20),
        file_id: d.file_id,
        ..lost(
            first,
            first,
            last,
            kvik_log::manifest::LossCause::Corruption,
            false,
        )
    }
}

/// `case()` with the holder recorded lost at epoch 3 (`at`), and retired at epoch 4 if `retire`.
pub fn lost_case(at: i64, retire: bool) -> Case {
    let mut k = case();
    k.c.apply(&Record::new(
        3,
        0,
        at,
        Body::LostRange(file_lost(&holder())),
    ))
    .unwrap();
    k.written_at.insert(3, at);
    if retire {
        let r = Publish {
            retired: vec![holder()],
            ..Publish::default()
        };
        k.c.apply(&Record::new(4, 0, at, Body::Publish(r))).unwrap();
        k.written_at.insert(4, at);
        k.expected = 0;
        k.evidence = Evidence::default();
    }
    k
}
