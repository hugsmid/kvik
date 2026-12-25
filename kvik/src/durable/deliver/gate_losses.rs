//! What a start's recorded losses are to delivery: reset points (`spec.md` §4 Resync), and the count a gate checkpoint
//! holds of those its state leaves out (`format.md` A.15; Q-13653).

use std::collections::HashSet;
use std::path::Path;

use kvik_log::manifest::LostRange;
use kvik_log::writer::Position as LogPos;

use super::{Deliverer, before, next};
use crate::durable::loss::Served;
use crate::durable::read::chunks::Chunks;
use crate::durable::saved::describes;
use crate::env::Env;

/// The first and last position of each distinct recorded loss, in order, less those live compacted files serve: their
/// facts are not lost, and a start records a released prefix so (Q-10445, Q-13655). Fixed for the life of the process:
/// its gates have judged the facts of a loss recorded later, so the next start must find another count (Q-13658).
#[derive(Debug, Default)]
pub(super) struct GateLosses(Box<[(LogPos, LogPos)]>);

fn bounds(l: &LostRange) -> (LogPos, LogPos) {
    let pos = |(generation, sequence)| LogPos {
        generation,
        sequence,
    };
    (pos(l.first), pos(l.last))
}

impl GateLosses {
    /// `unserved`: the first position of a range that no live compacted file serves.
    fn new(lost: &[LostRange], unserved: impl Fn(LogPos, LogPos) -> Option<LogPos>) -> Self {
        let distinct: HashSet<&LostRange> = lost.iter().collect();
        let mut at: Vec<_> = distinct
            .into_iter()
            .map(bounds)
            .filter_map(|(first, last)| Some((unserved(first, last)?, last)))
            .collect();
        at.sort_unstable();
        GateLosses(at.into())
    }

    fn below(&self, k: LogPos) -> &[(LogPos, LogPos)] {
        &self.0[..self.0.partition_point(|(first, _)| *first <= k)]
    }

    /// The losses that begin at or below `k`, records counted as a tree root counts them
    /// (`kvik_tree::root::lost_at`).
    pub(super) fn at(&self, k: LogPos) -> u32 {
        u32::try_from(self.below(k).len()).unwrap_or(u32::MAX)
    }

    /// The position before the first of the losses that begin at or below `k` and end below `behind`; a catch-up from
    /// `behind` meets the others (Q-13654).
    pub(super) fn forget_above(&self, k: LogPos, behind: LogPos) -> Option<LogPos> {
        self.below(k)
            .iter()
            .find(|(_, last)| *last < behind)
            .map(|(first, _)| before(*first))
    }
}

impl Deliverer {
    /// Takes the manifest's lost ranges at a start. One no recovery entry describes is a reset point: `forget_above`
    /// the position before it, id its last position.
    pub(super) fn take_losses(&mut self, lost: &[LostRange], dir: &Path, env: &Env) {
        let chunks = (!lost.is_empty())
            .then(|| Chunks::try_read(&*env.fs, dir, &self.store_id, u64::MAX).ok())
            .flatten();
        let served = chunks
            .as_ref()
            .map(|c| Served::new(c, &|f| self.latch.serves(f)));
        self.gate_losses = GateLosses::new(lost, |first, last| match &served {
            Some(s) => s.first_unserved(first, last),
            None => Some(first),
        });
        for l in lost {
            let (first, last) = bounds(l);
            let described = self
                .resets
                .get(&next(last))
                .is_some_and(|after| describes(next(last), *after, l));
            if !described {
                let fa = before(first);
                let e = self.resets.entry(last).or_insert(fa);
                *e = (*e).min(fa);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use kvik_log::fs::{DirEntry, Fs, FsFile, OpenMode, Space};
    use kvik_log::manifest::LossCause;
    use kvik_log::store::MANIFEST;

    use super::*;
    use crate::durable::tests::block_on;
    use crate::env::ManualClock;
    use crate::time::Timestamp;
    use crate::{Store, StoreConfig};

    fn p(generation: u32, sequence: u64) -> LogPos {
        LogPos {
            generation,
            sequence,
        }
    }

    fn lost(first: (u32, u64), last: (u32, u64), offset: u64) -> LostRange {
        LostRange {
            identity: first,
            first,
            last,
            file_id: 1,
            offset,
            length: 8,
            cause: LossCause::Corruption,
            boot_id: [0; 16],
            id_floor: 0,
            time_before: None,
            time_after: None,
            extends: false,
            stamp: None,
            positions: None,
        }
    }

    fn records() -> Vec<LostRange> {
        vec![
            lost((1, 3), (1, 4), 0),
            lost((0, 9), (0, 9), 0),
            lost((0, 5), (0, 7), 0),
            lost((0, 5), (0, 7), 0),
            lost((0, 5), (0, 5), 64),
        ]
    }

    #[test]
    fn the_count_at_a_position_is_the_one_a_tree_root_holds() {
        let all = records();
        let g = GateLosses::new(&all, |first, _| Some(first));
        for k in (0..2).flat_map(|g| (0..12).map(move |s| p(g, s))) {
            let tree = LogPos {
                generation: k.generation,
                sequence: k.sequence,
            };
            assert_eq!(g.at(k), kvik_tree::root::lost_at(&all, tree), "{k:?}");
        }
        let edges = [p(0, 4), p(0, 5), p(0, 8), p(0, 9), p(1, 2), p(1, 3)];
        assert_eq!(edges.map(|k| g.at(k)), [0, 2, 2, 3, 3, 4]);
    }

    #[test]
    fn a_loss_counts_from_its_first_position_no_live_compacted_file_serves() {
        let all = [lost((0, 1), (0, 4), 0), lost((0, 5), (0, 9), 64)];
        let served_to_6 = |first: LogPos, last| Some(first.max(p(0, 7))).filter(|f| *f <= last);
        let g = GateLosses::new(&all, served_to_6);
        assert_eq!([6, 7, 20].map(|k| g.at(p(0, k))), [0, 1, 1]);
        assert_eq!(g.forget_above(p(0, 20), p(0, 20)), Some(p(0, 6)));
    }

    #[test]
    fn forget_above_is_before_the_first_loss_the_catch_up_does_not_meet() {
        let all = [
            lost((0, 5), (0, 8), 0),
            lost((0, 6), (0, 6), 64),
            lost((0, 9), (0, 9), 0),
        ];
        let g = GateLosses::new(&all, |first, _| Some(first));
        let k = p(0, 7);
        let at = |k, behind| g.forget_above(k, p(0, behind));
        assert_eq!(at(k, 9), Some(p(0, 4)));
        assert_eq!(at(k, 8), Some(p(0, 5)));
        assert_eq!(at(k, 6), None);
        assert_eq!(at(p(0, 4), 20), None);
        assert_eq!(GateLosses::default().forget_above(k, p(0, 20)), None);
    }
    /// Fails every call, noting the files opened.
    #[derive(Debug, Default)]
    struct Unreadable(Mutex<Vec<PathBuf>>);

    fn refused<T>() -> io::Result<T> {
        Err(io::Error::other("unreadable"))
    }

    impl Fs for Unreadable {
        fn open(&self, path: &Path, _: OpenMode) -> io::Result<Box<dyn FsFile>> {
            self.0.lock().unwrap().push(path.into());
            refused()
        }
        fn create_dir_all(&self, _: &Path) -> io::Result<()> {
            refused()
        }
        fn read_dir(&self, _: &Path) -> io::Result<Vec<DirEntry>> {
            refused()
        }
        fn rename(&self, _: &Path, _: &Path) -> io::Result<()> {
            refused()
        }
        fn remove_file(&self, _: &Path) -> io::Result<()> {
            refused()
        }
        fn sync_dir(&self, _: &Path) -> io::Result<()> {
            refused()
        }
        fn space(&self, _: &Path) -> io::Result<Space> {
            refused()
        }
    }

    /// The losses taken over a file system that cannot be read, and the files opened for them.
    fn taken(lost: &[LostRange]) -> (Deliverer, Vec<PathBuf>) {
        let mut env = Env::test(ManualClock::new(Timestamp(0)));
        let dir = Path::new("losses");
        let config = StoreConfig::new(dir, "Etc/UTC").create_if_missing(true);
        let s = block_on(Store::open(config.env(env.clone()))).unwrap();
        block_on(s.shutdown()).unwrap();
        let latch = Arc::default();
        let mut d = Deliverer::new(dir, &env, [1; 16], 16, 4, usize::MAX, latch, None).unwrap();
        let fs = Arc::new(Unreadable::default());
        env.fs = fs.clone();
        d.take_losses(lost, dir, &env);
        let opened = std::mem::take(&mut *fs.0.lock().unwrap());
        (d, opened)
    }

    #[test]
    fn a_start_with_no_recorded_loss_does_not_read_the_catalogue_again() {
        assert_eq!(taken(&[]).1, [] as [PathBuf; 0]);
        assert_eq!(taken(&records()).1, [Path::new("losses").join(MANIFEST)]);
    }

    #[test]
    fn a_loss_counts_where_the_catalogue_cannot_be_read() {
        let (d, _) = taken(&[lost((0, 5), (0, 7), 0)]);
        assert_eq!([4, 5].map(|k| d.gate_losses.at(p(0, k))), [0, 1]);
        assert_eq!(d.gate_losses.forget_above(p(0, 9), p(0, 9)), Some(p(0, 4)));
    }
}
