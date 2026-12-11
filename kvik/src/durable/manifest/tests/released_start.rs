//! A released prefix at the log start (chunk track design §6.2 C3c1; X-4, X-5, Q-808).

use super::*;

/// A store with `n` sealed segments of generation 1, every position synced.
fn sealed_store(name: &str, n: usize) -> (Rig, Arc<Writer>, SeriesId) {
    super::super::super::LOG_ON_ENV_CLOCK.set(true);
    listing::LISTS.set(false);
    let r = rig(name, true);
    let w = Writer::open(&r.config).unwrap();
    let id = define(&w);
    for k in 0..n {
        emit(&w, id, 10 * k as i64, &format!("SEG-{k}"));
        r.clock.advance(SEAL + Duration::from_secs(1));
        emit(&w, id, 10 * k as i64 + 1, &format!("NEXT-{k}"));
        until("a segment sealed", || {
            r.clock.advance(Duration::from_millis(100));
            w.log().as_ref().unwrap().stats().sealed_segments > k as u64
        });
    }
    (r, w, id)
}

/// The sealed segments in the log directory, lowest first.
fn sealed_names(r: &Rig) -> Vec<SegmentName> {
    let mut v: Vec<SegmentName> =
        r.fs.read_dir(&r.dir.join(LOG_DIR))
            .unwrap()
            .into_iter()
            .filter_map(|e| SegmentName::parse(&e.name).filter(|n| n.sealed))
            .collect();
    v.sort_by_key(|n| n.file_id);
    v
}

fn describe(r: &Rig, store_id: [u8; 16], n: &SegmentName) -> FileDescription {
    let file = kvik_log::writer::describe_sealed(
        &*r.config.env.fs,
        &r.dir.join(LOG_DIR),
        &SegmentIdentity {
            store_id,
            generation: n.generation,
            file_id: n.file_id,
        },
    )
    .unwrap();
    let (first, last) = file.sequences.unwrap();
    FileDescription {
        kind: kind::LOG_SEGMENT,
        class: FileClass::None,
        generation: n.generation,
        file_id: n.file_id,
        range: Some(((n.generation, first), (n.generation, last))),
        hash: file.sha256,
        inputs: Vec::new(),
    }
}

/// Lists every sealed segment, compacts the lowest `released` of them and publishes the outputs; with `record`,
/// appends one residence record naming them. Returns the released descriptions.
fn compact_and_release(
    r: &Rig,
    w: &Arc<Writer>,
    released: usize,
    record_it: bool,
) -> Vec<FileDescription> {
    compact_and_release_with(r, w, released, record_it, |_| {})
}

/// [`compact_and_release`] with `tweak` applied to each output's layout before its publish record is written.
fn compact_and_release_with(
    r: &Rig,
    w: &Arc<Writer>,
    released: usize,
    record_it: bool,
    tweak: impl Fn(&mut kvik_chunk::file::Layout),
) -> Vec<FileDescription> {
    let store_id = w.store_id;
    let names = sealed_names(r);
    let descs: Vec<FileDescription> = names.iter().map(|n| describe(r, store_id, n)).collect();
    let top = descs.last().unwrap().range.unwrap().1;
    until("the mark past the sealed segments", || {
        r.clock.advance(Duration::from_millis(100));
        synced(w) >= top
    });
    let s = slot(w);
    let mut d = s.drive().unwrap();
    d.append(Body::Sealed(descs.clone()), 10).unwrap();
    let set_aside = SetAside::new(vec![]);
    let weeks = BTreeSet::new();
    let ids: BTreeSet<u64> = names[..released].iter().map(|n| n.file_id).collect();
    let segs: Vec<_> = candidates(&*r.config.env.fs, &r.dir, &store_id)
        .unwrap()
        .into_iter()
        .filter(|c| ids.contains(&c.file_id))
        .collect();
    let input = RunInput {
        fs: &*r.config.env.fs,
        dir: &r.dir,
        store_id,
        generation: names[0].generation,
        first_file_id: 1 << 40,
        run_id: None,
        created_at: 11,
        set_aside: &set_aside,
        weeks_merged: &weeks,
        registry: &|_| None,
    };
    let mut outputs = run(&input, &segs).unwrap();
    for o in &mut outputs {
        tweak(&mut o.layout);
    }
    for o in &outputs {
        r.fs.rename(&o.path, &final_path(&r.dir, o.id.generation, o.id.file_id))
            .unwrap();
    }
    r.fs.sync_dir(&r.dir.join("data")).unwrap();
    d.append(record(&outputs), 12).unwrap();
    let out = descs[..released].to_vec();
    if record_it {
        let residence = Residence {
            segments: out.clone(),
            residence: RELEASED_NO_COPY,
        };
        d.append(residence.to_body(), 12).unwrap();
    }
    out
}

fn unlink(r: &Rig, released: &[FileDescription]) {
    let log = r.dir.join(LOG_DIR);
    for d in released {
        let name = SegmentName {
            generation: d.generation,
            file_id: d.file_id,
            sealed: true,
        };
        r.fs.remove_file(&log.join(name.to_string())).unwrap();
    }
    r.fs.sync_dir(&log).unwrap();
}

fn lost_count(r: &Rig, store_id: &[u8; 16]) -> usize {
    read_manifest(&manifest_bytes(&r.fs, &r.dir), store_id)
        .unwrap()
        .lost_ranges()
        .count()
}

#[test]
fn a_start_after_the_lower_segments_are_released_records_no_loss_with_the_residence_record_present()
{
    let (r, w, _) = sealed_store("released-present", 3);
    let released = compact_and_release(&r, &w, 2, true);
    let store_id = w.store_id;
    w.shutdown().unwrap();
    drop(w);
    unlink(&r, &released);
    let w = Writer::open(&r.config).unwrap();
    assert_eq!(lost_count(&r, &store_id), 0);
    let reader = log_reader(&r.dir, &r.config.env).unwrap();
    assert!(reader.lost_ranges().is_empty());
    w.shutdown().unwrap();
}

/// Releases the lowest `released` of `segments` sealed segments with or without the record, cuts the manifest's
/// last `torn` bytes, unlinks the released segments, restarts after `idle` and returns the losses then recorded.
fn start_after_release(
    name: &str,
    segments: usize,
    released: usize,
    record_it: bool,
    torn: usize,
    idle: Duration,
) -> (usize, usize) {
    let (r, w, id) = sealed_store(name, segments);
    let gone = compact_and_release(&r, &w, released, record_it);
    let store_id = w.store_id;
    emit(&w, id, 1_000, "ABOVE");
    w.shutdown().unwrap();
    drop(w);
    if torn > 0 {
        let path = r.dir.join(MANIFEST);
        let len = r.fs.read(&path).unwrap().len() - torn;
        let f = r.fs.open(&path, OpenMode::ReadWrite).unwrap();
        f.set_len(len as u64).unwrap();
        f.sync_all().unwrap();
    }
    unlink(&r, &gone);
    r.clock.advance(idle);
    let w = Writer::open(&r.config).unwrap();
    let lost = lost_count(&r, &store_id);
    let reader = log_reader(&r.dir, &r.config.env).unwrap();
    let reader_lost = reader.lost_ranges().len();
    assert!(
        sealed_names(&r).len() == segments - released,
        "the kept log is the suffix left by the test"
    );
    w.shutdown().unwrap();
    (lost, reader_lost)
}

#[test]
fn a_start_after_a_release_records_no_loss_with_the_residence_record_torn() {
    assert_eq!(
        start_after_release("released-torn", 3, 2, true, 3, Duration::ZERO),
        (0, 0)
    );
}

#[test]
fn a_start_after_a_release_records_no_loss_with_the_residence_record_lost() {
    assert_eq!(
        start_after_release("released-lost", 3, 2, false, 0, Duration::ZERO),
        (0, 0)
    );
}

#[test]
fn a_start_after_eight_stopped_days_with_every_segment_but_the_highest_released_records_no_loss() {
    assert_eq!(
        start_after_release(
            "released-idle",
            3,
            2,
            true,
            0,
            Duration::from_secs(8 * 86_400)
        ),
        (0, 0)
    );
}

#[test]
fn a_start_after_one_segment_of_four_is_released_keeps_the_contiguous_suffix_and_records_no_loss() {
    assert_eq!(
        start_after_release("released-one", 4, 1, true, 0, Duration::ZERO),
        (0, 0)
    );
}

#[test]
fn compacted_files_hold_the_full_definition_of_every_compacted_series() {
    let (r, w, id) = sealed_store("released-defs", 3);
    compact_and_release(&r, &w, 2, false);
    w.shutdown().unwrap();
    drop(w);
    let store_id = descriptor_id(&r);
    let rows = crate::durable::open::released::compacted_entries(&r.fs, &r.dir, store_id).unwrap();
    assert!(
        rows.iter().any(|(_, _, e)| matches!(e, kvik_log::entries::Entry::Definition(d) if d.id == id.0 && !d.name.is_empty())),
        "{rows:?}"
    );
}

#[test]
fn a_start_from_the_kept_log_alone_after_a_release_takes_definitions_from_the_compacted_files() {
    let (r, w, id) = sealed_store("released-unseeded", 3);
    let gone = compact_and_release(&r, &w, 2, true);
    w.shutdown().unwrap();
    drop(w);
    unlink(&r, &gone);
    let reg = r.dir.join(kvik_log::registry::REGISTRY_DIR);
    for p in r.fs.paths().into_iter().filter(|p| p.starts_with(&reg)) {
        r.fs.remove_file(&p).unwrap();
    }
    let w = Writer::open(&r.config).expect("compacted files are the authority below the kept log");
    assert_eq!(define(&w), id, "the compacted series keeps its id");
    w.shutdown().unwrap();
}

#[test]
fn a_start_from_the_whole_kept_log_with_compacted_files_and_nothing_released_opens() {
    let (r, w, id) = sealed_store("unreleased-unseeded", 3);
    compact_and_release(&r, &w, 2, false);
    w.shutdown().unwrap();
    drop(w);
    let reg = r.dir.join(kvik_log::registry::REGISTRY_DIR);
    for p in r.fs.paths().into_iter().filter(|p| p.starts_with(&reg)) {
        r.fs.remove_file(&p).unwrap();
    }
    let w = Writer::open(&r.config).unwrap();
    assert_eq!(define(&w), id);
    w.shutdown().unwrap();
}

fn descriptor_id(r: &Rig) -> [u8; 16] {
    let w = Writer::open(&r.config).unwrap();
    let id = w.store_id;
    w.shutdown().unwrap();
    id
}

/// A store of three sealed segments with the lower two released and unlinked, closed.
fn released_store(name: &str) -> Rig {
    let (r, w, id) = sealed_store(name, 3);
    let gone = compact_and_release(&r, &w, 2, true);
    emit(&w, id, 1_000, "ABOVE");
    w.shutdown().unwrap();
    drop(w);
    unlink(&r, &gone);
    r
}

#[test]
fn the_damage_scan_over_a_released_prefix_meets_no_region_and_notes_no_loss() {
    let r = released_store("scan-released");
    let latch = super::super::super::loss::Latch::default();
    let stop = std::sync::atomic::AtomicBool::new(false);
    let through = kvik_log::writer::Position {
        generation: 1,
        sequence: u64::MAX,
    };
    let scanned =
        super::super::super::scan::scan_below(&r.dir, &r.config.env, through, &latch, &stop)
            .unwrap()
            .expect("the scan ran to its end");
    assert_eq!(scanned.regions.spans().count(), 0);
    assert!(!scanned.below);
    assert!(latch.found().is_empty());
}

#[test]
fn the_log_readers_listing_over_a_released_prefix_reads_the_kept_log_without_a_missing_segment() {
    let r = released_store("log-reader-released");
    let mut reader = log_reader(&r.dir, &r.config.env).unwrap();
    let update = reader.refresh().unwrap();
    assert!(
        !update
            .events
            .iter()
            .any(|e| matches!(e, kvik_log::reader::ReadEvent::Corruption { .. }))
    );
    assert!(!update.events.is_empty());
}

#[test]
fn the_durable_readers_listing_over_a_released_prefix_opens_refreshes_and_finds_no_loss() {
    let r = released_store("durable-reader-released");
    let hour = Duration::from_secs(3_600);
    let reader =
        super::super::super::reader::DurableReader::open(&r.dir, &r.config.env, hour, hour)
            .unwrap();
    reader.refresh().unwrap();
    reader.find_losses().unwrap();
}

fn released_prefix_of(r: &Rig, store_id: &[u8; 16]) -> bool {
    super::super::super::open::released_prefix(&*r.config.env.fs, &r.dir, store_id)
}

#[test]
fn a_released_prefix_is_seen_only_once_a_listed_segment_is_gone() {
    let (r, w, _) = sealed_store("prefix-seen", 3);
    let gone = compact_and_release(&r, &w, 1, true);
    let store_id = w.store_id;
    w.shutdown().unwrap();
    drop(w);
    assert!(
        !released_prefix_of(&r, &store_id),
        "every listed segment is present"
    );
    unlink(&r, &gone);
    assert!(released_prefix_of(&r, &store_id));
}

#[test]
fn a_manifest_that_does_not_parse_may_hide_a_released_prefix() {
    let r = released_store("prefix-corrupt");
    assert!(
        released_prefix_of(&r, &[0xEE; 16]),
        "another store's id fails the read"
    );
    let store_id = descriptor_id(&r);
    assert!(released_prefix_of(&r, &store_id));
    let path = r.dir.join(MANIFEST);
    let f = r.fs.open(&path, OpenMode::ReadWrite).unwrap();
    f.set_len(8).unwrap();
    f.sync_all().unwrap();
    assert!(released_prefix_of(&r, &store_id));
    r.fs.remove_file(&path).unwrap();
    assert!(
        !released_prefix_of(&r, &store_id),
        "an absent manifest lists nothing"
    );
}

/// A released store whose publish record's layout is changed by `tweak`, with its registry removed so the start
/// reads definitions from the compacted files.
fn released_store_with_layout(name: &str, tweak: impl Fn(&mut kvik_chunk::file::Layout)) -> Rig {
    let (r, w, id) = sealed_store(name, 3);
    let gone = compact_and_release_with(&r, &w, 2, true, tweak);
    emit(&w, id, 1_000, "ABOVE");
    w.shutdown().unwrap();
    drop(w);
    unlink(&r, &gone);
    let reg = r.dir.join(kvik_log::registry::REGISTRY_DIR);
    for p in r.fs.paths() {
        if p.starts_with(&reg) {
            r.fs.remove_file(&p).unwrap();
        }
    }
    r
}

fn descriptor_id_of(r: &Rig) -> [u8; 16] {
    kvik_log::store::read_descriptor(&*r.config.env.fs, &r.dir)
        .unwrap()
        .store_id
}

fn refused_on_read(r: &Rig) -> String {
    let refused = Writer::open(&r.config).expect_err("a refusal");
    let text = refused.to_string();
    assert!(text.contains("layout in run"), "{text}");
    let hour = Duration::from_secs(3_600);
    let refused_by_reader =
        crate::durable::reader::DurableReader::open(&r.dir, &r.config.env, hour, hour)
            .is_ok_and(|d| d.refresh().is_err());
    assert!(refused_by_reader, "the reader refuses it too");
    text
}

#[test]
fn a_description_whose_run_id_differs_from_its_layout_is_refused_on_read() {
    let r = released_store_with_layout("run-id-differs", |l| l.run_id += 1);
    refused_on_read(&r);
}

#[test]
fn a_description_whose_run_count_differs_from_its_layout_is_refused_on_read() {
    // The writer's own compaction rules refuse every record that changes a run's count alone (rules 1 and 4), so
    // the live files the manifest gives are changed after they are read.
    let r = released_store_with_layout("run-count-differs", |_| {});
    let fs = &*r.config.env.fs;
    let store_id = descriptor_id_of(&r);
    let mut chunks =
        crate::durable::read::chunks::Chunks::try_read(fs, &r.dir, &store_id, u64::MAX).unwrap();
    assert!(!chunks.files().is_empty());
    for f in chunks.files_mut() {
        f.layout.run_count += 1;
    }
    let (_, e) = crate::durable::read::chunk_source::entry_rows(fs, &r.dir, store_id, &chunks)
        .expect_err("a refusal");
    assert!(
        matches!(e, kvik_chunk::file::FileError::Layout("run")),
        "{e}"
    );
    let (_, e) =
        crate::durable::read::chunk_source::undefined_series(fs, &r.dir, store_id, &chunks, |_| {
            true
        })
        .expect_err("a refusal");
    assert!(
        matches!(e, kvik_chunk::file::FileError::Layout("run")),
        "{e}"
    );
}

#[test]
fn a_description_matching_its_layout_opens_without_a_registry() {
    let r = released_store_with_layout("run-agrees", |_| {});
    Writer::open(&r.config).unwrap().shutdown().unwrap();
}

#[test]
fn a_start_from_the_kept_log_after_a_release_with_a_compacted_file_unreadable_refuses_naming_it() {
    let r = released_store("released-unreadable");
    let reg = r.dir.join(kvik_log::registry::REGISTRY_DIR);
    let data = r.dir.join("data");
    for p in r.fs.paths() {
        if p.starts_with(&reg) {
            r.fs.remove_file(&p).unwrap();
        } else if p.starts_with(&data) && p.extension().is_some_and(|e| e == "kvc") {
            r.fs.poke(&p, 0, b"XXXXXXXX");
        }
    }
    let refused = Writer::open(&r.config).expect_err("a refusal");
    assert!(
        refused.to_string().contains("could not be read"),
        "{refused}"
    );
}

#[cfg(test)]
mod deliver_back;
#[cfg(test)]
mod executor;
#[cfg(test)]
mod executor_holds;
#[cfg(test)]
mod executor_loss;
#[cfg(test)]
mod export;
#[cfg(test)]
mod keys;
mod lease_scan;
mod readers;
#[cfg(test)]
mod registry;
#[cfg(test)]
mod resync;
mod rounds;
#[cfg(test)]
mod unopenable;
#[cfg(test)]
mod unreadable;

#[test]
fn a_truncated_compacted_segment_holding_a_definition_never_opens_healthy_with_the_series_gone() {
    for drop_registry in [false, true] {
        let (r, w, id) = sealed_store(&format!("truncated-compacted-{drop_registry}"), 3);
        compact_and_release(&r, &w, 2, false);
        w.shutdown().unwrap();
        drop(w);
        let lowest = sealed_names(&r)[0].to_string();
        let f =
            r.fs.open(
                &r.dir.join(LOG_DIR).join(lowest),
                kvik_log::fs::OpenMode::ReadWrite,
            )
            .unwrap();
        f.set_len(64).unwrap();
        f.sync_all().unwrap();
        drop(f);
        if drop_registry {
            let reg = r.dir.join(kvik_log::registry::REGISTRY_DIR);
            for p in r.fs.paths().into_iter().filter(|p| p.starts_with(&reg)) {
                r.fs.remove_file(&p).unwrap();
            }
        }
        let Ok(w) = Writer::open(&r.config) else {
            continue;
        };
        let healthy = matches!(w.health(), Health::Ok);
        let kept = define(&w) == id;
        assert!(
            kept || !healthy,
            "registry dropped: {drop_registry}; healthy with the series gone"
        );
        w.shutdown().unwrap();
        let reader = crate::store::Reader::open(
            crate::config::ReaderConfig::new(&r.dir).env(r.config.env.clone()),
        )
        .unwrap();
        let all = crate::time::TimeRange {
            from: Timestamp(i64::MIN),
            to: Timestamp(i64::MAX),
        };
        assert!(
            reader.facts(id, all, crate::read::View::Current).is_ok(),
            "registry dropped: {drop_registry}; a reader lost the series"
        );
    }
}
