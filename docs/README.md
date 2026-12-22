# Documentation

Start with the [README](../README.md) for what kvik is and what works today. Then:

- **To use the library:** [`api.md`](api.md), with the [`kvik` crate's README](../kvik/README.md) for what each
  backend supports and [`quickstart.rs`](../kvik/examples/quickstart.rs) for a running example.
- **To work on the engine:** [`design.md`](design.md), then [`spec.md`](spec.md), then the
  [reference model](../model/README.md) and [CONTRIBUTING.md](../CONTRIBUTING.md).
- **To read the files with other software:** [`format.md`](format.md) and the three files beside it.

| File | What it is for |
|---|---|
| [`spec.md`](spec.md) | The specification: the rules an implementation must follow. It decides where documents differ |
| [`design.md`](design.md) | The design direction, the requirements and the performance budgets |
| [`api.md`](api.md) | The public interface, its configuration keys and errors |
| [`format.md`](format.md) | The byte-level format: common rules, the log, the manifest, the deep tier, derived files |
| [`format-chunk.md`](format-chunk.md) | Block bodies and column encodings of compacted chunks |
| [`format-compacted.md`](format-compacted.md) | Compacted segments and chunk index objects |
| [`format-tree.md`](format-tree.md) | Summary nodes, tree parts and the tree root |
| [`export.md`](export.md) | The Parquet export schema, version 1 |
| [`roadmap.md`](roadmap.md) | Status by item, and what waits until after 1.0 |
| [`benchmarks.md`](benchmarks.md) | The plan for comparative benchmarks, not yet run |
| [`format-check.md`](format-check.md), [`api-check.md`](api-check.md) | Records of the checks made before the format and the interface were accepted (roadmap 3.1 and 3.2); history, not rules |
| [`measurements/`](measurements/README.md) | Recorded measurements, one file each |
| [`assets/`](assets/) | Images used by the README |

A number such as Q-117 in the code or in these files is an entry in
[`model/OPEN-QUESTIONS.md`](../model/OPEN-QUESTIONS.md): the scenario, the decision and why.
