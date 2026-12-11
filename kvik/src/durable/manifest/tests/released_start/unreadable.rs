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

/// The outcome of `run` with the `skip`-th later read of the manifest failing, for every `skip` until one runs clean.
fn each_manifest_read_failing<T>(r: &Rig, mut run: impl FnMut() -> T) -> Vec<T> {
    (0..16)
        .map(|skip| {
            r.fs.restart();
            r.fs.fail_nth(FaultOp::Read, MANIFEST, skip, std::io::ErrorKind::Other);
            let got = run();
            r.fs.restart();
            got
        })
        .collect()
}

fn reader_whole(opened: &Reader) -> Result<usize, String> {
    let all = TimeRange {
        from: Timestamp(i64::MIN),
        to: Timestamp(i64::MAX),
    };
    let mut n = 0;
    for id in 0..8 {
        match opened.facts(SeriesId(id), all, View::Current) {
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

fn open_reader(r: &Rig) -> Reader {
    Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap()
}

#[test]
fn the_query_view_over_a_released_prefix_with_the_manifest_unreadable_errs() {
    let r = released_store("query-view-unreadable");
    let whole = read_all(&r).unwrap();
    let mut named = 0;
    for skip in 0..8 {
        let opened = open_reader(&r);
        r.fs.fail_nth(FaultOp::Read, MANIFEST, skip, std::io::ErrorKind::Other);
        let got = reader_whole(&opened);
        r.fs.restart();
        assert!(
            got.as_ref().is_err() || got == Ok(whole),
            "skip {skip}: {got:?} of {whole}"
        );
        named += usize::from(got.is_err_and(|e| e.contains("MANIFEST\" is corrupt")));
    }
    assert!(named > 0, "the round names the manifest corrupt");
}

#[test]
fn a_catalogue_that_cannot_be_judged_is_origin_before_a_release_and_an_error_after() {
    let (r, w, _) = sealed_store("judge-before-after", 3);
    let _ = compact_and_release(&r, &w, 2, false);
    w.shutdown().unwrap();
    drop(w);
    let whole = read_all(&r).unwrap();
    let mut corrupt = 0;
    for skip in 0..8 {
        let opened = open_reader(&r);
        r.fs.fail_nth(FaultOp::Read, MANIFEST, skip, std::io::ErrorKind::Other);
        let got = reader_whole(&opened);
        r.fs.restart();
        corrupt += usize::from(got.as_ref().is_err_and(|e| e.contains("corrupt")));
        assert!(got.is_err() || got == Ok(whole), "skip {skip}: {got:?}");
    }
    assert_eq!(
        corrupt, 0,
        "before a release an unreadable catalogue is the origin"
    );
    let after = released_store("judge-after");
    let whole = read_all(&after).unwrap();
    let mut errs = 0;
    for skip in 0..8 {
        let opened = open_reader(&after);
        after
            .fs
            .fail_nth(FaultOp::Read, MANIFEST, skip, std::io::ErrorKind::Other);
        let got = reader_whole(&opened);
        after.fs.restart();
        if got.as_ref().is_err_and(|e| e.contains("corrupt")) {
            let held = opened.durable().unwrap().unwrap().cuts_held();
            assert_eq!(held, 0, "skip {skip}: the round releases its cut");
        }
        errs += usize::from(got.is_err());
        assert!(got.is_err() || got == Ok(whole), "skip {skip}: {got:?}");
    }
    assert!(errs > 0);
}

#[test]
fn a_manifest_open_failing_may_hide_a_released_prefix() {
    let (r, w, _) = sealed_store("prefix-open-fails", 2);
    let store_id = w.store_id;
    w.shutdown().unwrap();
    drop(w);
    assert!(!released_prefix_of(&r, &store_id));
    r.fs.fail_nth(FaultOp::Read, MANIFEST, 0, std::io::ErrorKind::Other);
    assert!(released_prefix_of(&r, &store_id));
}

#[test]
fn a_log_listing_failing_may_hide_a_released_prefix() {
    let (r, w, _) = sealed_store("prefix-listing-fails", 2);
    let store_id = w.store_id;
    w.shutdown().unwrap();
    drop(w);
    assert!(!released_prefix_of(&r, &store_id));
    r.fs.fail_nth(FaultOp::ReadDir, LOG_DIR, 0, std::io::ErrorKind::Other);
    assert!(released_prefix_of(&r, &store_id));
}

/// Q-4605: with any one read of the manifest failing, a start over a released prefix without a registry refuses
/// naming the manifest or opens whole; never opens on the origin's catalogue (the two `try_read` at the start).
#[test]
fn a_start_over_a_released_prefix_with_a_manifest_read_failing_refuses_or_opens_whole() {
    let r = released_store("start-read-fails");
    drop_registry(&r);
    let got = each_manifest_read_failing(&r, || {
        Writer::open(&r.config).map(|w| {
            let _ = w.shutdown();
        })
    });
    let first_ok = got.iter().position(Result::is_ok).expect("a clean start");
    for (skip, g) in got.iter().enumerate() {
        match g {
            Ok(()) => assert!(skip >= first_ok),
            Err(e) => {
                assert!(skip < first_ok, "skip {skip}: {e} after a clean start");
                assert!(
                    !matches!(e, crate::error::OpenError::RegistryMissing { .. }),
                    "skip {skip}: {e}"
                );
            }
        }
    }
}

/// Q-4605: the reader's unseeded seed (`reader/seed.rs`) with any one manifest read failing errs or reads whole.
#[test]
fn a_reader_seed_over_a_released_prefix_with_a_manifest_read_failing_errs_or_reads_whole() {
    let r = released_store("seed-read-fails");
    drop_registry(&r);
    let whole = read_all(&r).unwrap();
    let got = each_manifest_read_failing(&r, || read_all(&r));
    for (skip, g) in got.iter().enumerate() {
        assert!(
            g.is_err() || *g == Ok(whole),
            "skip {skip}: {g:?} of {whole}"
        );
    }
}

fn start_reads(r: &Rig) -> Vec<(bool, bool)> {
    let store_id = descriptor_id(r);
    let fs = &*r.config.env.fs;
    (0..4)
        .map(|skip| {
            r.fs.fail_nth(FaultOp::Read, MANIFEST, skip, std::io::ErrorKind::Other);
            let entries = crate::durable::open::released::compacted_entries(fs, &r.dir, store_id);
            r.fs.restart();
            r.fs.fail_nth(FaultOp::Read, MANIFEST, skip, std::io::ErrorKind::Other);
            let refused =
                crate::durable::open::released::refuse_unseeded(fs, &r.dir, store_id, |_| true);
            r.fs.restart();
            let manifest =
                |e: &crate::error::OpenError| e.to_string().contains("manifest could not be read");
            (
                entries.as_ref().is_err_and(manifest),
                refused.as_ref().is_err_and(manifest),
            )
        })
        .collect()
}

/// Q-4605: each `try_read` at the start, its manifest read failing over a released prefix, refuses naming the
/// manifest, never reads the origin's catalogue.
#[test]
fn the_starts_catalogue_reads_with_the_manifest_read_failing_refuse_naming_the_manifest() {
    let r = released_store("start-try-read-fails");
    let got = start_reads(&r);
    assert!(got.iter().any(|g| g.0), "compacted_entries: {got:?}");
    assert!(got.iter().any(|g| g.1), "refuse_unseeded: {got:?}");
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
        // Errors quote paths with `{:?}`, which doubles a Windows separator.
        poked.iter().any(|p| got.contains(&format!("{p:?}"))),
        "{got} names none of {poked:?}"
    );
    assert!(!got.contains("could not be read"), "{got}");
}
