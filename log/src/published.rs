//! The highest manifest epoch the writer of this process has synced (Q-4511): a reader sharing that writer
//! reads the manifest when this is above the epoch it holds, and no file for it otherwise.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// A cloneable handle on the announced epoch; every clone sees every announce.
#[derive(Clone, Debug, Default)]
pub struct Published(Arc<AtomicU64>);

impl Published {
    /// A handle with nothing announced (epoch 0).
    pub fn new() -> Self {
        Self::default()
    }

    /// The highest epoch announced.
    pub fn epoch(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }

    /// Announces `epoch` after its record's sync returned; a lower one than already announced changes nothing.
    pub fn announce(&self, epoch: u64) {
        self.0.fetch_max(epoch, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::Published;

    #[test]
    fn an_announce_never_lowers_the_epoch_and_every_clone_sees_it() {
        let p = Published::new();
        let q = p.clone();
        assert_eq!(p.epoch(), 0);
        p.announce(5);
        q.announce(3);
        assert_eq!((p.epoch(), q.epoch()), (5, 5));
        q.announce(7);
        assert_eq!(p.epoch(), 7);
    }
}
