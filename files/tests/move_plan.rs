//! Which files move from hot to cold (`move_plan`, `spec.md` §8 Eviction, Retention class and Fill pressure): the plan
//! against rules written out separately over generated stores, and named cases at each limit.

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use kvik_files::catalogue::{Catalogue, Tier};
use kvik_files::damage::Damaged;
use kvik_files::desc::{FileClass, FileDescription, FileRef, kind};
use kvik_files::moves::{
    FileFacts, Move, MoveAge, MoveFacts, MoveReason, PlanFacts, SecondCheck, TierPolicy, move_plan,
    unlink_check,
};
use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
use kvik_files::record::{Body, Publish, Record};
use kvik_files::residence::{RELEASED_NO_COPY, RESIDES_COLD, RESIDES_HOT, Residence};
use kvik_files::tier::{CopyVerified, DeepCopy};
use kvik_log::fs::Space;
use proptest::prelude::*;
use support::*;

const DAY: i64 = 86_400_000_000_000;
const NOW: i64 = 1_000 * DAY;

fn days(n: u64) -> Duration {
    Duration::from_secs(n * 86_400)
}

fn cold_copy(d: &FileDescription) -> Body {
    CopyVerified {
        file: d.clone(),
        tier: Tier::Cold,
        copy: DeepCopy {
            size: 1,
            sha256: d.hash,
            restatement: 0,
        },
    }
    .to_body()
}

fn residence(d: &FileDescription, residence: u8) -> Body {
    Residence {
        segments: vec![d.clone()],
        residence,
    }
    .to_body()
}

fn push(c: &mut Catalogue, body: Body) {
    c.apply(&Record::new(c.last_epoch() + 1, 0, T0, body))
        .unwrap();
}

/// What happened to a file before the plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Past {
    Plain,
    Copied,
    Moved,
    Returned,
    /// Returned, its cold mark cleared or never recorded.
    ReturnedUnmarked,
    /// Released where it is a log segment, else retired.
    Gone,
    Retired,
    Quarantined,
    Marked,
}

#[derive(Clone, Debug)]
struct Row {
    d: FileDescription,
    past: Past,
    facts: Option<FileFacts>,
    /// The layout's `max_reach` and `fact_count`.
    layout: Option<(i64, u64)>,
}

impl Row {
    fn new(d: FileDescription) -> Self {
        let compacted = d.kind == kind::COMPACTED;
        Row {
            d,
            past: Past::Plain,
            facts: Some(FileFacts {
                size: 100,
                sealed_at: Some(NOW),
                age: MoveAge::Default,
                retention: None,
            }),
            layout: compacted.then_some((NOW, 5)),
        }
    }

    fn sealed(mut self, at: i64) -> Self {
        self.facts.as_mut().unwrap().sealed_at = Some(at);
        self
    }

    fn reach(mut self, at: i64) -> Self {
        self.layout = Some((at, 5));
        self
    }

    fn with(mut self, change: impl FnOnce(&mut FileFacts)) -> Self {
        change(self.facts.as_mut().unwrap());
        self
    }

    fn movable(&self) -> bool {
        self.facts.is_some()
            && matches!(
                self.past,
                Past::Plain | Past::Copied | Past::Returned | Past::ReturnedUnmarked
            )
    }

    fn copied(&self) -> bool {
        matches!(self.past, Past::Copied | Past::Returned)
    }
}

#[derive(Clone, Debug)]
struct Scene {
    rows: Vec<Row>,
    cfg: TierPolicy,
    hot: Space,
    cold: Space,
    pending: u64,
    now: i64,
    manifest_held: bool,
    cold_available: bool,
}

impl Scene {
    /// Hot a tenth full with room on cold, so nothing moves by fill.
    fn new(rows: Vec<Row>) -> Self {
        Scene {
            rows,
            cfg: TierPolicy {
                cold: true,
                same_device: false,
                cold_age: days(90),
                fill_threshold: 0.5,
                cold_low_mark: 0,
            },
            hot: Space {
                free: 900,
                total: 1_000,
            },
            cold: Space {
                free: 1_000_000,
                total: 1_000_000,
            },
            pending: 0,
            now: NOW,
            manifest_held: false,
            cold_available: true,
        }
    }

    fn used(mut self, used: u64) -> Self {
        self.hot.free = self.hot.total - used;
        self
    }

    fn catalogue(&self) -> Catalogue {
        let mut c = Catalogue::new();
        let of = |k: u8| {
            self.rows
                .iter()
                .filter(move |r| r.d.kind == k)
                .collect::<Vec<_>>()
        };
        let descriptions = |rows: Vec<&Row>| rows.iter().map(|r| r.d.clone()).collect::<Vec<_>>();
        push(&mut c, Body::Sealed(descriptions(of(kind::LOG_SEGMENT))));
        let layouts = of(kind::COMPACTED)
            .into_iter()
            .filter_map(|r| {
                let (max_reach, fact_count) = r.layout?;
                let mut l = layout_of(&r.d);
                l.max_reach = max_reach;
                l.fact_count = fact_count;
                Some(l)
            })
            .collect();
        push(
            &mut c,
            Body::Publish(Publish {
                published: descriptions(of(kind::COMPACTED)),
                layouts,
                ..Publish::default()
            }),
        );
        for r in &self.rows {
            let d = &r.d;
            let retired = || {
                Body::Publish(Publish {
                    retired: vec![d.clone()],
                    ..Publish::default()
                })
            };
            let past = match r.past {
                Past::Plain | Past::Marked => vec![],
                Past::Copied => vec![cold_copy(d)],
                Past::Moved => vec![cold_copy(d), residence(d, RESIDES_COLD)],
                Past::Returned => vec![
                    cold_copy(d),
                    residence(d, RESIDES_COLD),
                    residence(d, RESIDES_HOT),
                ],
                Past::ReturnedUnmarked => {
                    vec![residence(d, RESIDES_COLD), residence(d, RESIDES_HOT)]
                }
                Past::Gone if d.kind == kind::LOG_SEGMENT => vec![residence(d, RELEASED_NO_COPY)],
                Past::Gone | Past::Retired => vec![retired()],
                Past::Quarantined => vec![
                    Quarantine {
                        file: d.clone(),
                        reason: Reason::DamagedOnHot,
                        copy_tried: CopyTried::None,
                    }
                    .to_body(),
                ],
            };
            for b in past {
                push(&mut c, b);
            }
        }
        c
    }

    fn plan_on(&self, c: &Catalogue) -> Vec<Move> {
        let files: BTreeMap<FileRef, FileFacts> = self
            .rows
            .iter()
            .filter_map(|r| Some((r.d.file_ref(), r.facts?)))
            .collect();
        let marked = self.rows.iter().filter(|r| r.past == Past::Marked);
        let damaged = Damaged::of(marked.map(|r| r.d.file_ref()), c);
        let facts = PlanFacts {
            files: &files,
            damaged: &damaged,
            manifest_held: self.manifest_held,
            cold_available: self.cold_available,
        };
        move_plan(
            c,
            &self.cfg,
            &facts,
            self.now,
            self.hot,
            self.cold,
            self.pending,
        )
    }

    fn plan(&self) -> Vec<Move> {
        self.plan_on(&self.catalogue())
    }

    fn row(&self, f: FileRef) -> &Row {
        self.rows.iter().find(|r| r.d.file_ref() == f).unwrap()
    }

    fn size(&self, f: FileRef) -> u64 {
        self.row(f).facts.unwrap().size
    }

    /// Whether hot is above the threshold once `freed` bytes are gone.
    fn over(&self, freed: u64) -> bool {
        let used = i128::from(self.hot.total) - i128::from(self.hot.free) - i128::from(freed);
        let quarters = (self.cfg.fill_threshold * 4.0) as i128;
        self.hot.total != 0 && used.max(0) * 4 > quarters * i128::from(self.hot.total)
    }

    /// `spec.md` §8 by hand: each file has a rank, and the lowest goes next while its rule still calls for it.
    fn reference(&self) -> Vec<Move> {
        let on = self.cfg.cold && !self.cfg.same_device && self.cold_available;
        if !on || self.manifest_held {
            return vec![];
        }
        let mut ranked: Vec<((u8, i64, FileRef), &Row, MoveReason)> = self
            .rows
            .iter()
            .filter(|r| r.movable())
            .filter_map(|r| {
                let (group, time, why) = self.rank(r)?;
                Some(((group, time, r.d.file_ref()), r, why))
            })
            .collect();
        ranked.sort_by_key(|(k, _, _)| *k);
        let mut out = vec![];
        let (mut freed, mut taken) = (self.pending, 0u64);
        for ((group, _, file), r, why) in ranked {
            if group > 0 && !self.over(freed) {
                break;
            }
            let size = r.facts.unwrap().size;
            if !r.copied() {
                if self.cold.free < self.cfg.cold_low_mark + taken + size {
                    break;
                }
                taken += size;
            }
            freed += size;
            out.push(Move {
                file,
                why,
                copied: r.copied(),
            });
        }
        out
    }

    fn rank(&self, r: &Row) -> Option<(u8, i64, MoveReason)> {
        let x = r.facts.unwrap();
        let before = |t: i64, d: Duration| t <= self.now - d.as_nanos() as i64;
        let reach = r.layout.filter(|l| l.1 != 0).map(|l| l.0);
        let own_age = match (r.d.class, x.age) {
            (FileClass::None, _) | (FileClass::Revision, MoveAge::Default) => {
                Some(self.cfg.cold_age)
            }
            (FileClass::Revision, MoveAge::After(d)) => Some(d),
            _ => None,
        };
        match (x.sealed_at, own_age, reach, x.retention) {
            (Some(s), Some(d), _, _) if before(s, d) => Some((0, s, MoveReason::Age)),
            (_, _, Some(m), Some(p)) if before(m + 1, p) => Some((0, m, MoveReason::Retention)),
            _ if r.d.class == FileClass::None => {
                Some((1, r.d.range.unwrap().0.1 as i64, MoveReason::Fill))
            }
            _ if r.d.class == FileClass::Current => reach
                .filter(|m| before(*m, days(7)))
                .map(|m| (2, m, MoveReason::Fill)),
            _ => None,
        }
    }
}

/// A time some days before `NOW`, at or a nanosecond either side of a whole day.
fn time() -> impl Strategy<Value = i64> {
    (
        prop_oneof![Just(-1i64), Just(7), Just(30), Just(90), 0i64..120],
        -1i64..=1,
    )
        .prop_map(|(d, ns)| NOW - d * DAY + ns)
}

fn past() -> impl Strategy<Value = Past> {
    prop_oneof![
        8 => Just(Past::Plain),
        2 => Just(Past::Copied),
        1 => Just(Past::Moved),
        1 => Just(Past::Returned),
        1 => Just(Past::ReturnedUnmarked),
        1 => Just(Past::Gone),
        1 => Just(Past::Retired),
        1 => Just(Past::Quarantined),
        1 => Just(Past::Marked),
    ]
}

fn facts() -> impl Strategy<Value = FileFacts> {
    let period = || prop_oneof![Just(7u64), Just(30), Just(90)].prop_map(days);
    (
        0u64..500,
        proptest::option::weighted(0.9, time()),
        prop_oneof![
            Just(MoveAge::Default),
            period().prop_map(MoveAge::After),
            Just(MoveAge::Never)
        ],
        proptest::option::weighted(0.3, period()),
    )
        .prop_map(|(size, sealed_at, age, retention)| FileFacts {
            size,
            sealed_at,
            age,
            retention,
        })
}

fn rows() -> impl Strategy<Value = Vec<Row>> {
    let row = (
        past(),
        proptest::option::weighted(0.9, facts()),
        proptest::option::weighted(0.9, (time(), prop_oneof![1 => Just(0u64), 9 => 1u64..9])),
    );
    (
        1usize..6,
        proptest::collection::vec((any::<bool>(), 1u64..6), 0..7),
        proptest::collection::vec(row, 12),
    )
        .prop_map(|(segments, files, rest)| {
            let segs = (1..=segments as u64).map(|i| segment(i, i * 10, i * 10 + 9));
            let comps = files.iter().zip(20u64..).map(|((current, over), id)| {
                let over = (*over).min(segments as u64);
                let class = if *current {
                    FileClass::Current
                } else {
                    FileClass::Revision
                };
                compacted(id, class, (over * 10, over * 10 + 9), &[seg_ref(over)])
            });
            segs.chain(comps)
                .zip(rest)
                .map(|(d, (past, facts, layout))| Row {
                    layout: layout
                        .filter(|_| d.kind == kind::COMPACTED)
                        .map(|(m, n)| if n == 0 { (0, 0) } else { (m, n) }),
                    d,
                    past,
                    facts,
                })
                .collect()
        })
}

/// A store whose plan is not empty by configuration.
fn scene() -> impl Strategy<Value = Scene> {
    let space = (prop_oneof![1 => Just(0u64), 9 => 1u64..4_000], 0u64..4_000);
    (
        rows(),
        prop_oneof![Just(30u64), Just(90)],
        0u8..=4,
        space,
        (0u64..4_000, 0u64..1_500),
        prop_oneof![Just(0u64), 0u64..1_500],
    )
        .prop_map(
            |(rows, age, quarters, (total, free), (cold_free, low), pending)| {
                let mut s = Scene::new(rows);
                s.cfg.cold_age = days(age);
                s.cfg.fill_threshold = f64::from(quarters) / 4.0;
                s.cfg.cold_low_mark = low;
                s.hot = Space { free, total };
                s.cold = Space {
                    free: cold_free,
                    total: 4_000,
                };
                s.pending = pending;
                s
            },
        )
}

fn by_fill(plan: &[Move]) -> Vec<FileRef> {
    plan.iter()
        .filter(|m| m.why == MoveReason::Fill)
        .map(|m| m.file)
        .collect()
}

/// Every position a file still present on a local tier holds; `gone` are the hot copies unlinked.
fn held(c: &Catalogue, gone: &BTreeSet<FileRef>) -> BTreeSet<u64> {
    c.live()
        .filter(|e| !c.released().contains_key(&e.description.file_ref()))
        .filter(|e| match e.tier {
            Tier::Hot => !gone.contains(&e.description.file_ref()),
            Tier::Cold => true,
            Tier::Deep => false,
        })
        .flat_map(|e| {
            let ((_, a), (_, b)) = e.description.range.unwrap();
            a..=b
        })
        .collect()
}

proptest! {
    #[test]
    fn the_plan_matches_the_reference_rules(s in scene()) {
        prop_assert_eq!(s.plan(), s.reference());
    }

    #[test]
    fn the_plan_never_names_a_retired_released_damaged_or_unlisted_file(s in scene()) {
        let plan = s.plan();
        for m in &plan {
            prop_assert!(s.row(m.file).movable(), "{:?}", s.row(m.file));
        }
        let distinct: BTreeSet<FileRef> = plan.iter().map(|m| m.file).collect();
        prop_assert_eq!(distinct.len(), plan.len());
    }

    #[test]
    fn the_plan_never_takes_the_last_local_copy(s in scene()) {
        let mut c = s.catalogue();
        let mut gone = BTreeSet::new();
        let before = held(&c, &gone);
        for m in s.plan_on(&c) {
            let d = s.row(m.file).d.clone();
            let none = Damaged::of([], &c);
            let facts = |mask: u32| MoveFacts {
                damaged: &none,
                manifest_held: mask & 1 == 0,
                cold_available: mask & 2 != 0,
                irreversible: mask & 4 != 0,
                leases_clear: mask & 8 != 0,
                since_move: days(if mask & 16 != 0 { 2 } else { 0 }),
                grace: days(1),
                second: (mask & 32 != 0).then_some(SecondCheck {
                    age: Duration::ZERO,
                    cache_dropped: mask & 64 != 0,
                    matched: mask & 128 != 0,
                }),
            };
            prop_assert!(unlink_check(&c, m.file, &facts(255)).is_err(), "before the move");
            if !m.copied {
                push(&mut c, cold_copy(&d));
            }
            prop_assert!(c.file(m.file).unwrap().verified.contains(&Tier::Cold));
            push(&mut c, residence(&d, RESIDES_COLD));
            for mask in 0..255 {
                prop_assert!(unlink_check(&c, m.file, &facts(mask)).is_err(), "{:08b}", mask);
            }
            prop_assert_eq!(unlink_check(&c, m.file, &facts(255)), Ok(()));
            gone.insert(m.file);
            prop_assert_eq!(&held(&c, &gone), &before);
        }
    }

    #[test]
    fn pending_bytes_count_as_freed(s in scene(), more in 0u64..1_500) {
        let plan = s.plan();
        let mut freed = s.pending;
        for m in &plan {
            if m.why == MoveReason::Fill {
                prop_assert!(s.over(freed), "{:?} moved with hot at its threshold", m.file);
            }
            freed += s.size(m.file);
        }
        let fuller = Scene { pending: s.pending + more, ..s.clone() };
        prop_assert!(by_fill(&plan).starts_with(&by_fill(&fuller.plan())));
    }

    #[test]
    fn the_plan_is_empty_on_one_device_or_without_an_available_cold_path(s in scene(), why in 0u8..4) {
        let mut s = s;
        match why {
            0 => s.cfg.same_device = true,
            1 => s.cfg.cold = false,
            2 => s.cold_available = false,
            _ => s.manifest_held = true,
        }
        prop_assert_eq!(s.plan(), vec![]);
    }

    #[test]
    fn the_plan_leaves_cold_at_or_above_its_low_mark(s in scene()) {
        let copied: Vec<u64> = s.plan().iter().filter(|m| !m.copied).map(|m| s.size(m.file)).collect();
        if !copied.is_empty() {
            prop_assert!(copied.iter().sum::<u64>() + s.cfg.cold_low_mark <= s.cold.free);
        }
    }
}

fn current(id: u64) -> Row {
    Row::new(compacted(id, FileClass::Current, (10, 19), &[seg_ref(1)]))
}

fn revision(id: u64) -> Row {
    Row::new(compacted(id, FileClass::Revision, (10, 19), &[seg_ref(1)]))
}

fn seg(id: u64) -> Row {
    Row::new(segment(id, id * 10, id * 10 + 9))
}

fn names(plan: &[Move]) -> Vec<(FileRef, MoveReason)> {
    plan.iter().map(|m| (m.file, m.why)).collect()
}

#[test]
fn fill_moves_segments_oldest_first_then_the_oldest_current_detail() {
    use MoveReason::Fill;
    let rows = vec![
        seg(1),
        seg(2),
        current(20).reach(NOW - 20 * DAY),
        current(21).reach(NOW - 40 * DAY),
        revision(22).reach(NOW - 80 * DAY),
    ];
    let s = Scene::new(rows);
    let order = [seg_ref(1), seg_ref(2), comp_ref(21), comp_ref(20)].map(|f| (f, Fill));
    assert_eq!(names(&s.clone().used(1_000).plan()), order);
    assert_eq!(names(&s.clone().used(701).plan()), order[..3]);
    assert_eq!(names(&s.clone().used(700).plan()), order[..2]);
    assert_eq!(names(&s.clone().used(501).plan()), order[..1]);
    assert_eq!(names(&s.used(500).plan()), []);
}

#[test]
fn moves_by_age_come_first_and_count_as_freed() {
    let rows = vec![seg(1), seg(2), revision(20).sealed(NOW - 90 * DAY)];
    let mut s = Scene::new(rows).used(601);
    assert_eq!(
        names(&s.plan()),
        [
            (comp_ref(20), MoveReason::Age),
            (seg_ref(1), MoveReason::Fill)
        ]
    );
    s.pending = 1;
    assert_eq!(names(&s.plan()), [(comp_ref(20), MoveReason::Age)]);
}

#[test]
fn segments_and_revision_files_move_at_the_cold_age_oldest_first() {
    let rows = vec![
        seg(1).sealed(NOW - 90 * DAY),
        seg(2).sealed(NOW - 90 * DAY + 1),
        revision(20).sealed(NOW - 91 * DAY),
    ];
    assert_eq!(
        names(&Scene::new(rows).plan()),
        [
            (comp_ref(20), MoveReason::Age),
            (seg_ref(1), MoveReason::Age)
        ]
    );
}

#[test]
fn detail_younger_than_seven_days_never_moves_under_fill() {
    let rows = vec![
        current(20).reach(NOW - 7 * DAY),
        current(21).reach(NOW - 7 * DAY + 1),
    ];
    let s = Scene::new(rows).used(1_000);
    assert_eq!(names(&s.plan()), [(comp_ref(20), MoveReason::Fill)]);
}

#[test]
fn a_file_with_no_facts_or_no_layout_never_moves_by_its_span() {
    let mut empty = current(20).with(|x| x.retention = Some(days(1)));
    empty.layout = Some((0, 0));
    let mut unknown = current(21).with(|x| x.retention = Some(days(1)));
    unknown.layout = None;
    assert_eq!(
        Scene::new(vec![seg(1), empty, unknown])
            .used(1_000)
            .plan()
            .len(),
        1
    );
}

#[test]
fn current_detail_does_not_move_by_age() {
    let mut row = current(20).sealed(0).reach(NOW - 900 * DAY);
    assert_eq!(Scene::new(vec![row.clone()]).plan(), vec![]);
    row = row.with(|x| x.age = MoveAge::After(days(1)));
    assert_eq!(Scene::new(vec![row]).plan(), vec![]);
}

#[test]
fn a_revision_file_of_age_never_stays() {
    let row = revision(20)
        .sealed(0)
        .reach(NOW - 900 * DAY)
        .with(|x| x.age = MoveAge::Never);
    assert_eq!(Scene::new(vec![row.clone()]).used(1_000).plan(), vec![]);
    let diagnostic = row.with(|x| x.retention = Some(days(30)));
    assert_eq!(
        names(&Scene::new(vec![diagnostic]).plan()),
        [(comp_ref(20), MoveReason::Retention)]
    );
}

#[test]
fn a_diagnostic_file_moves_past_its_period_and_not_at_it() {
    let of = |r: Row, reach| r.reach(reach).with(|x| x.retention = Some(days(30)));
    let rows = vec![
        of(current(20), NOW - 30 * DAY),
        of(current(21), NOW - 30 * DAY - 1),
        of(revision(22), NOW - 30 * DAY),
        of(revision(23), NOW - 30 * DAY - 2),
    ];
    assert_eq!(
        names(&Scene::new(rows).plan()),
        [
            (comp_ref(23), MoveReason::Retention),
            (comp_ref(21), MoveReason::Retention)
        ]
    );
}

#[test]
fn a_file_already_verified_on_cold_is_planned_without_a_copy_or_space() {
    let mut row = seg(1).sealed(0);
    row.past = Past::Copied;
    let mut s = Scene::new(vec![row, seg(2).sealed(1)]);
    s.cold.free = 10;
    s.cfg.cold_low_mark = 20;
    let copied = Move {
        file: seg_ref(1),
        why: MoveReason::Age,
        copied: true,
    };
    assert_eq!(s.plan(), vec![copied]);
}

#[test]
fn the_plan_stops_at_the_first_file_cold_has_no_room_for() {
    let rows = vec![
        seg(1).sealed(0),
        seg(2).sealed(1).with(|x| x.size = 500),
        seg(3).sealed(2),
    ];
    let mut s = Scene::new(rows);
    s.cold.free = 650;
    s.cfg.cold_low_mark = 50;
    assert_eq!(s.plan().len(), 2, "exactly down to the low mark");
    s.cfg.cold_low_mark = 51;
    assert_eq!(names(&s.plan()), [(seg_ref(1), MoveReason::Age)]);
}

#[test]
fn a_file_quarantined_after_the_damaged_set_was_taken_is_not_planned() {
    let s = Scene::new(vec![seg(1).sealed(0)]);
    let files = BTreeMap::from([(seg_ref(1), s.rows[0].facts.unwrap())]);
    let mut c = s.catalogue();
    let damaged = Damaged::of([], &c);
    push(
        &mut c,
        Quarantine {
            file: segment(1, 10, 19),
            reason: Reason::DamagedOnHot,
            copy_tried: CopyTried::None,
        }
        .to_body(),
    );
    let facts = PlanFacts {
        files: &files,
        damaged: &damaged,
        manifest_held: false,
        cold_available: true,
    };
    assert_eq!(move_plan(&c, &s.cfg, &facts, NOW, s.hot, s.cold, 0), vec![]);
}

#[test]
fn an_unknown_total_gives_no_fill_moves() {
    let mut s = Scene::new(vec![seg(1), seg(2).sealed(0)]);
    s.cfg.fill_threshold = 0.0;
    s.hot = Space { free: 0, total: 0 };
    assert_eq!(names(&s.plan()), [(seg_ref(2), MoveReason::Age)]);
    s.hot.total = 1_000;
    assert_eq!(s.plan().len(), 2);
}

#[test]
fn extreme_sizes_and_times_do_not_overflow() {
    let huge = |r: Row, at| {
        r.sealed(at).with(|x| {
            x.size = u64::MAX;
            x.retention = Some(Duration::MAX);
        })
    };
    let rows = vec![
        huge(seg(1), i64::MIN),
        huge(seg(2), i64::MAX),
        huge(current(20).reach(i64::MIN), 0),
        huge(current(21).reach(i64::MAX), 0),
        huge(revision(22).reach(i64::MIN), 0).with(|x| x.age = MoveAge::After(Duration::MAX)),
    ];
    let mut s = Scene::new(rows);
    for now in [i64::MIN, 0, i64::MAX] {
        for pending in [0, u64::MAX] {
            for (free, total) in [(0, u64::MAX), (u64::MAX, 1), (u64::MAX, u64::MAX)] {
                for (cold_free, low) in [(u64::MAX, 0), (0, u64::MAX), (u64::MAX, u64::MAX)] {
                    for threshold in [f64::NAN, f64::NEG_INFINITY, 0.7, f64::INFINITY] {
                        s.now = now;
                        s.pending = pending;
                        s.hot = Space { free, total };
                        s.cold.free = cold_free;
                        s.cfg.cold_low_mark = low;
                        s.cfg.fill_threshold = threshold;
                        let plan = s.plan();
                        assert!(plan.len() <= 1, "cold holds one such file: {plan:?}");
                    }
                }
            }
        }
    }
    s.cfg.cold_low_mark = 0;
    s.cfg.cold_age = Duration::MAX;
    (s.now, s.cold.free) = (i64::MAX, u64::MAX);
    assert_eq!(s.plan(), vec![], "no age reaches the longest");
}
