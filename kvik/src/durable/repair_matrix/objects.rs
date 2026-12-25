//! The rows in which the bucket loses the object of a compacted file, and the check of the bucket looks it up. Those
//! of a segment, through the attached backup's thread, are in `backup/tests/bucket_check.rs`.

use kvik_files::tier::CopyVerified;

use super::base::{ONE, TWO};
use super::*;

impl Pair {
    /// How many records say the file of `role` was copied.
    fn copy_records(&self, role: usize) -> usize {
        let bytes = self.fs.read(&Path::new(DIR).join(kvik_files::MANIFEST));
        let image = kvik_files::image::read(&bytes.unwrap(), &self.w.store_id).unwrap();
        let copied = image
            .records()
            .filter_map(|r| CopyVerified::from_body(&r.body));
        let of = |c: &CopyVerified| c.file.file_ref() == self.file_ref(role);
        copied.filter(|c| of(c.as_ref().unwrap())).count()
    }
}

#[test]
fn row_22_a_compacted_files_object_absent_on_two_lookups_then_present_records_nothing() {
    let mut p = Pair::new(Base::Copied, quiet());
    p.uploads();
    let at = p.epoch();
    // Twice, so that a lookup that sees the object starts the count again.
    for _ in 0..2 {
        p.lose_object(ONE);
        for wait in [MIN, MIN * 10] {
            p.advance(wait);
            assert!(p.bucket_check().is_empty());
        }
        p.find_object(ONE);
        p.advance(MIN);
        assert!(p.bucket_check().is_empty());
    }
    p.uploads();
    assert_eq!(p.epoch(), at);
    assert!(p.w.attention().is_empty() && matches!(p.w.health(), Health::Ok));

    // With its local file damaged, by the tries of the swap.
    let file = p.file_ref(TWO);
    p.lose_object(TWO);
    p.damage(TWO);
    p.check(TWO);
    for wait in [MIN, MIN * 10] {
        p.advance(wait);
        assert!(matches!(p.copy_step(), CopyStep::Waiting { file: f, .. } if f == file));
    }
    p.find_object(TWO);
    p.advance(MIN);
    assert_eq!(p.copy_step(), CopyStep::Fetched { file });
    assert!(matches!(p.copy_step(), CopyStep::Swapped { file: f, .. } if f == file));
    assert!(p.w.losses().is_empty() && matches!(p.w.health(), Health::Ok));
    assert_eq!(p.alerting(), 1);
}

#[test]
fn row_23_a_compacted_files_object_lost_with_a_clean_local_copy_is_uploaded_again() {
    let mut p = Pair::new(Base::Copied, quiet());
    assert_eq!(p.copy_records(ONE), 1);
    p.lose_object(ONE);
    for wait in [MIN, MIN * 5] {
        p.advance(wait);
        assert!(p.bucket_check().is_empty());
    }
    assert!(p.w.attention().is_empty());
    p.advance(MIN * 5);
    assert_eq!(p.bucket_check(), [ONE]);
    let repaired = |p: &Pair| -> Vec<bool> {
        let every = lock(&p.w.acks).every_corruption();
        every.iter().map(|(c, _)| c.repaired).collect()
    };
    assert_eq!(repaired(&p), [false]);
    p.advance(MIN);
    assert!(p.bucket_check().is_empty());
    assert_eq!(repaired(&p), [false], "before the upload");
    p.uploads();
    assert_eq!(repaired(&p), [true]);
    assert_eq!(p.copy_records(ONE), 2);
    assert_eq!(p.alerting(), 1);
    p.advance(MIN);
    assert!(p.bucket_check().is_empty());
    p.restart_after(quiet(), |_| ());
    assert_eq!(repaired(&p), [true]);
    assert!(p.w.losses().is_empty() && matches!(p.w.health(), Health::Ok));
}

/// The objects of the file and of the released segment it was made from are both lost, so its clean local file alone
/// holds its positions. On the store alone: the twin has no segment's object.
#[test]
fn row_23_a_file_lost_in_the_bucket_with_its_input_is_held_by_its_clean_local_copy() {
    let mut p = Pair::new(Base::Copied, quiet());
    let mut copies = p.copies.take().unwrap();
    let file = p.file_ref(ONE);
    let c = p.catalogue();
    let [input] = c.file(file).unwrap().description.inputs[..] else {
        panic!("a run of one segment");
    };
    for f in [input, file] {
        copies.bucket.lose(&copies.key(f));
    }
    let at = p.epoch();
    let mut judged = BTreeSet::new();
    for _ in 0..4 {
        p.clock.advance(MIN * 5);
        judged.extend(copies.check(&p.w).0);
    }
    assert_eq!(judged, BTreeSet::from([input, file]));
    assert_eq!(p.epoch(), at + 2, "their findings, and no lost range");
    assert_eq!(copies.upload(&p.w), None);
    assert!(copies.bucket.holds(&copies.key(file)));
    assert!(!copies.bucket.holds(&copies.key(input)));
    assert!(p.w.losses().is_empty());
}

#[test]
fn row_23_an_object_judged_lost_that_answers_again_is_recorded_copied_with_no_upload() {
    let mut p = Pair::new(Base::Copied, quiet());
    p.lose_object(ONE);
    for _ in 0..3 {
        p.advance(MIN * 5);
        p.bucket_check();
    }
    let twin = p.file(ONE).twin;
    assert!(p.twin.judged.contains(&twin));
    p.find_object(ONE);
    p.advance(MIN);
    assert!(p.bucket_check().is_empty());
    assert!(!p.twin.judged.contains(&twin));
    assert_eq!(p.copy_records(ONE), 2);
    assert!(p.uploads().is_empty());
    assert_eq!(p.copy_records(ONE), 2);
    p.damage(ONE);
    p.check(ONE);
    let file = p.file_ref(ONE);
    assert_eq!(p.copy_step(), CopyStep::Fetched { file });
}
