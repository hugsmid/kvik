//! Single histories of the property.

use super::*;

fn emit(gauge: usize, dt: u64, v: f64, with: Option<f64>) -> Op {
    Op::Emit { gauge, dt, v, with }
}

/// The reset point owed at that start is not confirmed when the power goes.
#[test]
fn a_power_loss_takes_a_checkpoint_the_start_read_unsynced_and_the_next_start_goes_by_the_one_before()
 {
    let legs = [
        Leg {
            ops: vec![
                emit(1, 6, 62.85028844279564, Some(95.78652158241076)),
                Op::Take(usize::MAX),
            ],
            confirm: 5,
            stop: Stopped::Reboot,
            down: 25,
            directory: Some(3),
            damage: vec![],
        },
        Leg {
            ops: vec![
                Op::Note(10),
                emit(1, 3, 0.0, None),
                Op::Tick(30),
                Op::Unwatch(1),
                emit(0, 6, 0.0, Some(99.33793269230252)),
                emit(1, 11, 0.0, Some(100.0)),
                Op::Note(2),
            ],
            confirm: 1,
            stop: Stopped::Clean,
            down: 0,
            directory: Some(7),
            damage: vec![2_636_204_923_660_311_901],
        },
        Leg {
            ops: vec![emit(1, 3, 100.0, None), Op::Tick(2)],
            confirm: 2,
            stop: Stopped::KillUnsynced,
            down: 0,
            directory: Some(3),
            damage: vec![3_114_205_402_650_647_791, 18_096_331_797_986_916_729],
        },
        Leg {
            ops: vec![
                emit(0, 1, 99.35377869256621, None),
                emit(1, 4, 0.0, Some(100.0)),
            ],
            confirm: 0,
            stop: Stopped::Power,
            down: 58,
            directory: Some(6),
            damage: vec![14_162_546_093_303_041_794],
        },
    ];
    let reach = follow(&BTreeSet::from([0, 2]), false, &legs).unwrap();
    assert_eq!((reach.unconfirmed, reach.taken), (1, 1));
}
