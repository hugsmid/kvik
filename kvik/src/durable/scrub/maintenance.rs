//! The maintenance thread's one task: the chunk job's turn, then the check's (repair design 2.2 Where it runs).

use kvik_log::writer::share::{Background, Next};

use super::Scrub;
use crate::durable::compact::job::Shared;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Turn {
    Compactor,
    Scrub,
}

/// The tasks in turn order; the check steps only while the chunk job is idle, and runs with it absent.
pub(crate) struct Maintenance<C = Shared> {
    pub(crate) compactor: Option<C>,
    pub(crate) scrub: Option<Scrub>,
    turn: Turn,
}

impl<C: Background> Maintenance<C> {
    pub(crate) fn new(compactor: Option<C>, scrub: Option<Scrub>) -> Self {
        Self {
            compactor,
            scrub,
            turn: Turn::Compactor,
        }
    }
}

impl<C: Background> Background for Maintenance<C> {
    fn next(&mut self) -> Next {
        if let Some(c) = &mut self.compactor {
            let n = c.next();
            if n != Next::Idle {
                self.turn = Turn::Compactor;
                return n;
            }
        }
        self.turn = Turn::Scrub;
        self.scrub.as_mut().map_or(Next::Idle, Scrub::next)
    }

    fn step(&mut self) {
        match (self.turn, &mut self.compactor, &mut self.scrub) {
            (Turn::Compactor, Some(c), _) => c.step(),
            (Turn::Scrub, _, Some(s)) => s.step(),
            _ => {}
        }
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
        let mut m = Maintenance::new(Some(Busy(2, std::sync::Arc::clone(&steps))), None);
        assert_eq!(m.next(), Next::Cpu);
        m.step();
        assert_eq!(m.turn, Turn::Compactor);
        assert_eq!(steps.load(std::sync::atomic::Ordering::Relaxed), 1);
        let r = crate::durable::scrub::tests::Rig::new("turns");
        r.add(crate::durable::scrub::tests::seg(1), 100);
        let mut m = Maintenance::new(
            Some(Busy(3, std::sync::Arc::clone(&steps))),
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
        let mut alone = Maintenance::<Busy>::new(None, Some(r.scrub()));
        assert_ne!(alone.next(), Next::Idle, "the check runs with no chunk job");
    }
}
