//! Whether a copy of a damaged file may still come from the backup: one answer, asked in one place (repair design
//! A1.4).

use kvik_files::catalogue::Catalogue;

/// What the backup can give for a damaged file (repair design A1.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CopyAnswer {
    /// The store never had a backup.
    NoBackup,
    /// A copy may still come, so nothing is judged lost yet.
    MayCome,
    /// No copy will come: the last three rows (Q-11566).
    #[allow(dead_code)]
    NoCopy,
}

/// Answers [`CopyAnswer`] for a file.
pub(crate) trait CopyOracle {
    /// The answer for file `file_id` at engine time `now`.
    fn answer(&self, file_id: u64, now: i64) -> CopyAnswer;
}

/// A1.4's first three rows: whether the store has a backup and one is attached. The last three rows need the
/// attached handle and the bucket's judge (Q-11566).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Attachment {
    pub(crate) attached: bool,
    pub(crate) has_backup: bool,
}

impl Attachment {
    /// A store has a backup once its catalogue records a deep copy or a restore (Q-11565).
    pub(crate) fn of(c: &Catalogue, attached: bool) -> Self {
        Self {
            attached,
            has_backup: !c.restores().is_empty() || c.files().any(|e| e.deep.is_some()),
        }
    }
}

impl CopyOracle for Attachment {
    fn answer(&self, _file_id: u64, _now: i64) -> CopyAnswer {
        if !self.attached && !self.has_backup {
            CopyAnswer::NoBackup
        } else {
            CopyAnswer::MayCome
        }
    }
}

#[cfg(test)]
mod tests {
    use kvik_files::catalogue::{Catalogue, FileEntry};

    use super::*;

    fn answer(attached: bool, has_backup: bool) -> CopyAnswer {
        let e = FileEntry {
            restatement: 0,
            description: kvik_files::desc::FileDescription {
                kind: kvik_files::desc::kind::LOG_SEGMENT,
                class: kvik_files::desc::FileClass::None,
                generation: 1,
                file_id: 5,
                range: None,
                hash: [1; 32],
                inputs: Vec::new(),
            },
            published: None,
            retired: None,
            tier: kvik_files::catalogue::Tier::Hot,
            verified: Default::default(),
            deep_verified_at: None,
            deep: None,
        };
        Attachment {
            attached,
            has_backup,
        }
        .answer(e.description.file_id, 0)
    }

    #[test]
    fn a_store_that_never_had_a_backup_answers_no_backup() {
        assert_eq!(answer(false, false), CopyAnswer::NoBackup);
    }

    #[test]
    fn a_store_with_a_backup_none_attached_answers_may_come() {
        assert_eq!(answer(false, true), CopyAnswer::MayCome);
    }

    #[test]
    fn an_attached_backup_answers_may_come_until_the_bucket_is_asked() {
        assert_eq!(answer(true, false), CopyAnswer::MayCome);
        assert_eq!(answer(true, true), CopyAnswer::MayCome);
    }

    #[test]
    fn an_empty_catalogue_has_no_backup() {
        assert!(!Attachment::of(&Catalogue::new(), false).has_backup);
    }
}
