//! Stores kept from earlier versions open, verify, take new readings and open again (`docs/format.md` A.3; Q-13277).
//! Nothing here writes to the tree, and no environment variable changes what is checked.

mod kept_support;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use kept_support::*;
use kvik::env::{ManualClock, MemFs};
use kvik::{
    CompactionConfig, ConditionsConfig, Consumer, DeliveryKind, GateState, Health, OpenError,
    Reader, ReaderConfig, Reading, ReplayMax, Select, Span, Start, Store, StoreConfig, Timestamp,
    TreeConfig, Value,
};

struct Kept {
    dir: &'static str,
    files: &'static str,
    facts: &'static str,
    /// The clock when the store was kept, above every `t`.
    until: Timestamp,
}

const KEPT: [Kept; 1] = [Kept {
    dir: "v1-2026-12",
    files: "fa823c2f237e47df1508cdc06cd2211b638d58f44e10cc40f87ae3438ef7ebd1",
    facts: "3ba29dbae16f4111e3c52667ce0ca30420d9315068aafb89a84f3bb937de5bd6",
    until: Timestamp(1_767_625_200_000_000_000),
}];

const HOUR: i64 = 3_600;
const REPLAY: Duration = Duration::from_secs(86_400);

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/kept")
}

impl Kept {
    fn tree(&self) -> Tree {
        read_tree(&root().join(self.dir))
    }

    fn load(&self) -> (MemFs, ManualClock, String) {
        let tree = self.tree();
        let image = check(&tree, self.files, self.facts).unwrap();
        let clock = ManualClock::new(self.until + Span::from_secs(1));
        let facts = String::from_utf8(tree["facts.txt"].clone()).unwrap();
        (image.load(), clock, facts)
    }
}

fn config(fs: &MemFs, clock: &ManualClock, zone: &str, seed: u64) -> StoreConfig {
    let mut c = StoreConfig::new(DIR, zone)
        .compaction(CompactionConfig::default().enabled(false))
        .tree(TreeConfig::default().enabled(true))
        .conditions(ConditionsConfig::default().replay_max(ReplayMax::new(REPLAY, 1_000_000)))
        .env(env(fs, clock, seed));
    c.log.segment_size = 16 << 20;
    c
}

fn assert_clean(fs: &MemFs, clock: &ManualClock, what: &str) {
    let (rows, ok) = verify(env(fs, clock, 1 << 50));
    assert!(
        ok && not_ok(&rows).is_empty(),
        "{what}: {:#?}",
        not_ok(&rows)
    );
}

/// Every delivery ready, confirmed: the facts' positions, and the gate's state in each resync and transition.
fn drain(consumer: &mut Consumer) -> (Vec<String>, Vec<GateState>) {
    let (mut facts, mut states) = (Vec::new(), Vec::new());
    while let Some(d) = consumer.try_next().unwrap() {
        match &d.kind {
            DeliveryKind::Fact(f) => {
                facts.push(format!("{}:{}", f.position.generation, f.position.sequence));
            }
            DeliveryKind::Transition(t) => states.extend(t.to.clone()),
            DeliveryKind::Resync(r) => states.extend(r.gates.iter().map(|g| g.state.clone())),
            _ => {}
        }
        block_on(consumer.confirm(d.id)).unwrap();
    }
    (facts, states)
}

/// The positions of the door's facts in the history view of a dump, in order.
fn door_history(facts: &str) -> Vec<String> {
    let head = format!("{DOOR} history");
    facts
        .lines()
        .skip_while(|l| *l != head)
        .skip(1)
        .take_while(|l| !l.starts_with("site/"))
        .map(|l| l.split(' ').nth(1).unwrap().to_owned())
        .collect()
}

fn history(facts: &str) -> BTreeSet<(String, String)> {
    let mut series = "";
    let mut out = BTreeSet::new();
    for l in facts.lines() {
        if l.starts_with("site/") {
            series = l;
        } else if series.ends_with(" history") && !l.starts_with("window ") {
            out.insert((series.to_owned(), l.to_owned()));
        }
    }
    out
}

#[test]
fn every_kept_file_has_its_recorded_hash_and_no_other_file_is_there() {
    let there: BTreeSet<String> = std::fs::read_dir(root())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    let expected = KEPT.iter().map(|k| k.dir).chain(["README.md"]);
    assert_eq!(there, expected.map(String::from).collect());
    for k in &KEPT {
        check(&k.tree(), k.files, k.facts).unwrap_or_else(|e| panic!("{}: {e}", k.dir));
    }
}

#[test]
fn a_changed_byte_in_any_kept_file_is_found() {
    for k in &KEPT {
        let whole = k.tree();
        let found = |t: &Tree| check(t, k.files, k.facts).is_err();
        for (name, bytes) in &whole {
            let mut t = whole.clone();
            let b = t.get_mut(name).unwrap();
            match bytes.len() {
                0 => b.push(0),
                n => b[n / 2] ^= 1,
            }
            assert!(found(&t), "{name} changed");
            t.remove(name);
            assert!(found(&t), "{name} missing");
        }
        let mut long = whole.clone();
        long.get_mut("store/STORE").unwrap().resize(1 << 16, 0);
        let e = check(&long, k.files, k.facts).unwrap_err();
        assert!(e.starts_with("STORE holds 65536 bytes"), "{e}");
        for extra in ["store/log/extra.kvl", "extra"] {
            let mut t = whole.clone();
            t.insert(extra.into(), Vec::new());
            assert!(found(&t), "{extra} added");
        }
    }
}

#[test]
fn the_kept_files_are_under_one_mebibyte_together() {
    let single = Path::new(env!("CARGO_MANIFEST_DIR")).join("../kvik/tests/kept");
    let bytes: usize = [root(), single]
        .iter()
        .flat_map(|d| read_tree(d).into_values())
        .map(|b| b.len())
        .sum();
    assert!(bytes < 1 << 20, "{bytes} bytes");
}

#[test]
fn a_kept_store_opens_verifies_appends_and_reopens() {
    for k in &KEPT {
        opens_verifies_appends_and_reopens(k);
    }
}

fn opens_verifies_appends_and_reopens(k: &Kept) {
    let (fs, clock, kept) = k.load();
    assert_clean(&fs, &clock, "as kept");

    let reader = Reader::open(ReaderConfig::new(DIR).env(env(&fs, &clock, 1 << 41))).unwrap();
    assert_eq!(dump(&reader, k.until), kept, "a reader");
    let names = reader.series(TEMPERATURE).unwrap().names;
    assert_eq!(names, [TEMPERATURE, ALIAS]);
    drop(reader);

    let wrong = block_on(Store::open(config(&fs, &clock, FIRST_ZONE, 1 << 42)));
    match wrong.map(|_| ()) {
        Err(OpenError::SiteZoneMismatch { in_force, .. }) => assert_eq!(in_force, ZONE),
        other => panic!("{other:?}"),
    }

    let store = block_on(Store::open(config(&fs, &clock, ZONE, 1 << 43))).unwrap();
    assert_eq!(dump(&store.reader(), k.until), kept, "the writer");
    assert!(matches!(store.health(), Health::Ok), "{:?}", store.health());
    assert!(store.losses().is_empty() && store.attention().is_empty());
    let ids = NAMES.map(|n| store.series(n).unwrap().id);
    assert_eq!(store.series(ALIAS).unwrap().id, ids[0]);

    let mut consumer = block_on(store.consumer(CONSUMER, Start::Now, Select::None)).unwrap();
    let routes: Vec<_> = consumer
        .routes()
        .unwrap()
        .into_iter()
        .map(|r| r.1)
        .collect();
    assert_eq!(routes, [funnel(ids[3])]);
    let gates: Vec<_> = consumer
        .gates()
        .unwrap()
        .into_iter()
        .map(|g| (g.1, g.2))
        .collect();
    assert_eq!(gates, [(GATE.to_owned(), gate(ids[0]))]);
    let (facts, states) = drain(&mut consumer);
    let door = door_history(&kept);
    assert!(!facts.is_empty() && facts.len() < door.len());
    assert_eq!(facts, door[door.len() - facts.len()..]);
    // Four days are past `replay_max`: the resync alone, with the gate's state.
    assert_eq!(states, [GateState::Level(1)]);

    let mut last = k.until;
    for n in 0..24i64 {
        let t = k.until + Span::from_secs(n * HOUR);
        let mut b = vec![
            Reading::new(ids[0], t, Value::F64(19.0)),
            Reading::new(ids[1], t, Value::F64(1_000.0 + n as f64)),
            Reading::new(ids[2], t, Value::F64(4.5)),
            Reading::new(ids[3], t, Value::Bool(n % 2 == 0)),
            Reading::new(ids[4], t, Value::State(1)),
            Reading::new(ids[5], t, Value::Text(format!("new {n}"))),
            Reading::new(ids[6], t + Span::from_secs(-HOUR), Value::F64(0.5)),
            Reading::new(ids[7], t, Value::F64(7.0)).changed_at(1),
        ];
        if n == 0 {
            let before = t + Span::from_secs(-HOUR);
            b.push(Reading::new(ids[0], before, Value::F64(31.0)));
            b.push(Reading::new(ids[7], before, Value::F64(-2.0)).changed_at(9));
        }
        let ack = block_on(store.emit(&b)).unwrap();
        assert_eq!(ack.refused().count(), 0);
        last = t + Span::from_secs(HOUR);
        clock.advance(Duration::from_secs(HOUR as u64));
        store.tick().unwrap();
    }
    let after = dump(&store.reader(), last);
    let (old, new) = (history(&kept), history(&after));
    assert!(old.is_subset(&new), "{:#?}", old.difference(&new));
    assert_eq!(new.len(), old.len() + 24 * NAMES.len() + 2);
    assert_eq!(
        windows(&store.reader()),
        kept[kept.find("window ").unwrap()..]
    );
    drop(consumer);
    block_on(store.shutdown()).unwrap();
    drop(store);
    assert_clean(&fs, &clock, "after new readings");

    let store = block_on(Store::open(config(&fs, &clock, ZONE, 1 << 44))).unwrap();
    assert_eq!(dump(&store.reader(), last), after, "opened again");
    assert!(matches!(store.health(), Health::Ok), "{:?}", store.health());
    assert!(store.losses().is_empty());
    let mut consumer = block_on(store.consumer(CONSUMER, Start::Now, Select::None)).unwrap();
    let door = door_history(&after);
    let (facts, states) = drain(&mut consumer);
    assert_eq!(facts, door[door.len() - 24..]);
    assert_eq!(states, [GateState::Level(0), GateState::Level(0)]);
    drop(consumer);
    block_on(store.shutdown()).unwrap();
    drop(store);

    compacts_with_the_kept_files(&fs, &clock, last, &after);
}

/// The segment in use when the store was kept is sealed and compacted beside the kept compacted files. No merge takes
/// a kept file: each of their days is merged, and week merges are off.
fn compacts_with_the_kept_files(fs: &MemFs, clock: &ManualClock, last: Timestamp, facts: &str) {
    let kept = compacted(fs);
    let mut c =
        config(fs, clock, ZONE, 1 << 45).compaction(CompactionConfig::default().enabled(true));
    c.log.seal_interval = Duration::from_secs(1);
    let store = block_on(Store::open(c)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while compacted(fs).is_subset(&kept) {
        assert!(Instant::now() < deadline, "no compacted file");
        std::thread::sleep(Duration::from_millis(50));
        store.tick().unwrap();
        store.settle().unwrap();
    }
    assert_eq!(dump(&store.reader(), last), facts, "compacted");
    assert!(matches!(store.health(), Health::Ok), "{:?}", store.health());
    block_on(store.shutdown()).unwrap();
    drop(store);
    // A shutdown may leave the temporary files of a merge it cut short.
    let (rows, _) = verify(env(fs, clock, 1 << 50));
    let mut bad = not_ok(&rows);
    bad.retain(|r| !r.contains(",temp,warning,"));
    assert!(bad.is_empty(), "after a compaction: {bad:#?}");
}

fn compacted(fs: &MemFs) -> BTreeSet<PathBuf> {
    let mut paths = fs.paths();
    paths.retain(|p| p.extension().is_some_and(|e| e == "kvc"));
    paths.into_iter().collect()
}

#[test]
fn the_kept_store_needs_its_compacted_file() {
    for k in &KEPT {
        let (fs, clock, _) = k.load();
        let file = fs
            .paths()
            .into_iter()
            .find(|p| p.extension().is_some_and(|e| e == "kvc"))
            .unwrap();
        let at = fs.read(&file).unwrap().len() / 2;
        let byte = fs.read(&file).unwrap()[at];
        fs.poke(&file, at, &[byte ^ 1]);
        let (rows, ok) = verify(env(&fs, &clock, 1 << 50));
        let name = file.file_name().unwrap().to_str().unwrap();
        assert!(
            !ok && not_ok(&rows).iter().any(|r| r.contains(name)),
            "{rows}"
        );
    }
}
