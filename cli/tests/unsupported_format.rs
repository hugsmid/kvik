//! A file of a newer major version is a version refusal the tool names with the file and the version found
//! (`format.md` A.3, A.18; Q-7060).

mod common;

use common::Fixture;
use kvik_log::directory::{self, Family};
use kvik_log::header::{FileHeader, HEADER_LEN, kind};

fn newer(b: &[u8]) -> [u8; HEADER_LEN] {
    let mut h = FileHeader::decode(b).unwrap();
    h.format_major = kvik_log::FORMAT_MAJOR + 1;
    h.encode()
}

#[test]
fn a_manifest_of_a_newer_major_is_unsupported_with_the_version_found_and_the_file_named() {
    let mut f = Fixture::new();
    f.shut();
    let path = f.dir.join("MANIFEST");
    let h = newer(&f.fs.read(&path).unwrap());
    f.fs.poke(&path, 0, &h);
    let e = f.run("health").unwrap_err();
    // Exit 1 (`main.rs`): neither a usage error nor an invalid query.
    assert!(
        matches!(
            &e,
            kvik_cli::Error::Open(kvik::OpenError::UnsupportedFormat { file, .. }) if *file == path
        ),
        "{e:?}"
    );
    let text = redact_store(&e.to_string(), &f.dir);
    insta::assert_snapshot!(text);
}

#[test]
fn health_names_a_status_file_of_a_newer_version() {
    let mut f = Fixture::new();
    f.shut();
    let store_id = f.store_id();
    let h = FileHeader::new(kind::STATUS, 0, 1 << 40, 0, store_id).encode();
    directory::write_file(&f.fs, &f.dir, Family::Status, 1 << 40, &newer(&h)).unwrap();
    let out = f.run("health").unwrap();
    let lines: Vec<&str> = out.lines().filter(|l| l.contains("unsupported")).collect();
    insta::assert_snapshot!(lines.join("\n"));
}

/// Errors quote paths with `{:?}`, which doubles a Windows separator, so the store prefix is matched in every spelling.
fn redact_store(text: &str, dir: &std::path::Path) -> String {
    let quoted = format!("{dir:?}");
    let quoted = quoted.trim_matches('"');
    let mut out = text.to_owned();
    for prefix in [quoted, &dir.display().to_string()] {
        for sep in ["\\\\", "\\", "/"] {
            out = out.replace(&format!("{prefix}{sep}"), "<store>/");
        }
    }
    out
}
