//! A lost `0x24` outcome 6 restated where its corrupt span was (Q-11840).

use crate::catalogue::{Catalogue, CatalogueError, Tier};
use crate::desc::{FileDescription, kind};
use crate::image::CorruptSpan;
use crate::quarantine::Quarantine;
use crate::record::{Acknowledgement, Body, OUTCOME_REBUILT_IN_PLACE, Record, Restated};
use crate::tier::CopyVerified;

use super::LocalFile;

/// The description a record gives a file, with the restatement it names, if it names one.
fn described(b: &Body) -> Option<(FileDescription, Option<u32>)> {
    if let Some(Ok(c)) = CopyVerified::from_body(b) {
        let r = (c.tier == Tier::Deep).then_some(c.copy.restatement);
        return Some((c.file, r));
    }
    if let Some(Ok(q)) = Quarantine::from_body(b) {
        return Some((q.file, None));
    }
    None
}

/// Each outcome 6 to restate, with the place in `valid` it goes before: a valid record describes a listed segment
/// otherwise than the fold does, a valid local file hashes to that description, and a corrupt span lies between.
pub(super) fn lost(
    valid: &[&Record],
    spans: &[CorruptSpan],
    files: &[LocalFile],
    written_at: i64,
) -> Vec<(usize, Record)> {
    let mut out: Vec<(usize, Record)> = Vec::new();
    while out.len() <= valid.len() {
        let Some(next) = first_lost(valid, &out, spans, files, written_at) else {
            break;
        };
        let at = out
            .iter()
            .position(|(i, _)| *i > next.0)
            .unwrap_or(out.len());
        out.insert(at, next);
    }
    out
}

fn first_lost(
    valid: &[&Record],
    out: &[(usize, Record)],
    spans: &[CorruptSpan],
    files: &[LocalFile],
    written_at: i64,
) -> Option<(usize, Record)> {
    let mut c = Catalogue::new();
    let mut extra = out.iter().peekable();
    for (i, r) in valid.iter().enumerate() {
        while let Some((_, x)) = extra.next_if(|(j, _)| *j == i) {
            c.apply_valid(x).ok()?;
        }
        let f = match c.apply_valid(r) {
            Ok(()) => continue,
            Err(CatalogueError::Conflict(f)) if f.kind == kind::LOG_SEGMENT => f,
            Err(_) => return None,
        };
        let (d, carried) = described(&r.body).filter(|(d, _)| d.file_ref() == f)?;
        files.iter().find(|l| l.verified && l.description == d)?;
        let e = c.file(f).filter(|e| e.is_live())?;
        let restatement = carried.unwrap_or(e.restatement.checked_add(1)?);
        if restatement <= e.restatement {
            return None;
        }
        let s = spans
            .iter()
            .rev()
            .find(|s| s.before_epoch.is_some_and(|b| b <= r.epoch))?;
        let epoch = s.presumed_epoch();
        if s.before_epoch.is_some_and(|b| epoch >= b) {
            return None;
        }
        let place = valid.iter().position(|v| v.epoch > s.after_epoch)?;
        let body = Body::Acknowledgement(Acknowledgement {
            outcome: Some(OUTCOME_REBUILT_IN_PLACE),
            restated: Some(Restated {
                restatement,
                description: d,
            }),
            ..Acknowledgement::default()
        });
        return Some((place, Record::new(epoch, r.generation, written_at, body)));
    }
    None
}
