//! Arbitrary bytes as the local tier records and as a stream of steps folded into a catalogue (`format.md` A.14
//! `0x27`, `0x29`, `0x2A`): no input may panic or leave a refused record's effect behind.

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    kvik_files::fuzz::cold_records(data);
});
