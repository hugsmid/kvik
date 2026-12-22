//! Arbitrary bytes as a cursor file, a gate checkpoint and a store descriptor (`format.md` A.15, A.12).

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    kvik_log::fuzz::decode_control(data);
});
