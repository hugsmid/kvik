//! Type 10 is dropped where readers and the derived fold store entries (Q-9984).

use kvik_log::content::{BatchContent, Item};
use kvik_log::entries::{Entry, Label, LabelOp};
use kvik_log::reader::{ReadBatch, ReadEvent};
use kvik_log::registry::RegistryFile;
use kvik_log::writer::Position as LogPos;

use super::derived::SeriesFold;
use super::read::latest::Latest;

fn at(sequence: u64) -> LogPos {
    LogPos {
        generation: 0,
        sequence,
    }
}

fn label() -> Entry {
    Entry::Label(Label {
        id: 1,
        from: Some(5),
        items: vec![("k".into(), LabelOp::Set("v".into()))],
    })
}

fn alias() -> Entry {
    Entry::Alias {
        id: 1,
        name: "x".into(),
    }
}

fn batch(first: u64, entries: Vec<Entry>) -> ReadBatch {
    ReadBatch {
        file_id: 1,
        offset: 0,
        first: at(first),
        last: at(first + entries.len() as u64 - 1),
        commit_time: 0,
        content: BatchContent {
            first_sequence: first,
            received_at: 0,
            items: entries.into_iter().map(Item::from).collect(),
        },
    }
}

fn held(l: &Latest) -> Vec<Entry> {
    l.entries().map(|(_, e)| e.clone()).collect()
}

#[test]
fn latest_holds_no_label_change_from_the_log_from_below_or_from_a_registry_file() {
    let mut l = Latest::new();
    l.apply(&[ReadEvent::Batch(batch(1, vec![label(), alias()]))], at(2));
    assert_eq!(held(&l), vec![alias()]);
    let l = Latest::below(vec![(at(1), 0, label()), (at(2), 0, alias())]);
    assert_eq!(held(&l), vec![alias()]);
    let file = RegistryFile {
        generation: 0,
        through: 2,
        max_series_id: 1,
        entries: vec![(1, 0, label()), (2, 0, alias())],
    };
    let l = Latest::seeded(&file, &Default::default(), 0);
    assert_eq!(held(&l), vec![alias()]);
}

#[test]
fn a_label_only_fold_sets_no_last_entry_and_an_alias_does() {
    let fold = SeriesFold::new(at(3));
    fold.batch(&batch(1, vec![label(), label()]));
    assert_eq!(fold.last_entry(), None);
    fold.seed_entries([(at(3), &label())]);
    assert_eq!(fold.last_entry(), None);
    fold.batch(&batch(3, vec![alias()]));
    assert_eq!(fold.last_entry(), Some(at(3)));
}
