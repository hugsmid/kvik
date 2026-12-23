//! A read that failed on a segment's cached page, found clean on the device: each finder of the process forgets the
//! loss (`docs/spec.md` §8 Self-repair; Q-10420, Q-11805).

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

/// A store with one listed segment more than its watch and reader have read, and that segment.
fn unread(r: &Rig, fs: Arc<dyn Fs>, site: Site) -> (Arc<Writer>, SeriesId, FileDescription) {
    let w = r
        .try_open_on(fs, Job::ListOnly, Default::default())
        .unwrap();
    let id = define(&w);
    if site == Site::Latest {
        // Seeded before the segment seals, the latest values read on in its bytes and not from a series directory.
        assert!(data_lost(w.reader().unwrap().losses().unwrap()).is_empty());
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
    let d = first_listed(r, &w.store_id);
    // Else its read could meet the spoiled page first, and the examination would drop it before the site's read.
    r.until("the deliverer caught up", || w.held(|_| ()).is_some());
    (w, id, d)
}

#[test]
fn a_withdrawn_segment_loss_leaves_losses_and_health_clean() {
    for site in [Site::Latest, Site::Index, Site::Watch] {
        let r = rig(&format!("withdrawn-{site:?}"));
        let spoiled = Spoiled::default();
        let fs = Arc::new(Cached::new(r.fs.clone(), spoiled.clone()));
        let (w, id, d) = unread(&r, fs, site);
        let batches = super::loss::batches(&r, w.store_id, &d);
        // The last two came after the latest values' first read, however the start's entries were batched.
        let at = match site {
            Site::Latest => batches.len() - 2,
            _ => 0,
        };
        let batch = batches[at].0;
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
