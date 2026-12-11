//! The plan step's file preparation while the upper levels are on.

use kvik_files::catalogue::Catalogue;
use kvik_log::fs::OpenMode;

use super::super::final_path;
use super::super::merge_plan::{Live, publish_times_needed};
use super::Compactor;

impl Compactor {
    /// Fills the sizes of sparse files and the publish times of top files that late data needs.
    pub(super) fn upper_files(&self, catalogue: &Catalogue, files: &mut [Live]) {
        use kvik_chunk::file::Level;
        let at = if publish_times_needed(files) {
            self.written_at()
        } else {
            Default::default()
        };
        for f in files.iter_mut() {
            let d = &f.description;
            if f.level == Level::Sparse {
                f.bytes = self
                    .fs
                    .open(
                        &final_path(&self.dir, d.generation, d.file_id),
                        OpenMode::Read,
                    )
                    .and_then(|h| h.len())
                    .unwrap_or(u64::MAX);
            }
            if f.level >= Level::Day {
                let epoch = catalogue.file(d.file_ref()).and_then(|e| e.published);
                f.published = epoch.and_then(|e| at.get(&e).copied()).unwrap_or(0);
            }
        }
    }
}
