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
pub(crate) struct Maintenance {
    pub(crate) compactor: Option<Shared>,
    pub(crate) scrub: Option<Scrub>,
    turn: Turn,
}

impl Maintenance {
    pub(crate) fn new(compactor: Option<Shared>, scrub: Option<Scrub>) -> Self {
        Self {
            compactor,
            scrub,
            turn: Turn::Compactor,
        }
    }
}

impl Background for Maintenance {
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
