//! Arrow schemas of the tables and functions, and rows to record batches (query design §2.4).

use std::sync::{Arc, LazyLock};

use datafusion::arrow::array::{
    ArrayRef, BooleanArray, BooleanBuilder, Float64Array, Float64Builder, Int64Builder,
    StringArray, StringBuilder, TimestampNanosecondArray, TimestampNanosecondBuilder, UInt8Builder,
    UInt16Builder, UInt32Array, UInt32Builder, UInt64Array, UInt64Builder,
};
use datafusion::arrow::datatypes::{DataType, Field, Schema, SchemaRef, TimeUnit};
use datafusion::arrow::record_batch::RecordBatch;
use datafusion::error::Result;
use kvik::{
    Aggregated, Bucket, Fact, Kind, Live, Quality, ResultFlags, SeriesId, SeriesInfo, Value,
    WindowResult,
};

fn ts(name: &str, nullable: bool) -> Field {
    Field::new(
        name,
        DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC".into())),
        nullable,
    )
}

const FACT_FLAGS: [&str; 7] = [
    "future",
    "late",
    "revise",
    "host_time",
    "unsynced_clock",
    "no_value",
    "rounded",
];

const RESULT_FLAGS: [&str; 6] = [
    "restoring",
    "approximate_edges",
    "apportioned",
    "displaced",
    "summary_stale",
    "rate_flagged",
];

/// The value columns shared by `facts` and `latest` (Q-11162).
fn value_fields() -> Vec<Field> {
    vec![
        Field::new("value", DataType::Float64, true),
        Field::new("decimal_units", DataType::Int64, true),
        Field::new("stored_scale", DataType::UInt8, true),
        Field::new("value_bool", DataType::Boolean, true),
        Field::new("value_state", DataType::UInt16, true),
        Field::new("value_text", DataType::Utf8, true),
    ]
}

fn fact_fields() -> Vec<Field> {
    let mut f = vec![
        Field::new("series_id", DataType::UInt32, false),
        Field::new("series_name", DataType::Utf8, false),
        ts("t", false),
        Field::new("generation", DataType::UInt32, false),
        Field::new("sequence", DataType::UInt64, false),
        ts("received_at", false),
    ];
    f.extend(value_fields());
    f.push(Field::new("quality", DataType::Utf8, false));
    f.push(Field::new("supplied_quality", DataType::Utf8, false));
    f.extend(
        FACT_FLAGS
            .iter()
            .map(|n| Field::new(*n, DataType::Boolean, false)),
    );
    f.push(Field::new("changed_at", DataType::UInt64, true));
    f
}

/// `facts` and its as-of forms: the export's columns, with one value column per value type.
pub(crate) static FACTS: LazyLock<SchemaRef> =
    LazyLock::new(|| Arc::new(Schema::new(fact_fields())));

/// `series`: the registry's members.
pub(crate) static SERIES: LazyLock<SchemaRef> = LazyLock::new(|| {
    Arc::new(Schema::new(vec![
        Field::new("series_id", DataType::UInt32, false),
        Field::new("series_name", DataType::Utf8, false),
        Field::new("names", DataType::Utf8, false),
        Field::new("kind", DataType::Utf8, false),
        Field::new("unit", DataType::Utf8, false),
        ts("latest_t", true),
        Field::new("facts", DataType::UInt64, false),
    ]))
});

/// `latest`: one row per selected series, its live state.
pub(crate) static LATEST: LazyLock<SchemaRef> = LazyLock::new(|| {
    let mut f = vec![
        Field::new("series_id", DataType::UInt32, false),
        Field::new("series_name", DataType::Utf8, false),
        Field::new("state", DataType::Utf8, false),
        Field::new("stale", DataType::Boolean, true),
        ts("t", true),
        Field::new("generation", DataType::UInt32, true),
        Field::new("sequence", DataType::UInt64, true),
    ];
    f.extend(value_fields());
    f.push(Field::new("quality", DataType::Utf8, true));
    Arc::new(Schema::new(f))
});

fn result_flag_fields() -> impl Iterator<Item = Field> {
    RESULT_FLAGS
        .iter()
        .map(|n| Field::new(*n, DataType::Boolean, false))
}

/// `window(series, from, to, aggregate)`: the native result, one row.
pub(crate) static WINDOW: LazyLock<SchemaRef> = LazyLock::new(|| {
    let mut f = vec![
        Field::new("series_id", DataType::UInt32, false),
        Field::new("value", DataType::Float64, true),
        Field::new("value_text", DataType::Utf8, true),
        Field::new("count", DataType::UInt64, false),
        Field::new("coverage_s", DataType::Float64, false),
        Field::new("coverage_fraction", DataType::Float64, false),
        ts("from", false),
        ts("to", false),
    ];
    f.extend(result_flag_fields());
    Arc::new(Schema::new(f))
});

/// `buckets(series, from, to, points)`: one row per bucket, or per fact when the native call answers raw facts.
pub(crate) static BUCKETS: LazyLock<SchemaRef> = LazyLock::new(|| {
    let mut f = vec![
        Field::new("series_id", DataType::UInt32, false),
        Field::new("raw", DataType::Boolean, false),
        ts("from", false),
        ts("to", true),
        Field::new("count", DataType::UInt64, true),
        Field::new("min", DataType::Float64, true),
        Field::new("max", DataType::Float64, true),
        Field::new("mean", DataType::Float64, true),
        Field::new("coverage_s", DataType::Float64, true),
        Field::new("sum", DataType::Float64, true),
        Field::new("increase", DataType::Float64, true),
        Field::new("resets", DataType::UInt64, true),
        Field::new("regressions", DataType::UInt64, true),
        Field::new("value", DataType::Float64, true),
    ];
    f.extend(
        RESULT_FLAGS
            .iter()
            .map(|n| Field::new(*n, DataType::Boolean, true)),
    );
    Arc::new(Schema::new(f))
});

pub(crate) fn quality(q: Quality) -> &'static str {
    match q {
        Quality::Good => "good",
        Quality::Estimated => "estimated",
        Quality::Suspect => "suspect",
        Quality::Bad => "bad",
        _ => "unknown",
    }
}

pub(crate) fn kind(k: &Kind) -> &'static str {
    match k {
        Kind::Gauge { .. } => "gauge",
        Kind::Counter { .. } => "counter",
        Kind::State { .. } => "state",
        Kind::Text => "text",
        Kind::Interval { .. } => "interval",
        _ => "unknown",
    }
}

/// A numeric reading as `f64`: decimals divided by their scale, a boolean as 0 or 1, a state as its index.
pub(crate) fn number(v: &Value) -> Option<f64> {
    match v {
        Value::F64(x) => Some(*x),
        Value::Decimal { units, scale } => Some(*units as f64 / 10f64.powi(i32::from(*scale))),
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        Value::State(s) => Some(f64::from(*s)),
        _ => None,
    }
}

#[derive(Default)]
struct ValueCols {
    value: Float64Builder,
    units: Int64Builder,
    scale: UInt8Builder,
    boolean: BooleanBuilder,
    state: UInt16Builder,
    text: StringBuilder,
}

impl ValueCols {
    fn push(&mut self, v: Option<&Value>) {
        let v = v.unwrap_or(&Value::Absent);
        self.value.append_option(match v {
            Value::F64(_) | Value::Decimal { .. } => number(v),
            _ => None,
        });
        let (u, s) = match v {
            Value::Decimal { units, scale } => (Some(*units), Some(*scale)),
            _ => (None, None),
        };
        self.units.append_option(u);
        self.scale.append_option(s);
        self.boolean.append_option(match v {
            Value::Bool(b) => Some(*b),
            _ => None,
        });
        self.state.append_option(match v {
            Value::State(s) => Some(*s),
            _ => None,
        });
        self.text.append_option(match v {
            Value::Text(t) => Some(t.as_str()),
            _ => None,
        });
    }

    fn finish(mut self, out: &mut Vec<ArrayRef>) {
        out.push(Arc::new(self.value.finish()));
        out.push(Arc::new(self.units.finish()));
        out.push(Arc::new(self.scale.finish()));
        out.push(Arc::new(self.boolean.finish()));
        out.push(Arc::new(self.state.finish()));
        out.push(Arc::new(self.text.finish()));
    }
}

fn tsb() -> TimestampNanosecondBuilder {
    TimestampNanosecondBuilder::new().with_timezone("UTC")
}

fn batch(schema: &SchemaRef, cols: Vec<ArrayRef>) -> Result<RecordBatch> {
    Ok(RecordBatch::try_new(schema.clone(), cols)?)
}

/// Facts as a `FACTS` batch; `name` gives each series' display name.
pub(crate) fn facts(rows: &[Fact], name: &dyn Fn(SeriesId) -> String) -> Result<RecordBatch> {
    let mut id = UInt32Builder::new();
    let mut nm = StringBuilder::new();
    let (mut t, mut rec) = (tsb(), tsb());
    let mut generation = UInt32Builder::new();
    let mut sequence = UInt64Builder::new();
    let mut val = ValueCols::default();
    let (mut q, mut sq) = (StringBuilder::new(), StringBuilder::new());
    let mut flags: [BooleanBuilder; 7] = Default::default();
    let mut changed = UInt64Builder::new();
    for f in rows {
        id.append_value(f.series.0);
        nm.append_value(name(f.series));
        t.append_value(f.t.0);
        generation.append_value(f.position.generation);
        sequence.append_value(f.position.sequence);
        rec.append_value(f.received_at.0);
        val.push(Some(&f.value));
        q.append_value(quality(f.quality));
        sq.append_value(quality(f.supplied_quality));
        let fl = f.flags;
        let set = [
            fl.future,
            fl.late,
            fl.revise,
            fl.host_time,
            fl.unsynced_clock,
            fl.no_value,
            fl.rounded,
        ];
        for (b, v) in flags.iter_mut().zip(set) {
            b.append_value(v);
        }
        changed.append_option(f.changed_at);
    }
    let mut cols: Vec<ArrayRef> = vec![
        Arc::new(id.finish()),
        Arc::new(nm.finish()),
        Arc::new(t.finish()),
        Arc::new(generation.finish()),
        Arc::new(sequence.finish()),
        Arc::new(rec.finish()),
    ];
    val.finish(&mut cols);
    cols.push(Arc::new(q.finish()));
    cols.push(Arc::new(sq.finish()));
    for mut b in flags {
        cols.push(Arc::new(b.finish()));
    }
    cols.push(Arc::new(changed.finish()));
    batch(&FACTS, cols)
}

/// `(series, its fact count)` as a `SERIES` batch.
pub(crate) fn series(rows: &[(SeriesInfo, u64)]) -> Result<RecordBatch> {
    let mut id = UInt32Builder::new();
    let (mut nm, mut names, mut k, mut unit) = (
        StringBuilder::new(),
        StringBuilder::new(),
        StringBuilder::new(),
        StringBuilder::new(),
    );
    let mut latest = tsb();
    let mut count = UInt64Builder::new();
    for (i, n) in rows {
        id.append_value(i.id.0);
        nm.append_value(&i.name);
        names.append_value(i.names.join(" "));
        k.append_value(kind(&i.spec.kind));
        unit.append_value(&i.spec.unit);
        latest.append_option(i.latest_t.map(|t| t.0));
        count.append_value(*n);
    }
    batch(
        &SERIES,
        vec![
            Arc::new(id.finish()),
            Arc::new(nm.finish()),
            Arc::new(names.finish()),
            Arc::new(k.finish()),
            Arc::new(unit.finish()),
            Arc::new(latest.finish()),
            Arc::new(count.finish()),
        ],
    )
}

/// `(series, display name, live state)` as a `LATEST` batch.
pub(crate) fn latest(rows: &[(SeriesId, String, Live)]) -> Result<RecordBatch> {
    let mut id = UInt32Builder::new();
    let (mut nm, mut state) = (StringBuilder::new(), StringBuilder::new());
    let mut stale = BooleanBuilder::new();
    let mut t = tsb();
    let mut generation = UInt32Builder::new();
    let mut sequence = UInt64Builder::new();
    let mut val = ValueCols::default();
    let mut q = StringBuilder::new();
    for (s, name, live) in rows {
        id.append_value(s.0);
        nm.append_value(name);
        let v = match live {
            Live::Value(v) => Some(v),
            _ => None,
        };
        state.append_value(match live {
            Live::Value(_) => "value",
            Live::None => "none",
            _ => "unknown",
        });
        stale.append_option(v.map(|v| v.stale));
        t.append_option(v.map(|v| v.fact.t.0));
        generation.append_option(v.map(|v| v.fact.position.generation));
        sequence.append_option(v.map(|v| v.fact.position.sequence));
        val.push(v.map(|v| &v.fact.value));
        q.append_option(v.map(|v| quality(v.fact.quality)));
    }
    let mut cols: Vec<ArrayRef> = vec![
        Arc::new(id.finish()),
        Arc::new(nm.finish()),
        Arc::new(state.finish()),
        Arc::new(stale.finish()),
        Arc::new(t.finish()),
        Arc::new(generation.finish()),
        Arc::new(sequence.finish()),
    ];
    val.finish(&mut cols);
    cols.push(Arc::new(q.finish()));
    batch(&LATEST, cols)
}

fn flag_values(f: &ResultFlags) -> [bool; 6] {
    [
        f.restoring,
        f.approximate_edges,
        f.apportioned,
        f.displaced,
        f.summary_stale,
        f.rate_flagged,
    ]
}

/// A window result as a one-row `WINDOW` batch.
pub(crate) fn window(id: SeriesId, w: &WindowResult) -> Result<RecordBatch> {
    let (value, text) = match &w.value {
        Some(Aggregated::Number(x)) => (Some(*x), None),
        Some(Aggregated::Value(v)) => (
            number(v),
            match v {
                Value::Text(t) => Some(t.clone()),
                _ => None,
            },
        ),
        _ => (None, None),
    };
    let one_ts = |v: i64| -> ArrayRef {
        Arc::new(TimestampNanosecondArray::from(vec![v]).with_timezone("UTC"))
    };
    let mut cols: Vec<ArrayRef> = vec![
        Arc::new(UInt32Array::from(vec![id.0])),
        Arc::new(Float64Array::from(vec![value])),
        Arc::new(StringArray::from(vec![text])),
        Arc::new(UInt64Array::from(vec![w.count])),
        Arc::new(Float64Array::from(vec![w.coverage.as_secs_f64()])),
        Arc::new(Float64Array::from(vec![w.coverage_fraction])),
        one_ts(w.from.0),
        one_ts(w.to.0),
    ];
    for b in flag_values(&w.flags) {
        cols.push(Arc::new(BooleanArray::from(vec![b])));
    }
    batch(&WINDOW, cols)
}

/// One `BUCKETS` row: a bucket, or a raw fact.
pub(crate) enum ChartRow<'a> {
    Bucket(&'a Bucket),
    Fact(&'a Fact),
}

/// Chart rows of one series as a `BUCKETS` batch.
pub(crate) fn buckets(id: SeriesId, rows: &[ChartRow<'_>]) -> Result<RecordBatch> {
    let mut sid = UInt32Builder::new();
    let mut raw = BooleanBuilder::new();
    let (mut from, mut to) = (tsb(), tsb());
    let mut count = UInt64Builder::new();
    let mut f64s: [Float64Builder; 6] = Default::default();
    let (mut resets, mut regressions) = (UInt64Builder::new(), UInt64Builder::new());
    let mut value = Float64Builder::new();
    let mut flags: [BooleanBuilder; 6] = Default::default();
    for r in rows {
        sid.append_value(id.0);
        match r {
            ChartRow::Bucket(b) => {
                raw.append_value(false);
                from.append_value(b.from.0);
                to.append_value(b.to.0);
                count.append_value(b.count);
                let nums = [
                    b.min.as_ref().and_then(number),
                    b.max.as_ref().and_then(number),
                    b.mean,
                    Some(b.coverage.as_secs_f64()),
                    b.sum,
                    b.increase,
                ];
                for (c, v) in f64s.iter_mut().zip(nums) {
                    c.append_option(v);
                }
                resets.append_option(b.resets);
                regressions.append_option(b.regressions);
                value.append_null();
                for (c, v) in flags.iter_mut().zip(flag_values(&b.flags)) {
                    c.append_value(v);
                }
            }
            ChartRow::Fact(f) => {
                raw.append_value(true);
                from.append_value(f.t.0);
                to.append_null();
                count.append_null();
                for c in f64s.iter_mut() {
                    c.append_null();
                }
                resets.append_null();
                regressions.append_null();
                value.append_option(number(&f.value));
                for c in flags.iter_mut() {
                    c.append_null();
                }
            }
        }
    }
    let mut cols: Vec<ArrayRef> = vec![
        Arc::new(sid.finish()),
        Arc::new(raw.finish()),
        Arc::new(from.finish()),
        Arc::new(to.finish()),
        Arc::new(count.finish()),
    ];
    for mut c in f64s {
        cols.push(Arc::new(c.finish()));
    }
    cols.push(Arc::new(resets.finish()));
    cols.push(Arc::new(regressions.finish()));
    cols.push(Arc::new(value.finish()));
    for mut c in flags {
        cols.push(Arc::new(c.finish()));
    }
    batch(&BUCKETS, cols)
}

#[cfg(test)]
mod tests {
    use datafusion::arrow::array::{Array, AsArray, RecordBatch};
    use datafusion::arrow::datatypes::{Float64Type, Int64Type, UInt8Type};

    use super::*;

    /// No backend defines a decimal series yet, so no store-backed test reaches these columns (Q-11162).
    #[test]
    fn a_decimal_fills_units_scale_and_its_value_divided_by_the_scale() {
        let mut v = ValueCols::default();
        v.push(Some(&Value::Decimal {
            units: -1_250,
            scale: 3,
        }));
        v.push(Some(&Value::F64(2.5)));
        let mut cols = Vec::new();
        v.finish(&mut cols);
        let b = RecordBatch::try_from_iter(
            ["value", "units", "scale", "bool", "state", "text"]
                .into_iter()
                .zip(cols),
        )
        .unwrap();
        let value = b.column(0).as_primitive::<Float64Type>();
        let units = b.column(1).as_primitive::<Int64Type>();
        let scale = b.column(2).as_primitive::<UInt8Type>();
        assert_eq!(
            (value.value(0), units.value(0), scale.value(0)),
            (-1.25, -1_250, 3)
        );
        assert_eq!(value.value(1), 2.5);
        assert!(units.is_null(1) && scale.is_null(1));
    }
}
