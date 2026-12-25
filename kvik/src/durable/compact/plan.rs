//! The L0 planner (§3.1 Inputs): whole sealed segments the manifest lists, in position order, from the first above
//! C(g), up to `run_bytes`, never skipping one. A listed segment absent from `log/` is a candidate without a seal, so
//! it stalls the planner rather than being passed (Q-1522).

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};

use kvik_files::record::Body;
use kvik_log::body::Trailer;
use kvik_log::directory::catalogue::read_trailer;
use kvik_log::fs::{Fs, OpenMode};
use kvik_log::manifest::{listed_segments, read_manifest};
use kvik_log::name::SegmentName;
use kvik_log::store::{LOG_DIR, MANIFEST};

use super::gap::Gaps;
use super::{Cause, MAX_RUN_INPUTS, Stall};

/// A sealed log segment as the planner sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Candidate {
    /// Its generation.
    pub(crate) generation: u32,
    /// Its `file_id`.
    pub(crate) file_id: u64,
    /// Its path.
    pub(crate) path: PathBuf,
    /// Its length and trailer; `None` when they cannot be read.
    pub(crate) seal: Option<(u64, Trailer)>,
    /// Whether the manifest lists it (`0x22`).
    pub(crate) listed: bool,
    /// Its first and last sequence as its manifest description gives them.
    pub(crate) range: Option<(u64, u64)>,
    /// The recorded losses naming it (C-1).
    pub(crate) gaps: Gaps,
}

impl Candidate {
    /// Takes what the catalogue's fold says of it: its recorded losses, J-1 and J-2, and its range, which a rebuild
    /// in place restates where the raw `0x22` does not (self-repair A2.4).
    pub(crate) fn fold(&mut self, catalogue: &kvik_files::catalogue::Catalogue) {
        self.gaps = Gaps::of(catalogue, self.generation, self.file_id);
        let f = kvik_files::desc::FileRef {
            kind: kvik_files::desc::kind::LOG_SEGMENT,
            file_id: self.file_id,
        };
        if let Some(e) = catalogue
            .file(f)
            .filter(|e| e.description.generation == self.generation)
        {
            let g = self.generation;
            self.range = e
                .description
                .range
                .filter(|(a, b)| a.0 == g && b.0 == g)
                .map(|(a, b)| (a.1, b.1));
        }
    }
}

/// What the planner decided.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Plan {
    /// Nothing waits.
    Idle,
    /// A run of these segments, in position order.
    Run(Vec<Candidate>),
    /// Compaction of log segments stalls at a segment.
    Stalled(Stall),
}

/// Every sealed segment under `log/` and every segment the manifest lists, in position order, with its trailer
/// where one can be read.
pub(crate) fn candidates(
    fs: &dyn Fs,
    dir: &Path,
    store_id: &[u8; 16],
) -> io::Result<Vec<Candidate>> {
    let (listed, unreleased) = listed(fs, dir, store_id)?;
    let log = dir.join(LOG_DIR);
    let sealed =
        super::super::manifest::listing::sealed_in_log_listed(fs, dir, *store_id, &unreleased)?;
    let mut names = sealed.kept;
    names.extend(listed.keys());
    Ok(names
        .into_iter()
        .map(|(generation, file_id)| {
            let name = SegmentName {
                generation,
                file_id,
                sealed: true,
            };
            let path = log.join(name.to_string());
            Candidate {
                generation,
                file_id,
                // A stray under a released name is not the segment (format.md A.12).
                seal: (!sealed.strays.contains(&(generation, file_id)))
                    .then(|| read_trailer(fs, &path))
                    .flatten(),
                path,
                listed: listed.contains_key(&(generation, file_id)),
                range: listed.get(&(generation, file_id)).copied().flatten(),
                gaps: Gaps::default(),
            }
        })
        .collect())
}

/// Each listed segment's generation and `file_id`, with its first and last sequence where its description gives them.
type Listed = BTreeMap<(u32, u64), Option<(u64, u64)>>;

/// The segments the manifest lists, each with the sequence range its `0x22` description gives, and those of them no
/// record releases.
fn listed(
    fs: &dyn Fs,
    dir: &Path,
    store_id: &[u8; 16],
) -> io::Result<(Listed, BTreeSet<(u32, u64)>)> {
    let f = match fs.open(&dir.join(MANIFEST), OpenMode::Read) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Default::default()),
        Err(e) => return Err(e),
    };
    let bytes = kvik_log::manifest::read_open(&*f)?;
    let read = read_manifest(&bytes, store_id).ok();
    let mut out: Listed = read
        .as_ref()
        .map(|read| listed_segments(&bytes, read))
        .unwrap_or_default()
        .into_iter()
        .map(|k| (k, None))
        .collect();
    let unreleased = read
        .map(|read| super::super::manifest::listing::listed_unreleased(&bytes, &read))
        .unwrap_or_default();
    let Ok(image) = kvik_files::image::read(&bytes, store_id) else {
        return Ok((out, unreleased));
    };
    for r in image.records() {
        let Body::Sealed(descs) = &r.body else {
            continue;
        };
        for d in descs {
            if let Some(range) = out.get_mut(&(d.generation, d.file_id)) {
                *range = d
                    .range
                    .filter(|(a, b)| a.0 == d.generation && b.0 == d.generation)
                    .map(|(a, b)| (a.1, b.1));
            }
        }
    }
    Ok((out, unreleased))
}

/// The next run: `done` holds C(g) per generation; a run takes at least one segment and stops once its inputs reach
/// `run_bytes`, at a segment the manifest does not list yet, or at [`MAX_RUN_INPUTS`].
pub(crate) fn plan(candidates: &[Candidate], done: &BTreeMap<u32, u64>, run_bytes: u64) -> Plan {
    let mut run = Vec::new();
    let mut bytes = 0u64;
    for c in candidates {
        let c_g = done.get(&c.generation).copied();
        let last = c
            .seal
            .as_ref()
            .map(|s| s.1.last_sequence)
            .or(c.range.map(|r| r.1));
        if let (Some(c_g), Some(last)) = (c_g, last)
            && last <= c_g
        {
            continue;
        }
        if c.gaps.damaged() {
            return stop(run, c, super::gap::DAMAGED);
        }
        let Some((len, trailer)) = &c.seal else {
            return stop(run, c, Cause::Unreadable("no valid trailer"));
        };
        if c_g.is_some_and(|c_g| trailer.first_sequence <= c_g) {
            return stop(run, c, Cause::Straddles);
        }
        if !c.listed {
            break;
        }
        run.push(c.clone());
        bytes = bytes.saturating_add(*len);
        if bytes >= run_bytes || run.len() == MAX_RUN_INPUTS {
            break;
        }
    }
    if run.is_empty() {
        Plan::Idle
    } else {
        Plan::Run(run)
    }
}

/// The next run over the store's segments, with C(g) per generation from the catalogue: the end of that generation's
/// compacted prefix of listed segments (compaction design §3.4 rule 2).
pub(crate) fn next_run(
    fs: &dyn Fs,
    dir: &Path,
    store_id: &[u8; 16],
    catalogue: &kvik_files::catalogue::Catalogue,
    run_bytes: u64,
) -> io::Result<Plan> {
    let done = kvik_files::compaction::compacted_through(catalogue);
    let mut all = candidates(fs, dir, store_id)?;
    for c in &mut all {
        c.fold(catalogue);
    }
    Ok(plan(&all, &done, run_bytes))
}

/// The run so far, or a stall at `c` when nothing was taken before it.
fn stop(run: Vec<Candidate>, c: &Candidate, cause: Cause) -> Plan {
    if run.is_empty() {
        Plan::Stalled(Stall {
            generation: c.generation,
            file_id: c.file_id,
            cause,
        })
    } else {
        Plan::Run(run)
    }
}
