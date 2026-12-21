use kvik_log::writer::Position as LogPos;

use super::tests::Store;
use crate::series::{Kind, SeriesSpec, ValueType};

/// I-12: a rebuild marks each series, not only the first.
#[test]
fn a_rebuild_marks_every_series_for_rebuilding() {
    let st = Store::new_with("mark-every", false);
    let mut want = vec![st.id.0];
    for k in 0..2 {
        let spec = SeriesSpec::new(
            format!("a/b/d{k}"),
            Kind::Gauge {
                value: ValueType::F64,
            },
            "W",
        );
        want.push(st.w.define(&spec).unwrap().0);
    }
    st.w.mark_every_series(LogPos::default());
    let (_, _, series) = st.w.dirty.take();
    assert_eq!(series.into_iter().collect::<Vec<_>>(), want);
}
