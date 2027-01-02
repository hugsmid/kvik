//! Identical copies of sealed segments in the log directory (`docs/format.md` A.12): passed over by a store, its reader
//! and a live reader before and after the original is released, named in health, moved aside by the seal that needs their
//! name, and never deleted.

mod common;

use std::time::{Duration, Instant};

use common::at;
use common::durable::{history, num};
use common::strays::{HOLD, Rig, TURNS};
use kvik::env::{Fs, OpenMode};
use kvik::{Fact, FactRow, Health, Live, OpenError, Reader, View};
use kvik_log::fs::aside_name;
use kvik_log::header::{FileHeader, HEADER_LEN};
use kvik_log::name::SegmentName;

fn facts(r: &Rig, reader: &Reader) -> Vec<Fact> {
    r.series.iter().flat_map(|&s| history(reader, s)).collect()
}

/// What a reader answers of every series.
#[derive(Debug, PartialEq)]
struct Answers {
    facts: Vec<Fact>,
    /// The fact of each `live`, whose staleness the moved clock changes.
    live: Vec<Option<Fact>>,
    at: Vec<Option<FactRow>>,
}

fn answers(r: &Rig, reader: &Reader) -> Answers {
    let live = |s| match reader.live(s).unwrap() {
        Live::Value(v) => Some(v.fact),
        Live::None => None,
        l => panic!("{l:?}"),
    };
    let first = |s| reader.at(s, at(5), View::Current).unwrap();
    Answers {
        facts: facts(r, reader),
        live: r.series.iter().map(|&s| live(s)).collect(),
        at: r.series.iter().map(|&s| first(s)).collect(),
    }
}

/// Moves the clock past the readings' times: `live` leaves out a fact until then (spec §2.3).
fn past_the_readings(r: &Rig) {
    r.w.clock.advance(Duration::from_secs(120));
}

/// The answers of a fresh reader, the store's own reader and the next start's, all the same.
fn answers_everywhere(r: &mut Rig) -> Answers {
    let fresh = answers(r, &r.try_reader().unwrap());
    assert_eq!(answers(r, &r.store().reader()), fresh);
    r.reopen();
    assert_eq!(answers(r, &r.store().reader()), fresh);
    assert!(fresh.live[0].is_some() && fresh.at[0].is_some());
    fresh
}

fn opens_beside(name: &str, copies: u64) {
    let mut r = Rig::with_sealed(name, 3);
    let original = r.segments()[0];
    past_the_readings(&r);
    let before = answers_everywhere(&mut r);
    assert_eq!(before.facts.len(), 30);
    r.close();
    let top = r.top();
    for k in 1..=copies {
        r.copy(original, top + k);
    }
    r.reopen();
    assert_eq!(answers_everywhere(&mut r), before, "beside the original");
    r.release(original);
    assert_eq!(answers_everywhere(&mut r), before, "the original released");
    r.copies_unchanged();
}

#[test]
fn a_store_and_a_reader_open_beside_a_copy_whose_original_was_released() {
    opens_beside("stray-one", 1);
}

#[test]
fn a_store_and_a_reader_open_beside_three_copies_whose_original_was_released() {
    opens_beside("stray-three", 3);
}

#[test]
fn the_stores_reader_and_live_readers_refresh_past_a_copy_below_the_mark_and_across_the_release() {
    let mut r = Rig::with_sealed("stray-below-mark", 3);
    let original = r.segments()[0];
    let early = r.try_reader().unwrap();
    assert_eq!(facts(&r, &early).len(), 30);
    r.close();
    let copy = r.copy(original, r.top() + 1);
    r.reopen();
    let late = r.try_reader().unwrap();
    for n in 4..=6 {
        r.seal();
        for reader in [&early, &late, &r.store().reader()] {
            reader.refresh().unwrap();
            assert_eq!(facts(&r, reader).len(), n * 10);
        }
    }
    assert!(r.w.mark().file_id > copy.file_id);
    let before = facts(&r, &late);
    r.settle();
    for _ in 0..TURNS {
        r.release_turn();
        for reader in [&early, &late, &r.store().reader()] {
            reader.refresh().unwrap();
            assert_eq!(facts(&r, reader), before);
            assert!(reader.losses().is_empty());
        }
        if !r.is_there(original) {
            break;
        }
    }
    let m = r.store().stats().maintenance;
    assert!(!r.is_there(original), "{m:?}");
    r.seal();
    for reader in [&early, &late, &r.store().reader()] {
        reader.refresh().unwrap();
        assert_eq!(facts(&r, reader).len(), 70);
    }
    r.copies_unchanged();
}

#[test]
fn a_changed_copy_is_refused_before_and_after_the_release() {
    let mut r = Rig::with_sealed("stray-changed", 3);
    let original = r.segments()[0];
    let mut bytes = r.sealed[&original].clone();
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    r.close();
    let refused = |e: Option<OpenError>, n: SegmentName| {
        assert!(
            matches!(&e, Some(OpenError::Misnamed { file, .. }) if file.ends_with(n.to_string())),
            "{e:?}"
        );
    };
    for released in [false, true] {
        if released {
            r.reopen();
            r.release(original);
            r.close();
        }
        let name = SegmentName {
            file_id: r.above_sealed(),
            ..original
        };
        r.put(name, &bytes);
        refused(r.try_open().err(), name);
        refused(r.try_reader().err(), name);
        r.w.fs.remove_file(&r.path(name)).unwrap();
        r.copies.remove(&name);
    }
}

/// Q-13691.
#[test]
fn a_changed_copy_at_the_ids_of_the_unsealed_segments_refuses_nothing_and_is_kept_aside() {
    let mut r = Rig::with_sealed("stray-changed-in-use", 3);
    let original = r.segments()[0];
    let mut bytes = r.sealed[&original].clone();
    *bytes.last_mut().unwrap() ^= 1;
    past_the_readings(&r);
    let before = answers_everywhere(&mut r);
    r.close();
    let unsealed: Vec<_> = r.names().into_iter().filter(|n| !n.sealed).collect();
    assert!(!unsealed.is_empty());
    let names = unsealed.iter().map(|&n| SegmentName { sealed: true, ..n });
    let names: Vec<_> = names.collect();
    for &n in &names {
        r.put(n, &bytes);
    }
    r.reopen();
    assert_eq!(answers_everywhere(&mut r), before);
    let held = r.try_reader().unwrap();
    let kept = |n: &SegmentName| {
        let name = kvik_log::fs::aside_name(&n.to_string(), 0);
        r.w.fs.read(&r.path(*n).with_file_name(name))
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut emitted = 0;
    while names.iter().any(|n| kept(n).is_none()) {
        assert!(Instant::now() < deadline, "a file is still in place");
        let fact = num(r.series[0], 100 + emitted, 1.0);
        common::block_on(r.store().emit(&[fact])).unwrap();
        emitted += 1;
        held.refresh().unwrap();
        std::thread::sleep(Duration::from_millis(5));
    }
    held.refresh().unwrap();
    assert_eq!(facts(&r, &held).len(), 30 + emitted as usize);
    for n in &names {
        assert!(kept(n).as_ref() == Some(&bytes), "{n}");
    }
}

#[test]
fn a_stray_is_named_in_health_until_it_is_removed_and_is_never_deleted() {
    let mut r = Rig::with_sealed("stray-health", 3);
    let original = r.segments()[0];
    assert_eq!(r.named_strays(), [""; 0]);
    r.close();
    let copy = r.copy(original, r.top() + 1);
    r.reopen();
    // With `/` on every system.
    let name = format!("log/{copy}");
    let named = |r: &mut Rig| {
        assert_eq!(r.named_strays(), [name.as_str()]);
        assert!(r.store().health().needs_attention());
        r.copies_unchanged();
    };
    named(&mut r);
    r.settle();
    named(&mut r);
    r.release(original);
    named(&mut r);
    r.settle();
    named(&mut r);
    r.reopen();
    named(&mut r);
    // One put while the store runs shows at the next pass, and goes at the next pass after it is removed.
    r.seal();
    let last = *r.segments().last().unwrap();
    let second = r.copy(last, copy.file_id + 1_000);
    r.settle();
    assert_eq!(
        r.named_strays(),
        [format!("log/{copy}"), format!("log/{second}")]
    );
    for n in [copy, second] {
        r.w.fs.remove_file(&r.path(n)).unwrap();
        r.copies.remove(&n);
    }
    r.settle();
    assert_eq!(r.named_strays(), [""; 0]);
    r.reopen();
    r.settle();
    assert!(
        matches!(r.store().health(), Health::Ok),
        "{:?}",
        r.store().health()
    );
}

/// Q-13691: puts `change`d copies of segment 1 at the ids the running writer seals next, and seals past them.
fn sealed_over(name: &str, change: fn(&mut Vec<u8>)) -> Rig {
    let mut r = Rig::with_sealed(name, 3);
    past_the_readings(&r);
    let original = r.segments()[0];
    let mut bytes = r.sealed[&original].clone();
    change(&mut bytes);
    let held = r.try_reader().unwrap();
    let ids = r.unsealed();
    for file_id in ids {
        let n = SegmentName {
            file_id,
            ..original
        };
        r.put(n, &bytes);
    }
    for sealed in 1..=3 {
        r.seal();
        held.refresh().unwrap();
        assert_eq!(facts(&r, &held).len(), 30 + 10 * sealed);
    }
    r.wait_named();
    assert_eq!(r.copies.len(), 0);
    let kept: Vec<_> = ids
        .iter()
        .map(|id| format!("log/00000000-{id:016x}.kvl.aside-0"))
        .collect();
    assert_eq!(r.named_strays(), kept);
    assert_eq!(answers_everywhere(&mut r).facts.len(), 60);
    assert_eq!(r.named_strays(), kept, "after a start");
    r
}

#[test]
fn a_seal_keeps_a_copy_at_the_writers_next_ids_and_health_names_it() {
    sealed_over("stray-sealed-over", |_| {});
}

#[test]
fn a_seal_keeps_a_changed_copy_at_the_writers_next_ids_and_health_names_it() {
    sealed_over("stray-sealed-over-changed", |b| *b.last_mut().unwrap() ^= 1);
}

#[test]
fn a_kept_file_is_named_until_it_is_removed_by_hand() {
    let mut r = sealed_over("stray-kept", |_| {});
    r.settle();
    r.release_all();
    assert_eq!(r.named_strays(), r.copy_names());
    assert_eq!(r.aside.len(), 2);
    let log = std::path::Path::new(&r.w.dir).join("log");
    for name in std::mem::take(&mut r.aside).keys() {
        r.w.fs.remove_file(&log.join(name)).unwrap();
    }
    r.settle();
    assert_eq!(r.named_strays(), [""; 0]);
    r.reopen();
    assert_eq!(r.named_strays(), [""; 0]);
}

/// Q-13694: with compaction off no listing runs; a start or the scheduled check's count names the file.
#[test]
fn a_kept_file_is_named_at_the_next_start_with_compaction_off() {
    let mut r = Rig::new("stray-kept-no-job");
    r.config.compaction.enabled = false;
    r.reopen();
    r.seal();
    let original = r.segments()[0];
    r.copy(original, r.unsealed()[0]);
    r.seal();
    r.reopen();
    assert_eq!(r.named_strays(), r.copy_names());
    assert_eq!(r.aside.len(), 1);
}

/// Q-13691: a file of the length of the segment that takes its name, which the listing remembers by name and length.
#[test]
fn a_segment_as_long_as_the_copy_it_displaced_is_listed_and_compacted() {
    let mut r = Rig::with_sealed("stray-as-long", 2);
    let len = |r: &Rig, n: SegmentName| r.w.fs.read(&r.path(n)).unwrap().len();
    // Segments of one call of ten readings each have one length, but under load one may hold another call too.
    let mut as_long = None;
    for _ in 0..20 {
        let last = *r.segments().last().unwrap();
        let want = len(&r, last);
        let n = SegmentName {
            file_id: r.unsealed()[0],
            ..last
        };
        r.put(n, &vec![0xA5; want]);
        r.settle();
        assert_eq!(r.named_strays(), r.copy_names());
        r.seal();
        r.settle();
        assert_eq!(r.copies.len(), 0);
        assert_eq!(r.named_strays(), r.copy_names());
        if len(&r, n) == want {
            as_long = Some(n);
            break;
        }
    }
    // The highest sealed segment is not released, so the one before it has to be listed and compacted for this.
    r.seal();
    r.release(as_long.expect("a segment as long as the file"));
    assert_eq!(r.named_strays(), r.copy_names());
}

/// The ids that leave none above them, or one.
#[test]
fn a_store_opens_beside_a_copy_at_the_last_file_ids() {
    for (name, id) in [
        ("stray-last-id", u64::MAX),
        ("stray-last-but-one", u64::MAX - 1),
    ] {
        let mut r = Rig::with_sealed(name, 3);
        past_the_readings(&r);
        let original = r.segments()[0];
        let before = answers_everywhere(&mut r);
        r.close();
        let next = r.top() + 1;
        r.copy(original, id);
        r.reopen();
        assert_eq!(answers_everywhere(&mut r), before);
        let held = r.try_reader().unwrap();
        for n in 4..=6 {
            r.seal();
            held.refresh().unwrap();
            assert_eq!(facts(&r, &held).len(), n * 10);
        }
        assert!(r.segments().last().unwrap().file_id <= next + 6);
        r.copies_unchanged();
        assert_eq!(r.named_strays(), r.copy_names());
    }
}

#[test]
fn a_copy_under_a_released_segments_name_is_not_unlinked() {
    let mut r = Rig::with_sealed("stray-released-name", 4);
    let [first, second] = r.segments()[..2] else {
        panic!("sealed segments")
    };
    r.release(second);
    assert!(!r.is_there(first));
    let before = answers_everywhere(&mut r);
    // A copy of one released segment under the other's name, put while the store runs.
    r.copy(first, second.file_id);
    for _ in 0..3 {
        r.settle();
        r.release_turn();
        r.copies_unchanged();
        assert_eq!(answers_everywhere(&mut r), before);
        assert_eq!(r.named_strays(), r.copy_names());
    }
}

#[test]
fn a_changed_copy_under_a_released_segments_name_is_not_unlinked_and_holds_no_release() {
    let mut r = Rig::with_sealed("stray-released-name-changed", 4);
    let [first, second, third] = r.segments()[..3] else {
        panic!("sealed segments")
    };
    r.release(second);
    let mut bytes = r.sealed[&first].clone();
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    r.put(second, &bytes);
    r.seal();
    r.seal();
    r.release(third);
    r.copies_unchanged();
}

/// Q-13690: `change` makes of a released segment's bytes what is put under its name. A release keeps it aside, health
/// names it, no answer changes and the segments after it are released.
fn kept_under_a_released_name(name: &str, change: fn(&mut Vec<u8>)) {
    let mut r = Rig::with_sealed(name, 4);
    r.settle();
    r.release_all();
    let kept = r.segments();
    let under = *r.sealed.keys().rfind(|n| !kept.contains(n)).unwrap();
    let mut bytes = r.sealed[&under].clone();
    change(&mut bytes);
    let before = answers_everywhere(&mut r);
    r.close();
    r.put(under, &bytes);
    r.config.log.release_after = None;
    r.reopen();
    assert_eq!(
        r.named_strays(),
        [format!("log/{under}")],
        "with no release"
    );
    r.close();
    r.copies_unchanged();
    r.config.log.release_after = Some(HOLD);
    // Health and the directory agree before the file is moved too, and a busy machine may not reach it in one turn.
    for _ in 0..TURNS {
        r.release_turn();
        r.wait_named();
        if !r.aside.is_empty() {
            break;
        }
    }
    let aside = aside_name(&under.to_string(), 0);
    assert_eq!(r.aside.keys().collect::<Vec<_>>(), [&aside]);
    assert_eq!(answers_everywhere(&mut r), before);
    r.seal();
    r.seal();
    r.release(kept[0]);
    r.release_all();
    r.wait_named();
    answers_everywhere(&mut r);
}

#[test]
fn a_changed_released_segment_under_its_own_name_is_kept_aside_and_holds_no_release() {
    kept_under_a_released_name("stray-own-name-changed", |b| {
        let middle = b.len() / 2;
        b[middle] ^= 1;
    });
}

#[test]
fn another_stores_segment_under_a_released_name_is_kept_aside_and_holds_no_release() {
    kept_under_a_released_name("stray-own-name-other-store", |b| {
        let mut h = FileHeader::decode(b).unwrap();
        h.store_id[0] ^= 1;
        b[..HEADER_LEN].copy_from_slice(&h.encode());
    });
}

#[test]
fn a_file_with_no_valid_header_under_a_released_name_is_kept_aside_and_holds_no_release() {
    kept_under_a_released_name("stray-own-name-garbage", |b| *b = vec![0xEE; 900]);
}

/// Q-13690.
#[test]
fn a_released_segment_put_back_under_its_own_name_changes_no_answer_and_is_unlinked_again() {
    let mut r = Rig::with_sealed("stray-put-back", 4);
    r.settle();
    r.release_all();
    let before = answers_everywhere(&mut r);
    let kept = r.segments();
    let released: Vec<_> = r
        .sealed
        .keys()
        .filter(|n| !kept.contains(n))
        .copied()
        .collect();
    assert!(released.len() >= 2, "{released:?}");
    for back in [&released[..1], &released[..2]] {
        let held = r.try_reader().unwrap();
        r.close();
        for &n in back {
            let bytes = r.sealed[&n].clone();
            r.put(n, &bytes);
            // The segment itself, no copy under a further name.
            r.copies.remove(&n);
        }
        r.reopen();
        held.refresh().unwrap();
        assert_eq!(answers(&r, &held), before);
        assert_eq!(answers_everywhere(&mut r), before);
        assert_eq!(r.named_strays(), [""; 0]);
        r.release_all();
        assert!(back.iter().all(|&n| !r.is_there(n)), "{back:?}");
        assert_eq!(answers_everywhere(&mut r), before);
    }
}

/// Q-13690: only a release deletes a segment, so with none asked for a segment put back stays.
#[test]
fn a_released_segment_put_back_stays_while_release_after_is_unset() {
    for compaction in [true, false] {
        let name = format!("stray-put-back-kept-{compaction}");
        let mut r = Rig::with_sealed(&name, 4);
        r.settle();
        r.release_all();
        let before = answers_everywhere(&mut r);
        let kept = r.segments();
        let back = *r.sealed.keys().find(|n| !kept.contains(n)).unwrap();
        r.config.log.release_after = None;
        r.config.compaction.enabled = compaction;
        r.close();
        let bytes = r.sealed[&back].clone();
        r.put(back, &bytes);
        r.copies.remove(&back);
        r.reopen();
        for _ in 0..3 {
            r.w.clock.advance(Duration::from_secs(30 * 86_400));
            if compaction {
                r.settle();
            }
            r.reopen();
            assert!(r.w.fs.read(&r.path(back)).as_ref() == Some(&bytes));
            assert_eq!(answers_everywhere(&mut r), before);
            assert_eq!(r.named_strays(), [""; 0]);
        }
    }
}

#[test]
fn the_listing_after_a_seal_names_a_copy_put_while_the_store_runs() {
    let mut r = Rig::with_sealed("stray-after-seal", 2);
    r.settle();
    let original = r.segments()[0];
    r.copy(original, r.top() + 1_000);
    r.seal();
    r.wait_named();
}

#[test]
fn compaction_and_release_go_on_beside_a_copy() {
    let run = |copies: bool| {
        let name = if copies {
            "stray-goes-on"
        } else {
            "stray-goes-on-without"
        };
        let mut r = Rig::with_sealed(name, 3);
        let [first, second] = r.segments()[..2] else {
            panic!("sealed segments")
        };
        if copies {
            r.close();
            r.copy(first, 0);
            r.copy(second, r.top() + 1);
            r.reopen();
        }
        r.seal();
        r.seal();
        // The highest sealed segment is never released.
        let last = *r.segments().last().unwrap();
        let lower = r.segments()[r.segments().len() - 2];
        r.release(lower);
        assert_eq!(r.segments(), [last]);
        r.copies_unchanged();
        answers_everywhere(&mut r)
    };
    assert_eq!(run(true), run(false));
}

/// A file of the store under `dir` with extension `ext`, the highest by name.
fn newest(r: &Rig, dir: &str, ext: &str) -> std::path::PathBuf {
    let dir = std::path::Path::new(&r.w.dir).join(dir);
    r.w.fs
        .paths()
        .into_iter()
        .filter(|p| p.parent() == Some(&dir) && p.extension().is_some_and(|e| e == ext))
        .max()
        .unwrap_or_else(|| panic!("no .{ext} in {dir:?}"))
}

fn duplicate(r: &Rig, of: &std::path::Path, name: &str) -> std::path::PathBuf {
    let to = of.with_file_name(name);
    let f = r.w.fs.open(&to, OpenMode::CreateNew).unwrap();
    f.write_at(&r.w.fs.read(of).unwrap(), 0).unwrap();
    f.sync_all().unwrap();
    r.w.fs.sync_dir(to.parent().unwrap()).unwrap();
    to
}

/// The highest file of each derived family.
fn derived_files(r: &Rig) -> Vec<std::path::PathBuf> {
    let dir = std::path::Path::new(&r.w.dir).join("derived");
    let mut by_family = std::collections::BTreeMap::new();
    for p in
        r.w.fs
            .paths()
            .into_iter()
            .filter(|p| p.parent() == Some(&dir))
    {
        let name = p.file_name().unwrap().to_str().unwrap().to_owned();
        if let Some((family, rest)) = name.rsplit_once('-')
            && rest.split('.').next().is_some_and(|h| h.len() == 16)
        {
            by_family.insert(family.to_owned(), p);
        }
    }
    assert!(!by_family.is_empty());
    by_family.into_values().collect()
}

/// Q-13695: what is found beside the store's other files refuses no open and changes no answer.
#[test]
fn a_copy_of_a_compacted_tree_registry_or_derived_file_refuses_nothing() {
    let mut r = Rig::with_sealed("stray-siblings", 3);
    r.settle();
    r.reopen();
    let before = answers_everywhere(&mut r);
    r.close();
    for (dir, ext, name) in [
        ("data", "kvc", "00000000-0000000000000fff.kvc"),
        ("tree", "kvt", "00000000-0000000000000fff.kvt"),
        ("tree", "kvr", "root-0000000000000fff.kvr"),
        ("registry", "reg", "00000000-0000000000000fff.reg"),
    ] {
        duplicate(&r, &newest(&r, dir, ext), name);
        assert_eq!(answers(&r, &r.try_reader().unwrap()), before, "{name}");
    }
    for path in derived_files(&r) {
        let name = path.file_name().unwrap().to_str().unwrap();
        let (family, rest) = name.rsplit_once('-').unwrap();
        let ext = rest.split_once('.').unwrap().1;
        let _ = duplicate(&r, &path, &format!("{family}-0000000000000fff.{ext}"));
        assert_eq!(answers(&r, &r.try_reader().unwrap()), before, "{name}");
    }
    r.reopen();
    assert_eq!(answers_everywhere(&mut r), before);
    r.seal();
    r.settle();
    assert_eq!(answers_everywhere(&mut r).facts.len(), 40);
}
