//! The decoded nodes blocks a reader keeps (design tree-memory section 4 `BlockCache`): least recently used by
//! weight, never above its share of `ReaderConfig.memory` (the reader bound of design tree-memory section 5, Q-2440).

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use kvik_tree::part::NodesBlock;

/// `(file_id, offset)` of a nodes block.
pub(crate) type BlockKey = (u64, u64);

/// See the module documentation.
#[derive(Debug)]
pub(crate) struct BlockCache {
    cap: usize,
    held: usize,
    tick: u64,
    blocks: HashMap<BlockKey, (Arc<NodesBlock>, u64)>,
    order: BTreeMap<u64, BlockKey>,
    #[cfg(test)]
    pub(crate) most: usize,
}

impl BlockCache {
    /// An empty cache holding at most `cap` bytes of weight.
    pub(crate) fn new(cap: usize) -> Self {
        BlockCache {
            cap,
            held: 0,
            tick: 0,
            blocks: HashMap::new(),
            order: BTreeMap::new(),
            #[cfg(test)]
            most: 0,
        }
    }

    /// Its cap.
    #[cfg(test)]
    pub(crate) fn cap(&self) -> usize {
        self.cap
    }

    /// The weight it holds.
    #[cfg(test)]
    pub(crate) fn held(&self) -> usize {
        self.held
    }

    /// The block at `key`, now the most recently used.
    pub(crate) fn get(&mut self, key: BlockKey) -> Option<Arc<NodesBlock>> {
        self.tick += 1;
        let (b, t) = self.blocks.get_mut(&key)?;
        self.order.remove(t);
        *t = self.tick;
        self.order.insert(self.tick, key);
        Some(b.clone())
    }

    /// Keeps `block` at `key`, dropping the least recently used until it fits; a block heavier than the cap is not
    /// kept.
    pub(crate) fn put(&mut self, key: BlockKey, block: Arc<NodesBlock>) {
        let w = block.weight();
        if w > self.cap || self.blocks.contains_key(&key) {
            return;
        }
        while self.held + w > self.cap {
            let Some((_, old)) = self.order.pop_first() else {
                break;
            };
            if let Some((b, _)) = self.blocks.remove(&old) {
                self.held -= b.weight();
            }
        }
        self.tick += 1;
        self.held += w;
        self.blocks.insert(key, (block, self.tick));
        self.order.insert(self.tick, key);
        #[cfg(test)]
        {
            self.most = self.most.max(self.held);
        }
    }

    /// Drops the blocks of parts `keep` refuses.
    pub(crate) fn retain(&mut self, keep: impl Fn(u64) -> bool) {
        let gone: Vec<BlockKey> = self
            .blocks
            .keys()
            .filter(|(f, _)| !keep(*f))
            .copied()
            .collect();
        for k in gone {
            if let Some((b, t)) = self.blocks.remove(&k) {
                self.held -= b.weight();
                self.order.remove(&t);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use kvik_tree::part::{DirRecord, NodesBlock};

    use super::*;

    fn block(len: u32) -> Arc<NodesBlock> {
        Arc::new(NodesBlock {
            record: DirRecord {
                series: 1,
                level: 2,
                entries: 0,
                first_start: 0,
                last_end: 1,
                offset: 64,
                len,
            },
            entries: Vec::new(),
        })
    }

    #[test]
    fn the_least_recently_used_block_goes_first_and_the_weight_never_passes_the_cap() {
        let mut c = BlockCache::new(300);
        c.put((1, 0), block(50));
        c.put((1, 8), block(50));
        c.put((2, 0), block(50));
        assert!(c.get((1, 0)).is_some());
        c.put((3, 0), block(50));
        assert_eq!(c.held(), 300);
        assert!(c.get((1, 8)).is_none(), "least recently used");
        assert!(c.get((1, 0)).is_some() && c.get((2, 0)).is_some() && c.get((3, 0)).is_some());
        c.put((4, 0), block(100));
        assert_eq!(c.held(), 300);
        assert!(c.get((1, 0)).is_none() && c.get((2, 0)).is_none());
        assert!(c.get((3, 0)).is_some() && c.get((4, 0)).is_some());
        assert_eq!(c.most, 300);
    }

    #[test]
    fn a_block_heavier_than_the_cap_is_used_but_not_kept_and_evicts_nothing() {
        let mut c = BlockCache::new(300);
        c.put((1, 0), block(100));
        c.put((2, 0), block(151));
        assert!(c.get((2, 0)).is_none());
        assert!(c.get((1, 0)).is_some());
        assert_eq!(c.held(), 200);
    }

    #[test]
    fn retaining_listed_parts_drops_the_others_blocks_and_their_weight() {
        let mut c = BlockCache::new(1_000);
        c.put((1, 0), block(50));
        c.put((2, 0), block(50));
        c.put((2, 8), block(50));
        c.retain(|f| f == 1);
        assert_eq!(c.held(), 100);
        assert!(c.get((1, 0)).is_some() && c.get((2, 0)).is_none());
        c.put((3, 0), block(400));
        assert_eq!(c.held(), 900);
    }
}
