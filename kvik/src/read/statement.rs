use crate::read::{QueryStats, Snapshot};

/// One statement of several heavy reads (`docs/api.md` Admission, Q-11161, Q-11689): a snapshot admitted by one query
/// slot, held until the `Statement` and every clone of its snapshot are dropped. Not `Clone`.
#[derive(Debug)]
pub struct Statement {
    snapshot: Snapshot,
    admission: Option<QueryStats>,
}

impl Statement {
    pub(crate) fn new(snapshot: Snapshot) -> Self {
        Statement {
            snapshot,
            admission: None,
        }
    }

    pub(crate) fn admitted(mut self, admission: Option<QueryStats>) -> Self {
        self.admission = admission;
        self
    }

    /// The statement's snapshot; its clones read at the same cut under the statement's slot (Q-11689).
    pub fn snapshot(&self) -> &Snapshot {
        &self.snapshot
    }

    /// How the statement's slot was admitted; `None` on the model backend.
    pub fn admission(&self) -> Option<&QueryStats> {
        self.admission.as_ref()
    }
}
