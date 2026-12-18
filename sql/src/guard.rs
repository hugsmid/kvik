//! What a statement may be before it runs: shallow enough to plan (Q-11282) and a query (Q-11281).

use datafusion::common::tree_node::TreeNodeRecursion;
use datafusion::logical_expr::LogicalPlan;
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
