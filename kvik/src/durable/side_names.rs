//! The names a repair from a copy puts beside a file `N` (restore-83 A.4): `N.copy.tmp` while a copy is written and
//! `N.damaged-<e>`, the damaged bytes kept as evidence of finding `e`. Shared by every repair that swaps a file under
//! its name (Q-10919).

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use kvik_files::catalogue::Catalogue;
use kvik_files::corruption::Corruption;
use kvik_files::desc::FileRef;
use kvik_log::fs::Fs;
use kvik_log::store::LOG_DIR;

use super::compact::run::DATA_DIR;

/// What follows `N` in the name of a copy being written.
pub(crate) const COPY_TMP: &str = ".copy.tmp";
const KEPT: &str = ".damaged-";

/// `N.copy.tmp` for the file at `path`.
pub(crate) fn copy_tmp(path: &Path) -> PathBuf {
    beside(path, COPY_TMP)
}

/// `N.damaged-<epoch>` for the file at `path`.
pub(crate) fn kept(path: &Path, epoch: u64) -> PathBuf {
    beside(path, &format!("{KEPT}{epoch}"))
}

fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// The file name `N` and epoch a kept name gives, if `name` is one.
pub(crate) fn parse_kept(name: &str) -> Option<(&str, u64)> {
    let (n, e) = name.rsplit_once(KEPT)?;
    if n.is_empty() || e.is_empty() || !e.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((n, e.parse().ok()?))
}

/// Removes every `*.copy.tmp` under `log/` and `data/` and syncs each directory it removed from (I-9, Q-10861);
/// the count removed.
pub(crate) fn remove_copies(fs: &dyn Fs, dir: &Path) -> io::Result<usize> {
    let mut removed = 0;
    for sub in [LOG_DIR, DATA_DIR] {
        let d = dir.join(sub);
        let entries = match fs.read_dir(&d) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        let mut here = 0;
        for e in entries.iter().filter(|e| !e.is_dir) {
            if e.name.strip_suffix(COPY_TMP).is_some_and(|n| !n.is_empty()) {
                fs.remove_file(&d.join(&e.name))?;
                here += 1;
            }
        }
        if here > 0 {
            fs.sync_dir(&d)?;
        }
        removed += here;
    }
    Ok(removed)
}

/// Removes each kept name in directory `d` that `may_go` allows, given its `N` and epoch, and syncs `d` if any
/// went (I-9, Q-11301); the count removed and whether a kept name is left.
pub(crate) fn remove_kept(
    fs: &dyn Fs,
    d: &Path,
    may_go: impl Fn(&str, u64) -> bool,
) -> io::Result<(usize, bool)> {
    let entries = match fs.read_dir(d) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((0, false)),
        Err(e) => return Err(e),
    };
    let mut removed = 0;
    let mut left = false;
    for e in entries.iter().filter(|e| !e.is_dir) {
        let Some((n, epoch)) = parse_kept(&e.name) else {
            continue;
        };
        if may_go(n, epoch) {
            fs.remove_file(&d.join(&e.name))?;
            removed += 1;
        } else {
            left = true;
        }
    }
    if removed > 0 {
        fs.sync_dir(d)?;
    }
    Ok((removed, left))
}

/// Whether the kept file of finding `e` of `file` may go: a synced record names the finding seen and the grace hour
/// since the start has passed (corruption-ack section 6 (a) and (c); no cut names a kept file, so no lease applies).
pub(crate) fn kept_may_go(c: &Catalogue, file: FileRef, epoch: u64, since_start: Duration) -> bool {
    since_start >= super::compact::job::GRACE
        && c.seen().contains(&Corruption::File { file, epoch })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn side_names_sit_beside_the_file_and_parse_back() {
        let n = Path::new("data/00000001-0000000000000002.kvc");
        assert_eq!(
            copy_tmp(n),
            Path::new("data/00000001-0000000000000002.kvc.copy.tmp")
        );
        let k = kept(n, 17);
        assert_eq!(
            k,
            Path::new("data/00000001-0000000000000002.kvc.damaged-17")
        );
        let name = k.file_name().unwrap().to_str().unwrap();
        assert_eq!(
            parse_kept(name),
            Some(("00000001-0000000000000002.kvc", 17))
        );
        assert!(kvik_log::fs::is_side_name(name));
        for bad in ["x.damaged-", ".damaged-3", "x.damaged-3a", "x.kvc"] {
            assert_eq!(parse_kept(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_start_removes_left_copies_in_both_directories_and_nothing_else() {
        let fs = kvik_log::fs::MemFs::new();
        let dir = Path::new("store");
        let keep = [
            dir.join(DATA_DIR).join("a.kvc"),
            dir.join(DATA_DIR).join("a.kvc.damaged-4"),
            dir.join(LOG_DIR).join("seg.copy"),
        ];
        let gone = [
            dir.join(DATA_DIR).join("a.kvc.copy.tmp"),
            dir.join(LOG_DIR).join("seg.copy.tmp"),
        ];
        for p in keep.iter().chain(&gone) {
            fs.create_dir_all(p.parent().unwrap()).unwrap();
            let f = fs.open(p, kvik_log::fs::OpenMode::CreateNew).unwrap();
            f.write_at(b"x", 0).unwrap();
            f.sync_all().unwrap();
        }
        fs.sync_dir(&dir.join(DATA_DIR)).unwrap();
        fs.sync_dir(&dir.join(LOG_DIR)).unwrap();
        assert_eq!(remove_copies(&fs, dir).unwrap(), 2);
        fs.power_loss();
        for p in &keep {
            assert!(fs.read(p).is_some(), "{p:?}");
        }
        for p in &gone {
            assert!(fs.read(p).is_none(), "{p:?}");
        }
        assert_eq!(remove_copies(&fs, Path::new("none")).unwrap(), 0);
    }
}
