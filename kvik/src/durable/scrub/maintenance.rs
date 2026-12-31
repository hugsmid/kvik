//! The maintenance thread's one task: the repair turn, the chunk job's, the examination's, then the check's (repair
//! design 2.2 Where it runs, A1.3).

use kvik_log::writer::share::{Background, Next};

use super::Scrub;
use crate::durable::compact::job::Shared;
use crate::durable::repair::segment::hole::Examination;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Turn {
    Repair,
    Compactor,
    Examine,
    Scrub,
}

/// The tasks in turn order; each steps only while those before it are idle, and runs with them absent.
pub(crate) struct Maintenance<C = Shared, E = Examination> {
    /// Asked first: it is cheap, and the chunk job can stay busy for hours (Q-12750).
    pub(crate) repair: Option<Box<dyn Background>>,
    pub(crate) compactor: Option<C>,
    pub(crate) examine: Option<E>,
    pub(crate) scrub: Option<Scrub>,
    turn: Turn,
}

impl<C: Background, E: Background> Maintenance<C, E> {
    pub(crate) fn new(compactor: Option<C>, examine: Option<E>, scrub: Option<Scrub>) -> Self {
        Self {
            repair: None,
            compactor,
            examine,
            scrub,
            turn: Turn::Compactor,
        }
    }

    /// With the repair turn before every other.
    pub(crate) fn with_repair(mut self, repair: Option<impl Background + 'static>) -> Self {
        self.repair = repair.map(|r| Box::new(r) as Box<dyn Background>);
        self
    }
}

impl<C: Background, E: Background> Background for Maintenance<C, E> {
    fn next(&mut self) -> Next {
        if let Some(r) = &mut self.repair {
            let n = r.next();
            if n != Next::Idle {
                self.turn = Turn::Repair;
                return n;
            }
        }
        if let Some(c) = &mut self.compactor {
            let n = c.next();
            if n != Next::Idle {
                self.turn = Turn::Compactor;
                return n;
            }
        }
        if let Some(e) = &mut self.examine {
            let n = e.next();
            if n != Next::Idle {
                self.turn = Turn::Examine;
                return n;
            }
        }
        self.turn = Turn::Scrub;
        self.scrub.as_mut().map_or(Next::Idle, Scrub::next)
    }

    fn step(&mut self) {
        match self.turn {
            Turn::Repair => self.repair.as_mut().map(|r| r.step()),
            Turn::Compactor => self.compactor.as_mut().map(Background::step),
            Turn::Examine => self.examine.as_mut().map(Background::step),
            Turn::Scrub => self.scrub.as_mut().map(Scrub::step),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Busy(u32, std::sync::Arc<std::sync::atomic::AtomicU32>);

    impl Background for Busy {
        fn next(&mut self) -> Next {
            if self.0 > 0 { Next::Cpu } else { Next::Idle }
        }
        fn step(&mut self) {
            self.0 -= 1;
            self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    #[test]
    fn the_chunk_job_steps_before_the_check_and_the_check_runs_without_it() {
        let steps = std::sync::Arc::default();
        let mut m = Maintenance::<Busy, Busy>::new(
            Some(Busy(2, std::sync::Arc::clone(&steps))),
            None,
            None,
        );
        assert_eq!(m.next(), Next::Cpu);
        m.step();
        assert_eq!(m.turn, Turn::Compactor);
        assert_eq!(steps.load(std::sync::atomic::Ordering::Relaxed), 1);
        let r = crate::durable::scrub::tests::Rig::new("turns");
        r.add(crate::durable::scrub::tests::seg(1), 100);
        let mut m = Maintenance::<Busy, Busy>::new(
            Some(Busy(3, std::sync::Arc::clone(&steps))),
            None,
            Some(r.scrub()),
        );
        for _ in 0..3 {
            assert_eq!(m.next(), Next::Cpu);
            assert_eq!(
                m.turn,
                Turn::Compactor,
                "the check waits while the job has work"
            );
            m.step();
        }
        assert_ne!(m.next(), Next::Idle);
        assert_eq!(m.turn, Turn::Scrub);
        let mut alone = Maintenance::<Busy, Busy>::new(None, None, Some(r.scrub()));
        assert_ne!(alone.next(), Next::Idle, "the check runs with no chunk job");
    }

    #[test]
    fn the_repair_turn_is_asked_before_the_chunk_job() {
        let steps = std::sync::Arc::default();
        let mut m = Maintenance::<Busy, Busy>::new(
            Some(Busy(1, std::sync::Arc::clone(&steps))),
            None,
            None,
        )
        .with_repair(Some(Busy(2, std::sync::Arc::clone(&steps))));
        let mut turns = Vec::new();
        while m.next() != Next::Idle {
            turns.push(m.turn);
            m.step();
        }
        assert_eq!(turns, [Turn::Repair, Turn::Repair, Turn::Compactor]);
    }

    #[test]
    fn the_examination_steps_after_the_chunk_job_and_before_the_check() {
        let steps = std::sync::Arc::default();
        let r = crate::durable::scrub::tests::Rig::new("turns-examine");
        r.add(crate::durable::scrub::tests::seg(1), 100);
        let mut m = Maintenance::<Busy, Busy>::new(
            Some(Busy(1, std::sync::Arc::clone(&steps))),
            Some(Busy(2, std::sync::Arc::clone(&steps))),
            Some(r.scrub()),
        );
        let mut turns = Vec::new();
        for _ in 0..4 {
            assert_ne!(m.next(), Next::Idle);
            turns.push(m.turn);
            m.step();
        }
        assert_eq!(
            turns,
            [Turn::Compactor, Turn::Examine, Turn::Examine, Turn::Scrub]
        );
        assert_eq!(m.examine.as_ref().map(|e| e.0), Some(0));
    }
}
