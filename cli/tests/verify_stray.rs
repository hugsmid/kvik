//! `kvik verify` on files under names that are not theirs: identical copies of a store's files, and what lies under the
//! name of a segment not sealed yet or was moved aside by its seal (format.md A.12).

mod verify_support;

use kvik_files::residence::{RELEASED_NO_COPY, Residence};
use verify_support::*;

const FIRST: &str = "log/00000000-0000000000000001.kvl";
const COPY: &str = "log/00000000-0000000000000009.kvl";

/// Every row but `path`'s, and `path`'s own.
fn rows(g: &GoldenStore, args: &str, path: &str) -> (Vec<String>, Option<String>) {
    let (out, _) = g.run(&format!("verify --no-lease --format csv{args}"));
    let (own, rest): (Vec<_>, Vec<_>) = out
        .lines()
        .map(str::to_owned)
        .partition(|l| l.starts_with(&format!("{path},")));
    assert!(own.len() < 2, "{out}");
    (rest, own.into_iter().next())
}

/// Records segment 1 released and removes it.
fn release_first(g: &GoldenStore) {
    let segment = FileDescription {
        kind: man_kind::LOG_SEGMENT,
        class: FileClass::None,
        generation: 0,
        file_id: 1,
        range: Some(((0, 1), (0, 3))),
        hash: g.kvl1_hash,
        inputs: Vec::new(),
    };
    let body = Residence {
        segments: vec![segment],
        residence: RELEASED_NO_COPY,
    }
    .to_body();
    let mut man = g.read("MANIFEST");
    man.extend_from_slice(&ManRecord::new(4, 0, T0 + 27 * S, body).encode().unwrap());
    g.write("MANIFEST", &man);
    g.remove(FIRST);
}

#[test]
fn a_copy_is_a_stray_file_warning_with_its_original_present_and_released() {
    for (released, state) in [(false, "present"), (true, "released")] {
        for args in ["", " --quick"] {
            let g = GoldenStore::new();
            let bytes = g.read(FIRST);
            if released {
                release_first(&g);
            }
            let (without, none) = rows(&g, args, COPY);
            assert_eq!(none, None);
            g.write(COPY, &bytes);
            let (others, own) = rows(&g, args, COPY);
            assert_eq!(others, without, "released {released} args {args:?}");
            let own = own.unwrap();
            let want = format!(
                "{COPY},log-segment,warning,A.12,stray file: an identical copy of {FIRST} ({state})"
            );
            assert!(own.replace('"', "").starts_with(&want), "{own}");
        }
    }
}

/// Q-13691.
#[test]
fn a_file_a_seal_kept_aside_is_a_warning_whatever_it_holds() {
    for args in ["", " --quick"] {
        let g = GoldenStore::new();
        let bytes = g.read(FIRST);
        for (n, bytes) in [&bytes[..], &[0xEE; 900], &[]].into_iter().enumerate() {
            let path = format!("{FIRST}.aside-{n}");
            let (without, _) = rows(&g, args, &path);
            g.write(&path, bytes);
            let (others, own) = rows(&g, args, &path);
            assert_eq!(others, without, "{args:?}");
            let own = own.unwrap().replace('"', "");
            let want = format!("{path},aside,warning,A.12,stray file: found under");
            assert!(own.starts_with(&want), "{own}");
        }
    }
}

#[test]
fn a_file_beside_the_unsealed_segment_of_its_name_is_a_warning_and_no_copy() {
    let path = "log/00000000-0000000000000003.kvl";
    let g = GoldenStore::new();
    let (without, _) = rows(&g, "", path);
    let copy = g.read(FIRST);
    let mut changed = copy.clone();
    *changed.last_mut().unwrap() ^= 1;
    let mut elsewhere = copy.clone();
    let mut h = kvik_log::header::FileHeader::decode(&copy).unwrap();
    h.store_id[0] ^= 1;
    elsewhere[..kvik_log::header::HEADER_LEN].copy_from_slice(&h.encode());
    for (what, bytes, want) in [
        ("a copy", copy, "stray file: an identical copy of"),
        (
            "changed",
            changed,
            "stray file: not the segment of its name",
        ),
        (
            "another store's",
            elsewhere,
            "stray file: not the segment of its name",
        ),
        (
            "garbage",
            vec![0xEE; 900],
            "stray file: not the segment of its name",
        ),
    ] {
        g.write(path, &bytes);
        let (others, own) = rows(&g, "", path);
        assert_eq!(others, without, "{what}");
        let own = own.unwrap().replace('"', "");
        let want = format!("{path},log-segment,warning,A.12,{want}");
        assert!(own.starts_with(&want), "{what}: {own}");
    }
    g.remove(&path.replace(".kvl", ".open"));
    let own = rows(&g, "", path).1.unwrap();
    assert!(own.contains(",error,"), "{own}");
}

/// A listed segment is judged by its own checks, though an unsealed file stands beside it.
#[test]
fn a_damaged_listed_segment_beside_an_unsealed_file_is_an_error() {
    let g = GoldenStore::new();
    let mut bytes = g.read(FIRST);
    bytes[0] ^= 1;
    g.write(FIRST, &bytes);
    g.write(&FIRST.replace(".kvl", ".open"), &bytes);
    let own = rows(&g, "", FIRST).1.unwrap();
    assert!(own.contains(",error,"), "{own}");
}

#[test]
fn a_changed_copy_is_an_error() {
    for released in [false, true] {
        let g = GoldenStore::new();
        let mut bytes = g.read(FIRST);
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        if released {
            release_first(&g);
        }
        g.write(COPY, &bytes);
        let own = rows(&g, "", COPY).1.unwrap();
        assert!(
            own.starts_with(&format!("{COPY},log-segment,error,")),
            "{own}"
        );
    }
}

#[test]
fn a_copy_that_took_a_listed_segments_place_is_an_error() {
    let g = GoldenStore::new();
    let second = "log/00000000-0000000000000002.kvl";
    g.write(second, &g.read(FIRST));
    let own = rows(&g, "", FIRST.replace("01.", "02.").as_str())
        .1
        .unwrap();
    assert!(
        own.starts_with(&format!("{second},log-segment,error,")),
        "{own}"
    );
}

/// Q-13695: the files a store rebuilds or lists by record.
#[test]
fn a_copy_of_a_compacted_tree_or_registry_file_is_a_warning_that_names_it() {
    for (dir, ext, name) in [
        ("data", "kvc", "00000000-0000000000000fff.kvc"),
        ("data", "kvi", "00000000-0000000000000fff.kvi"),
        ("tree", "kvt", "00000000-0000000000000fff.kvt"),
        ("tree", "kvr", "root-0000000000000fff.kvr"),
        ("registry", "reg", "00000000-0000000000000fff.reg"),
    ] {
        let g = GoldenStore::new();
        let original =
            g.fs.paths()
                .into_iter()
                .filter_map(|p| Some(p.strip_prefix(&g.dir).ok()?.to_str()?.replace('\\', "/")))
                .find(|p| p.starts_with(dir) && p.ends_with(&format!(".{ext}")))
                .unwrap();
        let path = format!("{dir}/{name}");
        let (without, _) = rows(&g, "", &path);
        let mut bytes = g.read(&original);
        g.write(&path, &bytes);
        let (others, own) = rows(&g, "", &path);
        assert_eq!(others, without, "{path}");
        let own = own.unwrap();
        assert!(own.contains(",warning,A.12,"), "{own}");
        assert!(
            own.contains(&format!("identical copy of {original}")),
            "{own}"
        );
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        g.write(&path, &bytes);
        let own = rows(&g, "", &path).1.unwrap();
        assert!(own.contains(",error,"), "{own}");
    }
}
