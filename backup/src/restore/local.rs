//! The new directory: what a restore finds there, and its writes (`spec.md` §8 Restore, Failures and end; Q-39 (f)).
//! The restore record reaches `MANIFEST` whole, all its parts at once, by a synced `MANIFEST.new` renamed into place, so
//! a directory holds either the record or only that leftover.

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};

use kvik_files::appender::{Appender, Opened};
use kvik_files::desc::FileDescription;
use kvik_files::image;
use kvik_files::record::{Body, EncodeError, Record};
use kvik_files::restore::{
    INTERRUPTED, Joined, PartRecord, RestoreRecord, UNFINISHED, body_len, join,
};
use kvik_files::{MANIFEST, MANIFEST_NEW};
use kvik_log::block::MAX_BODY_LEN;
use kvik_log::fs::OpenMode;
use kvik_log::header::{FileHeader, kind};
use kvik_log::manifest::LostRange;
#[cfg(test)]
use kvik_log::manifest::MAX_MANIFEST_FILE;
use kvik_log::mark::{self, read_mark};
use kvik_log::name::SegmentName;
use kvik_log::store::{LOCK, LOG_DIR, MARK, STORE};
use kvik_log::writer::is_first_mark;

use super::RestoreError;
use crate::LocalStore;

const STORE_TMP: &str = "STORE.tmp";

pub(crate) fn invalid(what: impl Into<String>) -> RestoreError {
    RestoreError::Io(io::Error::new(io::ErrorKind::InvalidData, what.into()))
}

/// What the directory holds.
pub(crate) enum Found {
    /// Nothing.
    Empty,
    /// Only what a restore writes before its record: removed, and the restore starts again (Q-39 (f)).
    Leftovers,
    /// A restore record: the restore resumes.
    Resume {
        store_id: [u8; 16],
        /// The manifest records holding it, as written: one, or its parts in order.
        written: Vec<Record>,
        record: Box<RestoreRecord>,
        /// The lost ranges recorded since.
        lost: Vec<LostRange>,
        /// Above every log segment id the manifest lists (Q-8961).
        next_file_id: u64,
    },
    /// Files and no restore record.
    NotEmpty,
}

fn names(local: &LocalStore, dir: &Path) -> io::Result<BTreeSet<String>> {
    match local.fs.read_dir(dir) {
        Ok(es) => Ok(es.into_iter().map(|e| e.name).collect()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(BTreeSet::new()),
        Err(e) => Err(e),
    }
}

/// `LOCK` is the lock the restoring call holds, so it counts as absent (restore-83 A.1 S1).
pub(crate) fn inspect(local: &LocalStore) -> Result<Found, RestoreError> {
    let mut present = names(local, &local.dir)?;
    present.remove(LOCK);
    if present.is_empty() {
        return Ok(Found::Empty);
    }
    if present.len() == 1 && present.contains(MANIFEST_NEW) {
        return Ok(Found::Leftovers);
    }
    if !present.contains(MANIFEST) {
        return Ok(Found::NotEmpty);
    }
    let bytes = kvik_log::manifest::read_path(&*local.fs, &local.dir.join(MANIFEST))?;
    let Some(h) = FileHeader::decode(&bytes).filter(|h| h.kind == kind::MANIFEST) else {
        return Ok(Found::NotEmpty);
    };
    let Ok(img) = image::read(&bytes, &h.store_id) else {
        return Ok(Found::NotEmpty);
    };
    // A run of parts not all there is damage: `MANIFEST` is renamed into place whole. Read as no restore record, it
    // would open with no position set aside.
    let bad = |source| RestoreError::Record {
        key: MANIFEST.to_owned(),
        source,
    };
    let mut written = Vec::new();
    let mut open = None;
    let mut found = None;
    let mut lost = Vec::new();
    let mut listed = kvik_files::catalogue::Catalogue::new();
    for r in img.records() {
        // A record the fold refuses lists no file; the start's own replay judges the manifest.
        let _ = listed.apply(r);
        if let Some(p) = PartRecord::from_body(&r.body) {
            if found.is_none() {
                written.push(r.clone());
                match p.and_then(|p| join(open.take(), p)).map_err(bad)? {
                    Joined::Whole(rec) => found = Some(Box::new(rec)),
                    Joined::Open(j) => open = Some(j),
                }
            }
        } else if open.is_some() {
            return Err(bad(INTERRUPTED));
        } else if let Body::LostRange(l) = &r.body {
            lost.push(l.clone());
        }
    }
    if open.is_some() {
        return Err(bad(UNFINISHED));
    }
    Ok(match found {
        Some(record) => Found::Resume {
            store_id: h.store_id,
            written,
            record,
            lost,
            next_file_id: listed
                .files()
                .filter(|f| f.description.kind == kind::LOG_SEGMENT)
                .map(|f| f.description.file_id.saturating_add(1))
                .max()
                .unwrap_or(0),
        },
        None => Found::NotEmpty,
    })
}

/// Whether the directory holds files a restore refuses ([`RestoreError::NotEmpty`]) and no `LOCK`. It writes nothing;
/// with a `LOCK` there, only its holder may judge the rest.
pub fn foreign_files(local: &LocalStore) -> Result<bool, RestoreError> {
    // `LOCK` last: it is never removed, so without one nobody held the directory while it was judged.
    Ok(matches!(inspect(local)?, Found::NotEmpty) && !names(local, &local.dir)?.contains(LOCK))
}

/// Whether a writer has run in the generation `record` starts: it left a segment there, or a mark other than the
/// first, which the restore writes itself (Q-260).
pub(crate) fn in_service(
    local: &LocalStore,
    store_id: &[u8; 16],
    record: &RestoreRecord,
) -> Result<bool, RestoreError> {
    let g = record.generation;
    if names(local, &local.dir.join(LOG_DIR))?
        .iter()
        .any(|n| SegmentName::parse(n).is_some_and(|n| n.generation >= g))
    {
        return Ok(true);
    }
    let bytes = match mark::read_file(&*local.fs, &local.dir.join(LOG_DIR).join(MARK)) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    let mark = read_mark(&bytes, store_id).map_err(|e| invalid(format!("the mark: {e}")))?;
    Ok(mark.is_some_and(|(_, m)| {
        m.generation > g || (m.generation == g && !is_first_mark(&record.generation_start(), &m))
    }))
}

pub(crate) fn clear_leftovers(local: &LocalStore) -> io::Result<()> {
    local.fs.remove_file(&local.dir.join(MANIFEST_NEW))?;
    local.fs.sync_dir(&local.dir)
}

fn write_whole(local: &LocalStore, tmp: &Path, to: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = to.parent().map_or_else(|| local.dir.clone(), PathBuf::from);
    match local.fs.remove_file(tmp) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let f = local.fs.open(tmp, OpenMode::CreateNew)?;
    f.write_at(bytes, 0)?;
    f.sync_all()?;
    drop(f);
    local.fs.rename(tmp, to)?;
    local.fs.sync_dir(&dir)
}

/// The manifest of `generation` that begins with `records`: its restore record, in all its parts. More than `max`
/// bytes, which no open would read, are refused before anything is written (Q-13746).
pub(crate) fn write_manifest(
    local: &LocalStore,
    store_id: [u8; 16],
    generation: u32,
    records: &[Record],
    created_at: i64,
    max: u64,
) -> Result<(), RestoreError> {
    let mut bytes = FileHeader::new(kind::MANIFEST, generation, 0, created_at, store_id)
        .encode()
        .to_vec();
    for r in records {
        bytes.extend(r.encode().map_err(|e| match e {
            EncodeError::BodyTooLong => RestoreError::RecordTooLarge {
                bytes: body_len(&r.body) as u64,
                limit: u64::from(MAX_BODY_LEN),
            },
            e => RestoreError::Append(e.into()),
        })?);
    }
    if bytes.len() as u64 > max {
        return Err(RestoreError::RecordTooLarge {
            bytes: bytes.len() as u64,
            limit: max,
        });
    }
    local.fs.create_dir_all(&local.dir)?;
    kvik_log::store::sync_parent(&*local.fs, &local.dir)?;
    write_whole(
        local,
        &local.dir.join(MANIFEST_NEW),
        &local.dir.join(MANIFEST),
        &bytes,
    )?;
    Ok(())
}

pub(crate) fn open_appender(
    local: &LocalStore,
    store_id: [u8; 16],
) -> Result<Appender, RestoreError> {
    match Appender::open(&*local.fs, &local.dir, store_id, 0) {
        Ok(Opened::Ready(a)) => Ok(*a),
        Ok(Opened::Corrupt(_)) => Err(invalid("the restore's manifest holds a corrupt record")),
        Err(e) => Err(invalid(format!("the restore's manifest: {e}"))),
    }
}

/// Writes `STORE` unchanged (`format.md` A.12) unless it is there, after every directory a store holds (Q-11530).
pub(crate) fn write_store(local: &LocalStore, bytes: &[u8]) -> io::Result<()> {
    kvik_log::store::create_dirs(&*local.fs, &local.dir)?;
    if names(local, &local.dir)?.contains(STORE) {
        return Ok(());
    }
    write_whole(
        local,
        &local.dir.join(STORE_TMP),
        &local.dir.join(STORE),
        bytes,
    )
}

fn segment_name(d: &FileDescription) -> String {
    SegmentName {
        generation: d.generation,
        file_id: d.file_id,
        sealed: true,
    }
    .to_string()
}

/// The names under `log/`.
pub(crate) fn installed(local: &LocalStore) -> io::Result<BTreeSet<String>> {
    let mut n = names(local, &local.dir.join(LOG_DIR))?;
    n.retain(|n| !kvik_log::fs::is_side_name(n));
    Ok(n)
}

pub(crate) fn is_installed(names: &BTreeSet<String>, d: &FileDescription) -> bool {
    names.contains(&segment_name(d))
}

/// Installs a verified log segment under its name (`format.md` A.12): synced, renamed into place, directory synced.
pub(crate) fn install(local: &LocalStore, d: &FileDescription, plain: &[u8]) -> io::Result<()> {
    let dir = local.dir.join(LOG_DIR);
    local.fs.create_dir_all(&dir)?;
    let name = segment_name(d);
    write_whole(
        local,
        &dir.join(format!("{name}.tmp")),
        &dir.join(name),
        plain,
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use kvik_files::catalogue::Tier;
    use kvik_files::restore::RestoredFile;
    use kvik_files::tier::DeepCopy;
    use kvik_log::fs::{FaultOp, Fs, MemFs};
    use kvik_log::mark::ResetStamp;

    use super::*;

    /// Q-871, `format.md` A.12: a restore that creates the store directory makes its entry durable by a sync of its
    /// parent before it writes the manifest. `MemFs` has no directories, so this pins the sync, not the loss.
    #[test]
    fn a_restore_syncs_the_parent_of_the_store_directory_it_creates_first() {
        for (dir, parent) in [("store", "."), ("data/store", "data")] {
            let fs = MemFs::new();
            let local = LocalStore {
                fs: Arc::new(fs.clone()),
                dir: PathBuf::from(dir),
            };
            let record = Record::new(1, 1, 0, Body::Empty);
            write_manifest(&local, [3; 16], 1, &[record], 0, MAX_MANIFEST_FILE).unwrap();
            let ops = fs.ops();
            assert_eq!(
                (ops[0].op, ops[0].path.as_path()),
                (FaultOp::SyncDir, Path::new(parent)),
                "{dir}"
            );
        }
    }

    /// Q-13746: the refusal names both sizes and leaves nothing behind.
    #[test]
    fn a_restore_record_no_open_would_read_is_refused_before_a_file_is_made() {
        let fs = MemFs::new();
        let local = LocalStore {
            fs: Arc::new(fs.clone()),
            dir: PathBuf::from("store"),
        };
        let records = [1, 2].map(|e| Record::new(e, 1, 0, Body::Empty));
        let bytes = 64 + 2 * 40;
        let write = |max| write_manifest(&local, [3; 16], 1, &records, 0, max);
        let e = write(bytes - 1).unwrap_err();
        assert!(
            matches!(e, RestoreError::RecordTooLarge { bytes: b, limit } if (b, limit) == (bytes, bytes - 1)),
            "{e:?}"
        );
        let text = e.to_string();
        assert!(text.contains(" 144 ") && text.contains(" 143 "), "{text}");
        assert!(fs.paths().is_empty());
        write(bytes).unwrap();
        assert!(fs.read(&local.dir.join(MANIFEST)).is_some());

        let file = |file_id| RestoredFile {
            description: FileDescription {
                kind: kvik_files::desc::kind::LOG_SEGMENT,
                class: kvik_files::desc::FileClass::None,
                generation: 0,
                file_id,
                range: Some(((0, file_id), (0, file_id))),
                hash: [0; 32],
                inputs: Vec::new(),
            },
            tier: Tier::Hot,
            copy: DeepCopy {
                size: 0,
                sha256: [0; 32],
                restatement: 0,
            },
        };
        let whole = RestoreRecord {
            generation: 1,
            stamp: ResetStamp {
                sequence: 1,
                nonce: 1,
            },
            source_generation: 0,
            restored_end: (0, 1),
            carried_ends: Vec::new(),
            losses: Vec::new(),
            acknowledgements: Vec::new(),
            entry_losses: Vec::new(),
            files: (1..=131_072).map(file).collect(),
            file_losses: Vec::new(),
            file_loss_acks: Vec::new(),
            log_loss_acks: Vec::new(),
            drill: false,
        };
        let long = Record::new(1, 1, 0, whole.to_body());
        let e = write_manifest(&local, [3; 16], 1, &[long], 0, MAX_MANIFEST_FILE).unwrap_err();
        // 131,072 files of 128 bytes fill the block alone.
        assert!(
            matches!(e, RestoreError::RecordTooLarge { bytes, limit } if bytes > limit && limit == 1 << 24),
            "{e:?}"
        );
    }

    #[test]
    fn a_restore_does_not_take_a_side_name_for_an_installed_segment() {
        let fs = MemFs::new();
        let local = LocalStore {
            fs: Arc::new(fs.clone()),
            dir: PathBuf::from("store"),
        };
        let log = local.dir.join(LOG_DIR);
        let d = FileDescription {
            kind: kvik_files::desc::kind::LOG_SEGMENT,
            class: kvik_files::desc::FileClass::None,
            generation: 1,
            file_id: 3,
            range: None,
            hash: [0; 32],
            inputs: Vec::new(),
        };
        let name = segment_name(&d);
        for side in [
            format!("{name}.copy.tmp"),
            format!("{name}.damaged-4"),
            kvik_log::fs::aside_name(&name, 0),
        ] {
            drop(
                fs.open(&log.join(&side), kvik_log::fs::OpenMode::CreateNew)
                    .unwrap(),
            );
        }
        let names = installed(&local).unwrap();
        assert!(names.is_empty(), "{names:?}");
        assert!(!is_installed(&names, &d));
        drop(
            fs.open(&log.join(&name), kvik_log::fs::OpenMode::CreateNew)
                .unwrap(),
        );
        assert!(is_installed(&installed(&local).unwrap(), &d));
    }
}
