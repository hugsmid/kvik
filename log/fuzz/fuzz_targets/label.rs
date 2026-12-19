//! Arbitrary bytes as the fields of one label change (`format.md` A.6 type 10).

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    kvik_log::fuzz::decode_label(data);
});
