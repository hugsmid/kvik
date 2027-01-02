use std::sync::Arc;

use kvik_log::manifest::LostRange;

use super::*;
use crate::durable::loss::Served;
use crate::durable::tree::loss_tests::found::fact_batches;
use crate::durable::tree::tests::{Store, a_find};
use crate::types::Intent;

#[test]
fn a_scan_that_fails_inside_a_lost_range_notes_what_it_read_as_no_later_round_reads_it() {
    let mut st = Store::new_hand("take-fails");
    for k in [30, 20, 10] {
        st.emit(Intent::Normal, &[(k, Some(1.0))]);
    }
    st.stop();
    let batches = fact_batches(&st.fs, &st.dir);
    let [a, b] = [&batches[0], &batches[1]];
    let latch = Latch::default();
    latch.note(&[a_find(0, a.first.sequence, b.last.sequence)]);
    let recorded: Arc<[LostRange]> = [].into();
    let out = || {
        let left_out = latch.left_out(&recorded, Served::AsMet);
        left_out.log().iter().collect::<Vec<_>>()
    };
    let mut log = crate::durable::tree::loss_tests::found::log(&st.fs, &st.dir);
    let mut round = |fail: bool| {
        let mut read = Vec::new();
        let got = take(&mut log, 1, None, &latch, &mut 0, |events, _| {
            for e in events {
                let ReadEvent::Batch(e) = e else { continue };
                read.push(e.first);
                if fail && e.first == a.first {
                    st.fs.fail_reads(Some(kvik_log::store::LOG_DIR));
                }
            }
            Vec::new()
        });
        st.fs.fail_reads(None);
        assert_eq!(got.is_err(), fail);
        read
    };
    assert_eq!(round(true).last(), Some(&a.first));
    assert_eq!(out(), [(b.first, b.last)]);
    assert_eq!(round(false).first(), Some(&b.first));
    assert_eq!(out(), []);
}
