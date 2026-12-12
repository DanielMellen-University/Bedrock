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
