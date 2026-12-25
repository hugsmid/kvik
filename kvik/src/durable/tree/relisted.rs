//! The marks of a file listed again (Q-12881): a checkpoint taken while the file was lost folded its span without its
//! rows. The span is owed until a checkpoint whose cut reads the listing has written it; positions cannot say so, as
//! the rows keep theirs.

use kvik_files::catalogue::Catalogue;
use kvik_files::desc::FileRef;

use super::*;

/// A file listed again whose span is owed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Relisted {
    file: FileRef,
    /// A manifest epoch that lists it: a cut below reads without its rows.
    epoch: u64,
    /// Its least `t` and greatest reach; every day where no layout says.
    span: Option<(i64, i64)>,
    /// A split part's first and last series name.
    names: Option<(String, String)>,
}

impl Relisted {
    pub(crate) fn of(c: &Catalogue, file: FileRef, epoch: u64) -> Self {
        let l = c.layout(file);
        Self {
            file,
            epoch,
            span: l.map(|l| (l.min_t, l.max_reach)),
            names: l.and_then(|l| l.name_range.clone()),
        }
    }

    /// What an open owes: each file recorded lost and listed again since, retired or not (Q-13256).
    pub(crate) fn back(c: &Catalogue) -> Vec<Self> {
        c.losses()
            .flat_map(|l| l.files.iter())
            // Tree marks are kept in memory alone, so each open owes them again.
            .filter(|f| c.is_back(f))
            .map(|f| Self::of(c, f.file, c.last_epoch()))
            .collect()
    }

    /// Whether the file may hold a series named `name`.
    pub(crate) fn holds(&self, name: &str) -> bool {
        self.names
            .as_ref()
            .is_none_or(|(a, b)| a.as_str() <= name && name <= b.as_str())
    }
}

impl State {
    /// Marks the days of `from..=to` of `series` at `p`, or the series where they are more than the set holds.
    fn mark_days(&mut self, series: u32, span: Option<(i64, i64)>, p: LogPos) {
        let days = span.map(|(a, b)| (day_of(a.max(kvik_tree::FIRST_DAY)), day_of(b)));
        let few = |&(a, b): &(i64, i64)| (b.saturating_sub(a) / DAY) < DAYS_MAX as i64;
        let Some((mut d, last)) = days.filter(few) else {
            self.escalate(series);
            let m = self.rebuild.get_mut(&series).expect("escalated");
            m.last = m.last.max(p);
            return;
        };
        while d <= last {
            if let Some(m) = self.rebuild.get_mut(&series) {
                m.last = m.last.max(p);
                return;
            }
            let mut m = self.days.get(&(series, d)).copied().unwrap_or_else(|| {
                *self.day_count.entry(series).or_default() += 1;
                Mark::default()
            });
            if self.key_count.contains_key(&series) {
                for i in 0..DAY / QUARTER {
                    if let Some(k) = self.remove_key(&(series, d + i * QUARTER)) {
                        join(&mut m, k);
                    }
                }
            }
            m.last = m.last.max(p);
            self.days.insert((series, d), m);
            d += DAY;
        }
        self.bound();
    }
}

impl Dirty {
    /// Owes the spans of `files`, and makes a checkpoint due.
    pub(crate) fn relist(&self, files: impl IntoIterator<Item = Relisted>) {
        let mut s = lock(&self.0);
        let mut any = false;
        for f in files {
            s.relisted.retain(|r| r.file != f.file);
            s.relisted.push(f);
            any = true;
        }
        if !any {
            return;
        }
        s.relist_due = true;
        let wake = s.wake.clone();
        drop(s);
        if let Some(w) = wake {
            w.wake();
        }
    }

    /// Whether a file was listed again since the last call.
    pub(crate) fn take_relist_due(&self) -> bool {
        std::mem::take(&mut lock(&self.0).relist_due)
    }

    /// Whether a span is still owed.
    pub(crate) fn relisted(&self) -> bool {
        !lock(&self.0).relisted.is_empty()
    }

    /// Marks, at `k`, the owed days of every series that a cut at manifest epoch `epoch` reads with the file's rows;
    /// what it marked is for [`Dirty::relist_done`].
    pub(crate) fn mark_relisted(
        &self,
        registry: &Registry,
        k: LogPos,
        epoch: u64,
    ) -> Vec<Relisted> {
        let mut s = lock(&self.0);
        let due: Vec<Relisted> = s
            .relisted
            .iter()
            .filter(|r| r.epoch <= epoch)
            .cloned()
            .collect();
        for r in &due {
            for x in registry.iter().filter(|x| r.holds(&x.def.name)) {
                s.mark_days(x.def.id, r.span, k);
            }
        }
        due
    }

    /// A checkpoint wrote what [`Dirty::mark_relisted`] marked.
    pub(crate) fn relist_done(&self, done: &[Relisted]) {
        if !done.is_empty() {
            lock(&self.0).relisted.retain(|r| !done.contains(r));
        }
    }
}

#[cfg(test)]
#[path = "relisted_tests.rs"]
mod tests;
