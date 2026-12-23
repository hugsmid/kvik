//! Arbitrary bytes as an uploaded record, a marker and an object key (`format.md` A.17).

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    kvik_backup::fuzz::decode_uploaded(data);
});
