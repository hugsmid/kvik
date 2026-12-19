//! Push-down of series and time predicates (query design §2.4): each conjunct either fully understood (`Exact`, so
//! the engine drops it and may push a limit), narrowing only (`Inexact`), or left to the engine.

use std::collections::BTreeSet;

use datafusion::logical_expr::{BinaryExpr, Expr, Operator, TableProviderFilterPushDown};
use datafusion::scalar::ScalarValue;
use kvik::{TimeRange, Timestamp};

/// What the pushed conjuncts leave to read: a series set (`None` for every series), names that narrow it, and a
/// half-open range of `t` (`[i64::MIN, i64::MAX)` when unbounded).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Pushed {
    pub(crate) ids: Option<BTreeSet<u32>>,
    pub(crate) names: Option<BTreeSet<String>>,
    pub(crate) from: i64,
    pub(crate) to: i64,
}

impl Default for Pushed {
    fn default() -> Self {
        Pushed {
            ids: None,
            names: None,
            from: i64::MIN,
            to: i64::MAX,
        }
    }
}

impl Pushed {
    /// Whether nothing narrows the read: neither series nor time (the full-scan refusal, §2.4).
    pub(crate) fn unbounded(&self) -> bool {
        self.ids.is_none() && self.names.is_none() && self.from == i64::MIN && self.to == i64::MAX
    }

    /// The range, or `None` when it is empty.
    pub(crate) fn range(&self) -> Option<TimeRange> {
        (self.from < self.to).then(|| TimeRange::new(Timestamp(self.from), Timestamp(self.to)))
    }

    fn ids(&mut self, set: BTreeSet<u32>) {
        self.ids = Some(match self.ids.take() {
            Some(old) => old.intersection(&set).copied().collect(),
            None => set,
        });
    }

    fn names(&mut self, set: BTreeSet<String>) {
        self.names = Some(match self.names.take() {
            Some(old) => old.intersection(&set).cloned().collect(),
            None => set,
        });
    }
}

/// The columns a table offers for push-down.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Columns {
    pub(crate) time: Option<&'static str>,
}

fn column(e: &Expr) -> Option<&str> {
    match e {
        Expr::Column(c) => Some(c.name.as_str()),
        _ => None,
    }
}

/// The series id column, bare or cast to an integer type that holds every `u32`, so the cast changes no value.
fn is_series_id(e: &Expr) -> bool {
    use datafusion::arrow::datatypes::DataType::{Int64, UInt32, UInt64};
    match e {
        Expr::Cast(c) => {
            matches!(c.field.data_type(), UInt32 | Int64 | UInt64)
                && column(&c.expr) == Some("series_id")
        }
        _ => column(e) == Some("series_id"),
    }
}

fn literal(e: &Expr) -> Option<&ScalarValue> {
    match e {
        Expr::Literal(v, _) if !v.is_null() => Some(v),
        _ => None,
    }
}

/// A series id literal; `Some(None)` for an integer no series can have.
fn id_of(v: &ScalarValue) -> Option<Option<u32>> {
    let n: i128 = match v {
        ScalarValue::Int8(Some(x)) => (*x).into(),
        ScalarValue::Int16(Some(x)) => (*x).into(),
        ScalarValue::Int32(Some(x)) => (*x).into(),
        ScalarValue::Int64(Some(x)) => (*x).into(),
        ScalarValue::UInt8(Some(x)) => (*x).into(),
        ScalarValue::UInt16(Some(x)) => (*x).into(),
        ScalarValue::UInt32(Some(x)) => (*x).into(),
        ScalarValue::UInt64(Some(x)) => (*x).into(),
        _ => return None,
    };
    Some(u32::try_from(n).ok())
}

fn name_of(v: &ScalarValue) -> Option<String> {
    match v {
        ScalarValue::Utf8(Some(s))
        | ScalarValue::LargeUtf8(Some(s))
        | ScalarValue::Utf8View(Some(s)) => Some(s.clone()),
        _ => None,
    }
}

/// A timestamp literal in nanoseconds; `None` when it does not fit.
pub(crate) fn nanos_of(v: &ScalarValue) -> Option<i64> {
    match v {
        ScalarValue::TimestampNanosecond(Some(x), _) => Some(*x),
        ScalarValue::TimestampMicrosecond(Some(x), _) => x.checked_mul(1_000),
        ScalarValue::TimestampMillisecond(Some(x), _) => x.checked_mul(1_000_000),
        ScalarValue::TimestampSecond(Some(x), _) => x.checked_mul(1_000_000_000),
        _ => None,
    }
}

fn flip(op: Operator) -> Option<Operator> {
    Some(match op {
        Operator::Eq => Operator::Eq,
        Operator::Lt => Operator::Gt,
        Operator::LtEq => Operator::GtEq,
        Operator::Gt => Operator::Lt,
        Operator::GtEq => Operator::LtEq,
        _ => return None,
    })
}

/// `(column side, operator, literal)` with the column on the left.
fn compare(b: &BinaryExpr) -> Option<(&Expr, Operator, &ScalarValue)> {
    if let Some(v) = literal(&b.right) {
        return Some((&b.left, b.op, v));
    }
    let v = literal(&b.left)?;
    Some((&b.right, flip(b.op)?, v))
}

/// Applies one conjunct to `p`, returning how far it was pushed; `p` is unchanged unless it was.
pub(crate) fn push(e: &Expr, cols: Columns, p: &mut Pushed) -> TableProviderFilterPushDown {
    use TableProviderFilterPushDown::{Exact, Inexact, Unsupported};
    match e {
        Expr::BinaryExpr(b) if b.op == Operator::Or => {
            // The engine rewrites a short `IN` list into equalities joined by `OR`.
            match (disjunct(&b.left), disjunct(&b.right)) {
                (Some((Set::Ids(l), x)), Some((Set::Ids(r), y))) => {
                    p.ids(l.union(&r).copied().collect());
                    if x == Exact && y == Exact {
                        Exact
                    } else {
                        Inexact
                    }
                }
                (Some((Set::Names(l), _)), Some((Set::Names(r), _))) => {
                    p.names(l.union(&r).cloned().collect());
                    Inexact
                }
                _ => Unsupported,
            }
        }
        Expr::BinaryExpr(b) => {
            let Some((c, op, v)) = compare(b) else {
                return Unsupported;
            };
            if is_series_id(c) && op == Operator::Eq {
                let Some(id) = id_of(v) else {
                    return Unsupported;
                };
                p.ids(id.into_iter().collect());
                return Exact;
            }
            if column(c) == Some("series_name") && op == Operator::Eq {
                let Some(n) = name_of(v) else {
                    return Unsupported;
                };
                p.names([n].into());
                return Inexact;
            }
            if cols.time.is_some() && column(c) == cols.time {
                let Some(x) = nanos_of(v) else {
                    return Unsupported;
                };
                match op {
                    Operator::Eq => {
                        p.from = p.from.max(x);
                        p.to = p.to.min(x.saturating_add(1));
                    }
                    Operator::Gt => p.from = p.from.max(x.saturating_add(1)),
                    Operator::GtEq => p.from = p.from.max(x),
                    Operator::Lt => p.to = p.to.min(x),
                    Operator::LtEq => p.to = p.to.min(x.saturating_add(1)),
                    _ => return Unsupported,
                }
                return Exact;
            }
            Unsupported
        }
        Expr::InList(l) if !l.negated => {
            if is_series_id(&l.expr) {
                let mut set = BTreeSet::new();
                for x in &l.list {
                    match literal(x).and_then(id_of) {
                        Some(Some(id)) => {
                            set.insert(id);
                        }
                        Some(None) => {}
                        None => return Unsupported,
                    }
                }
                p.ids(set);
                return Exact;
            }
            if column(&l.expr) == Some("series_name") {
                let names: Option<BTreeSet<String>> = l
                    .list
                    .iter()
                    .map(|x| literal(x).and_then(name_of))
                    .collect();
                let Some(names) = names else {
                    return Unsupported;
                };
                p.names(names);
                return Inexact;
            }
            Unsupported
        }
        Expr::Between(b) if !b.negated && cols.time.is_some() && column(&b.expr) == cols.time => {
            let (Some(lo), Some(hi)) = (
                literal(&b.low).and_then(nanos_of),
                literal(&b.high).and_then(nanos_of),
            ) else {
                return Unsupported;
            };
            p.from = p.from.max(lo);
            p.to = p.to.min(hi.saturating_add(1));
            Exact
        }
        _ => Unsupported,
    }
}

enum Set {
    Ids(BTreeSet<u32>),
    Names(BTreeSet<String>),
}

/// The series one side of an `OR` selects, by ids or by names alone; `None` for anything else.
fn disjunct(e: &Expr) -> Option<(Set, TableProviderFilterPushDown)> {
    let mut p = Pushed::default();
    let how = push(e, Columns { time: None }, &mut p);
    if how == TableProviderFilterPushDown::Unsupported || p.from != i64::MIN || p.to != i64::MAX {
        return None;
    }
    match (p.ids, p.names) {
        (Some(ids), None) => Some((Set::Ids(ids), how)),
        (None, Some(names)) => Some((Set::Names(names), how)),
        _ => None,
    }
}

/// Every conjunct in `filters` pushed into one [`Pushed`].
pub(crate) fn pushed(filters: &[Expr], cols: Columns) -> Pushed {
    let mut p = Pushed::default();
    for f in filters {
        push(f, cols, &mut p);
    }
    p
}

/// How far each of `filters` is pushed.
pub(crate) fn support(filters: &[&Expr], cols: Columns) -> Vec<TableProviderFilterPushDown> {
    filters
        .iter()
        .map(|f| push(f, cols, &mut Pushed::default()))
        .collect()
}
