use std::path::PathBuf;

use super::ends_consumers;
use crate::error::Fault;

#[test]
fn a_corrupt_manifest_alone_does_not_end_a_consumer() {
    assert!(!ends_consumers(&Fault::ManifestCorrupt { epoch: 7 }));
    let path = PathBuf::from("log");
    for f in [
        Fault::Io {
            op: "write",
            path: path.clone(),
            kind: std::io::ErrorKind::Other,
        },
        Fault::SyncFailed { path: path.clone() },
        Fault::NoSpace { path },
        Fault::Drill,
        Fault::Superseded { generation: 2 },
    ] {
        assert!(ends_consumers(&f), "{f}");
    }
}
