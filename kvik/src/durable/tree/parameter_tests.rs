//! A changed expected interval (spec §2.1): the staleness limit that follows it reaches every stored node, and the
//! stored levels stay those of the definition (§5.1).

use std::time::Duration;

use super::rebuild_tests::{assert_model, step_until};
use super::tests::{Store, assert_t1, history, tree_state, wait_started};
use crate::series::ParameterChange;
use crate::time::Timestamp;

#[test]
fn a_changed_expected_interval_rebuilds_the_nodes_and_keeps_the_levels() {
    let mut st = Store::new("interval-change");
    // The start before the readings leaves the stop a checkpoint (Q-1428).
    wait_started(&st);
    history(&mut st);
    let old = st.params();
    st.stop();
    let (_, before) = tree_state(&st.fs, &st.dir);
    assert_t1(&old, st.id.0, &st.current, &before);
    st.reopen();
    // An hour: a series defined with it stores neither level.
    let change = ParameterChange::default().expected_interval(Duration::from_secs(3_600));
    let (id, clock) = (st.id, st.clock.clone());
    crate::durable::read::chunk_rig::moving(&clock, || {
        st.w.set_parameters(id, Timestamp::MIN, &change).unwrap();
    });
    let new = st.params();
    assert_ne!(new.staleness, old.staleness);
    step_until(&st, "the series is rebuilt", |r| {
        !r.floors.is_empty() && r.floors.iter().all(|f| !f.rebuilding)
    });
    st.stop();
    let (root, vis) = tree_state(&st.fs, &st.dir);
    assert_t1(&new, id.0, &st.current, &vis);
    assert_model(&st, &root, &vis);
    assert!(vis.keys().any(|k| k.1 == 2), "the 15-minute level is kept");
    assert!(
        before.keys().eq(vis.keys()) && before != vis,
        "the same nodes, folded under the new limit"
    );
}
