//! The invalid regions this process has reported lost, as a union of byte spans per segment (Q-922).

use std::collections::BTreeMap;

use crate::health::LossReport;

/// Byte spans by segment, overlapping and touching spans merged, so that a region met later is covered when the
/// union holds it, however many finds it took to grow.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Regions(BTreeMap<u64, BTreeMap<u64, u64>>);

/// Whether a lost range of `recorded` (the manifest's, by segment and bytes) holds the whole span `start..end` of
/// segment `file_id`.
pub(crate) fn recorded_holds(
    recorded: &[kvik_log::manifest::LostRange],
    file_id: u64,
    start: u64,
    end: u64,
) -> bool {
    recorded.iter().any(|l| {
        l.file_id == file_id && l.offset <= start && end <= l.offset.saturating_add(l.length)
    })
}

impl Regions {
    /// Adds the span `start..end` of segment `file_id`.
    pub(crate) fn insert(&mut self, file_id: u64, start: u64, end: u64) {
        let spans = self.0.entry(file_id).or_default();
        let (mut a, mut z) = (start, end.max(start));
        let touching: Vec<u64> = spans
            .range(..=z)
            .rev()
            .take_while(|(_, e)| **e >= a)
            .map(|(s, _)| *s)
            .collect();
        for s in touching {
            let e = spans.remove(&s).expect("listed above");
            a = a.min(s);
            z = z.max(e);
        }
        spans.insert(a, z);
    }

    /// The regions no lost range of `recorded` (the manifest's, by segment and bytes) holds whole, in segments other
    /// than `standing` (those of losses the start found and could not record, Q-929), as Q-755 counts them.
    pub(crate) fn unrecorded(
        &self,
        recorded: &[kvik_log::manifest::LostRange],
        standing: &[u64],
    ) -> u64 {
        let mut n = 0;
        for (file_id, spans) in self.0.iter().filter(|(f, _)| !standing.contains(f)) {
            for (a, z) in spans {
                n += u64::from(!recorded_holds(recorded, *file_id, *a, *z));
            }
        }
        n
    }

    /// The reports of `found` a region stands for that no lost range of `recorded` holds whole. A find runs to the mark
    /// where no batch follows its region in the segment, so past what the examination records of that segment (Q-12743);
    /// it may have taken in a find of any later segment.
    pub(crate) fn unrecorded_finds(
        &self,
        found: &[LossReport],
        recorded: &[kvik_log::manifest::LostRange],
    ) -> Vec<LossReport> {
        let open = |from: u64| {
            self.0.range(from..).any(|(f, spans)| {
                let held = |(a, z): (&u64, &u64)| recorded_holds(recorded, *f, *a, *z);
                !spans.iter().all(held)
            })
        };
        found
            .iter()
            .filter(|l| l.file_id.is_none_or(open))
            .cloned()
            .collect()
    }

    /// Forgets every span of segment `file_id`: a device read found it whole (repair design A1.3 row 1, Q-10420).
    pub(crate) fn withdraw(&mut self, file_id: u64) {
        self.0.remove(&file_id);
    }

    /// The segments with a span.
    pub(crate) fn segments(&self) -> impl Iterator<Item = u64> + '_ {
        self.0.keys().copied()
    }

    /// Every span of the union, by segment and offset.
    pub(crate) fn spans(&self) -> impl Iterator<Item = (u64, u64, u64)> + '_ {
        self.0
            .iter()
            .flat_map(|(f, spans)| spans.iter().map(move |(a, z)| (*f, *a, *z)))
    }

    /// Whether a span of the union holds offset `start` of segment `file_id`: a span from there extends that region.
    pub(crate) fn holds_start(&self, file_id: u64, start: u64) -> bool {
        self.0
            .get(&file_id)
            .and_then(|spans| spans.range(..=start).next_back())
            .is_some_and(|(_, e)| start < *e)
    }

    /// Whether the union holds the whole span `start..end` of segment `file_id`.
    pub(crate) fn covers(&self, file_id: u64, start: u64, end: u64) -> bool {
        self.0
            .get(&file_id)
            .and_then(|spans| spans.range(..=start).next_back())
            .is_some_and(|(_, e)| end <= *e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn touching_and_overlapping_spans_are_one_region() {
        let mut r = Regions::default();
        r.insert(3, 100, 200);
        r.insert(3, 200, 300);
        assert!(r.covers(3, 100, 300), "touching");
        r.insert(3, 500, 600);
        assert!(!r.covers(3, 250, 550), "a gap between them");
        r.insert(3, 280, 520);
        assert!(r.covers(3, 100, 600), "a span bridging two");
        assert_eq!(r.0[&3].len(), 1);
    }

    #[test]
    fn a_span_extends_a_region_only_from_an_offset_inside_it() {
        let mut r = Regions::default();
        r.insert(3, 64, 400);
        assert!(r.holds_start(3, 64));
        assert!(r.holds_start(3, 399));
        assert!(!r.holds_start(3, 400), "touching its end");
        assert!(!r.holds_start(3, 63));
        assert!(!r.holds_start(4, 100), "another segment");
    }

    #[test]
    fn a_span_is_covered_only_inside_the_union_of_its_segment() {
        let mut r = Regions::default();
        r.insert(3, 64, 400);
        assert!(r.covers(3, 64, 400));
        assert!(r.covers(3, 128, 256));
        assert!(!r.covers(3, 64, 401), "lengthened by damage found later");
        assert!(!r.covers(3, 32, 400));
        assert!(!r.covers(4, 64, 400));
        r.insert(3, 401, 500);
        assert!(!r.covers(3, 64, 500), "a byte apart is not touching");
        r.insert(3, 10, 20);
        assert!(!r.covers(3, 10, 100), "the span below does not reach it");
    }

    #[test]
    fn a_withdrawal_forgets_one_segment_only() {
        let mut r = Regions::default();
        r.insert(3, 64, 400);
        r.insert(4, 64, 400);
        r.withdraw(3);
        assert!(!r.covers(3, 64, 400));
        assert!(r.covers(4, 64, 400));
        assert_eq!(r.segments().collect::<Vec<_>>(), vec![4]);
    }

    /// The report of a find that began in segment `file_id`.
    fn found(file_id: u64) -> LossReport {
        use crate::health::{LossCause, LossKind, MarkState};
        LossReport {
            identity: crate::Position::new(1, 5),
            kind: LossKind::DataLost,
            cause: LossCause::Corruption,
            first: None,
            last: None,
            file_id: Some(file_id),
            bytes: 0,
            readable_commit_blocks: 0,
            mark_state: MarkState::Readable,
            boot_id: None,
            commit_time_before: None,
            commit_time_after: None,
            cursors_missing: Vec::new(),
            recorded: false,
            acknowledged: false,
            absorbed: Vec::new(),
            state: None,
        }
    }

    #[test]
    fn a_find_stands_while_a_later_segments_region_it_may_have_taken_in_is_unrecorded() {
        let mut r = Regions::default();
        r.insert(3, 64, 400);
        r.insert(4, 64, 400);
        let finds = [found(3)];
        let first = lost(3, 64, 336);
        let stands = |recorded: &[_]| !r.unrecorded_finds(&finds, recorded).is_empty();
        assert!(stands(std::slice::from_ref(&first)));
        assert!(!stands(&[first, lost(4, 64, 336)]));
    }

    fn lost(file_id: u64, offset: u64, length: u64) -> kvik_log::manifest::LostRange {
        kvik_log::manifest::LostRange {
            positions: None,
            identity: (0, 1),
            first: (0, 1),
            last: (0, 2),
            file_id,
            offset,
            length,
            cause: kvik_log::manifest::LossCause::Corruption,
            boot_id: [0; 16],
            id_floor: 0,
            time_before: None,
            time_after: None,
            extends: false,
            stamp: None,
        }
    }

    #[test]
    fn a_region_is_recorded_only_inside_a_lost_range_of_its_segment() {
        let mut r = Regions::default();
        r.insert(3, 64, 400);
        assert_eq!(r.unrecorded(&[], &[]), 1);
        assert_eq!(r.unrecorded(&[lost(3, 64, 336)], &[]), 0);
        assert_eq!(
            r.unrecorded(&[lost(3, 64, 335)], &[]),
            1,
            "ends short of the region"
        );
        assert_eq!(r.unrecorded(&[lost(3, 72, 400)], &[]), 1, "starts after it");
        assert_eq!(r.unrecorded(&[lost(4, 64, 336)], &[]), 1, "another segment");
        assert_eq!(
            r.unrecorded(&[], &[3]),
            0,
            "a start loss in its segment stands for it"
        );
    }
}
