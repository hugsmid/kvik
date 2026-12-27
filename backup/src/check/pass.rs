//! One pass of the check: what the listing leaves to look up, the order of the lookups, and when a pass is due.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::Duration;

use kvik_files::catalogue::{Catalogue, Tier};
use kvik_files::desc::FileRef;
use kvik_files::quarantine::Reason;
use kvik_files::restore::RestoredFile;
use kvik_sink_api::ListPage;

use super::state::{Key, State};
use super::{CheckError, CheckStep, expected, may_return, verdict_body};
use crate::fetch::FetchState;
use crate::keys::{Keys, ObjectName};
use crate::port::ManifestPort;

/// The objects a pass listed, by class (counts only, Q-12782).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Listing {
    /// Under the key of a recorded copy.
    pub current: u64,
    /// Under the key the next upload of its file uses.
    pub pending: u64,
    /// Of a retired file, or of a file rebuilt in place since: never looked up, judged or sampled.
    pub superseded: u64,
    /// Of a restatement above the file's: a record lost in a rebuild, or another store writing here.
    pub ahead: u64,
    /// Under a key no record names.
    pub unknown: u64,
}

/// What a lookup found, not yet recorded: a finding, or with none a copy that answers again.
#[derive(Debug)]
pub(super) struct Verdict {
    pub(super) file: RestoredFile,
    pub(super) reason: Option<Reason>,
    /// Whether the pass's sample gave it, which counts as made only once the verdict is recorded.
    sampled: bool,
}

/// What to ask of the bucket next.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Job {
    /// Look up a file judged lost whose key is listed again.
    Returned(FileRef),
    /// Look up a file the listing leaves out.
    Missing(FileRef),
    /// Download a file.
    Sample(FileRef),
}

impl Job {
    fn file(&self) -> FileRef {
        match self {
            Self::Returned(f) | Self::Missing(f) | Self::Sample(f) => *f,
        }
    }
}

/// The prefix being listed, 0 the log and 1 the other files, and the last key listed.
#[derive(Debug, Default)]
pub(super) struct Cursor {
    files: bool,
    after: Option<String>,
}

#[derive(Debug)]
pub(super) struct Pass {
    /// `None` once every page is listed.
    pub(super) listing: Option<Cursor>,
    pub(super) seen: Listing,
    /// The files whose copy must be there as of the start, less those listed or looked up.
    missing: BTreeSet<FileRef>,
    returned: BTreeSet<FileRef>,
    sample: Option<FileRef>,
    verdicts: VecDeque<Verdict>,
    settled: Option<Key>,
    ended: bool,
}

/// Whether a pass is due.
pub(super) enum Due {
    /// Not before `next`, or not before a copy is recorded.
    Not { next: Option<i64> },
    /// The pass a stop interrupted.
    Resume,
    /// A new pass, under this state.
    Start(State),
}

/// With no copy to check no pass starts, so an empty bucket does not put the first real check off by a period. `behind`
/// says that the clock has long been behind the last start, which would hold the check off for as long as it was ahead.
pub(super) fn due(
    s: Option<&State>,
    c: &Catalogue,
    period: Duration,
    wall: i64,
    behind: bool,
) -> Due {
    if !c.live().any(|e| expected(e, c)) {
        return Due::Not { next: None };
    }
    let Some(s) = s else {
        return Due::Start(State::begin(None, wall));
    };
    if s.running() {
        return Due::Resume;
    }
    if wall < s.pass_start && !behind {
        return Due::Not { next: None };
    }
    let period = i64::try_from(period.as_nanos()).unwrap_or(i64::MAX);
    // `None` past the clock's range: never due, where a saturated time would be due at once and again.
    let next = s.pass_start.checked_add(period);
    if behind || next.is_some_and(|n| wall >= n) {
        return Due::Start(State::begin(Some(s), wall));
    }
    Due::Not { next }
}

pub(super) type Tries = BTreeMap<FileRef, (u32, FetchState)>;

/// The tries of the copy `file` names, begun again if those kept are of an earlier restatement's.
pub(super) fn tries_of<'a>(tries: &'a mut Tries, file: &RestoredFile) -> &'a mut FetchState {
    let restatement = file.copy.restatement;
    let (of, state) = tries.entry(file.description.file_ref()).or_default();
    if *of != restatement {
        (*of, *state) = (restatement, FetchState::default());
    }
    state
}

impl Pass {
    pub(super) fn begin(c: &Catalogue) -> Self {
        Self {
            listing: Some(Cursor::default()),
            seen: Listing::default(),
            missing: c
                .live()
                .filter(|e| expected(e, c))
                .map(|e| e.description.file_ref())
                .collect(),
            returned: BTreeSet::new(),
            sample: None,
            verdicts: VecDeque::new(),
            settled: None,
            ended: false,
        }
    }

    pub(super) fn ended(&self) -> bool {
        self.ended
    }

    pub(super) fn end(&mut self) {
        self.ended = true;
    }

    /// The prefix and start of the next page.
    pub(super) fn page(&self, keys: &Keys) -> (String, Option<String>) {
        let c = self.listing.as_ref();
        let prefix = if c.is_some_and(|c| c.files) {
            keys.files_prefix()
        } else {
            keys.logs_prefix()
        };
        (prefix, c.and_then(|c| c.after.clone()))
    }

    pub(super) fn take_page(&mut self, keys: &Keys, c: &Catalogue, page: &ListPage) {
        for k in &page.keys {
            self.class(keys, c, k);
        }
        let files = self.listing.as_ref().is_some_and(|l| l.files);
        self.listing = match page.keys.last() {
            Some(last) if page.more => Some(Cursor {
                files,
                after: Some(last.clone()),
            }),
            _ if files => None,
            _ => Some(Cursor {
                files: true,
                after: None,
            }),
        };
    }

    fn class(&mut self, keys: &Keys, c: &Catalogue, key: &str) {
        let Some(ObjectName::File {
            file,
            generation,
            restatement,
        }) = keys.parse(key)
        else {
            self.seen.unknown += 1;
            return;
        };
        let Some(e) = c
            .file(file)
            .filter(|e| e.description.generation == generation)
        else {
            self.seen.unknown += 1;
            return;
        };
        let copy = e.deep.as_ref().map(|d| d.restatement);
        if !e.is_live() {
            self.seen.superseded += 1;
        } else if copy == Some(restatement) {
            self.seen.current += 1;
            self.missing.remove(&file);
            if may_return(e, c) {
                self.returned.insert(file);
            }
        } else if restatement < e.restatement {
            self.seen.superseded += 1;
        } else if restatement > e.restatement {
            self.seen.ahead += 1;
        } else {
            self.seen.pending += 1;
        }
    }

    /// Drops what the manifest has moved on from, and chooses the sample: the file after `last`, round and round, so
    /// that passes work through the bucket.
    pub(super) fn refresh(&mut self, c: &Catalogue, last: Option<Key>, sampled: bool) {
        let entry = |f: &FileRef| c.file(*f);
        self.missing
            .retain(|f| entry(f).is_some_and(|e| expected(e, c)));
        self.returned
            .retain(|f| entry(f).is_some_and(|e| may_return(e, c)));
        let verified = |f: &FileRef| {
            entry(f).is_some_and(|e| {
                e.is_live() && e.deep.is_some() && e.verified.contains(&Tier::Deep)
            })
        };
        if sampled {
            self.sample = None;
            return;
        }
        if self.sample.as_ref().is_some_and(verified) {
            return;
        }
        let mut of: Vec<Key> = c
            .live()
            .filter(|e| {
                let f = e.description.file_ref();
                verified(&f) && !self.missing.contains(&f)
            })
            .map(|e| Key::of(&e.description))
            .collect();
        of.sort();
        let after = of.iter().find(|k| last.is_none_or(|l| **k > l));
        self.sample = after.or(of.first()).map(Key::file);
    }

    /// The job whose turn comes first, and when; `None` once the pass is through.
    pub(super) fn next(&self, tries: &Tries) -> Option<(Duration, Job)> {
        let returned = self.returned.iter().map(|f| Job::Returned(*f));
        let missing = self.missing.iter().map(|f| Job::Missing(*f));
        returned
            .chain(missing)
            .chain(self.sample.map(Job::Sample))
            .map(|j| {
                let at = tries.get(&j.file()).map(|(_, t)| t.not_before());
                (at.unwrap_or_default(), j)
            })
            .min()
    }

    pub(super) fn resolve(&mut self, f: FileRef) {
        self.missing.remove(&f);
        self.returned.remove(&f);
    }

    pub(super) fn judge(&mut self, file: RestoredFile, reason: Reason, sampled: bool) {
        self.resolve(file.description.file_ref());
        self.verdicts.push_back(Verdict {
            file,
            reason: Some(reason),
            sampled,
        });
    }

    pub(super) fn found(&mut self, file: RestoredFile) {
        self.verdicts.push_back(Verdict {
            file,
            reason: None,
            sampled: false,
        });
    }

    /// Appends the record of the next verdict; it stays first if the append fails.
    pub(super) fn record<M: ManifestPort>(
        &mut self,
        port: &mut M,
        c: &Catalogue,
    ) -> Result<Option<CheckStep>, CheckError> {
        while let Some(v) = self.verdicts.front() {
            let owed = verdict_body(v, c);
            if let Some((body, step)) = owed {
                port.append(body)?;
                self.settle();
                return Ok(Some(step));
            }
            self.settle();
        }
        Ok(None)
    }

    /// The first verdict is recorded, or its file has moved on and none is owed.
    fn settle(&mut self) {
        if let Some(v) = self.verdicts.pop_front().filter(|v| v.sampled) {
            self.settled = Some(Key::of(&v.file.description));
        }
    }

    /// The file of a sample whose verdict is settled, once.
    pub(super) fn take_settled(&mut self) -> Option<Key> {
        self.settled.take()
    }
}
