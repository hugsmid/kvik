//! What has a row in place of a derived file gone between the listing and its read (Q-12958, Q-13292), and temporary
//! files gone by the end of the walk (Q-13602).

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use kvik::env::{Fs, OpenMode};
use kvik_log::directory::Family;

use super::{FileKind, ResultKind, StoreSummary, VerifyRow, checks, classify_path};

/// How often `derived/` is listed again for one gone file: a writer replaces a family about once a second at most.
const LISTINGS: usize = 3;

/// The rows in place of `gone`: none for a lease or where the walk still comes to a newer file of the family, else those
/// of the newer files of a new listing, or `gone` as an error where there never was one.
pub(super) fn rows_for_gone(
    fs: &dyn Fs,
    store: &Path,
    mut gone: VerifyRow,
    walked: &[(String, u64)],
    quick: bool,
    summary: &mut StoreSummary,
) -> Vec<VerifyRow> {
    let FileKind::Derived(family, id) = classify_path(&gone.path) else {
        return Vec::new();
    };
    let newer =
        |rel: &str| matches!(classify_path(rel), FileKind::Derived(f, i) if f == family && i > id);
    if walked.iter().any(|(rel, _)| newer(rel)) {
        return Vec::new();
    }
    for listing in 0..LISTINGS {
        let mut found = match derived_files(fs, store) {
            Ok(names) => names,
            Err(e) => {
                let detail = format!("{} is gone and derived/ cannot be listed: {e}", gone.path);
                gone.fail(ResultKind::Error, "A.18", detail);
                return vec![gone];
            }
        };
        found.retain(|rel| newer(rel));
        if found.is_empty() {
            if listing > 0 || removed_with_no_newer(family) {
                return Vec::new();
            }
            let detail = format!("{} is gone and no newer one took its place", gone.path);
            gone.fail(ResultKind::Error, "A.18", detail);
            return vec![gone];
        }
        let rows: Vec<VerifyRow> = found
            .iter()
            .map(|rel| checks::verify_file(fs, store, rel, classify_path(rel), quick, summary))
            .filter(|row| !row.gone)
            .collect();
        if !rows.is_empty() {
            return rows;
        }
    }
    Vec::new()
}

/// Whether a sound writer removes files of `family` that have no newer one (Q-13600): series directories it voids
/// (Q-2870), and group files no root will name again (Q-13148).
fn removed_with_no_newer(family: Family) -> bool {
    matches!(family, Family::Series | Family::Group(_))
}

/// Drops the row of each temporary file that is gone: a running writer was still writing it, so it is no leftover.
pub(super) fn forget_gone_temporaries(
    fs: &dyn Fs,
    store: &Path,
    rows: &mut BTreeMap<String, VerifyRow>,
) {
    let gone = |rel: &str| {
        fs.open(&store.join(rel), OpenMode::Read)
            .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
    };
    rows.retain(|rel, _| classify_path(rel) != FileKind::Temp || !gone(rel));
}

fn derived_files(fs: &dyn Fs, store: &Path) -> io::Result<Vec<String>> {
    let listed = fs.read_dir(&store.join("derived"))?;
    Ok(listed
        .into_iter()
        .filter(|e| !e.is_dir)
        .map(|e| format!("derived/{}", e.name))
        .collect())
}
