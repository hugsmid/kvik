//! Whatever is zeroed, cut or removed, a consumer passes no routed fact in silence, and the store records what is lost
//! and nothing else (`docs/spec.md` §4 Resync, §8 Corrupt block; I-9, I-16).

use std::sync::OnceLock;

use proptest::prelude::*;

use super::super::property::{Harm, apply, harms, listing};
use super::consumers::{FIRST_FACT, Run, routed};
use super::*;
use crate::backend::Error;
use crate::consume::{DeliveryKind, Select, Start};
use crate::durable::seed::WHOLE;

fn of(kept: Kept) -> Base {
    static BASES: [OnceLock<Base>; 4] = [const { OnceLock::new() }; 4];
    BASES[kept as usize]
        .get_or_init(|| routed("consumer-property", kept))
        .fork()
}

const NAMES: [&str; 2] = ["low", "level"];

/// Per consumer, the position up to which it was handed or told of everything.
type Told = [u64; 2];

/// Takes what each consumer is handed; a fact above one it was neither handed nor told of is the error.
fn drain(s: &Run, told: &mut Told) -> Result<(), String> {
    for (name, told) in NAMES.iter().zip(told) {
        while let Ok(Some(d)) = s.w.poll_delivery(name, None) {
            let at = d.position.sequence;
            match &d.kind {
                DeliveryKind::Fact(_) if at > *told + 1 => {
                    return Err(format!("{name} was handed {at} after {told}"));
                }
                DeliveryKind::Fact(_) | DeliveryKind::Resync(_) => *told = at.max(*told),
                k => return Err(format!("{k:?}")),
            }
            let _ = s.w.confirm(name, d.id);
        }
    }
    Ok(())
}

fn take(s: &Run) -> Result<(), Error> {
    NAMES
        .iter()
        .try_for_each(|n| s.w.take_consumer(n, Start::Now, &Select::None))
}

fn step(b: &Base) {
    b.clock.advance(Duration::from_millis(500));
    std::thread::sleep(Duration::from_millis(1));
}

proptest! {
    // Each case is a store and its waits, over a second.
    #![proptest_config(ProptestConfig::with_cases(ProptestConfig::default().cases.min(1_024)))]
    #[test]
    fn a_consumer_passes_no_fact_in_silence_and_every_loss_shown_is_recorded(
        kept in listing(),
        harms in harms(),
        seeded in any::<bool>(),
        scrub in any::<bool>(),
        crash in prop::option::of(0..24usize),
    ) {
        let b = of(kept);
        // The routes went with the lowest segment: only a seed still has them.
        let seeded = seeded || harms.iter().any(|h| h.0 == 0);
        apply(&b, kept, &harms);
        let gone = harms.iter().any(|h| matches!(h.1, Harm::Remove));
        let mut kept_too = b.held();
        if kept == Kept::Compacted {
            kept_too.push((1, b.segments[2].1.1));
        }
        let open = || {
            WHOLE.set(!seeded);
            let s = Run::try_open(&b, kept, scrub, false);
            WHOLE.set(false);
            s
        };
        let s = match open() {
            Ok(s) => s,
            // Q-13021.
            Err(crate::OpenError::RegistryMissing { .. }) if gone && !seeded && kept != Kept::Unlisted => {
                return Ok(());
            }
            Err(e) => return Err(TestCaseError::fail(e.to_string())),
        };
        let end = s.w.log().as_ref().unwrap().stats().durable.sequence;
        let mut told = [FIRST_FACT - 1, end];
        take(&s).unwrap();
        let s = match crash {
            None => s,
            Some(n) => {
                b.fs.crash_after(n);
                for _ in 0..60 {
                    drain(&s, &mut told).map_err(TestCaseError::fail)?;
                    step(&b);
                }
                b.fs.crash_after(0);
                let _ = s.w.shutdown();
                drop(s);
                b.fs.restart();
                let s = open().unwrap();
                take(&s).unwrap();
                s
            }
        };
        let live = s.emit(1);
        let all = vec![(1, b.segments.last().unwrap().1.1)];
        let mut silent = Vec::new();
        for _ in 0..4_000 {
            drain(&s, &mut told).map_err(TestCaseError::fail)?;
            silent = minus(minus(all.clone(), &kept_too), &b.lost());
            if told == [live; 2] && silent.is_empty() && s.w.losses().iter().all(|l| l.recorded) {
                break;
            }
            s.look();
            step(&b);
        }
        prop_assert_eq!(told, [live; 2], "recorded: {:?}", b.lost());
        prop_assert_eq!(silent, vec![], "recorded: {:?}", b.lost());
        let shown: Vec<_> = s.w.losses().iter().map(|l| {
            assert!(l.recorded, "{l:?}");
            (l.first.unwrap().sequence, l.last.unwrap().sequence)
        }).collect();
        prop_assert_eq!(within(&shown, &kept_too), vec![], "lost and kept: {:?}", shown);
        prop_assert_eq!(within(&b.lost(), &kept_too), vec![]);
        s.shut();
    }
}
