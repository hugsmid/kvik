use crate::durable::read::admit::Slot;
use crate::read::{QueryStats, Snapshot};

/// One statement of several heavy reads (`docs/api.md` Admission, Q-11161, Q-11280): a snapshot admitted by one query
/// slot, held until the `Statement` is dropped, whatever clones of its snapshot remain. Not `Clone`.
#[derive(Debug)]
pub struct Statement {
    snapshot: Snapshot,
    admission: Option<QueryStats>,
    _slot: Option<Slot>,
}

impl Statement {
    pub(crate) fn new(snapshot: Snapshot, slot: Option<Slot>) -> Self {
        Statement {
            snapshot,
            admission: None,
            _slot: slot,
        }
    }

    pub(crate) fn admitted(mut self, admission: Option<QueryStats>) -> Self {
        self.admission = admission;
        self
    }

    /// The statement's snapshot; its clones read at the same cut and take no slot of their own (Q-10220).
    pub fn snapshot(&self) -> &Snapshot {
        &self.snapshot
    }

    /// How the statement's slot was admitted; `None` on the model backend.
    pub fn admission(&self) -> Option<&QueryStats> {
        self.admission.as_ref()
    }
}
