//! What the saved-points property's histories reach (Q-13881).

use proptest::collection::vec;
use proptest::prelude::*;

use super::{Rig, Seen, Step, arb_step, common, run_on};

/// Saves a point at an acknowledged batch and loses it with the one before in a power loss, so a recovery entry voids
/// the point above an earlier position.
const VOID_BY_ENTRY: [Step; 6] = [
    Step::Sync,
    Step::Emit,
    Step::Emit,
    Step::Save(0),
    Step::PowerLoss(2),
    Step::Check,
];

/// The property's histories. A quarter are aimed at a point voided by a recovery entry, which about one in fifty
/// of the others reaches.
pub(super) fn arb_history() -> impl Strategy<Value = Vec<Step>> {
    let aimed = (vec(arb_step(), 0..4), vec(arb_step(), 0..30))
        .prop_map(|(before, after)| [before, VOID_BY_ENTRY.to_vec(), after].concat());
    prop_oneof![3 => vec(arb_step(), 1..40), 1 => aimed]
}

/// Every case the property counts, reached at any number of cases by histories compared as its own are.
#[test]
fn fixed_histories_reach_every_case_the_saved_points_property_counts() {
    let histories = [
        vec![Step::Emit, Step::Save(0), Step::Start(0)],
        VOID_BY_ENTRY.to_vec(),
        vec![
            Step::Emit,
            Step::Damage(0, false),
            Step::Save(0),
            Step::Emit,
            Step::Emit,
            Step::PowerLoss(2),
        ],
        vec![
            Step::PowerLoss(0),
            Step::Emit,
            Step::Save(0),
            Step::PowerLoss(0),
            Step::Emit,
            Step::Damage(0, true),
        ],
    ];
    let mut seen = Seen::default();
    for steps in histories {
        let rig = Rig::new();
        // Q-2521: a checkpoint's mark sync would keep the batches a power loss is to lose.
        common::settle::settle_retrying(|| rig.d().settle());
        run_on(rig, &steps, &mut seen);
    }
    seen.assert_reached();
}
