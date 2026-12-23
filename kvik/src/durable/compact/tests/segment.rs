//! What an open segment counts itself at.

use kvik_log::content::Item;
use kvik_log::facts::Value;
use kvik_log::fs::StdFs;
use kvik_log::setaside::SetAside;

use super::super::segment::{Event, PIECE, Segment};
use super::{DAY, STORE, batch, label_change, put_segment, reading, segment_bytes, temp_dir};

#[test]
fn a_segments_held_bytes_equal_a_fresh_count_after_every_step() {
    let mut first = 1;
    let batches: Vec<_> = (0..40)
        .map(|b| {
            let mut items = vec![reading(1, DAY + b, Value::F64(b as u64))];
            if b % 3 == 0 {
                items.push(Item::Entry(Box::new(label_change(1, b as u16))));
            }
            first += items.len() as u64;
            batch(first - items.len() as u64, 2 * DAY + b, items)
        })
        .collect();
    let dir = temp_dir("held");
    let bytes = segment_bytes(0, 1, &batches);
    let len = bytes.len() as u64;
    let c = put_segment(&dir, 0, 1, &bytes);
    let set_aside = SetAside::new(vec![]);
    let mut s = Segment::open(&StdFs, &c).unwrap();
    assert_eq!(s.held(), 0);
    let mut decoded = 0;
    loop {
        let reading = s.reading().is_some();
        let event = s.step(STORE, &set_aside).unwrap();
        assert_eq!(s.held(), s.recounted_held());
        match event {
            Event::Pending if reading => assert_eq!(s.held(), len),
            Event::End => break,
            // 40 batches, 14 of them with an entries block beside the facts block.
            _ => assert_eq!(s.held(), len + 40 * 64 + 54 * 48),
        }
        decoded += u64::from(matches!(event, Event::Batch(_)));
    }
    assert_eq!((decoded, s.held()), (40, 0));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_segment_longer_than_one_read_counts_its_whole_buffer_from_the_first_read() {
    let dir = temp_dir("held-reads");
    let len = 2 * PIECE + 1;
    // The scan is not reached, so the content does not matter.
    let c = put_segment(&dir, 0, 1, &vec![0; len]);
    let set_aside = SetAside::new(vec![]);
    let mut s = Segment::open(&StdFs, &c).unwrap();
    for read in [PIECE, PIECE, 1] {
        assert_eq!(s.reading(), Some(read as u64));
        assert!(matches!(s.step(STORE, &set_aside), Ok(Event::Pending)));
        assert_eq!(s.held(), len as u64);
    }
    assert_eq!(s.reading(), None);
    std::fs::remove_dir_all(&dir).unwrap();
}
