//! A read that failed on a segment's cached page, found clean on the device: each finder of the process forgets the
//! loss (Q-10420, Q-11805).

use kvik_log::fs::Fs;

use super::*;
use crate::durable::cached_fs::{Cached, Spoiled};
use crate::health::{LossKind, LossReport};

/// The reader whose finder meets the spoiled page first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Site {
    /// The process's latest values (`reader.rs`).
    Latest,
    /// Its fact index (`index.rs`).
    Index,
    /// The loss watch (`loss/watch.rs`).
    Watch,
}

fn data_lost(l: Vec<LossReport>) -> Vec<LossReport> {
    l.into_iter()
        .filter(|l| l.kind == LossKind::DataLost)
        .collect()
}

/// What the site's own finder reports, after a refresh.
fn reported(w: &Writer, site: Site) -> Vec<LossReport> {
    let r = || w.reader().unwrap();
    data_lost(match site {
        Site::Latest => r().losses().unwrap(),
        Site::Index => {
            r().with(|_, _| Ok(())).unwrap();
            r().losses().unwrap()
        }
        Site::Watch => w.losses(),
    })
}

/// A store whose watch and reader have not read all its listed segments, a segment one has not and the offset of a
/// batch of it that is new to the site.
fn unread(r: &Rig, fs: Arc<dyn Fs>, site: Site) -> (Arc<Writer>, SeriesId, FileDescription, u64) {
    let w = r
        .try_open_on(fs, Job::ListAlone, Default::default())
        .unwrap();
    let id = define(&w);
    let mut seen = 0;
    if site == Site::Latest {
        // Seeded before the segment seals, the latest values read on in its bytes and not from a series directory.
        assert!(data_lost(w.reader().unwrap().losses().unwrap()).is_empty());
        seen = w.log().as_ref().unwrap().stats().durable.sequence;
        emit(&w, id, -2);
        emit(&w, id, -1);
    }
    if site == Site::Index {
        // The latest values read the segments before the page is spoiled; the fact index is built after it.
        emit(&w, id, 0);
    }
    r.seal(&w, id, 1);
    r.until("listed", || r.listed(&w.store_id) >= r.segments().len());
    if site == Site::Index {
        assert!(data_lost(w.reader().unwrap().losses().unwrap()).is_empty());
    }
    // Not by its place in the first segment: on a slow machine that one seals before the emits above.
    let c = r.catalogue(&w.store_id);
    let segments = c.live().filter(|e| e.description.kind == kind::LOG_SEGMENT);
    let (d, at) = segments
        .flat_map(|e| {
            let d = &e.description;
            let batches = super::loss::batches(r, w.store_id, d).into_iter();
            batches.map(move |(at, first, _)| (first, d.clone(), at))
        })
        .filter(|(first, _, _)| *first > seen)
        .min_by_key(|(first, _, _)| *first)
        .map(|(_, d, at)| (d, at))
        .expect("a listed batch the site has not read");
    // Else its read could meet the spoiled page first, and the examination would drop it before the site's read.
    r.until("the deliverer caught up", || w.held(|_| ()).is_some());
    (w, id, d, at)
}

#[test]
fn a_withdrawn_segment_loss_leaves_losses_and_health_clean() {
    for site in [Site::Latest, Site::Index, Site::Watch] {
        let r = rig(&format!("withdrawn-{site:?}"));
        let spoiled = Spoiled::default();
        let fs = Arc::new(Cached::new(r.fs.clone(), spoiled.clone()));
        let (w, id, d, batch) = unread(&r, fs, site);
        lock(&spoiled).insert(segment_path(&r, &d), (batch, vec![0; 64]));
        let found = reported(&w, site);
        assert_eq!(found.len(), 1, "{site:?}: {found:#?}");
        assert_eq!(found[0].file_id, Some(d.file_id));
        let mut t = 2;
        r.until("withdrawn", || {
            // A round is run only for something new to read.
            emit(&w, id, t);
            t += 1;
            reported(&w, site).is_empty()
        });
        assert!(data_lost(w.losses()).is_empty(), "{site:?}");
        assert!(
            matches!(w.health(), Health::Ok),
            "{site:?}: {:?}",
            w.health()
        );
        assert!(quarantines(&r, &w.store_id, &d).is_empty());
        w.shutdown().unwrap();
    }
}
