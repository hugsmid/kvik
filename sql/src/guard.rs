//! What a statement may be before it runs: shallow and narrow enough to plan (Q-11282, Q-13044) and a query (Q-11281).

use std::ops::ControlFlow;

use datafusion::common::tree_node::TreeNodeRecursion;
use datafusion::logical_expr::LogicalPlan;
use datafusion::sql::parser::{CopyToSource, DFParser, Statement};
use datafusion::sql::sqlparser::ast::{
    Expr, GroupByExpr, GroupByWithModifier, ObjectName, Query, Visit, Visitor,
};
use datafusion::sql::sqlparser::dialect::GenericDialect;
use datafusion::sql::sqlparser::keywords::Keyword;
use datafusion::sql::sqlparser::tokenizer::{Token, Tokenizer};

use crate::SqlError;

/// Refuses a statement of more than `limit` tokens that can each add a level to an expression the parser builds
/// without counting its depth (a chain of `+`, `OR`, `::`, `IS`): every token but identifiers, literals, commas,
/// parentheses and whitespace. The engine plans by recursion with no guard on cloning a deep expression, so a deeper
/// one aborts the process on stack overflow; the parser itself refuses nesting by parentheses.
pub(crate) fn shallow(sql: &str, limit: usize) -> Result<(), SqlError> {
    // A statement that does not tokenise is left to the parser to refuse.
    let Ok(tokens) = Tokenizer::new(&GenericDialect {}, sql).tokenize() else {
        return Ok(());
    };
    let operators = tokens
        .iter()
        .filter(|t| match t {
            Token::Word(w) => w.keyword != Keyword::NoKeyword && w.quote_style.is_none(),
            Token::Number(..)
            | Token::SingleQuotedString(_)
            | Token::Comma
            | Token::LParen
            | Token::RParen
            | Token::Whitespace(_)
            | Token::EOF => false,
            _ => true,
        })
        .count();
    if operators > limit {
        return Err(SqlError::TooComplex { operators, limit });
    }
    Ok(())
}

/// Refuses, before it is planned, a statement naming more than `limit` tables and queries, wherever they stand (a
/// `FROM` list, a join, a subquery, a CTE), or of more than `sets` grouping sets: the planner's memory grows with the
/// square of a join list and with the grouping sets, and none of it is counted (Q-11421, Q-13044).
pub(crate) fn narrow(sql: &str, limit: usize, sets: usize) -> Result<(), SqlError> {
    // A statement that does not parse is left to the engine to refuse.
    let Ok(statements) = DFParser::parse_sql(sql) else {
        return Ok(());
    };
    let mut count = Count {
        operators: 0,
        limit,
        sets: 0,
    };
    for s in &statements {
        count.statement(s);
    }
    if count.operators > limit {
        return Err(SqlError::TooComplex {
            operators: count.operators,
            limit,
        });
    }
    if count.sets > sets {
        return Err(SqlError::TooManyGroupingSets {
            sets: count.sets,
            limit: sets,
        });
    }
    Ok(())
}

struct Count {
    /// Tables and queries.
    operators: usize,
    limit: usize,
    /// Grouping sets of every `GROUP BY` that has any.
    sets: usize,
}

impl Count {
    fn add(&mut self) -> ControlFlow<()> {
        self.operators += 1;
        if self.operators > self.limit {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    }

    fn statement(&mut self, s: &Statement) {
        let _ = match s {
            Statement::Statement(s) => s.visit(self),
            Statement::Explain(e) => {
                self.statement(&e.statement);
                ControlFlow::Continue(())
            }
            Statement::CopyTo(c) => match &c.source {
                CopyToSource::Query(q) => q.visit(self),
                CopyToSource::Relation(_) => ControlFlow::Continue(()),
            },
            _ => ControlFlow::Continue(()),
        };
    }
}

impl Visitor for Count {
    type Break = ();
    fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
        self.add()
    }
    fn pre_visit_relation(&mut self, _: &ObjectName) -> ControlFlow<()> {
        self.add()
    }
    fn pre_visit_group_by(&mut self, g: &GroupByExpr) -> ControlFlow<()> {
        self.sets = self.sets.saturating_add(grouping_sets(g).unwrap_or(0));
        ControlFlow::Continue(())
    }
}

/// `2^n`, at most `usize::MAX`.
fn subsets(n: usize) -> usize {
    u32::try_from(n)
        .ok()
        .and_then(|n| 1usize.checked_shl(n))
        .unwrap_or(usize::MAX)
}

/// The grouping sets of one `GROUP BY`: the product over its items; `None` for a plain one.
fn grouping_sets(g: &GroupByExpr) -> Option<usize> {
    let (items, modifiers): (&[Expr], _) = match g {
        GroupByExpr::All(m) => (&[], m),
        GroupByExpr::Expressions(e, m) => (e, m),
    };
    let modified = modifiers.iter().filter_map(|m| match m {
        GroupByWithModifier::Rollup => Some(items.len().saturating_add(1)),
        GroupByWithModifier::Cube => Some(subsets(items.len())),
        GroupByWithModifier::GroupingSets(e) => sets_of(e),
        GroupByWithModifier::Totals => None,
    });
    items
        .iter()
        .filter_map(sets_of)
        .chain(modified)
        .reduce(usize::saturating_mul)
}

/// The grouping sets of one item of a `GROUP BY`; `None` for an expression.
fn sets_of(e: &Expr) -> Option<usize> {
    match e {
        Expr::Cube(items) => Some(subsets(items.len())),
        Expr::Rollup(items) => Some(items.len().saturating_add(1)),
        Expr::GroupingSets(lists) => Some(lists.iter().fold(0, |n, list| {
            let nested = list.iter().filter_map(sets_of);
            n.saturating_add(nested.fold(1, usize::saturating_mul))
        })),
        Expr::Nested(e) => sets_of(e),
        _ => None,
    }
}

/// Refuses a plan holding anything but a query (Q-11281): an allow-list, so a plan kind the engine adds is refused.
pub(crate) fn queries_only(plan: &LogicalPlan) -> Result<(), SqlError> {
    let mut refused = None;
    plan.apply_with_subqueries(|p| {
        Ok(match p {
            LogicalPlan::Projection(_)
            | LogicalPlan::Filter(_)
            | LogicalPlan::Window(_)
            | LogicalPlan::Aggregate(_)
            | LogicalPlan::Sort(_)
            | LogicalPlan::Join(_)
            | LogicalPlan::AsOfJoin(_)
            | LogicalPlan::Repartition(_)
            | LogicalPlan::Union(_)
            | LogicalPlan::TableScan(_)
            | LogicalPlan::EmptyRelation(_)
            | LogicalPlan::Subquery(_)
            | LogicalPlan::SubqueryAlias(_)
            | LogicalPlan::Limit(_)
            | LogicalPlan::Values(_)
            | LogicalPlan::Explain(_)
            | LogicalPlan::Analyze(_)
            | LogicalPlan::Distinct(_)
            | LogicalPlan::Unnest(_)
            | LogicalPlan::RecursiveQuery(_)
            | LogicalPlan::MaterializedCte(_) => TreeNodeRecursion::Continue,
            other => {
                refused = Some(match other {
                    LogicalPlan::Ddl(d) => d.name().to_owned(),
                    LogicalPlan::Dml(d) => d.op.to_string(),
                    LogicalPlan::Copy(_) => "COPY".to_owned(),
                    LogicalPlan::Statement(s) => s.name().to_owned(),
                    _ => "a plan that is not a query".to_owned(),
                });
                TreeNodeRecursion::Stop
            }
        })
    })?;
    match refused {
        Some(statement) => Err(SqlError::NotAQuery { statement }),
        None => Ok(()),
    }
}
