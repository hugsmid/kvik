//! What a start does with the names a rebuild left.

use std::path::Path;

use kvik_files::catalogue::Catalogue;
use kvik_files::corruption::Corruption;
use kvik_files::desc::FileRef;
use kvik_log::fs::Fs;

use super::super::swap_file;
use super::NO_EPOCH;
use crate::durable::side_names::kept;

/// The start's rule for the names a rebuild left in `log/` (Q-10939, Q-13066, Q-13067), given `N`'s entry in `c`.
pub(crate) fn settle_kept(
    fs: &dyn Fs,
    c: &Catalogue,
    n: &Path,
    (f, epoch): (FileRef, u64),
) -> std::io::Result<()> {
    let link = kept(n, epoch);
    let dir = n.parent().unwrap_or(Path::new(""));
    if c.findings()
        .any(|x| x == Corruption::File { file: f, epoch })
    {
        return Ok(());
    }
    let Some(e) = c.file(f) else {
        return Ok(());
    };
    let is_described = || -> std::io::Result<bool> {
        Ok(swap_file::read_back(fs, n, e.description.hash)?.matched)
    };
    let gone = !e.is_live() || c.released().contains_key(&f);
    if gone || is_described()? || kvik_log::fs::same_file(fs, n, &link)? {
        // The link of a segment listed with an invalid batch, renamed but not yet recorded, is another file: it stays,
        // as the rebuild resumes by it.
        fs.remove_file(&link)?;
    } else if epoch == NO_EPOCH {
        fs.rename(&link, n)?;
    } else {
        return Ok(());
    }
    fs.sync_dir(dir)
}
