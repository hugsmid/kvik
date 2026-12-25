//! Readers beside the store: of its process and of another, and the compare of one with the writer.

use super::seen::{SeenLoss, meets_any, seen_loss};
use super::*;

impl Pair {
    /// A new reader of the store's process, which shares its marks, reads the log as a query for facts does. Returns
    /// whether it was not refused for a damaged file (Q-13114).
    pub(super) fn read_beside(&self) -> bool {
        let read = |r: DurableReader| {
            r.with(|_, _| Ok(())).map_err(|e| e.to_string())?;
            r.losses().map(|_| ()).map_err(|e| e.to_string())
        };
        self.unless_refused(|| self.beside().and_then(read))
            .is_some()
    }

    /// [`settled`], or `None` for the refusal of Q-13114. The store's threads write and void its series directories
    /// meanwhile, so a reader may be refused where one just now was not.
    fn unless_refused<T>(&self, f: impl Fn() -> Result<T, String>) -> Option<T> {
        settled(|| match f() {
            Err(e) if self.excused(&e) => Ok(None),
            r => r.map(Some),
        })
    }

    pub(super) fn beside(&self) -> Result<DurableReader, String> {
        let hour = Duration::from_secs(3_600);
        let (clocks, latch) = (self.w.clocks.clone(), self.w.latch.clone());
        let env = &self.config.env;
        DurableReader::open_with(Path::new(DIR), env, (hour, hour), clocks, latch, None)
            .map(|r| r.with_repair(self.config.repair))
            .map_err(|e| e.to_string())
    }

    /// A reader opened now, with the writer's `repair` keys, gives each loss the writer's state and asks for the same.
    pub(super) fn compare_reader(&self) {
        // It would find the damage nothing in the store's process has, and need not meet what that has only found.
        let found = |l: &LossReport| !l.recorded && !self.runs_on(l);
        let found = !self.hurt.is_empty() && self.w.losses().iter().any(found);
        if found || !self.unfound.is_empty() || self.unread_records() {
            return;
        }
        let read = |r: DurableReader| Ok((r.losses().map_err(|e| e.to_string())?, r.attention()));
        let read = self.unless_refused(|| self.reader().and_then(read));
        let Some((mut losses, attention)) = read else {
            return;
        };
        let now = self.clock.wall();
        // Only the writer knows a `repair_done` it wrote no record for (Q-243).
        for l in losses
            .iter_mut()
            .filter(|l| self.w.driver.noted(l.identity))
        {
            let waits = matches!(l.state, Some(LossState::AwaitingResend { until }) if now < until);
            if waits {
                l.state = Some(LossState::AwaitingOperator);
            }
        }
        let states = |ls: &[LossReport]| {
            let mut v: Vec<SeenLoss> = ls.iter().map(|l| seen_loss(l, &self.twin)).collect();
            v.sort_by(SeenLoss::order);
            v
        };
        let mut writers = self.w.losses();
        // Either may have met what the other has not.
        let hidden = [self.hidden(&losses), self.hidden(&writers)].concat();
        for shown in [&mut losses, &mut writers] {
            shown.retain(|l| !meets_any(&hidden, (l.first, l.last)));
        }
        assert_eq!(states(&losses), states(&writers), "a reader's losses");
        // A fault is the writer's own.
        let mut asks = self.w.attention();
        asks.retain(|a| !matches!(a, Alert::Fault(_)));
        assert_eq!(attention, asks, "a reader's attention");
    }

    /// Whether refusal `e` is the one of Q-13114: only once a loss is recorded or a segment damaged, and naming a
    /// damaged file.
    pub(super) fn excused(&self, e: &str) -> bool {
        let lost = !self.recorded_lost().is_empty() || !self.hurt.is_empty();
        lost && e.contains("could not be read over a released prefix")
            && self.damaged.iter().any(|&role| {
                let f = self.file(role);
                let path = final_path(Path::new(DIR), f.generation, f.file_id);
                e.contains(&*path.to_string_lossy())
            })
    }

    pub(super) fn reader(&self) -> Result<DurableReader, String> {
        let hour = Duration::from_secs(3_600);
        DurableReader::open(Path::new(DIR), &self.config.env, hour, hour)
            .map(|r| r.with_repair(self.config.repair))
            .map_err(|e| e.to_string())
    }
}

/// `f` until it answers: a lease or a cut that expired in a jump of days is taken again at the next read.
pub(super) fn settled<T, E: std::fmt::Display>(mut f: impl FnMut() -> Result<T, E>) -> T {
    let mut last = String::new();
    for _ in 0..3 {
        match f() {
            Ok(t) => return t,
            Err(e) => last = e.to_string(),
        }
    }
    panic!("{last}")
}
