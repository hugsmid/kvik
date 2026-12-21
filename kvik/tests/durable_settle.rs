//! `Store::settle` is a blocking call, like the Reader's (Q-3506): it needs no executor and returns once the tree
//! is at the durable cut.

mod common;

use common::block_on;
use common::durable::{World, gauge, num};

#[test]
fn settle_blocks_the_calling_thread_and_returns_without_an_executor() {
    let w = World::new("settle-blocking");
    let s = w.open();
    let g = block_on(s.define_series(gauge("site/meter/power"))).unwrap();
    for i in 0..50 {
        block_on(s.emit(&[num(g, i, i as f64)])).unwrap();
    }
    common::settle::settle_retrying(|| s.settle());
    common::settle::settle_retrying(|| s.settle());
}
