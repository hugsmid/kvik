//! The live compacted files of a view, in `file_id` order; a copy shares all it does not change.

use std::iter::Map;
use std::ops::Bound;
use std::sync::Arc;

use super::LiveFile;
use crate::durable::read::pmap::{PMap, Range};

/// See the module documentation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct LiveFiles(PMap<u64, Arc<LiveFile>>);

type Entry<'a> = (&'a u64, &'a Arc<LiveFile>);

/// The files of a [`LiveFiles`], in order.
pub(crate) type Iter<'a> =
    Map<Range<'a, u64, Arc<LiveFile>>, fn(Entry<'a>) -> <&'a LiveFiles as IntoIterator>::Item>;

impl LiveFiles {
    /// `files`, which are in `file_id` order with none twice.
    pub(super) fn from_sorted(files: Vec<LiveFile>) -> Self {
        let files = files.into_iter().map(|f| (f.file_id, Arc::new(f)));
        LiveFiles(PMap::from_sorted(files))
    }

    pub(super) fn insert(&mut self, f: LiveFile) {
        self.0.insert(f.file_id, Arc::new(f));
    }

    pub(super) fn remove(&mut self, file_id: u64) {
        self.0.remove(&file_id);
    }

    pub(crate) fn iter(&self) -> Iter<'_> {
        self.0
            .range(Bound::Unbounded, Bound::Unbounded)
            .map(|(_, f)| f)
    }

    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn to_vec(&self) -> Vec<LiveFile> {
        self.iter().cloned().collect()
    }
}

impl<'a> IntoIterator for &'a LiveFiles {
    type Item = &'a LiveFile;
    type IntoIter = Iter<'a>;

    fn into_iter(self) -> Iter<'a> {
        self.iter()
    }
}

#[cfg(test)]
impl FromIterator<LiveFile> for LiveFiles {
    fn from_iter<T: IntoIterator<Item = LiveFile>>(files: T) -> Self {
        let mut out = LiveFiles::default();
        files.into_iter().for_each(|f| out.insert(f));
        out
    }
}

#[cfg(test)]
impl std::ops::Index<usize> for LiveFiles {
    type Output = LiveFile;

    fn index(&self, i: usize) -> &LiveFile {
        self.iter().nth(i).expect("a file at the index")
    }
}
