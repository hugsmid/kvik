//! The model's side of the history: the same facts, seals and compactions, its files restated to the store's ranges.

use std::collections::BTreeMap;

use kvik_files::desc::FileDescription;
use kvik_model::engine::{Config, FileClass, FileId, ManifestOp, ManifestRecord, Model};
use kvik_model::types::{Kind, Nanos, Position as P, Reading, SECOND, SeriesId, ValueType};

use crate::types::Position;

/// The compacted file of one role on both sides.
#[derive(Clone, Copy, Debug)]
pub(super) struct Twinned {
    pub(super) generation: u32,
    pub(super) file_id: u64,
    pub(super) twin: FileId,
}

#[derive(Clone)]
pub(super) struct Twin {
    pub(super) model: Model,
    /// The model writes a file a series, the store one a day: the second series holds the odd day of run 4.
    power: [SeriesId; 2],
    note: SeriesId,
    /// The model's position of each of the store's, from the acknowledgements.
    positions: BTreeMap<Position, P>,
    pub(super) files: Vec<Twinned>,
    /// The identities under which the store recorded a file whose range meets a recorded loss's, each with the
    /// identity of the model's loss, which takes the file in (Q-13109).
    pub(super) taken_in: BTreeMap<P, P>,
    /// Losses whose range the last start read in a live file and found damaged (Q-11334).
    pub(super) unread: u64,
}

/// The day of run 4 the model keeps in its second series.
const ODD_DAY: i64 = 4;

impl Twin {
    pub(super) fn new(wall: Nanos) -> Self {
        // Its open segment seals only when a case says so, as the store's does.
        let config = Config {
            seal_after_batches: usize::MAX,
            seal_interval: Nanos::MAX,
            ..Config::default()
        };
        let mut model = Model::new(config, Vec::new(), wall);
        let mut series = |name: &str| {
            let value = ValueType::Number;
            let gap = 10 * SECOND;
            model.define(name, Kind::Gauge, value, "kW", gap).unwrap()
        };
        let power = [series("plant/line-1/power"), series("plant/line-1/odd")];
        let note = series("plant/line-1/note");
        Self {
            model,
            power,
            note,
            positions: BTreeMap::new(),
            files: Vec::new(),
            taken_in: BTreeMap::new(),
            unread: 0,
        }
    }

    fn ingest(&mut self, rs: Vec<Reading>, got: &[Position]) {
        let positions = self.model.ingest(rs).unwrap().positions;
        assert_eq!(positions.len(), got.len());
        self.positions
            .extend(got.iter().copied().zip(positions.iter().copied()));
    }

    /// A batch of facts, each with its day and `t`, which the store acknowledged at `got`.
    pub(super) fn batch(&mut self, rows: &[(i64, i64)], got: &[Position]) {
        let rs = rows
            .iter()
            .map(|&(day, t)| Reading::num(self.power[usize::from(day == ODD_DAY)], t, 1.0))
            .collect();
        self.ingest(rs, got);
    }

    /// One text in its own batch.
    pub(super) fn note(&mut self, t: i64, got: &[Position]) {
        self.ingest(vec![Reading::num(self.note, t, 1.0)], got);
    }

    /// The model's position of the store's `p`.
    pub(super) fn of(&self, p: Position) -> P {
        *self
            .positions
            .get(&p)
            .unwrap_or_else(|| panic!("no fact was acknowledged at {p:?}"))
    }

    /// The model's identity of the store's loss `identity`.
    pub(super) fn loss(&self, identity: Position) -> P {
        let p = self.of(identity);
        self.taken_in.get(&p).copied().unwrap_or(p)
    }

    /// Pairs one run's files in the order of their ranges and restates each of the model's to hold every position of
    /// the store's range (Q-13106).
    pub(super) fn pair(&mut self, files: &[FileDescription], twins: &[FileId]) {
        let d = &mut self.model.disk;
        let mut twins = twins.to_vec();
        twins.sort_by_key(|f| d.span(*f));
        assert_eq!(files.len(), twins.len());
        for (file, &twin) in files.iter().zip(&twins) {
            let (a, z) = file.range.unwrap();
            let of = |(g, s): (u32, u64)| self.positions[&Position::new(g, s)];
            let range = of(a)..=of(z);
            let [segment] = d.inputs_of(twin)[..] else {
                panic!("a run of one segment");
            };
            let entries: Vec<_> = d.files[&segment]
                .entries()
                .filter(|e| range.contains(&e.position))
                .cloned()
                .collect();
            let stored = d.files.get_mut(&twin).unwrap();
            stored.batches = vec![entries];
            let hash = stored.hash();
            for r in &mut d.manifest {
                if let ManifestOp::Publish { added, .. } = &mut r.op {
                    for a in added.iter_mut().filter(|a| a.file == twin) {
                        a.hash = hash;
                    }
                }
            }
            self.files.push(Twinned {
                generation: file.generation,
                file_id: file.file_id,
                twin,
            });
        }
    }

    /// Releases the compacted segments below the highest by hand: the model's rule waits for ages a case does not live through.
    pub(super) fn release(&mut self) {
        let d = &mut self.model.disk;
        let mut files: Vec<FileId> = d.compacted_segments().into_iter().collect();
        files.sort_by_key(|f| d.span(*f));
        files.pop();
        assert_eq!(files.len(), 5);
        for f in &files {
            assert_eq!(d.files[f].class, FileClass::Segment);
            d.hot.remove(f);
        }
        let epoch = d.manifest.last().map_or(1, |r| r.epoch + 1);
        d.manifest.push(ManifestRecord {
            epoch,
            at: self.model.wall,
            op: ManifestOp::Residence { files },
        });
    }

    /// The batch of the open segment holding `p`.
    pub(super) fn batch_of(&self, p: P) -> usize {
        let d = &self.model.disk;
        let batches = &d.files[&d.active.unwrap()].batches;
        batches
            .iter()
            .position(|b| b.iter().any(|e| e.position == p))
            .unwrap()
    }

    /// Damages a batch of the open segment while the model runs: `corrupt_open_batch` takes a stopped one only.
    pub(super) fn damage_open(&mut self, batch: usize) {
        let d = &mut self.model.disk;
        let active = d.active.unwrap();
        let lost = std::mem::take(&mut d.files.get_mut(&active).unwrap().batches[batch]);
        let range = (
            lost.first().unwrap().position,
            lost.last().unwrap().position,
        );
        d.damaged.insert((active, batch), range);
    }

    /// The role of the model's file `f`.
    pub(super) fn role_of(&self, f: FileId) -> usize {
        self.files.iter().position(|x| x.twin == f).unwrap()
    }
}
