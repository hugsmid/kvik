//! Read-only verification of every file in a kvik store (`kvik verify`).

mod checks;
mod cross;
mod labels;
mod relist;

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use kvik::env::{Env, Fs, OpenMode};
use kvik_files::catalogue::Catalogue;
use kvik_log::block::MAX_BLOCK_FILE;
use kvik_log::cursor::CursorFile;
use kvik_log::directory::{Family, Frame, logdir, series::SeriesDirectory, status::StatusFile};
use kvik_log::entries::Entry;
use kvik_log::fs::read_file;
use kvik_log::lease::{LeaseSlot, lease_name, parse_lease_name, parse_slot_name};
use kvik_log::mark::MarkSlot;
use kvik_log::name::SegmentName;
use kvik_log::registry::RegistryFile;
use kvik_log::store::StoreDescriptor;
use sha2::{Digest, Sha256};

use crate::Error;
use crate::args::Args;
use crate::out::{Cell, Table};

pub(crate) use labels::{parse_lower_hex_u32, parse_lower_hex_u64};

/// Per-file outcome reported by `kvik verify`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ResultKind {
    Ok,
    Warning,
    Error,
}

impl ResultKind {
    fn as_str(self) -> &'static str {
        match self {
            ResultKind::Ok => "ok",
            ResultKind::Warning => "warning",
            ResultKind::Error => "error",
        }
    }
}

/// One output row in the `kvik verify` report.
#[derive(Clone, Debug)]
pub(crate) struct VerifyRow {
    pub path: String,
    pub kind: String,
    pub result: ResultKind,
    pub clause: String,
    pub detail: String,
    /// The file was removed between the listing and its read, as a running store may (Q-12958): a derived file goes
    /// to [`relist`], a lease has no row.
    pub gone: bool,
}

impl VerifyRow {
    pub(crate) fn ok(path: impl Into<String>, kind: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            kind: kind.into(),
            result: ResultKind::Ok,
            clause: String::new(),
            detail: String::new(),
            gone: false,
        }
    }

    /// Notes a finding on a row that stays ok; a failure replaces it.
    pub(crate) fn note(&mut self, clause: impl Into<String>, detail: impl Into<String>) {
        if self.result == ResultKind::Ok && self.detail.is_empty() {
            self.clause = clause.into();
            self.detail = detail.into();
        }
    }

    /// Leaves the row ok whatever its own checks found, with that or `found` as the detail, and `why`: the file's bytes
    /// are not the only holders of its facts (Q-13548).
    pub(crate) fn excuse(&mut self, clause: &str, found: &str, why: &str) {
        if self.result == ResultKind::Ok {
            self.clause = clause.to_owned();
            self.detail = found.to_owned();
        }
        self.result = ResultKind::Ok;
        self.detail = format!("{}; {why}", self.detail);
    }

    /// An error found before the row's current one, so it replaces it.
    pub(crate) fn fail_ahead(&mut self, clause: impl Into<String>, detail: impl Into<String>) {
        self.result = ResultKind::Error;
        self.clause = clause.into();
        self.detail = detail.into();
    }

    /// Adds `detail` to what the row says, leaving its result and clause.
    pub(crate) fn add(&mut self, detail: &str) {
        if !self.detail.is_empty() {
            self.detail.push_str("; ");
        }
        self.detail.push_str(detail);
    }

    pub(crate) fn fail(
        &mut self,
        result: ResultKind,
        clause: impl Into<String>,
        detail: impl Into<String>,
    ) {
        if result > self.result {
            self.result = result;
            self.clause = clause.into();
            self.detail = detail.into();
        }
    }
}

/// Classification of a path walked inside a store directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FileKind {
    Store,
    Lock,
    Manifest,
    Mark,
    RebuildMarker,
    DiskSamples,
    ScrubState,
    BucketCheckState,
    LogSegment(SegmentName),
    LogOpen(SegmentName),
    Cursor(String),
    Lease,
    /// A query slot file (A.12, Q-8325): not a lease.
    Slot(u32),
    Registry(u32, u64),
    Derived(Family, u64),
    Compacted(u32, u64),
    ChunkIndex(u32, u64),
    TreePart(u32, u64),
    TreeRoot(u64),
    LabelPart(u32, u64, u64, u64),
    Temp,
    Quarantine,
    /// `N.copy.tmp` beside a segment or compacted file (`format.md` A.12, Q-11304).
    Copy,
    /// `N.damaged-<e>` beside a segment or compacted file (`format.md` A.12, Q-11304).
    Kept,
    /// `N.kvl.aside-<n>`, which a seal found under its segment's name (`format.md` A.12, Q-13691).
    Aside,
    BadName {
        kind: &'static str,
        clause: &'static str,
    },
    Unknown,
}

impl FileKind {
    pub(crate) fn label(&self) -> &'static str {
        match self {
            FileKind::Store => "store",
            FileKind::Lock => "lock",
            FileKind::Manifest => "manifest",
            FileKind::Mark => "mark",
            FileKind::RebuildMarker => "rebuild-marker",
            FileKind::DiskSamples => "disk-samples",
            FileKind::ScrubState => "scrub-state",
            FileKind::BucketCheckState => "bucket-check-state",
            FileKind::LogSegment(_) => "log-segment",
            FileKind::LogOpen(_) => "log-open",
            FileKind::Cursor(_) => "cursor",
            FileKind::Lease => "lease",
            FileKind::Slot(_) => "slot",
            FileKind::Registry(_, _) => "registry",
            FileKind::Derived(fam, _) => match fam {
                Family::Root => "derived-logdir",
                Family::Group(_) => "derived-logdir-group",
                Family::Series => "derived-series",
                Family::Status => "derived-status",
            },
            FileKind::Compacted(_, _) => "compacted",
            FileKind::ChunkIndex(_, _) => "chunk-index",
            FileKind::TreePart(_, _) => "tree-part",
            FileKind::TreeRoot(_) => "tree-root",
            FileKind::LabelPart(_, _, _, _) => "label-part",
            FileKind::Temp => "temp",
            FileKind::Quarantine => "quarantine",
            FileKind::Copy => "copy",
            FileKind::Kept => "kept",
            FileKind::Aside => "aside",
            FileKind::BadName { kind, .. } => kind,
            FileKind::Unknown => "unknown",
        }
    }
}

/// Extracted summaries from individual verified files for cross-file checks.
#[derive(Default)]
pub(crate) struct StoreSummary {
    pub store_id: Option<[u8; 16]>,
    pub mark: Option<MarkSlot>,
    pub log_segments: Vec<LogSegmentInfo>,
    /// Generation and file id of each segment present, no copy, that is not in `log_segments`.
    pub unread_segments: Vec<(u32, u64)>,
    pub manifest: Option<ManifestInfo>,
    pub cursors: Vec<CursorInfo>,
    pub registries: Vec<RegistryInfo>,
    pub derived_logdir_roots: Vec<(String, Frame, logdir::Root)>,
    pub derived_logdir_groups: Vec<(String, Frame, logdir::Group, u32)>,
    pub derived_series: Vec<(String, Frame, SeriesDirectory)>,
    pub derived_status: Vec<(String, Frame, StatusFile)>,
    pub compacted: Vec<CompactedInfo>,
    pub chunk_indexes: Vec<ChunkIndexInfo>,
    pub tree_parts: Vec<TreePartInfo>,
    pub tree_roots: Vec<(String, kvik_tree::root::Root)>,
    pub label_parts: Vec<labels::LabelPartData>,
    /// The status file's slot count, read at the first slot file (A.12).
    pub slot_count: Option<Option<u32>>,
}

#[derive(Clone, Debug)]
pub(crate) struct ScannedBatchInfo {
    pub first_sequence: u64,
    pub last_sequence: u64,
    pub entries: Vec<(u64, Entry)>,
    pub fact_series: BTreeMap<u32, SeriesFactStats>,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SeriesFactStats {
    pub count: u64,
    pub min_t: i64,
    pub max_t: i64,
}

#[derive(Clone, Debug)]
pub(crate) struct LogSegmentInfo {
    pub path: String,
    pub generation: u32,
    pub file_id: u64,
    pub sealed: bool,
    pub base_sequence: u64,
    pub first_sequence: Option<u64>,
    pub last_sequence: Option<u64>,
    pub first_commit_time: Option<i64>,
    pub last_commit_time: Option<i64>,
    pub has_entries: bool,
    /// A.8 bit 1 of a sealed segment's index.
    pub index_has_labels: bool,
    pub fact_count: u64,
    /// Its trailer's; `None` when it has no seal that reads.
    pub file_crc32c: Option<u32>,
    pub batch_ends: Vec<(u64, u64)>,
    pub torn_start: Option<u64>,
    pub torn_diagnosis: Option<(&'static str, String)>,
    pub batches: Vec<ScannedBatchInfo>,
    pub recovery_afters: Vec<(u64, u64)>,
    pub loss_faults: Vec<LossFault>,
    pub byte_len: u64,
    pub sha256: Option<[u8; 32]>,
}

/// An invalid region or interior gap of a segment, an error unless a recorded loss covers it (Q-10931; below the mark
/// for an open segment, Q-11533).
#[derive(Clone, Debug)]
pub(crate) struct LossFault {
    /// The positions it stands for in the segment's generation; `None` when the file bounds none.
    pub positions: Option<(u64, u64)>,
    pub clause: &'static str,
    pub detail: String,
    /// Whether the row had no error when it was found, so it is the row's first error if uncovered.
    pub ahead: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct ManifestInfo {
    pub catalogue: Catalogue,
    pub record_blocks: BTreeMap<u64, (u64, u32)>,
    pub byte_len: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct CursorInfo {
    pub path: String,
    pub file: CursorFile,
}

#[derive(Clone, Debug)]
pub(crate) struct RegistryInfo {
    pub path: String,
    pub generation: u32,
    pub file: RegistryFile,
}

#[derive(Clone, Debug)]
pub(crate) struct CompactedInfo {
    pub path: String,
    pub generation: u32,
    pub file_id: u64,
    pub byte_len: u64,
    pub sha256: Option<[u8; 32]>,
    pub layout: kvik_chunk::file::Layout,
    pub trailer: kvik_chunk::file::Trailer,
    pub per_file_error: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct ChunkIndexInfo {
    pub path: String,
    pub generation: u32,
    pub file_id: u64,
    pub compacted_hash: [u8; 32],
    pub compacted_len: u64,
    pub trailer: kvik_chunk::file::Trailer,
    pub layout: kvik_chunk::file::Layout,
}

#[derive(Clone, Debug)]
pub(crate) struct TreePartInfo {
    pub generation: u32,
    pub file_id: u64,
    pub part_ref: kvik_tree::root::PartRef,
}

/// Runs `kvik verify` on `args.store`.
pub(crate) fn run(
    args: &Args,
    quick: bool,
    no_lease: bool,
    env: &Env,
    out: &mut dyn Write,
) -> Result<(), Error> {
    // Q-7725: a verify that cannot run exits 2 through an error row, never 1.
    if let Err(e) = env.fs.read_dir(&args.store) {
        return cannot_run(".", "directory", &e, args, out);
    }

    let lease_guard = if no_lease {
        None
    } else {
        match acquire_lease_if_store_readable(&*env.fs, &args.store, env) {
            Ok(g) => g,
            Err(e) => return cannot_run("leases", "lease", &e, args, out),
        }
    };

    let own_lease_rel = lease_guard.as_ref().map(|g| g.rel_path.clone());
    let mut rows: BTreeMap<String, VerifyRow> = BTreeMap::new();
    let walked = walk_store(&*env.fs, &args.store, own_lease_rel.as_deref(), &mut rows);

    let mut summary = StoreSummary::default();

    // Verify STORE first so expected `store_id` is available for every other file's A.1 header check.
    if walked.iter().any(|(p, _)| p == "STORE") {
        let row = checks::verify_store(&*env.fs, &args.store, &mut summary);
        rows.insert("STORE".to_owned(), row);
    } else {
        let mut r = VerifyRow::ok("STORE", "store");
        r.fail(ResultKind::Error, "A.12", "missing mandatory STORE file");
        rows.insert("STORE".to_owned(), r);
    }

    for (rel, _len) in &walked {
        if rel == "STORE" {
            continue;
        }
        let kind = classify_path(rel);
        let row = match kind {
            FileKind::LabelPart(g, after, through, id) => checks::verify_label_part_file(
                &*env.fs,
                &args.store,
                rel,
                (g, after, through, id),
                &mut summary,
            ),
            other => checks::verify_file(&*env.fs, &args.store, rel, other, quick, &mut summary),
        };
        if row.gone {
            for r in relist::rows_for_gone(&*env.fs, &args.store, row, &walked, quick, &mut summary)
            {
                rows.insert(r.path.clone(), r);
            }
        } else {
            rows.insert(rel.clone(), row);
        }
    }
    relist::forget_gone_temporaries(&*env.fs, &args.store, &mut rows);

    drop_moving_temps(&*env.fs, &args.store, &walked, &mut rows);

    for mandatory in [("MANIFEST", "manifest"), ("log/MARK", "mark")] {
        if !rows.contains_key(mandatory.0) {
            let mut r = VerifyRow::ok(mandatory.0, mandatory.1);
            r.fail(
                ResultKind::Error,
                "A.12",
                format!("missing mandatory {} file", mandatory.0),
            );
            rows.insert(mandatory.0.to_owned(), r);
        }
    }

    checks::resolve_loss_faults(&mut rows, &summary);
    if !quick {
        cross::verify(&mut rows, &summary);
    }
    checks::state_missing_ends(&mut rows, &summary);

    let mut table = Table::new(&["path", "kind", "result", "clause", "detail"]);
    let mut warnings = 0usize;
    let mut errors = 0usize;
    for row in rows.values() {
        match row.result {
            ResultKind::Ok => {}
            ResultKind::Warning => warnings += 1,
            ResultKind::Error => errors += 1,
        }
        table.row(vec![
            Cell::from(row.path.as_str()),
            Cell::from(row.kind.as_str()),
            Cell::from(row.result.as_str()),
            Cell::from(row.clause.as_str()),
            Cell::from(row.detail.as_str()),
        ]);
    }
    table.write(args.format, true, out)?;

    drop(lease_guard);

    if errors > 0 || warnings > 0 {
        return Err(Error::Verify { warnings, errors });
    }
    Ok(())
}

fn cannot_run(
    path: &str,
    kind: &str,
    e: &dyn std::fmt::Display,
    args: &Args,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let mut table = Table::new(&["path", "kind", "result", "clause", "detail"]);
    table.row(vec![
        Cell::from(path),
        Cell::from(kind),
        Cell::from(ResultKind::Error.as_str()),
        Cell::from("A.12"),
        Cell::from(format!("verify cannot run: {e}").as_str()),
    ]);
    table.write(args.format, true, out)?;
    Err(Error::Verify {
        warnings: 0,
        errors: 1,
    })
}

struct LeaseGuard<'a> {
    fs: &'a dyn Fs,
    abs_path: PathBuf,
    rel_path: String,
}

impl Drop for LeaseGuard<'_> {
    fn drop(&mut self) {
        let _ = self.fs.remove_file(&self.abs_path);
    }
}

fn acquire_lease_if_store_readable<'a>(
    fs: &'a dyn Fs,
    store: &Path,
    env: &Env,
) -> Result<Option<LeaseGuard<'a>>, Error> {
    let store_path = store.join("STORE");
    let store_bytes = match read_file(fs, &store_path, MAX_BLOCK_FILE) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::Output(e)),
    };
    let Ok(desc) = StoreDescriptor::decode(&store_bytes) else {
        return Ok(None);
    };

    let leases_dir = store.join("leases");
    fs.create_dir_all(&leases_dir)?;
    for _ in 0..16 {
        let mut reader_id = [0u8; 16];
        env.entropy.fill(&mut reader_id);
        let name = lease_name(&reader_id);
        let rel_path = format!("leases/{name}");
        let abs_path = leases_dir.join(&name);
        match fs.open(&abs_path, OpenMode::CreateNew) {
            Ok(f) => {
                let slot = LeaseSlot {
                    epoch: 0,
                    refresh_counter: 1,
                    boot_id: env.boot.current().unwrap_or([0; 16]),
                    created_at: env.clock.wall().0,
                    highest_read: 0,
                };
                let bytes = slot.encode_file(desc.store_id, 0);
                f.write_at(&bytes, 0)?;
                return Ok(Some(LeaseGuard {
                    fs,
                    abs_path,
                    rel_path,
                }));
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(Error::Output(e)),
        }
    }
    Err(Error::Output(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate a temporary verify lease",
    )))
}

pub(crate) fn sha256(bytes: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().into()
}

pub(crate) fn hex16(b: &[u8; 16]) -> String {
    let mut s = String::with_capacity(32);
    for byte in b {
        use std::fmt::Write as _;
        let _ = write!(s, "{byte:02x}");
    }
    s
}

fn walk_store(
    fs: &dyn Fs,
    root: &Path,
    skip_rel: Option<&str>,
    rows: &mut BTreeMap<String, VerifyRow>,
) -> Vec<(String, u64)> {
    let mut out = Vec::new();
    walk_dir(fs, root, "", 0, skip_rel, &mut out, rows);
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn walk_dir(
    fs: &dyn Fs,
    dir: &Path,
    prefix: &str,
    depth: usize,
    skip_rel: Option<&str>,
    out: &mut Vec<(String, u64)>,
    rows: &mut BTreeMap<String, VerifyRow>,
) {
    let here = if prefix.is_empty() { "." } else { prefix };
    if depth > 16 {
        let mut r = VerifyRow::ok(here, "directory");
        r.fail(
            ResultKind::Warning,
            "A.12",
            "directory nested too deep; its contents were not read",
        );
        rows.insert(here.to_owned(), r);
        return;
    }
    let entries = match fs.read_dir(dir) {
        Ok(e) => e,
        Err(e) => {
            let mut r = VerifyRow::ok(here, "directory");
            r.fail(
                ResultKind::Error,
                "A.12",
                format!("cannot list directory: {e}"),
            );
            rows.insert(here.to_owned(), r);
            return;
        }
    };
    for entry in entries {
        let rel = if prefix.is_empty() {
            entry.name.clone()
        } else {
            format!("{prefix}/{}", entry.name)
        };
        if skip_rel == Some(rel.as_str()) {
            continue;
        }
        if entry.is_dir {
            walk_dir(
                fs,
                &dir.join(&entry.name),
                &rel,
                depth + 1,
                skip_rel,
                out,
                rows,
            );
        } else {
            out.push((rel, entry.len));
        }
    }
}

/// How long a temporary file must stay as it is to be a leftover one.
const TEMP_STAYS: Duration = Duration::from_secs(2);

/// Drops the row of each temporary file that goes, or changes its length, while it is watched: a running writer writes
/// one and renames it.
fn drop_moving_temps(
    fs: &dyn Fs,
    root: &Path,
    walked: &[(String, u64)],
    rows: &mut BTreeMap<String, VerifyRow>,
) {
    let until = Instant::now() + TEMP_STAYS;
    let mut left: Vec<_> = walked
        .iter()
        .filter(|(rel, _)| classify_path(rel) == FileKind::Temp)
        .map(|(rel, _)| (rel, None))
        .collect();
    loop {
        left.retain_mut(|(rel, len)| {
            let now = fs
                .open(&root.join(rel.as_str()), OpenMode::Read)
                .and_then(|f| f.len());
            let stays = match now {
                Ok(n) => *len.get_or_insert(n) == n,
                Err(e) => e.kind() != io::ErrorKind::NotFound,
            };
            if !stays {
                rows.remove(rel.as_str());
            }
            stays
        });
        if left.is_empty() || Instant::now() >= until {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub(crate) fn classify_path(rel: &str) -> FileKind {
    match rel {
        "STORE" => return FileKind::Store,
        "LOCK" => return FileKind::Lock,
        "MANIFEST" => return FileKind::Manifest,
        "log/MARK" => return FileKind::Mark,
        "REBUILD" => return FileKind::RebuildMarker,
        // Q-8820: best-effort and unsynced, so its contents are not judged.
        "derived/disk-samples" => return FileKind::DiskSamples,
        // format.md A.12: local state no reader depends on; a bad one starts a new pass.
        "SCRUB" => return FileKind::ScrubState,
        "BUCKET-CHECK" => return FileKind::BucketCheckState,
        _ => {}
    }

    if let Some((dir, name)) = rel.split_once('/')
        && matches!(dir, "log" | "data")
        && !name.contains('/')
        && kvik_log::fs::is_side_name(name)
    {
        return if name.ends_with(".copy.tmp") {
            FileKind::Copy
        } else if kvik_log::fs::is_aside_name(name) {
            FileKind::Aside
        } else {
            FileKind::Kept
        };
    }
    if rel.ends_with(".tmp") || rel.ends_with(".new") {
        return FileKind::Temp;
    }
    if rel.starts_with("quarantine/") {
        return FileKind::Quarantine;
    }

    if let Some((dir, rest)) = rel.split_once('/') {
        match dir {
            "log" => {
                if rest.contains('/') {
                    return FileKind::BadName {
                        kind: "log-file",
                        clause: "A.12",
                    };
                }
                if let Some(sn) = SegmentName::parse(rest) {
                    if sn.sealed {
                        return FileKind::LogSegment(sn);
                    }
                    return FileKind::LogOpen(sn);
                }
                return FileKind::BadName {
                    kind: "log-file",
                    clause: "A.12",
                };
            }
            "cursors" => {
                if rest.contains('/') {
                    return FileKind::BadName {
                        kind: "cursor",
                        clause: "A.12",
                    };
                }
                if let Some(name) = kvik_log::cursor::parse_name(rest) {
                    return FileKind::Cursor(name.to_owned());
                }
                return FileKind::BadName {
                    kind: "cursor",
                    clause: "A.12",
                };
            }
            "leases" => {
                if rest.contains('/') {
                    return FileKind::BadName {
                        kind: "lease",
                        clause: "A.12",
                    };
                }
                if parse_lease_name(rest).is_some() {
                    return FileKind::Lease;
                }
                if let Some(n) = parse_slot_name(rest) {
                    return FileKind::Slot(n);
                }
                return FileKind::BadName {
                    kind: "lease",
                    clause: "A.12",
                };
            }
            "registry" => {
                if let Some(label_name) = rest.strip_prefix("labels/") {
                    if label_name.contains('/') {
                        return FileKind::BadName {
                            kind: "label-part",
                            clause: "A.19",
                        };
                    }
                    if let Some((g, a, t, id)) = labels::parse_label_name(label_name) {
                        return FileKind::LabelPart(g, a, t, id);
                    }
                    return FileKind::BadName {
                        kind: "label-part",
                        clause: "A.19",
                    };
                }
                if rest.contains('/') {
                    return FileKind::BadName {
                        kind: "registry",
                        clause: "A.12",
                    };
                }
                if let Some((g, id)) = kvik_log::registry::parse_name(rest) {
                    return FileKind::Registry(g, id);
                }
                return FileKind::BadName {
                    kind: "registry",
                    clause: "A.12",
                };
            }
            "derived" => {
                if rest.contains('/') {
                    return FileKind::BadName {
                        kind: "derived",
                        clause: "A.18",
                    };
                }
                if let Some((fam, id)) = Family::parse(rest) {
                    return FileKind::Derived(fam, id);
                }
                return FileKind::BadName {
                    kind: "derived",
                    clause: "A.18",
                };
            }
            "data" => {
                if rest.contains('/') {
                    return FileKind::BadName {
                        kind: "data-file",
                        clause: "A.12",
                    };
                }
                if let Some(stem) = rest.strip_suffix(".kvc")
                    && let Some((g, id)) = parse_gen_id(stem)
                {
                    return FileKind::Compacted(g, id);
                }
                if let Some(stem) = rest.strip_suffix(".kvi")
                    && let Some((g, id)) = parse_gen_id(stem)
                {
                    return FileKind::ChunkIndex(g, id);
                }
                return FileKind::BadName {
                    kind: "data-file",
                    clause: "A.12",
                };
            }
            "tree" => {
                if rest.contains('/') {
                    return FileKind::BadName {
                        kind: "tree-file",
                        clause: "T.11",
                    };
                }
                if let Some(hex) = rest
                    .strip_prefix("root-")
                    .and_then(|s| s.strip_suffix(".kvr"))
                    && let Some(seq) = parse_lower_hex_u64(hex)
                {
                    return FileKind::TreeRoot(seq);
                }
                if let Some(stem) = rest.strip_suffix(".kvt")
                    && let Some((g, id)) = parse_gen_id(stem)
                {
                    return FileKind::TreePart(g, id);
                }
                return FileKind::BadName {
                    kind: "tree-file",
                    clause: "T.11",
                };
            }
            _ => {}
        }
    }

    FileKind::Unknown
}

fn parse_gen_id(stem: &str) -> Option<(u32, u64)> {
    let (g, id) = stem.split_once('-')?;
    Some((parse_lower_hex_u32(g)?, parse_lower_hex_u64(id)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_checks_state_files_are_known_by_name() {
        assert_eq!(classify_path("SCRUB").label(), "scrub-state");
        let bucket = classify_path("BUCKET-CHECK");
        assert_eq!(bucket.label(), "bucket-check-state");
    }

    #[test]
    fn slot_files_under_leases_are_slots_and_misnamed_ones_bad_lease_names() {
        assert!(matches!(
            classify_path("leases/slot-0.slot"),
            FileKind::Slot(0)
        ));
        assert!(matches!(
            classify_path("leases/slot-17.slot"),
            FileKind::Slot(17)
        ));
        assert_eq!(classify_path("leases/slot-17.slot").label(), "slot");
        for bad in [
            "leases/slot-01.slot",
            "leases/slot-.slot",
            "leases/slot-x.slot",
        ] {
            assert!(
                matches!(
                    classify_path(bad),
                    FileKind::BadName {
                        kind: "lease",
                        clause: "A.12"
                    }
                ),
                "{bad}"
            );
        }
        assert!(matches!(
            classify_path(&format!("leases/{}", lease_name(&[0xab; 16]))),
            FileKind::Lease
        ));
    }
}
