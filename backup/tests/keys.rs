//! Object keys (`format.md` A.17 Keys, Q-198 (e), Q-271): every built key is short ASCII, parses back to what it
//! names under its own store only, and a generation's records list in epoch order.

use kvik_backup::keys::{Keys, ObjectName};
use kvik_files::desc::{FileClass, FileDescription, FileRef, kind};
use proptest::prelude::*;

fn desc(kind: u8, generation: u32, file_id: u64) -> FileDescription {
    FileDescription {
        kind,
        class: FileClass::None,
        generation,
        file_id,
        range: None,
        hash: [0; 32],
        inputs: Vec::new(),
    }
}

fn named(k: &Keys, kd: u8, g: u32, f: u64, n: u32, epoch: u64) -> Vec<(String, ObjectName)> {
    vec![
        (k.store(), ObjectName::Store),
        (k.probe(), ObjectName::Probe),
        (
            k.file(&desc(kd, g, f), 0),
            ObjectName::File {
                file: FileRef {
                    kind: kd,
                    file_id: f,
                },
                generation: g,
                restatement: 0,
            },
        ),
        (
            k.file(&desc(kind::LOG_SEGMENT, g, f), n),
            ObjectName::File {
                file: FileRef {
                    kind: kind::LOG_SEGMENT,
                    file_id: f,
                },
                generation: g,
                restatement: n,
            },
        ),
        (k.claim(g), ObjectName::Claim(g)),
        (
            k.record(g, epoch),
            ObjectName::Record {
                generation: g,
                epoch,
            },
        ),
    ]
}

proptest! {
    #[test]
    fn every_built_key_is_short_ascii_and_parses_back_under_its_own_store_only(id in any::<[u8; 16]>(), other in any::<[u8; 16]>(), kd in any::<u8>(), g in any::<u32>(), f in any::<u64>(), n in any::<u32>(), epoch in any::<u64>()) {
        let k = Keys::new(id);
        let mut o = other;
        if o == id { o[0] ^= 1; }
        let ko = Keys::new(o);
        for (key, name) in named(&k, kd, g, f, n, epoch) {
            prop_assert!(key.is_ascii() && key.len() <= 128, "{key}");
            prop_assert!(!key.bytes().any(|b| b.is_ascii_uppercase()) || key.ends_with("/STORE"), "{key}");
            prop_assert_eq!(k.parse(&key), Some(name), "{}", key);
            prop_assert_eq!(Keys::store_id_of(&key), Some(id));
            prop_assert_eq!(ko.parse(&key), None);
        }
    }

    #[test]
    fn records_of_a_generation_list_in_epoch_order(id in any::<[u8; 16]>(), g in any::<u32>(), epochs in proptest::collection::vec(any::<u64>(), 1..20)) {
        let k = Keys::new(id);
        let mut keys: Vec<String> = epochs.iter().map(|&e| k.record(g, e)).collect();
        keys.sort();
        let listed: Vec<u64> = keys.iter().map(|s| match k.parse(s) {
            Some(ObjectName::Record { epoch, .. }) => epoch,
            other => panic!("{other:?}"),
        }).collect();
        let mut want = epochs.clone();
        want.sort();
        prop_assert_eq!(listed, want);
        prop_assert!(keys.iter().all(|s| s.starts_with(&k.records_prefix(g))));
    }

    #[test]
    fn a_built_key_with_one_character_edited_parses_only_if_it_is_canonical(id in any::<[u8; 16]>(), kd in any::<u8>(), g in any::<u32>(), f in any::<u64>(), n in any::<u32>(), epoch in any::<u64>(), pick in any::<prop::sample::Index>(), at in any::<prop::sample::Index>(), c in prop::sample::select(b"0123456789abcdefABCDEFg/.-xSTORE".to_vec())) {
        let k = Keys::new(id);
        let keys = named(&k, kd, g, f, n, epoch);
        let mut b = keys[pick.index(keys.len())].0.clone().into_bytes();
        let i = at.index(b.len());
        b[i] = c;
        let key = String::from_utf8(b).unwrap();
        if let Some(name) = k.parse(&key) {
            let rebuilt = match name {
                ObjectName::Store => k.store(),
                ObjectName::Probe => k.probe(),
                ObjectName::File { file, generation, restatement } => k.file(&desc(file.kind, generation, file.file_id), restatement),
                ObjectName::Record { generation, epoch } => k.record(generation, epoch),
                ObjectName::Claim(g) => k.claim(g),
                other => panic!("{other:?}"),
            };
            prop_assert_eq!(&rebuilt, &key);
        }
        if let Some(sid) = Keys::store_id_of(&key) {
            prop_assert_eq!(Keys::new(sid).store()[..33].to_owned(), key[..33].to_owned());
        }
    }
}

#[test]
fn a_file_of_another_kind_has_only_the_first_key_form() {
    let k = Keys::new([7; 16]);
    let key = k.file(&desc(kind::COMPACTED, 1, 2), 0);
    assert!(!key.ends_with(".kvl"));
    assert_eq!(k.parse(&format!("{key}-00000001")), None);
}

#[test]
fn both_key_forms_of_a_segment_list_together_under_its_generation() {
    let k = Keys::new([7; 16]);
    let d = desc(kind::LOG_SEGMENT, 3, 9);
    let mut keys: Vec<String> = [2, 0, 1, u32::MAX].map(|n| k.file(&d, n)).into();
    keys.push(k.file(&desc(kind::LOG_SEGMENT, 3, 10), 0));
    keys.sort();
    let order: Vec<(u64, u32)> = keys
        .iter()
        .map(|s| match k.parse(s) {
            Some(ObjectName::File {
                file, restatement, ..
            }) => (file.file_id, restatement),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(order, [(9, 1), (9, 2), (9, u32::MAX), (9, 0), (10, 0)]);
    assert!(
        keys.iter()
            .all(|s| s.starts_with(&k.log_prefix(3)) && s.len() <= 128)
    );
}
