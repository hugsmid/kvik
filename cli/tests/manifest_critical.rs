//! `kvik health` on a store whose MANIFEST holds an unknown critical field: a version refusal (`format.md` A.14).

mod common;

use common::Fixture;
use kvik_log::block::encode_block;
use kvik_log::manifest::{RECORD_EMPTY, encode_record, read_manifest};

#[test]
fn a_store_whose_manifest_holds_an_unknown_critical_field_does_not_open_for_health() {
    let mut f = Fixture::new();
    f.shut();
    let path = f.dir.join("MANIFEST");
    let m = read_manifest(&f.fs.read(&path).unwrap(), &f.store_id()).unwrap();
    let rec = encode_record(RECORD_EMPTY, m.last_epoch() + 1, 0, 0, None);
    let len = u32::from_le_bytes(rec[4..8].try_into().unwrap()) as usize;
    let mut body = rec[16..16 + len].to_vec();
    body.extend_from_slice(&[7, 0, 4, 0, 0, 0, 0, 0]);
    let mut block = Vec::new();
    encode_block(rec[0], rec[1], &body, &mut block).unwrap();
    f.fs.poke(&path, m.valid_end as usize, &block);
    let e = f.run("health").unwrap_err();
    // Exit 1 (`main.rs`): neither a usage error nor an invalid query.
    assert!(
        matches!(
            e,
            kvik_cli::Error::Open(kvik::OpenError::UnsupportedFormat { .. })
                | kvik_cli::Error::Query(kvik::QueryError::UnsupportedFormat { .. })
        ),
        "{e:?}"
    );
}
