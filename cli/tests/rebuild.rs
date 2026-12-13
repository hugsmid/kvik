//! `kvik rebuild` opens the store as its writer: refused while a writer holds it, and with the writer shut it
//! rebuilds and leaves no `REBUILD` marker.

mod common;

use common::Fixture;

#[test]
fn rebuild_is_refused_while_a_writer_holds_the_store() {
    let f = Fixture::new();
    let e = f.run("rebuild").unwrap_err();
    assert!(matches!(e, kvik_cli::Error::Rebuild(_)), "{e}");
    assert_eq!(e.exit_code(), 1);
}

#[test]
fn rebuild_with_the_writer_shut_succeeds_and_leaves_no_marker() {
    let mut f = Fixture::new();
    f.shut();
    f.run("rebuild").unwrap();
    assert!(
        f.files().iter().all(|(p, _)| !p.ends_with("REBUILD")),
        "a marker remained"
    );
    f.run("series").unwrap();
}

#[test]
fn rebuild_takes_no_pattern() {
    let mut f = Fixture::new();
    f.shut();
    assert!(matches!(
        f.run("rebuild site/x"),
        Err(kvik_cli::Error::Usage(_))
    ));
}

/// Q-8462: `REBUILD` is a known name (`format.md` A.12), not a warning.
#[test]
fn verify_beside_an_unfinished_rebuild_marker_does_not_warn() {
    let mut f = Fixture::new();
    f.shut();
    {
        use kvik_log::fs::{Fs, OpenMode};
        let m =
            f.fs.open(&f.dir.join("REBUILD"), OpenMode::CreateNew)
                .unwrap();
        m.write_at(b"1 1\n", 0).unwrap();
        m.sync_all().unwrap();
    }
    let out = f.run("verify --no-lease").unwrap();
    assert!(out.contains("REBUILD"), "{out}");
}

/// Q-8820: `derived/disk-samples`, saved by any health or status call, is a known name (`format.md` A.12).
#[test]
fn verify_after_a_health_call_accepts_the_disk_samples_file() {
    let mut f = Fixture::new();
    let _ = f.store.as_ref().unwrap().health();
    assert!(
        f.files()
            .iter()
            .any(|(p, _)| p.ends_with("derived/disk-samples")),
        "the health call saved no samples"
    );
    f.shut();
    let (text, done) = f.run_both("verify --no-lease", f.env.clone());
    done.unwrap_or_else(|e| panic!("{e}: {text}"));
    assert!(!text.contains("malformed"), "{text}");
}
