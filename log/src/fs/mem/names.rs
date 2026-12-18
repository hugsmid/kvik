//! The names a crash can undo, and the bytes a name holds.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::MemData;
use crate::fs::lock;

#[derive(Debug)]
pub(super) enum NameChange {
    Created(PathBuf),
    Renamed {
        from: PathBuf,
        to: PathBuf,
        /// The file the rename replaced, if `to` existed: an undone rename puts it back.
        replaced: Option<Arc<Mutex<MemData>>>,
    },
    Removed {
        path: PathBuf,
        data: Arc<Mutex<MemData>>,
    },
    Linked(PathBuf),
}

/// A name other than `except` that holds `data`.
fn other_name(
    files: &BTreeMap<PathBuf, Arc<Mutex<MemData>>>,
    data: &Arc<Mutex<MemData>>,
    except: &Path,
) -> Option<PathBuf> {
    files
        .iter()
        .find(|(p, d)| p.as_path() != except && Arc::ptr_eq(d, data))
        .map(|(p, _)| p.clone())
}

/// Takes the name `path` away from `data`: its bytes are freed once no name holds it, and a handle's path follows a
/// remaining name.
pub(super) fn unname(
    files: &BTreeMap<PathBuf, Arc<Mutex<MemData>>>,
    data: &Arc<Mutex<MemData>>,
    path: &Path,
    free: &Mutex<u64>,
) {
    match other_name(files, data, path) {
        Some(p) => {
            let mut d = lock(data);
            if d.path == path {
                d.path = p;
            }
        }
        None => *lock(free) += lock(data).bytes.len() as u64,
    }
}

/// Counts `data`'s bytes again as it gets a name back after a crash, unless another name already holds it.
pub(super) fn count_again(
    files: &BTreeMap<PathBuf, Arc<Mutex<MemData>>>,
    data: &Arc<Mutex<MemData>>,
    free: &Mutex<u64>,
) {
    if files.values().any(|d| Arc::ptr_eq(d, data)) {
        return;
    }
    let len = lock(data).bytes.len() as u64;
    let mut f = lock(free);
    *f = f.saturating_sub(len);
}
