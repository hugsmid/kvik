//! The maintenance thread's task as the open builds it: the chunk job, the examination of damage, the check.

use std::path::Path;
use std::sync::{Arc, Mutex};

use kvik_log::writer::share::{ShareConfig, Task};
use kvik_log::writer::{Fault, Watch};

use super::super::compact::job::{Compactor, Shared};
use super::super::loss::Latch;
use super::super::manifest::listing::Blocks;
use super::super::repair::driver::RepairDriver;
use super::super::repair::rebuild;
use super::super::repair::segment::hole::{Examination, LogCell, SlotRecords};
use super::super::repair::segment::loss::Recorder;
use super::super::repair::segment::{Parts, SlotSegments};
use super::super::repair::turn::Turn;
use super::super::scrub::{Handle, Maintenance, Scrub, SlotSource};
use super::super::{backup, lock};
use crate::env::Env;

/// What the examination is built from, on a store whose manifest takes records.
pub(super) struct Examined<'a> {
    pub(super) env: &'a Env,
    pub(super) dir: &'a Path,
    pub(super) store_id: [u8; 16],
    pub(super) slot: &'a SlotSource,
    pub(super) gauge: &'a Arc<backup::Gauge>,
    pub(super) latch: &'a Arc<Latch>,
    pub(super) driver: &'a Arc<RepairDriver>,
    pub(super) check: Option<Arc<Handle>>,
    pub(super) stamp: Option<kvik_log::mark::ResetStamp>,
    pub(super) log: &'a LogCell,
    pub(super) blocks: &'a Arc<Blocks>,
    pub(super) rebuild: Option<rebuild::Parts>,
}

impl Examined<'_> {
    pub(super) fn build(self) -> Examination {
        let segments = SlotSegments {
            slot: self.slot.clone(),
            attached: self.gauge.clone(),
            latch: self.latch.clone(),
            by: Recorder {
                boot_id: self.env.boot.current().unwrap_or_default(),
                // A mark of no reset carries the zero stamp, as a start's own record does; absent would count
                // as later than every reset (Q-124 (c)).
                stamp: Some(self.stamp.unwrap_or_default()),
            },
            driver: self.driver.clone(),
        };
        let parts = Parts {
            fs: self.env.fs.clone(),
            dir: self.dir.to_path_buf(),
            store_id: self.store_id,
            clock: self.env.clock.clone(),
            segments: Box::new(segments.clone()),
            latch: self.latch.clone(),
            check: self.check,
            rebuild: self.rebuild,
        };
        let records = SlotRecords {
            segments,
            log: self.log.clone(),
            blocks: self.blocks.clone(),
        };
        Examination::new(parts, records)
    }
}

/// The task, if the store has anything to run.
pub(super) fn task(
    job: Option<Arc<Mutex<Compactor>>>,
    examine: Option<Examination>,
    scrub: Option<Scrub>,
    turn: Option<Turn>,
    share: ShareConfig,
) -> Option<Task> {
    (job.is_some() || examine.is_some() || scrub.is_some() || turn.is_some()).then(|| Task {
        task: Box::new(Maintenance::new(job.map(Shared), examine, scrub).with_repair(turn)),
        share,
    })
}

/// Lets the examination ask the running log; it is told nothing once the store has a fault.
pub(super) fn follow(cell: &LogCell, watch: Watch, fault: Arc<Mutex<Option<Fault>>>) {
    let ask = move || {
        let writes = lock(&fault).is_none() && watch.fault().is_none() && !watch.stopped();
        writes.then(|| watch.on_way())
    };
    let _ = cell.set(Box::new(ask));
}
