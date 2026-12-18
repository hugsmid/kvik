//! Table functions: the as-of forms of `facts`, and `buckets` and `window` as the native calls answer them.

use std::sync::Arc;

use async_trait::async_trait;
use datafusion::arrow::datatypes::{Schema, SchemaRef};
use datafusion::arrow::record_batch::{RecordBatch, RecordBatchOptions};
use datafusion::catalog::{Session, TableFunctionArgs, TableFunctionImpl, TableProvider};
use datafusion::common::DFSchema;
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::{ColumnarValue, Expr, TableType};
use datafusion::physical_plan::ExecutionPlan;
use datafusion::scalar::ScalarValue;
use kvik::{
    Aggregate, ChartData, Position, Resolution, SeriesId, SeriesKey, TimeRange, Timestamp, Value,
    View, Window,
};

use crate::convert::{self, ChartRow};
use crate::exec::{self, Scan, native};
use crate::filters::nanos_of;
use crate::tables::{Ctx, FactsTable};

fn arg_err(f: &str, what: &str) -> DataFusionError {
    DataFusionError::Plan(format!("{f}: {what}"))
}

/// Argument `i` evaluated to a constant.
fn arg(args: &TableFunctionArgs, f: &str, i: usize) -> Result<ScalarValue> {
    let e: &Expr = args
        .exprs()
        .get(i)
        .ok_or_else(|| arg_err(f, &format!("argument {} is missing", i + 1)))?;
    let phys = args
        .session()
        .create_physical_expr(e.clone(), &DFSchema::empty())?;
    let one = RecordBatch::try_new_with_options(
        Arc::new(Schema::empty()),
        vec![],
        &RecordBatchOptions::new().with_row_count(Some(1)),
    )?;
    match phys.evaluate(&one)? {
        ColumnarValue::Scalar(s) => Ok(s),
        ColumnarValue::Array(a) => ScalarValue::try_from_array(&a, 0),
    }
}

fn count(args: &TableFunctionArgs, f: &str, n: std::ops::RangeInclusive<usize>) -> Result<()> {
    if n.contains(&args.exprs().len()) {
        Ok(())
    } else {
        Err(arg_err(
            f,
            &format!("takes {} to {} arguments", n.start(), n.end()),
        ))
    }
}

fn integer(v: &ScalarValue) -> Option<i128> {
    Some(match v {
        ScalarValue::Int8(Some(x)) => (*x).into(),
        ScalarValue::Int16(Some(x)) => (*x).into(),
        ScalarValue::Int32(Some(x)) => (*x).into(),
        ScalarValue::Int64(Some(x)) => (*x).into(),
        ScalarValue::UInt8(Some(x)) => (*x).into(),
        ScalarValue::UInt16(Some(x)) => (*x).into(),
        ScalarValue::UInt32(Some(x)) => (*x).into(),
        ScalarValue::UInt64(Some(x)) => (*x).into(),
        _ => return None,
    })
}

fn text(v: &ScalarValue) -> Option<&str> {
    match v {
        ScalarValue::Utf8(Some(s))
        | ScalarValue::LargeUtf8(Some(s))
        | ScalarValue::Utf8View(Some(s)) => Some(s),
        _ => None,
    }
}

/// A time argument: a timestamp, or an integer of nanoseconds since the epoch.
fn time(args: &TableFunctionArgs, f: &str, i: usize) -> Result<Timestamp> {
    let v = arg(args, f, i)?;
    nanos_of(&v)
        .or_else(|| integer(&v).and_then(|n| i64::try_from(n).ok()))
        .map(Timestamp)
        .ok_or_else(|| arg_err(f, &format!("argument {} must be a timestamp", i + 1)))
}

fn unsigned<T: TryFrom<i128>>(args: &TableFunctionArgs, f: &str, i: usize) -> Result<T> {
    integer(&arg(args, f, i)?)
        .and_then(|n| T::try_from(n).ok())
        .ok_or_else(|| {
            arg_err(
                f,
                &format!("argument {} must be a non-negative integer in range", i + 1),
            )
        })
}

/// A series argument: its id, or one of its names, resolved at the statement's snapshot.
fn series(ctx: &Ctx, args: &TableFunctionArgs, f: &str, i: usize) -> Result<SeriesId> {
    let v = arg(args, f, i)?;
    let key = match (integer(&v), text(&v)) {
        (Some(n), _) => SeriesKey::Id(SeriesId(
            u32::try_from(n).map_err(|_| arg_err(f, "no such series"))?,
        )),
        (None, Some(n)) => SeriesKey::Name(n.to_owned()),
        _ => return Err(arg_err(f, "the series is an id or a name")),
    };
    ctx.counters.call();
    ctx.snap.series(key).map(|i| i.id).map_err(native)
}

fn aggregate(args: &TableFunctionArgs, f: &str) -> Result<Aggregate> {
    let v = arg(args, f, 3)?;
    let name = text(&v).ok_or_else(|| arg_err(f, "the aggregate is a name"))?;
    Ok(match name.to_ascii_lowercase().as_str() {
        "avg" => Aggregate::Avg,
        "sum" => Aggregate::Sum,
        "integral" => Aggregate::Integral,
        "min" => Aggregate::Min,
        "max" => Aggregate::Max,
        "count" => Aggregate::Count,
        "increase" => Aggregate::Increase,
        "rate" => Aggregate::Rate,
        "last" => Aggregate::Last,
        "time_in_state" => {
            let s = arg(args, f, 4)?;
            Aggregate::TimeInState(match (&s, integer(&s)) {
                (ScalarValue::Boolean(Some(b)), _) => Value::Bool(*b),
                (_, Some(n)) => Value::State(
                    u16::try_from(n)
                        .map_err(|_| arg_err(f, "the state is a boolean or a state index"))?,
                ),
                _ => return Err(arg_err(f, "the state is a boolean or a state index")),
            })
        }
        other => return Err(arg_err(f, &format!("unknown aggregate {other:?}"))),
    })
}

/// A view of `facts` named by its function.
#[derive(Debug)]
pub(crate) struct FactsAs {
    pub(crate) ctx: Ctx,
    pub(crate) name: &'static str,
}

impl TableFunctionImpl for FactsAs {
    fn call_with_args(&self, args: TableFunctionArgs) -> Result<Arc<dyn TableProvider>> {
        let f = self.name;
        let view = match f {
            "facts_as_of" => {
                count(&args, f, 2..=2)?;
                View::AsOf(Position {
                    generation: unsigned(&args, f, 0)?,
                    sequence: unsigned(&args, f, 1)?,
                })
            }
            "facts_as_of_time" => {
                count(&args, f, 1..=1)?;
                View::AsOfTime(time(&args, f, 0)?)
            }
            _ => {
                count(&args, f, 0..=0)?;
                View::History
            }
        };
        Ok(Arc::new(FactsTable {
            ctx: self.ctx.clone(),
            view,
            name: f,
        }))
    }
}

/// `buckets(series, from, to, points)` or `window(series, from, to, aggregate [, state])`.
#[derive(Debug)]
pub(crate) struct Native {
    pub(crate) ctx: Ctx,
    pub(crate) window: bool,
}

impl TableFunctionImpl for Native {
    fn call_with_args(&self, args: TableFunctionArgs) -> Result<Arc<dyn TableProvider>> {
        let f = if self.window { "window" } else { "buckets" };
        count(&args, f, 4..=if self.window { 5 } else { 4 })?;
        let id = series(&self.ctx, &args, f, 0)?;
        let (from, to) = (time(&args, f, 1)?, time(&args, f, 2)?);
        let call = if self.window {
            Call::Window(aggregate(&args, f)?)
        } else {
            Call::Buckets(unsigned(&args, f, 3)?)
        };
        Ok(Arc::new(NativeTable {
            ctx: self.ctx.clone(),
            id,
            range: TimeRange::new(from, to),
            call,
        }))
    }
}

#[derive(Clone, Debug)]
enum Call {
    Window(Aggregate),
    Buckets(usize),
}

#[derive(Debug)]
struct NativeTable {
    ctx: Ctx,
    id: SeriesId,
    range: TimeRange,
    call: Call,
}

#[async_trait]
impl TableProvider for NativeTable {
    fn schema(&self) -> SchemaRef {
        match self.call {
            Call::Window(_) => convert::WINDOW.clone(),
            Call::Buckets(_) => convert::BUCKETS.clone(),
        }
    }

    fn table_type(&self) -> TableType {
        TableType::Temporary
    }

    async fn scan(
        &self,
        _state: &dyn Session,
        projection: Option<&[usize]>,
        _filters: &[Expr],
        limit: Option<usize>,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        let (ctx, id, range, call) = (self.ctx.clone(), self.id, self.range, self.call.clone());
        exec::plan(self.schema(), projection, limit, move || {
            exec::once(native_call(&ctx, id, range, &call))
        })
    }
}

fn native_call(ctx: &Ctx, id: SeriesId, range: TimeRange, call: &Call) -> Result<RecordBatch> {
    ctx.counters.scan(Scan {
        table: match call {
            Call::Window(_) => "window",
            Call::Buckets(_) => "buckets",
        },
        series: Some(vec![id]),
        range: Some(range),
        limit: None,
    });
    ctx.counters.call();
    match call {
        Call::Window(a) => {
            let w = ctx
                .snap
                .window(id, Window::absolute(range), a.clone())
                .map_err(native)?;
            convert::window(id, &w)
        }
        Call::Buckets(points) => {
            let c = ctx
                .snap
                .buckets(
                    id,
                    range,
                    Resolution::Auto {
                        max_points: *points,
                    },
                )
                .map_err(native)?;
            let rows: Vec<ChartRow<'_>> = match &c {
                ChartData::Facts(f) => f.iter().map(ChartRow::Fact).collect(),
                ChartData::Buckets { buckets, .. } => {
                    buckets.iter().map(ChartRow::Bucket).collect()
                }
                other => {
                    return Err(DataFusionError::NotImplemented(format!(
                        "this kvik-sql does not know the chart answer {other:?}"
                    )));
                }
            };
            convert::buckets(id, &rows)
        }
    }
}
