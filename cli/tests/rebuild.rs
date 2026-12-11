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
