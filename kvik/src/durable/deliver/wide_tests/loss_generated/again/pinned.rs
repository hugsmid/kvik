//! Drawn histories kept as cases (Q-13776).

use super::*;

/// The index that picks `n * raw / 2^64` of `n`.
fn index(raw: u64) -> Index {
    let mut r = TestRunner::deterministic();
    let of = |n: usize| ((n as u128 * u128::from(raw)) >> 64) as usize;
    loop {
        let i = any::<Index>().new_tree(&mut r).unwrap().current();
        if (1..12).all(|n| i.index(n) == of(n)) {
            return i;
        }
    }
}

#[test]
fn windows_count_the_facts_of_a_batch_found_lost_and_never_recorded_that_reads_whole_at_the_next_start()
 {
    let h = History {
        bounds: (65536, 8192, 32768),
        small: false,
        twin: false,
        shapes: vec![(2, 5, 90000000000000, false, 1, 0)],
        before: vec![
            ((0, vec![(86400022150270, 254)]), vec![Op::Open]),
            (
                (
                    0,
                    vec![
                        (344700000000000, 9),
                        (196345808971507, 14),
                        (95335812601738, 12),
                        (39091886894915, 182),
                        (183868438698357, 90),
                        (349200000000000, 231),
                        (55014437744381, 123),
                        (31947766174547268, 166),
                        (37151304110145, 161),
                    ],
                ),
                vec![Op::Late((0, vec![(89314201773620, 171)]))],
            ),
            (
                (
                    2,
                    vec![
                        (21688536576387694, 163),
                        (57180208196769, 38),
                        (350771900033177, 156),
                        (119192270725193, 127),
                        (101296831791515, 178),
                        (137073164767887, 246),
                        (92748175040382, 208),
                        (42299698774920, 78),
                        (343429583895483, 7),
                        (279000000000000, 90),
                    ],
                ),
                vec![
                    Op::Emit(
                        2,
                        vec![
                            (7659380569477, 18),
                            (4085927486852, 203),
                            (5303764325671, 138),
                            (129002458615, 3),
                        ],
                        false,
                    ),
                    Op::Storm(0, 3, 6, 211),
                ],
            ),
        ],
        place: Place::Empty,
        losses: vec![Loss {
            which: index(16889934226259755940),
            unmet: vec![Op::Open, Op::Restart(false)],
            met: Met::Found {
                writer: true,
                outside: false,
            },
            then: vec![
                Op::Late((
                    2,
                    vec![
                        (68400000000000, 205),
                        (45117834269104, 58),
                        (243900000000000, 147),
                        (327425632844773, 30),
                        (379280660988548, 173),
                        (1075933980918259, 129),
                        (236700000000000, 69),
                    ],
                )),
                Op::Late((
                    2,
                    vec![
                        (8566996773730855, 60),
                        (23116560653990447, 20),
                        (151643420913806, 245),
                        (21143609753056, 16),
                        (305260364720377, 159),
                        (144900000000000, 70),
                        (18348027252359, 182),
                        (5150446473367563, 113),
                    ],
                )),
                Op::Late((
                    0,
                    vec![
                        (78077109164516, 102),
                        (106037322676881, 43),
                        (413107837472895, 150),
                        (439200000000000, 243),
                        (4846704822288914, 17),
                    ],
                )),
            ],
            place: Place::Empty,
        }],
        again: Some(Again {
            which: index(10381597406290571888),
            with: None,
            next: Next::Lost,
            other: index(0),
            query: false,
            before: Place::Empty,
            back: Back::Withdrawn,
            open: true,
            restored: vec![
                Op::Checkpoint,
                Op::Emit(
                    2,
                    vec![
                        (6397981077445, 105),
                        (519875576457, 18),
                        (6698976479731, 75),
                        (845153450671, 233),
                        (8844057447541, 222),
                        (630282598481, 74),
                        (7951920250474, 189),
                        (154274949262, 222),
                        (9298917520560, 236),
                        (5119875872442, 94),
                    ],
                    false,
                ),
                Op::Advance(2082980432707),
            ],
            whole: Place::Checkpoint,
            met: Met::Found {
                writer: true,
                outside: false,
            },
            lost: vec![
                Op::Emit(
                    0,
                    vec![
                        (7210113934423, 48),
                        (8606491228610, 20),
                        (737081541484, 171),
                        (4533469406040, 219),
                        (3082850594347, 210),
                        (220794826576, 129),
                        (1762226277079, 101),
                        (2558570992912, 179),
                    ],
                    false,
                ),
                Op::Open,
                Op::Advance(12351280989853),
            ],
            last: Place::Checkpoint,
        }),
    };
    run(&h, &mut super::super::Seen::default());
}

/// The first query meets the batch lost again, and only the second finds the other whole: the last fact before the window.
#[test]
fn a_window_counts_from_a_batch_that_reads_whole_once_the_queries_have_met_both_that_changed_places()
 {
    let h = History {
        bounds: (65536, 8192, 32768),
        small: false,
        twin: true,
        shapes: vec![(1, 6, 223208000000000, false, 1, 0)],
        before: vec![
            (
                (0, vec![(7200000002777, 167)]),
                vec![Op::Emit(
                    2,
                    vec![
                        (5306877090223, 161),
                        (1485484584490, 225),
                        (885588930805, 72),
                        (783028460559, 41),
                        (217464276332, 70),
                        (1572682150768, 14),
                    ],
                    true,
                )],
            ),
            (
                (
                    1,
                    vec![
                        (1340545602767237, 250),
                        (62005097478365, 138),
                        (223200000000000, 152),
                    ],
                ),
                vec![],
            ),
            (
                (
                    0,
                    vec![
                        (363500858188779, 87),
                        (362078764007082, 224),
                        (71254532215546, 58),
                        (58500000000000, 42),
                        (312300000000000, 13),
                    ],
                ),
                vec![],
            ),
        ],
        place: Place::Settle,
        losses: vec![Loss {
            which: index(11628644075720960668),
            unmet: vec![],
            met: Met::Recorded,
            then: vec![],
            place: Place::Settle,
        }],
        again: Some(Again {
            which: index(14688092333051845304),
            with: None,
            next: Next::Swap,
            other: index(14378296619135539375),
            query: true,
            before: Place::Checkpoint,
            back: Back::Withdrawn,
            open: false,
            restored: vec![
                Op::Emit(
                    0,
                    vec![
                        (1020420561543, 142),
                        (8187939863129, 221),
                        (672897332096, 21),
                        (747361170767, 38),
                        (4537242872336, 189),
                        (3368632357269, 137),
                        (700467455707, 152),
                        (1928877818816, 1),
                        (7717202207158, 20),
                        (7085328377760, 158),
                        (4037145510279, 115),
                    ],
                    false,
                ),
                Op::Query,
            ],
            whole: Place::Empty,
            met: Met::Found {
                writer: true,
                outside: false,
            },
            lost: vec![],
            last: Place::Settle,
        }),
    };
    run(&h, &mut super::super::Seen::default());
}
