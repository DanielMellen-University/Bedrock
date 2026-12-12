//! SELECT execution over the rows of one table.
//!
//! A query runs as a short pipeline: the source rows, then the rows the
//! `WHERE` clause accepts, then the select list computed for each of them.
//! Sorting and grouping fit between the filter and the projection.

use crate::{
    ast::{Expr, Select, SelectItem},
    engine::{EngineError, QueryResult},
    eval::{EvalError, Scope, eval, is_true, to_sql},
    table::Row,
    types::Value,
};

/// The rows a query reads, with the scope that names their columns.
pub struct Source {
    pub scope: Scope,
    pub rows: Vec<Row>,
}

impl Source {
    /// The single empty row that a `SELECT` with no `FROM` runs against.
    pub fn no_table() -> Source {
        Source {
            scope: Scope::empty(),
            rows: vec![Vec::new()],
        }
    }
}

/// Refuse clauses that parse but do not run yet, before any rows are read.
pub fn check_supported(select: &Select) -> Result<(), EngineError> {
    let clause = if !select.joins.is_empty() {
        "JOIN"
    } else if !select.group_by.is_empty() || select.having.is_some() {
        "GROUP BY"
    } else if !select.order_by.is_empty() {
        "ORDER BY"
    } else if select.limit.is_some() || select.offset.is_some() {
        "LIMIT"
    } else if select.distinct {
        "SELECT DISTINCT"
    } else {
        return Ok(());
    };
    Err(EngineError::Unsupported(clause.to_string()))
}

/// Evaluate an expression once against a row of `NULL`s, so that unknown
/// columns and unsupported functions are reported even when no rows match.
pub fn check(expr: &Expr, scope: &Scope) -> Result<(), EngineError> {
    eval(expr, scope, &vec![Value::Null; scope.columns().len()])?;
    Ok(())
}

/// Whether a row passes an optional `WHERE` clause.
pub fn matches(
    where_clause: Option<&Expr>,
    scope: &Scope,
    row: &[Value],
) -> Result<bool, EngineError> {
    match where_clause {
        Some(condition) => Ok(is_true(condition, scope, row)?),
        None => Ok(true),
    }
}

/// Keep the rows a `WHERE` clause accepts.
pub fn filter(
    where_clause: Option<&Expr>,
    scope: &Scope,
    rows: Vec<Row>,
) -> Result<Vec<Row>, EngineError> {
    if let Some(condition) = where_clause {
        check(condition, scope)?;
    }
    let mut kept = Vec::new();
    for row in rows {
        if matches(where_clause, scope, &row)? {
            kept.push(row);
        }
    }
    Ok(kept)
}

/// The select list with stars expanded: a name and an expression for each
/// output column.
pub struct Projection {
    columns: Vec<(String, Expr)>,
}

impl Projection {
    pub fn new(items: &[SelectItem], scope: &Scope) -> Result<Projection, EngineError> {
        let mut columns = Vec::new();
        for item in items {
            match item {
                SelectItem::Star => {
                    if scope.columns().is_empty() {
                        return Err(EngineError::Invalid("SELECT * needs a FROM table".into()));
                    }
                    columns.extend(scope.columns().iter().map(star_column));
                }
                SelectItem::TableStar(table) => {
                    let before = columns.len();
                    columns.extend(
                        scope
                            .columns()
                            .iter()
                            .filter(|column| column.table.eq_ignore_ascii_case(table))
                            .map(star_column),
                    );
                    if columns.len() == before {
                        return Err(EvalError::NoSuchColumn(format!("{table}.*")).into());
                    }
                }
                SelectItem::Expr { expr, alias } => {
                    check(expr, scope)?;
                    let name = alias.clone().unwrap_or_else(|| to_sql(expr));
                    columns.push((name, expr.clone()));
                }
            }
        }
        Ok(Projection { columns })
    }

    /// The output column names, in order.
    pub fn names(&self) -> Vec<String> {
        self.columns.iter().map(|(name, _)| name.clone()).collect()
    }

    /// Compute the output row for one source row.
    pub fn apply(&self, scope: &Scope, row: &[Value]) -> Result<Row, EngineError> {
        self.columns
            .iter()
            .map(|(_, expr)| Ok(eval(expr, scope, row)?))
            .collect()
    }
}

fn star_column(column: &crate::eval::ScopeColumn) -> (String, Expr) {
    (
        column.name.clone(),
        Expr::Column {
            table: Some(column.table.clone()),
            name: column.name.clone(),
        },
    )
}

/// The `OFFSET` and `LIMIT` of a query: how many rows to skip, then the
/// most to keep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    pub offset: usize,
    pub limit: Option<usize>,
}

impl Window {
    /// Evaluate the `LIMIT` and `OFFSET` expressions of a query. Both must be
    /// non-negative integers that do not read any column.
    pub fn new(select: &Select) -> Result<Window, EngineError> {
        Ok(Window {
            offset: count(select.offset.as_ref(), "OFFSET")?.unwrap_or(0),
            limit: count(select.limit.as_ref(), "LIMIT")?,
        })
    }

    /// Skip the offset rows, then keep at most `limit` of the rest.
    pub fn apply(&self, rows: Vec<Row>) -> Vec<Row> {
        let rows = rows.into_iter().skip(self.offset);
        match self.limit {
            Some(limit) => rows.take(limit).collect(),
            None => rows.collect(),
        }
    }
}

fn count(expr: Option<&Expr>, clause: &str) -> Result<Option<usize>, EngineError> {
    let Some(expr) = expr else {
        return Ok(None);
    };
    match eval(expr, &Scope::empty(), &[])? {
        Value::Integer(n) if n < 0 => Err(EngineError::Invalid(format!(
            "{clause} must not be negative"
        ))),
        Value::Integer(n) => Ok(Some(usize::try_from(n).unwrap_or(usize::MAX))),
        _ => Err(EngineError::Invalid(format!("{clause} must be an integer"))),
    }
}

/// Run a supported `SELECT` over its source rows.
pub fn run(select: &Select, source: Source) -> Result<QueryResult, EngineError> {
    let projection = Projection::new(&select.items, &source.scope)?;
    let rows = filter(select.where_clause.as_ref(), &source.scope, source.rows)?;
    let rows = rows
        .iter()
        .map(|row| projection.apply(&source.scope, row))
        .collect::<Result<_, _>>()?;
    Ok(QueryResult {
        columns: projection.names(),
        rows,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ast::Statement, parser::parse_statement};

    fn select(sql: &str) -> Select {
        match parse_statement(sql).unwrap() {
            Statement::Select(select) => *select,
            other => panic!("expected a SELECT, got {other:?}"),
        }
    }

    fn int(n: i64) -> Value {
        Value::Integer(n)
    }

    fn numbered(count: i64) -> Vec<Row> {
        (0..count).map(|n| vec![int(n)]).collect()
    }

    fn firsts(rows: &[Row]) -> Vec<i64> {
        rows.iter()
            .map(|row| match row[0] {
                Value::Integer(n) => n,
                _ => panic!("not an integer"),
            })
            .collect()
    }

    #[test]
    fn window_defaults_to_every_row() {
        let window = Window::new(&select("SELECT 1")).unwrap();
        assert_eq!(
            window,
            Window {
                offset: 0,
                limit: None
            }
        );
        assert_eq!(firsts(&window.apply(numbered(4))), [0, 1, 2, 3]);
    }

    #[test]
    fn window_limits_and_skips() {
        let limited = Window::new(&select("SELECT 1 LIMIT 2")).unwrap();
        assert_eq!(firsts(&limited.apply(numbered(5))), [0, 1]);
        let skipped = Window::new(&select("SELECT 1 LIMIT 2 OFFSET 3")).unwrap();
        assert_eq!(firsts(&skipped.apply(numbered(5))), [3, 4]);
        let only_offset = Window::new(&select("SELECT 1 OFFSET 4")).unwrap();
        assert_eq!(firsts(&only_offset.apply(numbered(5))), [4]);
    }

    #[test]
    fn window_edges_are_empty_or_whole() {
        let zero = Window::new(&select("SELECT 1 LIMIT 0")).unwrap();
        assert!(zero.apply(numbered(3)).is_empty());
        let large = Window::new(&select("SELECT 1 LIMIT 100")).unwrap();
        assert_eq!(large.apply(numbered(3)).len(), 3);
        let past = Window::new(&select("SELECT 1 LIMIT 5 OFFSET 9")).unwrap();
        assert!(past.apply(numbered(3)).is_empty());
        assert!(large.apply(Vec::new()).is_empty());
    }

    #[test]
    fn window_accepts_constant_expressions() {
        let window = Window::new(&select("SELECT 1 LIMIT 1 + 2 OFFSET 2 * 2")).unwrap();
        assert_eq!(
            window,
            Window {
                offset: 4,
                limit: Some(3)
            }
        );
    }

    #[test]
    fn window_rejects_bad_counts() {
        for sql in [
            "SELECT 1 LIMIT -1",
            "SELECT 1 LIMIT 1 OFFSET -2",
            "SELECT 1 LIMIT 1.5",
            "SELECT 1 LIMIT 'ten'",
            "SELECT 1 LIMIT NULL",
            "SELECT 1 OFFSET 2.0",
        ] {
            assert!(
                matches!(Window::new(&select(sql)), Err(EngineError::Invalid(_))),
                "{sql}"
            );
        }
        assert!(matches!(
            Window::new(&select("SELECT 1 LIMIT nope")),
            Err(EngineError::Eval(EvalError::NoSuchColumn(_)))
        ));
    }
}
