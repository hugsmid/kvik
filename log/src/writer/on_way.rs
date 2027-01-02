//! The segments whose files the writer has still to act on (Q-13246).

use std::collections::BTreeSet;

use super::LogWriter;

impl LogWriter {
    /// The file ids a seal or a description still waits for or runs on, blocked seals included, and those from the
    /// mark's segment on: what is wrong with such a file is not yet to be judged. A segment described and not yet taken
    /// is not among them: nobody takes it where nothing lists segments. Nor is one to describe whose file is gone: that
    /// wait has no end.
    pub fn on_way(&self) -> BTreeSet<u64> {
        let mut out = self.sealing.clone();
        out.extend(self.seals.iter().map(|j| j.file_id()));
        out.extend(self.blocked.iter().map(|(j, _)| j.file_id()));
        out.extend(self.unlisted.iter().map(|id| id.file_id));
        let describing = self.describing.iter().map(|(id, _)| id.file_id);
        let again = self.describe_retry.iter().map(|(id, ..)| id.file_id);
        out.extend(describing.chain(again).filter(|f| !self.absent.contains(f)));
        out.extend([self.mark_slot.file_id].into_iter().filter(|&id| id > 0));
        out.extend(self.stats.open_file_id);
        out
    }
}
