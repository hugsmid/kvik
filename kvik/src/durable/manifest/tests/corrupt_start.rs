use kvik_files::rebuild::{Finality, LocalFile, LocalState, Verdict, Verifier, rebuild_manifest};

use super::*;

/// Never consulted here: the rebuild below lists no local file.
struct Unused;

impl Verifier for Unused {
    fn verify(&self, _: &[&LocalFile], _: &[&LocalFile]) -> Verdict {
        unreachable!("no local file is listed")
    }
}

#[test]
fn the_log_start_reads_a_manifest_the_rebuild_wrote() {
    let r = rig("q8273", true);
    let w = Writer::open(&r.config).unwrap();
    let mut d = slot(&w).drive().unwrap();
    d.append(Body::Empty, 6).unwrap();
    d.append(Body::Empty, 7).unwrap();
    let store_id = w.store_id;
    let image = read_image(&manifest_bytes(&r.fs, &r.dir), &store_id).unwrap();
    let middle = image.records[image.records.len() - 2].offset;
    drop(d);
    w.shutdown().unwrap();
    drop(w);
    r.fs.poke(&r.dir.join(MANIFEST), middle as usize + 20, b"\xff\xff");
    assert!(read_manifest(&manifest_bytes(&r.fs, &r.dir), &store_id).is_err());
    let state = LocalState {
        files: &[],
        losses: &[],
        lease_epoch: 0,
        mark_file_id: 0,
    };
    let (appender, _) =
        rebuild_manifest(&r.fs, &r.dir, store_id, state, &Unused, Finality::Final, 1).unwrap();
    drop(appender);
    read_manifest(&manifest_bytes(&r.fs, &r.dir), &store_id).unwrap();
    let w = Writer::open(&r.config).unwrap();
    w.shutdown().unwrap();
}
