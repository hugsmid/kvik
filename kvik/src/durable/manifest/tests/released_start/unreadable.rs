//! Q-4532: an unreadable compacted file or manifest over a released prefix is an error, never "no entries".

use super::*;
use crate::config::ReaderConfig;
use crate::read::View;
use crate::store::Reader;
use crate::time::TimeRange;

fn drop_registry(r: &Rig) {
    let reg = r.dir.join(kvik_log::registry::REGISTRY_DIR);
    for p in r.fs.paths().into_iter().filter(|p| p.starts_with(&reg)) {
        r.fs.remove_file(&p).unwrap();
    }
}

fn poke_compacted(r: &Rig) {
    let data = r.dir.join("data");
    for p in r.fs.paths() {
        if p.starts_with(&data) && p.extension().is_some_and(|e| e == "kvc") {
            r.fs.poke(&p, 0, b"XXXXXXXX");
        }
    }
}

/// The facts of every known series through a fresh reader, or the first other error.
fn read_all(r: &Rig) -> Result<usize, String> {
    let reader = Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone()))
        .map_err(|e| e.to_string())?;
    let all = TimeRange {
        from: Timestamp(i64::MIN),
        to: Timestamp(i64::MAX),
    };
    let mut n = 0;
    for id in 0..8 {
        match reader.facts(SeriesId(id), all, View::Current) {
            Ok(it) => {
                for f in it {
                    f.map_err(|e| e.to_string())?;
                    n += 1;
                }
            }
            Err(e) if e.to_string() == "unknown series" => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(n)
}

#[test]
fn a_reader_from_the_kept_log_after_a_release_with_a_compacted_file_unreadable_errs() {
    let r = released_store("reader-unreadable-kvc");
    drop_registry(&r);
    let whole = read_all(&r).expect("readable before the damage");
    assert!(whole > 0);
    poke_compacted(&r);
    let got = read_all(&r);
    assert!(
        got.as_ref().is_err_and(|e| e.contains("could not be read")),
        "{got:?}"
    );
}

#[test]
fn a_reader_from_the_kept_log_after_a_release_with_the_manifest_unreadable_errs() {
    let r = released_store("reader-unreadable-manifest");
    drop_registry(&r);
    r.fs.poke(&r.dir.join(MANIFEST), 0, b"XXXXXXXX");
    let got = read_all(&r);
    assert!(got.is_err(), "{got:?}");
}

#[test]
fn a_start_after_a_release_with_the_manifest_unreadable_refuses() {
    let r = released_store("start-unreadable-manifest");
    drop_registry(&r);
    r.fs.poke(&r.dir.join(MANIFEST), 0, b"XXXXXXXX");
    let got = Writer::open(&r.config).map(|_| ());
    assert!(got.is_err(), "{got:?}");
}

fn newer_major_compacted(r: &Rig) -> Vec<std::path::PathBuf> {
    let data = r.dir.join("data");
    let mut out = Vec::new();
    for p in r.fs.paths() {
        if p.starts_with(&data) && p.extension().is_some_and(|e| e == "kvc") {
            let b = r.fs.read(&p).unwrap();
            let mut h = kvik_log::header::FileHeader::decode(&b).unwrap();
            h.format_major = kvik_log::FORMAT_MAJOR + 1;
            r.fs.poke(&p, 0, &h.encode());
            out.push(p);
        }
    }
    out
}

#[test]
fn a_start_after_a_release_with_a_compacted_file_of_a_newer_major_is_unsupported_naming_it() {
    let r = released_store("start-newer-kvc");
    drop_registry(&r);
    let poked = newer_major_compacted(&r);
    match Writer::open(&r.config).map(|_| ()) {
        Err(crate::error::OpenError::UnsupportedFormat { file, found, .. }) => {
            assert!(poked.contains(&file), "{file:?} not in {poked:?}");
            assert_eq!(found, u32::from(kvik_log::FORMAT_MAJOR) + 1);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_reader_after_a_release_with_a_compacted_file_of_a_newer_major_names_it() {
    let r = released_store("reader-newer-kvc");
    drop_registry(&r);
    let poked = newer_major_compacted(&r);
    let got = read_all(&r).unwrap_err();
    assert!(
        poked.iter().any(|p| got.contains(&p.display().to_string())),
        "{got} names none of {poked:?}"
    );
    assert!(!got.contains("could not be read"), "{got}");
}
