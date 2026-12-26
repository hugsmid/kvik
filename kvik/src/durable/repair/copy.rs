//! Whether a copy of a damaged file may still come from the backup: one answer, asked in one place (repair design
//! A1.4).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use kvik_files::catalogue::Catalogue;
use kvik_files::desc::{FileRef, kind};

use crate::Position;
use crate::durable::lock;

/// What the backup can give for a damaged file (repair design A1.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CopyAnswer {
    /// The store never had a backup.
    NoBackup,
    /// A copy may still come, so nothing is judged lost yet.
    MayCome,
    /// No copy will come: the bucket's copy was judged lost or damaged, or the bucket holds none (Q-11566).
    NoCopy,
}

/// Answers [`CopyAnswer`] for a file.
pub(crate) trait CopyOracle {
    /// The answer for `file` at engine time `now`.
    fn answer(&self, file: FileRef, now: i64) -> CopyAnswer;
}

/// Whether the store has a backup and one is attached.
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

/// What the bucket has said of single files, for this run (Q-10422). Only a judgement puts a
/// file here: a copy record that is missing says nothing (I-19).
#[derive(Debug, Default)]
pub(crate) struct Answers(Mutex<Known>);

#[derive(Debug, Default)]
struct Known {
    no_copy: BTreeSet<FileRef>,
    /// The files this run judged without a record, each with the epoch its copy was then verified at.
    judged: BTreeMap<FileRef, Option<u64>>,
    /// The identity and the file of each compacted file recorded lost.
    lost: BTreeSet<(Position, u64)>,
}

impl Answers {
    /// Takes up what `c` records and the files `judged` in this run; a copy recorded after its judgement counts again.
    pub(crate) fn refresh(&self, c: &Catalogue, judged: impl IntoIterator<Item = FileRef>) {
        let verified = |f: &FileRef| c.file(*f).and_then(|e| e.deep_verified_at);
        let mut k = lock(&self.0);
        for f in judged {
            k.judged.entry(f).or_insert_with(|| verified(&f));
        }
        let recorded = c.quarantined().keys();
        let mut no_copy: BTreeSet<FileRef> = recorded
            .filter(|f| c.bucket_finding(**f).is_some())
            .copied()
            .collect();
        no_copy.extend(k.judged.iter().filter_map(|(f, then)| {
            let now = verified(f);
            (now.is_none() || now == *then).then_some(*f)
        }));
        k.no_copy = no_copy;
        k.lost = c
            .losses()
            .flat_map(|l| {
                let (g, s) = l.identity();
                l.files
                    .iter()
                    .filter(|f| f.file.kind == kind::COMPACTED)
                    .map(move |f| (Position::new(g, s), f.file.file_id))
            })
            .collect();
    }

    fn no_copy(&self, f: FileRef) -> bool {
        lock(&self.0).no_copy.contains(&f)
    }

    /// The file a loss names: segments and compacted files have ids of their own, and a report gives the number alone.
    pub(crate) fn file_of(&self, identity: Position, file_id: u64) -> FileRef {
        let lost = lock(&self.0).lost.contains(&(identity, file_id));
        FileRef {
            kind: if lost {
                kind::COMPACTED
            } else {
                kind::LOG_SEGMENT
            },
            file_id,
        }
    }
}

/// The answer for a file, from the attachment and what the bucket has said.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Oracle<'a> {
    pub(crate) attachment: Attachment,
    pub(crate) answers: &'a Answers,
}

impl CopyOracle for Oracle<'_> {
    fn answer(&self, file: FileRef, _now: i64) -> CopyAnswer {
        let a = self.attachment;
        if !a.attached && !a.has_backup {
            CopyAnswer::NoBackup
        } else if a.attached && self.answers.no_copy(file) {
            CopyAnswer::NoCopy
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
            withdrawn: None,
            tier: kvik_files::catalogue::Tier::Hot,
            verified: Default::default(),
            deep_verified_at: None,
            deep: None,
        };
        Oracle {
            attachment: Attachment {
                attached,
                has_backup,
            },
            answers: &Answers::default(),
        }
        .answer(e.description.file_ref(), 0)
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

    use kvik_files::catalogue::Tier;
    use kvik_files::desc::{FileClass, FileDescription};
    use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
    use kvik_files::record::{Body, Record};
    use kvik_files::tier::{CopyVerified, DeepCopy};
    use kvik_log::manifest::{LossCause, LostRange};

    fn segment(file_id: u64) -> FileDescription {
        FileDescription {
            kind: kind::LOG_SEGMENT,
            class: FileClass::None,
            generation: 0,
            file_id,
            range: Some(((0, file_id * 10), (0, file_id * 10 + 9))),
            hash: [1; 32],
            inputs: Vec::new(),
        }
    }

    fn copied(d: &FileDescription) -> Body {
        CopyVerified {
            file: d.clone(),
            tier: Tier::Deep,
            copy: DeepCopy {
                size: 9,
                sha256: [2; 32],
                restatement: 0,
            },
        }
        .to_body()
    }

    fn found(d: &FileDescription, reason: Reason) -> Body {
        Quarantine {
            file: d.clone(),
            reason,
            copy_tried: CopyTried::None,
        }
        .to_body()
    }

    /// File `file_id` lost over the positions of segment 1.
    fn lost_file(file_id: u64) -> Body {
        Body::LostRange(LostRange {
            positions: Some(10),
            identity: (0, 10),
            first: (0, 10),
            last: (0, 19),
            file_id,
            offset: 0,
            length: 9,
            cause: LossCause::Corruption,
            boot_id: [0; 16],
            id_floor: 0,
            time_before: None,
            time_after: None,
            extends: false,
            stamp: None,
        })
    }

    /// The catalogue after `bodies`, whose first lists segments 1 to 3.
    fn after(bodies: &[Body]) -> Catalogue {
        let listed = Body::Sealed((1..=3).map(segment).collect());
        let all = std::iter::once(&listed).chain(bodies);
        let rs: Vec<Record> = all
            .enumerate()
            .map(|(i, b)| Record::new(i as u64 + 1, 0, 0, b.clone()))
            .collect();
        Catalogue::replay(&rs).unwrap()
    }

    fn of(a: &Answers, f: FileRef) -> CopyAnswer {
        let attachment = Attachment {
            attached: true,
            has_backup: true,
        };
        Oracle {
            attachment,
            answers: a,
        }
        .answer(f, 0)
    }

    #[test]
    fn a_recorded_copy_may_come_until_it_is_judged_lost() {
        let (d, a) = (segment(1), Answers::default());
        let mut log = vec![copied(&d), found(&d, Reason::DamagedOnHot)];
        a.refresh(&after(&log), []);
        assert_eq!(of(&a, d.file_ref()), CopyAnswer::MayCome);
        for reason in [Reason::LostInBucket, Reason::DamagedInDeep] {
            log.push(found(&d, reason));
            a.refresh(&after(&log), []);
            assert_eq!(of(&a, d.file_ref()), CopyAnswer::NoCopy);
            log.pop();
        }
    }

    #[test]
    fn a_judged_copy_is_no_copy_until_a_later_copy_record() {
        let (d, a) = (segment(1), Answers::default());
        // By record.
        let mut log = vec![copied(&d), found(&d, Reason::LostInBucket)];
        a.refresh(&after(&log), []);
        assert_eq!(of(&a, d.file_ref()), CopyAnswer::NoCopy);
        log.push(copied(&d));
        a.refresh(&after(&log), []);
        assert_eq!(of(&a, d.file_ref()), CopyAnswer::MayCome);
        // By this run alone: the same judgement given again after the new copy counts no more.
        a.refresh(&after(&log), [d.file_ref()]);
        assert_eq!(of(&a, d.file_ref()), CopyAnswer::NoCopy);
        log.extend([found(&d, Reason::LostInBucket), copied(&d)]);
        a.refresh(&after(&log), [d.file_ref()]);
        assert_eq!(of(&a, d.file_ref()), CopyAnswer::MayCome);
    }

    /// I-19.
    #[test]
    fn no_copy_is_never_assumed_from_a_missing_copy_record() {
        let (d, a) = (segment(1), Answers::default());
        let c = after(&[copied(&segment(2)), found(&d, Reason::DamagedOnHot)]);
        a.refresh(&c, []);
        assert!(c.file(d.file_ref()).unwrap().deep.is_none());
        assert_eq!(of(&a, d.file_ref()), CopyAnswer::MayCome);
        a.refresh(&c, [d.file_ref()]);
        assert_eq!(of(&a, d.file_ref()), CopyAnswer::NoCopy);
    }

    #[test]
    fn a_segment_and_a_compacted_file_with_one_id_have_their_own_answers() {
        let (d, a) = (segment(1), Answers::default());
        a.refresh(&after(&[copied(&d), found(&d, Reason::LostInBucket)]), []);
        let compacted = FileRef {
            kind: kind::COMPACTED,
            file_id: 1,
        };
        assert_eq!(of(&a, d.file_ref()), CopyAnswer::NoCopy);
        assert_eq!(of(&a, compacted), CopyAnswer::MayCome);
    }

    #[test]
    fn a_judgement_of_an_earlier_attach_says_nothing_while_none_is_attached() {
        let (d, a) = (segment(1), Answers::default());
        a.refresh(&after(&[copied(&d), found(&d, Reason::LostInBucket)]), []);
        let attachment = Attachment {
            attached: false,
            has_backup: true,
        };
        let o = Oracle {
            attachment,
            answers: &a,
        };
        assert_eq!(o.answer(d.file_ref(), 0), CopyAnswer::MayCome);
    }

    #[test]
    fn a_loss_names_a_compacted_file_only_once_that_file_is_recorded_lost() {
        let (a, id) = (Answers::default(), Position::new(0, 10));
        let d = FileDescription {
            kind: kind::COMPACTED,
            ..segment(1)
        };
        assert_eq!(a.file_of(id, 1), segment(1).file_ref());
        a.refresh(&after(&[found(&d, Reason::DamagedOnHot), lost_file(1)]), []);
        assert_eq!(a.file_of(id, 1), d.file_ref());
        assert_eq!(a.file_of(Position::new(0, 20), 1), segment(1).file_ref());
    }

    /// Such as a manifest rebuilt without its copy record: only a later copy record ends the judgement (I-19).
    #[test]
    fn a_judgement_outlives_the_copy_record_it_was_made_against() {
        let (d, a) = (segment(1), Answers::default());
        a.refresh(&after(&[copied(&d)]), [d.file_ref()]);
        assert_eq!(of(&a, d.file_ref()), CopyAnswer::NoCopy);
        a.refresh(&after(&[]), []);
        assert_eq!(of(&a, d.file_ref()), CopyAnswer::NoCopy);
    }

    #[test]
    fn a_loss_of_a_compacted_file_is_held_by_that_files_answer_not_its_segments() {
        use crate::durable::repair::driver::RepairDriver;
        use crate::health::{LossKind, LossReport, MarkState};

        let gauge = std::sync::Arc::new(crate::durable::backup::Gauge::default());
        gauge
            .attached
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let d = FileDescription {
            kind: kind::COMPACTED,
            class: FileClass::Current,
            inputs: vec![segment(1).file_ref()],
            ..segment(1)
        };
        let log = [
            found(&d, Reason::DamagedOnHot),
            lost_file(1),
            found(&d, Reason::LostInBucket),
        ];
        gauge.answers.refresh(&after(&log), []);
        let driver = RepairDriver::new(gauge);
        let report = |sequence| LossReport {
            identity: Position::new(0, sequence),
            kind: LossKind::DataLost,
            cause: crate::LossCause::Corruption,
            first: None,
            last: None,
            file_id: Some(1),
            bytes: 0,
            readable_commit_blocks: 0,
            mark_state: MarkState::Readable,
            boot_id: None,
            commit_time_before: None,
            commit_time_after: None,
            cursors_missing: Vec::new(),
            recorded: true,
            acknowledged: false,
            absorbed: Vec::new(),
            state: None,
        };
        assert_eq!(driver.held(&report(10)), (false, false));
        assert_eq!(driver.held(&report(20)), (true, false), "the segment's");
    }
}
