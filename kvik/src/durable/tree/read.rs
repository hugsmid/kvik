//! The tree a reader takes with its cut (design 7.1b section 6): the newest root of the cut's generation and reset
//! stamp with K at or below P, the stretch (K, P] of the log, extended as P moves, and the parts a read's span needs,
//! opened by block on first use and kept while a later root lists them; their nodes blocks are read when a key in
//! them is asked for and kept in a [`BlockCache`] (design tree-memory section 7). Any doubt gives no tree, or facts
//! for a part's period, and the read takes facts; so does a stretch of more than [`STRETCH_MAX`] positions or
//! [`SEGMENTS_MAX`] sealed segments.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kvik_log::fs::Fs;
use kvik_log::manifest::LostRange;
use kvik_log::mark::ResetStamp;
use kvik_log::reader::sealed_past;
use kvik_log::writer::Position as LogPos;
use kvik_tree::left_out::LeftOut;
use kvik_tree::part::{DirRecord, Entry, NodesBlock, PartFile};
use kvik_tree::read::{PartError, newest_root_from, open_part, within, without};
use kvik_tree::root::{PartRef, Root};
use kvik_tree::set::{DAY, above_floors, keep};

use super::blocks::BlockCache;
use super::stretch::{Stretch, dirty_from_log};
use crate::durable::lock;
use crate::durable::loss::{Latch, Served};
use crate::durable::read::chunks::Chunks;
use crate::durable::read::cut::Cut;
use crate::durable::read::view::View;
use crate::env::Env;

/// The longest stretch (K, P] a reader folds into its reads, in log positions: past it the reader takes facts
/// (section 6 `tree_stretch_max`, Q-2070: positions stand in for the 64 MiB of log).
pub(crate) const STRETCH_MAX: u64 = 1 << 20;
/// The most sealed segments a stretch may reach into (Q-13735): at a low rate far fewer positions than
/// [`STRETCH_MAX`] fill thousands of small ones, and opening them costs more than the tree saves.
pub(crate) const SEGMENTS_MAX: u64 = 64;

/// How long a reader serves its held root, while it fits the cut, before listing the directory again for a newer one
/// (Q-8790). Listing every part costs most of a window at ten years (`docs/measurements/tree-windows.md`); a held
/// root stays readable far longer, since retired parts outlive it by the writer's `GRACE` (`kvik_tree::write::GRACE`).
#[cfg(not(test))]
const LIST_EVERY: Duration = Duration::from_secs(1);
/// Every call lists, so rigs see a root the moment it is published.
#[cfg(test)]
const LIST_EVERY: Duration = Duration::ZERO;

const _: () = assert!(LIST_EVERY.as_secs() * 60 < kvik_tree::write::GRACE.as_secs());

/// Whether a tree checkpointed at `k` is more than `max` positions behind `at`, so neither read nor kept at a start.
pub(crate) fn past_stretch(at: LogPos, k: LogPos, max: u64) -> bool {
    at.sequence.saturating_sub(k.sequence) > max
}

/// What the reader's tree reads have done.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Counts {
    /// Cuts given a tree.
    pub(crate) served: u64,
    /// Parts that would not open, or whose block would not read or check, whose periods were then read from facts
    /// (`tree_damaged`).
    pub(crate) damaged: u64,
    /// Parts open and held.
    pub(crate) held: usize,
    /// The most weight the block cache has held, and its cap.
    pub(crate) blocks_most: usize,
    pub(crate) blocks_cap: usize,
    /// Roots read and decoded from disk.
    pub(crate) decoded: u64,
    /// The sequence number of the root held.
    pub(crate) root_seq: Option<u64>,
}

/// The parts opened so far, by `file_id`, those that failed, and their blocks read.
#[derive(Debug)]
pub(crate) struct Parts {
    open: BTreeMap<u64, Arc<PartFile>>,
    damaged: BTreeSet<u64>,
    found_damaged: u64,
    blocks: BlockCache,
}

impl Parts {
    /// No part open, and a block cache of `cap`.
    pub(crate) fn new(cap: usize) -> Self {
        Parts {
            open: BTreeMap::new(),
            damaged: BTreeSet::new(),
            found_damaged: 0,
            blocks: BlockCache::new(cap),
        }
    }

    /// Lets go of the parts `root` does not list.
    fn keep_listed(&mut self, root: &Root) {
        let listed: BTreeSet<u64> = root.parts.iter().map(|r| r.file_id).collect();
        self.open.retain(|f, _| listed.contains(f));
        self.damaged.retain(|f| listed.contains(f));
        self.blocks.retain(|f| listed.contains(&f));
    }

    fn damage(&mut self, file_id: u64) {
        self.open.remove(&file_id);
        if self.damaged.insert(file_id) {
            self.found_damaged += 1;
        }
        self.blocks.retain(|f| f != file_id);
    }
}

/// The tree at one cut.
#[derive(Debug)]
pub(crate) struct TreeAt {
    root: Arc<Root>,
    fs: Arc<dyn Fs>,
    dir: PathBuf,
    parts: Arc<Mutex<Parts>>,
    stretch: Arc<Stretch>,
}

/// What the tree says of one span: the root covering only that span, less damaged parts, and the parts it lists
/// there, open.
#[derive(Debug)]
pub(crate) struct Window {
    pub(crate) root: Root,
    /// The first instant of the span's first day.
    pub(crate) from: i64,
    live: Vec<(PartRef, Arc<PartFile>)>,
}

/// Why a lookup in a window gave no answer.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Miss {
    /// A part would not read or check where the lookup needed it; it is now damaged for this reader, so a window taken
    /// again leaves it out.
    Damaged,
    /// Two live parts of one `seq` hold the key (`SetError::SameSeq`), or a planned node is gone: the series takes
    /// facts.
    Unserved,
}

impl TreeAt {
    /// The tree over the UTC days that hold `[from, to)`; from the first instant when `from` is `i64::MIN`.
    pub(crate) fn window(&self, from: i64, to: i64) -> Window {
        // A range end: `i64::MIN` is "from the first instant", and no part starts before the first whole day.
        let from = kvik_tree::floor_or_least(from, DAY);
        let to = to.saturating_add(DAY - 1);
        let to = kvik_tree::floor_or_least(to, DAY);
        let mut p = lock(&self.parts);
        let mut live = Vec::new();
        let mut damaged = Vec::new();
        for r in &self.root.parts {
            let end = r.period_start.saturating_add(r.period_len as i64);
            if end <= from || to <= r.period_start {
                continue;
            }
            if let Some(f) = p.open.get(&r.file_id) {
                live.push((*r, f.clone()));
                continue;
            }
            if !p.damaged.contains(&r.file_id) {
                match open_part(&*self.fs, &self.dir, &self.root, r.file_id) {
                    Ok(f) => {
                        let f = Arc::new(f);
                        p.open.insert(r.file_id, f.clone());
                        live.push((*r, f));
                        continue;
                    }
                    Err(_) => p.damage(r.file_id),
                }
            }
            damaged.push(r.file_id);
        }
        Window {
            root: within(&without(&self.root, &damaged), from, to),
            from,
            live,
        }
    }

    /// The visible entry of `(series, level)` at `start` in `w` (section 3.3), cloned.
    pub(crate) fn entry(
        &self,
        w: &Window,
        series: u32,
        level: u8,
        start: i64,
    ) -> Result<Option<Entry>, Miss> {
        let mut found = None;
        self.each_visible(w, series, level, (start, start.saturating_add(1)), |e| {
            found = Some(e.clone());
            false
        })?;
        Ok(found)
    }

    /// Calls `f` with each visible entry of `(series, level)` in `w` starting in `[from, to)`, ascending, until it
    /// returns `false`: the overlay rule over the window's parts, one block per part held at a time.
    pub(crate) fn each_visible(
        &self,
        w: &Window,
        series: u32,
        level: u8,
        (from, to): (i64, i64),
        mut f: impl FnMut(&Entry) -> bool,
    ) -> Result<(), Miss> {
        let s = u64::from(series);
        let mut inputs = Vec::new();
        for (r, file) in &w.live {
            let holds = r.least_series <= s
                && s <= r.greatest_series
                && r.least_start < to
                && from < r.greatest_end;
            if !holds || !above_floors(&w.root, s, r.seq) {
                continue;
            }
            let records = file
                .blocks(s, level, from, to)
                .map_err(|_| self.damaged(r.file_id))?;
            if !records.is_empty() {
                inputs.push(Input {
                    r: *r,
                    file,
                    records: records.into_iter(),
                    block: None,
                    at: 0,
                });
            }
        }
        loop {
            let mut least: Option<i64> = None;
            for i in &mut inputs {
                if let Some(e) = self.head(i, from, to)? {
                    least = Some(least.map_or(e, |l| l.min(e)));
                }
            }
            let Some(start) = least else {
                return Ok(());
            };
            let mut best: Option<(u64, &Entry)> = None;
            let mut tied = false;
            for i in &inputs {
                let Some(b) = &i.block else { continue };
                let Some(e) = b.entries.get(i.at).filter(|e| e.start == start) else {
                    continue;
                };
                match best {
                    Some((q, _)) if q > i.r.seq => {}
                    Some((q, _)) if q == i.r.seq => tied = true,
                    _ => {
                        tied = false;
                        best = Some((i.r.seq, e));
                    }
                }
            }
            if tied {
                return Err(Miss::Unserved);
            }
            let (_, e) = best.expect("an input holds the least start");
            if keep(&w.root, (s, level, start), e) && !f(e) {
                return Ok(());
            }
            for i in &mut inputs {
                if i.block
                    .as_ref()
                    .and_then(|b| b.entries.get(i.at))
                    .is_some_and(|e| e.start == start)
                {
                    i.at += 1;
                }
            }
        }
    }

    /// The start of an input's next entry in `[from, to)`, reading blocks through the cache as it goes.
    fn head(&self, i: &mut Input<'_>, from: i64, to: i64) -> Result<Option<i64>, Miss> {
        loop {
            if let Some(b) = &i.block {
                match b.entries.get(i.at) {
                    Some(e) if e.start >= to => return Ok(None),
                    Some(e) => return Ok(Some(e.start)),
                    None => i.block = None,
                }
                continue;
            }
            let Some(rec) = i.records.next() else {
                return Ok(None);
            };
            let b = self
                .block(i.r.file_id, i.file, &rec)
                .map_err(|_| self.damaged(i.r.file_id))?;
            i.at = b.entries.partition_point(|e| e.start < from);
            i.block = Some(b);
        }
    }

    /// The nodes block of `rec`, from the cache or read and kept there; no lock is held while it is read.
    fn block(
        &self,
        file_id: u64,
        file: &PartFile,
        rec: &DirRecord,
    ) -> Result<Arc<NodesBlock>, PartError> {
        let key = (file_id, rec.offset);
        if let Some(b) = lock(&self.parts).blocks.get(key) {
            return Ok(b);
        }
        let b = Arc::new(file.read(rec)?);
        let mut p = lock(&self.parts);
        if p.open.contains_key(&file_id) {
            p.blocks.put(key, b.clone());
        }
        Ok(b)
    }

    fn damaged(&self, file_id: u64) -> Miss {
        lock(&self.parts).damage(file_id);
        Miss::Damaged
    }

    /// The tree of `root` in `dir` with an empty stretch, for a caller that knows itself what is dirty above K
    /// (Q-12932); of the `parts` it keeps, those `root` does not list are let go.
    pub(crate) fn of(
        root: Arc<Root>,
        fs: Arc<dyn Fs>,
        dir: &Path,
        parts: Arc<Mutex<Parts>>,
    ) -> Self {
        lock(&parts).keep_listed(&root);
        TreeAt {
            root,
            fs,
            dir: dir.to_path_buf(),
            parts,
            stretch: Arc::default(),
        }
    }

    /// [`TreeAt::of`] with no part open and a block cache of `cap`.
    #[cfg(test)]
    pub(crate) fn of_root(root: Root, fs: Arc<dyn Fs>, dir: &Path, cap: usize) -> Self {
        let parts = Arc::new(Mutex::new(Parts::new(cap)));
        TreeAt::of(Arc::new(root), fs, dir, parts)
    }

    /// Whether a fact in the stretch touches a quarter-hour of `series` in `[from, to)`.
    pub(crate) fn dirty(&self, series: u32, from: i64, to: i64) -> bool {
        from < to
            && self
                .stretch
                .keys
                .range((series, from)..(series, to))
                .next()
                .is_some()
    }

    /// Whether a node-changing entry in the stretch names `series`.
    pub(crate) fn changed(&self, series: u32) -> bool {
        self.stretch.series.contains_key(&series)
    }
}

/// One part's entries of a key range in an overlay: its records left, the block in hand and the next entry in it.
struct Input<'a> {
    r: PartRef,
    file: &'a PartFile,
    records: std::vec::IntoIter<DirRecord>,
    block: Option<Arc<NodesBlock>>,
    at: usize,
}

/// A reader's tree state across cuts, all of it read under the held root's reset stamp.
#[derive(Debug)]
pub(crate) struct Cache {
    /// The last root used, as on disk.
    root: Option<Root>,
    parts: Arc<Mutex<Parts>>,
    /// The stretch `(k, upto]` last read.
    stretch: Option<(LogPos, LogPos, Arc<Stretch>)>,
    /// The K passed over for the segments above it, which only grow in number while the stamp stands.
    refused: Option<LogPos>,
    #[cfg_attr(not(test), allow(dead_code))]
    served: u64,
    #[cfg_attr(not(test), allow(dead_code))]
    decoded: u64,
    hashed: RefCell<Hashed>,
    found: RefCell<Option<Found>>,
    /// When the directory was last listed.
    listed_at: Option<Instant>,
    list_every: Duration,
    /// A root taken in place of the newest on disk: one no decode accepts, such as a tie (T.12).
    #[cfg(test)]
    pub(crate) pinned: Option<Root>,
}

impl Cache {
    /// An empty state whose block cache holds at most `blocks` bytes of weight.
    pub(crate) fn new(blocks: usize) -> Self {
        Cache {
            root: None,
            parts: Arc::new(Mutex::new(Parts::new(blocks))),
            stretch: None,
            refused: None,
            served: 0,
            decoded: 0,
            hashed: RefCell::default(),
            found: RefCell::default(),
            listed_at: None,
            list_every: LIST_EVERY,
            #[cfg(test)]
            pinned: None,
        }
    }

    #[cfg(test)]
    fn pinned(&self) -> Option<Root> {
        self.pinned.clone()
    }

    #[cfg(not(test))]
    fn pinned(&self) -> Option<Root> {
        None
    }

    /// Drops what was read under another reset stamp than `stamp`: a start republishes a root at the same K, and
    /// positions, root numbers and part ids can be given again (Q-13698). A tree handed out keeps its own parts.
    fn keep_under(&mut self, stamp: ResetStamp) {
        if self.root.as_ref().is_some_and(|r| r.reset != stamp) {
            self.root = None;
            self.stretch = None;
            self.refused = None;
            let cap = lock(&self.parts).blocks.cap();
            self.parts = Arc::new(Mutex::new(Parts::new(cap)));
        }
    }

    /// Holds nothing, with the same limits.
    pub(crate) fn clear(&mut self) {
        let cap = lock(&self.parts).blocks.cap();
        *self = Cache {
            list_every: self.list_every,
            ..Cache::new(cap)
        };
    }

    /// Lists the directory at the next cut, whatever the held root.
    pub(crate) fn forget_listing(&mut self) {
        self.listed_at = None;
    }

    /// Serves a held root that fits for `every` before listing again.
    #[cfg(test)]
    pub(crate) fn set_list_every(&mut self, every: Duration) {
        self.list_every = every;
    }

    /// Holds `root` as if just listed.
    #[cfg(test)]
    pub(crate) fn hold(&mut self, root: Root) {
        self.root = Some(root);
        self.listed_at = Some(Instant::now());
    }

    #[cfg(test)]
    pub(crate) fn counts(&self) -> Counts {
        let parts = lock(&self.parts);
        Counts {
            served: self.served,
            damaged: parts.found_damaged,
            held: parts.open.len(),
            blocks_most: parts.blocks.most,
            blocks_cap: parts.blocks.cap(),
            decoded: self.decoded,
            root_seq: self.root.as_ref().map(|r| r.seq),
        }
    }

    /// The weight the block cache holds now.
    #[cfg(test)]
    pub(crate) fn blocks_held(&self) -> usize {
        lock(&self.parts).blocks.held()
    }
}

/// The last [`LeftOut::hash_at`] and what it was of: every window asks it of the held root.
pub(crate) type Hashed = Option<(Arc<LeftOut>, LogPos, u32)>;

pub(crate) fn hash_of(last: &RefCell<Hashed>, lost: &Arc<LeftOut>, k: LogPos) -> u32 {
    let mut last = last.borrow_mut();
    if let Some((of, at, n)) = &*last
        && Arc::ptr_eq(of, lost)
        && *at == k
    {
        return *n;
    }
    let n = lost.hash_at(k);
    *last = Some((lost.clone(), k, n));
    n
}

/// The last [`Latch::unserved_below`] and what it was asked with: a store with damage no start has recorded would
/// otherwise walk its compacted files at every window.
#[derive(Debug)]
struct Found {
    changes: u64,
    recorded: Arc<[LostRange]>,
    chunks: Arc<Chunks>,
    /// The root's K and floor.
    at: (LogPos, u64),
    stands: bool,
}

/// Whether a loss `latch` found stands at or below `k` over nodes of tree floor `floor` for a reader at `v`.
fn found_below(
    last: &RefCell<Option<Found>>,
    latch: &Latch,
    v: &View,
    (k, floor): (LogPos, u64),
) -> bool {
    if !latch.unanswered_below(v.lost_ranges(), k, floor) {
        return false;
    }
    let mut last = last.borrow_mut();
    // Read before the losses: a change between the two is then met at the next call.
    let changes = latch.changes();
    if let Some(f) = &*last
        && f.changes == changes
        && Arc::ptr_eq(&f.recorded, v.lost_ranges())
        && Arc::ptr_eq(&f.chunks, v.chunks())
        && f.at == (k, floor)
    {
        return f.stands;
    }
    let stands = latch.unserved_below(v.lost_ranges(), k, floor, v.chunks());
    *last = Some(Found {
        changes,
        recorded: v.lost_ranges().clone(),
        chunks: v.chunks().clone(),
        at: (k, floor),
        stands,
    });
    stands
}

/// The one rule for every way to a root (spec §5.6): its nodes leave out at or below its K what the process
/// does, `hash` of a K over [`Latch::left_out`] (Q-13286, Q-13773, Q-13776), and the process has found no loss there that
/// stands over them, `found` of a K and a floor (Q-13287).
pub(crate) fn losses_fit(
    r: &Root,
    hash: impl FnOnce(LogPos) -> u32,
    found: impl FnOnce(LogPos, u64) -> bool,
) -> bool {
    r.lost == hash(r.checkpoint) && !found(r.checkpoint, r.floor)
}

/// Whether `r` may serve `cut`: of its store, generation and reset stamp, with K at or below P (T7's precondition), and
/// checked if the log has ever `released` (T.12 Released log).
fn fits(r: &Root, store_id: [u8; 16], cut: &Cut, released: bool) -> bool {
    let p = cut.durable;
    r.header.generation == p.generation
        && r.header.store_id == store_id
        && r.reset == cut.stamp
        && r.checkpoint <= p
        && r.checkpoint.generation == p.generation
        && (r.checked() || !released)
}

/// The tree for the cut of `v`, if one may serve it to a process whose losses `latch` holds.
pub(crate) fn at_cut(
    cache: &Mutex<Cache>,
    dir: &Path,
    env: &Env,
    store_id: [u8; 16],
    v: &View,
    latch: &Latch,
) -> Option<Arc<TreeAt>> {
    let p = v.cut().durable;
    let mut c = lock(cache);
    c.keep_under(v.cut().stamp);
    let root = match c.pinned() {
        Some(r) => r,
        None => {
            let left_out = latch.left_out(v.lost_ranges(), Served::By(v.chunks()));
            let fresh = c.listed_at.is_some_and(|t| t.elapsed() < c.list_every);
            let usable = |r: &Root| {
                fits(r, store_id, v.cut(), v.log_released)
                    && losses_fit(
                        r,
                        |k| hash_of(&c.hashed, &left_out, k),
                        |k, floor| found_below(&c.found, latch, v, (k, floor)),
                    )
            };
            match c.root.as_ref().filter(|r| fresh && usable(r)) {
                Some(r) => r.clone(),
                None => {
                    // A discard says that the nodes of every root before it are wrong, which a hash that has come
                    // back to theirs would not (Q-13776).
                    let newest = Cell::new(None);
                    let undiscarded = |r: &Root| {
                        let floor = newest.get().unwrap_or(r.floor);
                        newest.set(Some(floor));
                        r.floor == floor && usable(r)
                    };
                    let (r, decoded) =
                        newest_root_from(&*env.fs, dir, c.root.as_ref(), undiscarded)?;
                    c.listed_at = Some(Instant::now());
                    c.decoded += u64::from(decoded);
                    r
                }
            }
        }
    };
    if past_stretch(p, root.checkpoint, STRETCH_MAX) {
        return None;
    }
    if c.root.as_ref().is_none_or(|r| r.seq != root.seq) {
        lock(&c.parts).keep_listed(&root);
        c.root = Some(root.clone());
    }
    let k = root.checkpoint;
    if c.refused == Some(k) {
        return None;
    }
    let held = matches!(&c.stretch, Some((ck, upto, _)) if *ck == k && *upto == p);
    if !held && sealed_past(&*env.fs, dir, &store_id, k, SEGMENTS_MAX) {
        c.refused = Some(k);
        c.stretch = None;
        return None;
    }
    let stretch = match c.stretch.take() {
        Some((ck, upto, s)) if ck == k && upto == p => s,
        Some((ck, upto, s)) if ck == k && upto < p => {
            let more = dirty_from_log(dir, env, upto, p).ok()?;
            let mut s = Arc::unwrap_or_clone(s);
            for (key, at) in more.keys {
                let e = s.keys.entry(key).or_default();
                *e = (*e).max(at);
            }
            s.series.extend(more.series);
            Arc::new(s)
        }
        _ => Arc::new(dirty_from_log(dir, env, k, p).ok()?),
    };
    c.stretch = Some((k, p, stretch.clone()));
    c.served += 1;
    Some(Arc::new(TreeAt {
        root: Arc::new(root),
        fs: env.fs.clone(),
        dir: dir.to_path_buf(),
        parts: c.parts.clone(),
        stretch,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lost(sequence: u64) -> LostRange {
        LostRange {
            identity: (2, sequence),
            first: (2, sequence),
            last: (2, sequence + 9),
            file_id: 1,
            offset: 0,
            length: 1,
            cause: kvik_log::manifest::LossCause::Corruption,
            boot_id: [0; 16],
            id_floor: 0,
            time_before: None,
            time_after: None,
            extends: false,
            stamp: None,
            positions: None,
        }
    }

    fn out(lost: &[LostRange]) -> LeftOut {
        LeftOut::new(lost, [], &Default::default())
    }

    fn root(checkpoint: LogPos, reset: ResetStamp) -> Root {
        Root {
            header: kvik_log::header::FileHeader::new(kvik_tree::root::KIND, 2, 3, 0, [7; 16]),
            seq: 3,
            checkpoint,
            lost: 0,
            reset,
            next_file_id: 9,
            floor: 0,
            levels: kvik_tree::LEVELS.to_vec(),
            parts: Vec::new(),
            covered: Vec::new(),
            floors: Vec::new(),
            retired: Vec::new(),
        }
    }

    #[test]
    fn a_refused_checkpoint_is_asked_about_again_only_under_another_reset_stamp() {
        let k = LogPos {
            generation: 2,
            sequence: 100,
        };
        let stamp = |nonce| ResetStamp { sequence: 5, nonce };
        let mut c = Cache::new(1);
        c.hold(root(k, stamp(9)));
        c.refused = Some(k);
        c.keep_under(stamp(9));
        assert_eq!(c.refused, Some(k));
        c.keep_under(stamp(10));
        assert_eq!(c.refused, None);
    }

    #[test]
    fn a_root_fits_a_cut_only_with_its_store_generation_and_stamp_k_at_or_below_p_and_what_it_leaves_out()
     {
        let fits = |r: &Root, id, cut: &Cut, lost: &[LostRange]| {
            super::fits(r, id, cut, false)
                && super::losses_fit(r, |k| out(lost).hash_at(k), |_, _| false)
        };
        let at = |generation, sequence| LogPos {
            generation,
            sequence,
        };
        let stamp = ResetStamp {
            sequence: 5,
            nonce: 9,
        };
        let cut = Cut {
            id: 1,
            epoch: 1,
            durable: at(2, 100),
            stamp,
        };
        let fit = root(at(2, 100), stamp);
        assert!(fits(&fit, [7; 16], &cut, &[]));
        assert!(!fits(&fit, [8; 16], &cut, &[]), "another store");
        type Alter = fn(&mut Root);
        let unfit: [(&str, Alter); 5] = [
            ("another generation", |r| r.header.generation = 3),
            ("another stamp", |r| r.reset.nonce = 10),
            ("K past P", |r| r.checkpoint.sequence = 101),
            ("K of an earlier generation", |r| {
                r.checkpoint = LogPos {
                    generation: 1,
                    sequence: 50,
                }
            }),
            ("K of a later generation", |r| {
                r.checkpoint = LogPos {
                    generation: 3,
                    sequence: 1,
                }
            }),
        ];
        for (why, alter) in unfit {
            let mut r = fit.clone();
            alter(&mut r);
            assert!(!fits(&r, [7; 16], &cut, &[]), "{why}");
        }
        let mut without = fit.clone();
        without.lost = out(&[lost(50)]).hash_at(at(2, 100));
        assert!(!fits(&fit, [7; 16], &cut, &[lost(100)]), "a loss it holds");
        assert!(fits(&fit, [7; 16], &cut, &[lost(101)]), "a loss above K");
        assert!(fits(&without, [7; 16], &cut, &[lost(50)]));
        assert!(
            !fits(&without, [7; 16], &cut, &[lost(50), lost(100)]),
            "one loss of two"
        );
        assert!(!fits(&without, [7; 16], &cut, &[]), "a loss not recorded");
        assert!(
            !fits(&without, [7; 16], &cut, &[lost(60)]),
            "one for another"
        );
    }

    #[test]
    fn the_kept_hash_of_what_is_left_out_is_taken_again_for_another_set_or_another_k() {
        let last = RefCell::default();
        let k = |sequence| LogPos {
            generation: 2,
            sequence,
        };
        let one = Arc::new(out(&[lost(50)]));
        let two = Arc::new(out(&[lost(50), lost(100)]));
        for (of, at) in [
            (&one, 100),
            (&two, 100),
            (&two, 100),
            (&two, 99),
            (&two, 49),
            (&one, 49),
            (&one, 50),
        ] {
            assert_eq!(hash_of(&last, of, k(at)), of.hash_at(k(at)), "at {at}");
        }
        assert_ne!(one.hash_at(k(100)), two.hash_at(k(100)));
    }
}
