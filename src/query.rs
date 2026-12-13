//! SELECT execution over the rows a query reads.
//!
//! A query runs as a short pipeline: the source rows (one table, or several
//! joined by [`crate::join`]), then the rows the
//! `WHERE` clause accepts, then the select list computed for each of them.
//! Rows are sorted as they are projected, and `OFFSET` and `LIMIT` then cut
//! the sorted rows.
//!
//! A query with aggregate functions, `GROUP BY` or `HAVING` takes the
//! grouped path instead: the filtered rows are split into groups, each
//! aggregate is folded over its group, and one output row is computed per
//! group from the group's key columns and aggregate values.

use std::cmp::Ordering;

use crate::{
    aggregate::{Accumulator, Call, contains_aggregate, find_aggregate, is_aggregate_call},
    ast::{Expr, Literal, OrderBy, Select, SelectItem},
    engine::{EngineError, QueryResult},
    eval::{EvalError, Scope, ScopeColumn, eval, is_true, to_sql},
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

/// Refuse queries that cannot run, before any rows are read: clauses that
/// parse but do not run yet, a join with no `FROM` table, and two tables
/// under one name.
pub fn check_supported(select: &Select) -> Result<(), EngineError> {
    if select.distinct {
        return Err(EngineError::Unsupported("SELECT DISTINCT".to_string()));
    }
    let Some(from) = &select.from else {
        if select.joins.is_empty() {
            return Ok(());
        }
        return Err(EngineError::Invalid("JOIN needs a FROM table".into()));
    };
    let mut names: Vec<&str> = vec![from.effective_name()];
    for join in &select.joins {
        let name = join.table.effective_name();
        if names.iter().any(|seen| seen.eq_ignore_ascii_case(name)) {
            return Err(EngineError::Invalid(format!(
                "table name {name} is used more than once; give one an alias"
            )));
        }
        names.push(name);
    }
    Ok(())
}

/// Evaluate an expression once against a row of `NULL`s, so that unknown
/// columns and unsupported functions are reported even when no rows match.
pub fn check(expr: &Expr, scope: &Scope) -> Result<(), EngineError> {
    if let Some(Expr::Function { name, .. }) = find_aggregate(expr) {
        return Err(EvalError::MisusedAggregate(name.to_ascii_uppercase()).into());
    }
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
        let projection = Projection::expand(items, scope)?;
        for (_, expr) in &projection.columns {
            check(expr, scope)?;
        }
        Ok(projection)
    }

    /// Expand the stars in a select list and name each output column,
    /// without checking the expressions.
    pub fn expand(items: &[SelectItem], scope: &Scope) -> Result<Projection, EngineError> {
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
                    let name = alias.clone().unwrap_or_else(|| to_sql(expr));
                    columns.push((name, expr.clone()));
                }
            }
        }
        Ok(Projection { columns })
    }

    /// The output columns, in order: each name and its expression.
    pub fn columns(&self) -> &[(String, Expr)] {
        &self.columns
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

impl Projection {
    /// Compute the output rows for `rows`, ordered by `keys`. Rows that tie
    /// on every key keep their source order.
    pub fn apply_sorted(
        &self,
        keys: &[SortKey],
        scope: &Scope,
        rows: &[Row],
    ) -> Result<Vec<Row>, EngineError> {
        let mut keyed = Vec::with_capacity(rows.len());
        for row in rows {
            let output = self.apply(scope, row)?;
            let values = keys
                .iter()
                .map(|key| match &key.source {
                    KeySource::Output(index) => Ok(output[*index].clone()),
                    KeySource::Expr(expr) => Ok(eval(expr, scope, row)?),
                })
                .collect::<Result<Vec<_>, EngineError>>()?;
            keyed.push((values, output));
        }
        Ok(sort_keyed(keys, keyed))
    }

    /// Turn the `ORDER BY` terms of a query into sort keys.
    ///
    /// A bare name that matches an output column name or alias sorts by that
    /// column, an integer literal sorts by the output column at that
    /// 1-based position, and anything else is an expression over the source
    /// row. Unknown columns are reported even when no rows match.
    pub fn sort_keys(
        &self,
        order_by: &[OrderBy],
        scope: &Scope,
    ) -> Result<Vec<SortKey>, EngineError> {
        self.sort_keys_with(order_by, |expr| {
            check(expr, scope)?;
            Ok(KeySource::Expr(expr.clone()))
        })
    }

    /// Like `sort_keys`, but `source_key` decides how a term that is not an
    /// output column is evaluated.
    pub fn sort_keys_with(
        &self,
        order_by: &[OrderBy],
        mut source_key: impl FnMut(&Expr) -> Result<KeySource, EngineError>,
    ) -> Result<Vec<SortKey>, EngineError> {
        order_by
            .iter()
            .map(|term| {
                let source = match &term.expr {
                    Expr::Literal(Literal::Integer(position)) => {
                        let index = usize::try_from(*position)
                            .ok()
                            .and_then(|position| position.checked_sub(1))
                            .filter(|index| *index < self.columns.len());
                        KeySource::Output(index.ok_or_else(|| {
                            EngineError::Invalid(format!(
                                "ORDER BY position {position} is not in the select list"
                            ))
                        })?)
                    }
                    Expr::Column { table: None, name } => {
                        match self
                            .columns
                            .iter()
                            .position(|(output, _)| output.eq_ignore_ascii_case(name))
                        {
                            Some(index) => KeySource::Output(index),
                            None => source_key(&term.expr)?,
                        }
                    }
                    expr => source_key(expr)?,
                };
                Ok(SortKey {
                    source,
                    descending: term.descending,
                })
            })
            .collect()
    }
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

/// Where the value of one `ORDER BY` term comes from.
#[derive(Debug, Clone, PartialEq)]
pub enum KeySource {
    /// The output column at this position.
    Output(usize),
    /// An expression over the source row.
    Expr(Expr),
}

/// One resolved `ORDER BY` term.
#[derive(Debug, Clone, PartialEq)]
pub struct SortKey {
    pub source: KeySource,
    pub descending: bool,
}

/// Sort output rows by their sort values. Rows that tie on every key keep
/// their order.
fn sort_keyed(keys: &[SortKey], mut keyed: Vec<(Vec<Value>, Row)>) -> Vec<Row> {
    keyed.sort_by(|a, b| compare_keys(keys, &a.0, &b.0));
    keyed.into_iter().map(|(_, output)| output).collect()
}

/// Compare two rows of sort values, one value per key. Each key uses the
/// total order of `Value::compare`, so `NULL` comes first when ascending and
/// last when descending. Rows that tie on every key compare equal.
pub fn compare_keys(keys: &[SortKey], a: &[Value], b: &[Value]) -> Ordering {
    for (key, (left, right)) in keys.iter().zip(a.iter().zip(b)) {
        let order = left.compare(right);
        let order = if key.descending {
            order.reverse()
        } else {
            order
        };
        if order != Ordering::Equal {
            return order;
        }
    }
    Ordering::Equal
}

/// Whether a query folds its rows into groups: it has an aggregate in its
/// select list or `ORDER BY`, or it has `GROUP BY` or `HAVING`.
pub fn is_grouped(select: &Select) -> bool {
    !select.group_by.is_empty()
        || select.having.is_some()
        || select
            .items
            .iter()
            .any(|item| matches!(item, SelectItem::Expr { expr, .. } if contains_aggregate(expr)))
        || select
            .order_by
            .iter()
            .any(|term| contains_aggregate(&term.expr))
}

/// The scope table that names aggregate results in a group's row.
const AGGREGATE_TABLE: &str = "$aggregate";

/// A source column written the way the scope names it, so that two spellings
/// of one column compare equal. A bare name that is not a column may be a
/// select-list alias; `aliases` holds those. Function names become upper case.
fn canonical(expr: &Expr, scope: &Scope, aliases: &[(String, Expr)]) -> Result<Expr, EngineError> {
    match expr {
        Expr::Column { table, name } => match scope.resolve(table.as_deref(), name) {
            Ok(index) => {
                let column = &scope.columns()[index];
                Ok(Expr::Column {
                    table: Some(column.table.clone()),
                    name: column.name.clone(),
                })
            }
            Err(EvalError::NoSuchColumn(missing)) if table.is_none() => {
                match aliases
                    .iter()
                    .find(|(alias, _)| alias.eq_ignore_ascii_case(name))
                {
                    Some((_, target)) => canonical(target, scope, &[]),
                    None => Err(EvalError::NoSuchColumn(missing).into()),
                }
            }
            Err(error) => Err(error.into()),
        },
        _ => match expr.map_children(&mut |child| canonical(child, scope, aliases))? {
            Expr::Function {
                name,
                args,
                distinct,
                star,
            } => Ok(Expr::Function {
                name: name.to_ascii_uppercase(),
                args,
                distinct,
                star,
            }),
            other => Ok(other),
        },
    }
}

/// The part of a grouped query that does not depend on the rows: the
/// aggregate calls, and the select list, `HAVING` and `ORDER BY` rewritten
/// to read aggregate results from extra columns of a group's row.
struct GroupPlan {
    calls: Vec<Call>,
    having: Option<Expr>,
    /// The source columns, then one column per aggregate call.
    scope: Scope,
    outputs: Vec<Expr>,
    order: Vec<SortKey>,
}

/// Collects the aggregate calls of a query while rewriting its expressions.
struct Rewriter<'a> {
    keys: &'a [Expr],
    calls: Vec<Call>,
}

impl Rewriter<'_> {
    /// Replace each aggregate call with a reference to its result column.
    /// Outside aggregates, a source column is only allowed where it is part
    /// of a grouping expression.
    fn rewrite(&mut self, expr: &Expr) -> Result<Expr, EngineError> {
        if self.keys.contains(expr) {
            return Ok(expr.clone());
        }
        if is_aggregate_call(expr) {
            let call = Call::from_expr(expr)?;
            let index = match self.calls.iter().position(|known| *known == call) {
                Some(index) => index,
                None => {
                    self.calls.push(call);
                    self.calls.len() - 1
                }
            };
            return Ok(Expr::Column {
                table: Some(AGGREGATE_TABLE.to_string()),
                name: index.to_string(),
            });
        }
        if let Expr::Column { name, .. } = expr {
            return Err(EngineError::Invalid(format!(
                "column {name} must appear in the GROUP BY clause or be used in an aggregate function"
            )));
        }
        expr.map_children(&mut |child| self.rewrite(child))
    }
}

impl GroupPlan {
    fn new(
        select: &Select,
        projection: &Projection,
        scope: &Scope,
        keys: &[Expr],
    ) -> Result<GroupPlan, EngineError> {
        let aliases = projection.columns();
        let mut rewriter = Rewriter {
            keys,
            calls: Vec::new(),
        };
        let mut rewrite = |expr: &Expr| -> Result<Expr, EngineError> {
            rewriter.rewrite(&canonical(expr, scope, aliases)?)
        };
        let outputs = aliases
            .iter()
            .map(|(_, expr)| rewrite(expr))
            .collect::<Result<Vec<_>, _>>()?;
        let having = select.having.as_ref().map(&mut rewrite).transpose()?;
        let order = projection
            .sort_keys_with(&select.order_by, |expr| Ok(KeySource::Expr(rewrite(expr)?)))?;
        let calls = rewriter.calls;
        let extra = (0..calls.len()).map(|index| ScopeColumn {
            table: AGGREGATE_TABLE.to_string(),
            name: index.to_string(),
        });
        let scope = scope.extended(extra);
        let sort_exprs = order.iter().filter_map(|key| match &key.source {
            KeySource::Expr(expr) => Some(expr),
            KeySource::Output(_) => None,
        });
        for expr in outputs.iter().chain(&having).chain(sort_exprs) {
            check(expr, &scope)?;
        }
        Ok(GroupPlan {
            calls,
            having,
            scope,
            outputs,
            order,
        })
    }

    /// Fold every aggregate over one group of source rows.
    fn aggregate(&self, source: &Scope, group: &[Row]) -> Result<Vec<Value>, EngineError> {
        let mut accumulators: Vec<Accumulator> = self.calls.iter().map(Accumulator::new).collect();
        for row in group {
            for (call, accumulator) in self.calls.iter().zip(&mut accumulators) {
                let value = match &call.arg {
                    Some(arg) => eval(arg, source, row)?,
                    None => Value::Null,
                };
                accumulator.add(&value)?;
            }
        }
        accumulators
            .into_iter()
            .map(|accumulator| Ok(accumulator.finish()?))
            .collect()
    }

    /// The output row and sort values for one group, or `None` when
    /// `HAVING` rejects the group.
    fn row_for(
        &self,
        source: &Scope,
        group: &[Row],
    ) -> Result<Option<(Vec<Value>, Row)>, EngineError> {
        let mut row = match group.first() {
            Some(first) => first.clone(),
            None => vec![Value::Null; source.columns().len()],
        };
        row.extend(self.aggregate(source, group)?);
        if let Some(having) = &self.having
            && !is_true(having, &self.scope, &row)?
        {
            return Ok(None);
        }
        let output = self
            .outputs
            .iter()
            .map(|expr| Ok(eval(expr, &self.scope, &row)?))
            .collect::<Result<Row, EngineError>>()?;
        let sort = self
            .order
            .iter()
            .map(|key| match &key.source {
                KeySource::Output(index) => Ok(output[*index].clone()),
                KeySource::Expr(expr) => Ok(eval(expr, &self.scope, &row)?),
            })
            .collect::<Result<Vec<_>, EngineError>>()?;
        Ok(Some((sort, output)))
    }
}

/// The grouping expressions of a query, in canonical form. A term may be
/// the 1-based position of an output column or a select-list alias.
fn group_keys(
    select: &Select,
    projection: &Projection,
    scope: &Scope,
) -> Result<Vec<Expr>, EngineError> {
    let outputs = projection.columns();
    select
        .group_by
        .iter()
        .map(|term| {
            let term = match term {
                Expr::Literal(Literal::Integer(position)) => {
                    let index = usize::try_from(*position)
                        .ok()
                        .and_then(|position| position.checked_sub(1))
                        .filter(|index| *index < outputs.len());
                    let index = index.ok_or_else(|| {
                        EngineError::Invalid(format!(
                            "GROUP BY position {position} is not in the select list"
                        ))
                    })?;
                    &outputs[index].1
                }
                term => term,
            };
            let key = canonical(term, scope, outputs)?;
            check(&key, scope)?;
            Ok(key)
        })
        .collect()
}

/// Compare two rows of group key values, one value per key.
fn compare_values(a: &[Value], b: &[Value]) -> Ordering {
    a.iter()
        .zip(b)
        .map(|(left, right)| left.compare(right))
        .find(|order| *order != Ordering::Equal)
        .unwrap_or(Ordering::Equal)
}

/// Split rows into groups of equal key values. `NULL` keys are equal to each
/// other. Groups come out in key order and keep their rows in source order.
/// With no keys the rows form one group, even when there are none.
fn split_groups(
    keys: &[Expr],
    scope: &Scope,
    rows: Vec<Row>,
) -> Result<Vec<Vec<Row>>, EngineError> {
    if keys.is_empty() {
        return Ok(vec![rows]);
    }
    let mut keyed = rows
        .into_iter()
        .map(|row| {
            let key = keys
                .iter()
                .map(|key| Ok(eval(key, scope, &row)?))
                .collect::<Result<Vec<_>, EngineError>>()?;
            Ok((key, row))
        })
        .collect::<Result<Vec<_>, EngineError>>()?;
    keyed.sort_by(|a, b| compare_values(&a.0, &b.0));
    let mut groups: Vec<(Vec<Value>, Vec<Row>)> = Vec::new();
    for (key, row) in keyed {
        match groups.last_mut() {
            Some((last, rows)) if compare_values(last, &key) == Ordering::Equal => rows.push(row),
            _ => groups.push((key, vec![row])),
        }
    }
    Ok(groups.into_iter().map(|(_, rows)| rows).collect())
}

fn run_grouped(select: &Select, source: Source) -> Result<QueryResult, EngineError> {
    let projection = Projection::expand(&select.items, &source.scope)?;
    let keys = group_keys(select, &projection, &source.scope)?;
    let plan = GroupPlan::new(select, &projection, &source.scope, &keys)?;
    let window = Window::new(select)?;
    let rows = filter(select.where_clause.as_ref(), &source.scope, source.rows)?;
    let mut keyed = Vec::new();
    for group in split_groups(&keys, &source.scope, rows)? {
        keyed.extend(plan.row_for(&source.scope, &group)?);
    }
    let rows = sort_keyed(&plan.order, keyed);
    Ok(QueryResult {
        columns: projection.names(),
        rows: window.apply(rows),
    })
}

/// Run a supported `SELECT` over its source rows.
pub fn run(select: &Select, source: Source) -> Result<QueryResult, EngineError> {
    if is_grouped(select) {
        return run_grouped(select, source);
    }
    let projection = Projection::new(&select.items, &source.scope)?;
    let keys = projection.sort_keys(&select.order_by, &source.scope)?;
    let window = Window::new(select)?;
    let rows = filter(select.where_clause.as_ref(), &source.scope, source.rows)?;
    let rows = projection.apply_sorted(&keys, &source.scope, &rows)?;
    Ok(QueryResult {
        columns: projection.names(),
        rows: window.apply(rows),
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
    fn key(position: usize, descending: bool) -> SortKey {
        SortKey {
            source: KeySource::Output(position),
            descending,
        }
    }

    fn text(s: &str) -> Value {
        Value::Text(s.to_string())
    }

    #[test]
    fn keys_order_every_type_with_null_first() {
        let keys = [key(0, false)];
        let ladder = [
            vec![Value::Null],
            vec![int(-5)],
            vec![Value::Real(0.5)],
            vec![int(1)],
            vec![text("a")],
            vec![text("b")],
            vec![Value::Blob(vec![0])],
        ];
        for pair in ladder.windows(2) {
            assert_eq!(compare_keys(&keys, &pair[0], &pair[1]), Ordering::Less);
            assert_eq!(compare_keys(&keys, &pair[1], &pair[0]), Ordering::Greater);
        }
    }

    #[test]
    fn descending_keys_reverse_the_order_and_put_null_last() {
        let keys = [key(0, true)];
        assert_eq!(
            compare_keys(&keys, &[Value::Null], &[int(1)]),
            Ordering::Greater
        );
        assert_eq!(compare_keys(&keys, &[int(2)], &[int(1)]), Ordering::Less);
    }

    #[test]
    fn later_keys_break_ties_and_full_ties_are_equal() {
        let keys = [key(0, false), key(1, true)];
        assert_eq!(
            compare_keys(&keys, &[int(1), int(5)], &[int(1), int(9)]),
            Ordering::Greater
        );
        assert_eq!(
            compare_keys(&keys, &[int(1), int(5)], &[int(2), int(0)]),
            Ordering::Less
        );
        assert_eq!(
            compare_keys(&keys, &[int(1), int(5)], &[int(1), int(5)]),
            Ordering::Equal
        );
    }
    fn keys(sql: &str) -> Result<Vec<SortKey>, EngineError> {
        let select = select(sql);
        let scope = Scope::for_table("t", ["id", "name", "score"]);
        let projection = Projection::new(&select.items, &scope)?;
        projection.sort_keys(&select.order_by, &scope)
    }

    fn column(table: Option<&str>, name: &str) -> Expr {
        Expr::Column {
            table: table.map(str::to_string),
            name: name.to_string(),
        }
    }

    #[test]
    fn names_and_aliases_sort_by_the_output_column() {
        let found = keys("SELECT name, score AS s FROM t ORDER BY s DESC, NAME").unwrap();
        assert_eq!(
            found,
            [
                SortKey {
                    source: KeySource::Output(1),
                    descending: true
                },
                SortKey {
                    source: KeySource::Output(0),
                    descending: false
                },
            ]
        );
    }

    #[test]
    fn an_alias_wins_over_a_source_column_of_the_same_name() {
        let found = keys("SELECT -id AS name FROM t ORDER BY name").unwrap();
        assert_eq!(found[0].source, KeySource::Output(0));
    }

    #[test]
    fn positions_count_from_one() {
        let found = keys("SELECT id, name FROM t ORDER BY 2, 1 DESC").unwrap();
        assert_eq!(found[0].source, KeySource::Output(1));
        assert_eq!(found[1].source, KeySource::Output(0));
        for sql in ["SELECT id FROM t ORDER BY 0", "SELECT id FROM t ORDER BY 2"] {
            assert!(matches!(keys(sql), Err(EngineError::Invalid(_))), "{sql}");
        }
    }

    #[test]
    fn other_terms_read_the_source_row() {
        let found = keys("SELECT id FROM t ORDER BY score, t.name, id + 1").unwrap();
        assert_eq!(found[0].source, KeySource::Expr(column(None, "score")));
        assert_eq!(found[1].source, KeySource::Expr(column(Some("t"), "name")));
        assert!(matches!(
            found[2].source,
            KeySource::Expr(Expr::Binary { .. })
        ));
    }

    #[test]
    fn unknown_columns_are_reported() {
        assert!(matches!(
            keys("SELECT id FROM t ORDER BY nope"),
            Err(EngineError::Eval(EvalError::NoSuchColumn(_)))
        ));
        assert!(matches!(
            keys("SELECT id FROM t ORDER BY nope + 1"),
            Err(EngineError::Eval(EvalError::NoSuchColumn(_)))
        ));
    }
    fn sorted(sql: &str, rows: &[Row]) -> Vec<Row> {
        let select = select(sql);
        let scope = Scope::for_table("t", ["id", "name", "score"]);
        let projection = Projection::new(&select.items, &scope).unwrap();
        let keys = projection.sort_keys(&select.order_by, &scope).unwrap();
        projection.apply_sorted(&keys, &scope, rows).unwrap()
    }

    fn people() -> Vec<Row> {
        vec![
            vec![int(1), text("Ada"), int(30)],
            vec![int(2), text("Grace"), Value::Null],
            vec![int(3), text("Linus"), int(30)],
            vec![int(4), text("Barbara"), int(10)],
        ]
    }

    fn ids(rows: &[Row]) -> Vec<i64> {
        firsts(rows)
    }

    #[test]
    fn rows_sort_by_one_key_in_either_direction() {
        let up = sorted("SELECT id, score FROM t ORDER BY score", &people());
        assert_eq!(ids(&up), [2, 4, 1, 3]);
        let down = sorted("SELECT id, score FROM t ORDER BY score DESC", &people());
        assert_eq!(ids(&down), [1, 3, 4, 2]);
    }

    #[test]
    fn ties_keep_source_order_and_later_keys_break_them() {
        let by_score = sorted("SELECT id FROM t ORDER BY score", &people());
        assert_eq!(ids(&by_score), [2, 4, 1, 3]);
        let then_name = sorted("SELECT id FROM t ORDER BY score DESC, name DESC", &people());
        assert_eq!(ids(&then_name), [3, 1, 4, 2]);
    }

    #[test]
    fn rows_sort_by_expressions_and_unselected_columns() {
        let by_name = sorted("SELECT id FROM t ORDER BY name", &people());
        assert_eq!(ids(&by_name), [1, 4, 2, 3]);
        let by_math = sorted("SELECT id FROM t ORDER BY 100 - id * 10", &people());
        assert_eq!(ids(&by_math), [4, 3, 2, 1]);
    }

    #[test]
    fn no_order_by_keeps_source_order() {
        let rows = sorted("SELECT id FROM t", &people());
        assert_eq!(ids(&rows), [1, 2, 3, 4]);
    }

    fn real(n: f64) -> Value {
        Value::Real(n)
    }

    fn run_on(sql: &str, rows: Vec<Row>) -> Result<QueryResult, EngineError> {
        let source = Source {
            scope: Scope::for_table("t", ["id", "g", "x"]),
            rows,
        };
        run(&select(sql), source)
    }

    /// Ids 1 to 5 with a group name and a nullable number.
    fn scores() -> Vec<Row> {
        vec![
            vec![int(1), text("a"), int(10)],
            vec![int(2), text("a"), Value::Null],
            vec![int(3), text("b"), int(5)],
            vec![int(4), text("b"), int(7)],
            vec![int(5), Value::Null, Value::Null],
        ]
    }

    fn only_row(sql: &str, rows: Vec<Row>) -> Row {
        let mut result = run_on(sql, rows).unwrap().rows;
        assert_eq!(result.len(), 1, "{sql}");
        result.remove(0)
    }

    #[test]
    fn whole_table_aggregates_give_one_row() {
        let row = only_row(
            "SELECT COUNT(*), COUNT(x), SUM(x), AVG(x), MIN(x), MAX(x) FROM t",
            scores(),
        );
        assert_eq!(
            row,
            [int(5), int(3), int(22), real(22.0 / 3.0), int(5), int(10)]
        );
    }

    #[test]
    fn whole_table_aggregates_over_no_rows() {
        let row = only_row(
            "SELECT COUNT(*), COUNT(x), SUM(x), AVG(x), MIN(x), MAX(x) FROM t",
            Vec::new(),
        );
        let null = Value::Null;
        assert_eq!(
            row,
            [
                int(0),
                int(0),
                null.clone(),
                null.clone(),
                null.clone(),
                null
            ]
        );
        let filtered = only_row("SELECT COUNT(*), SUM(x) FROM t WHERE id > 99", scores());
        assert_eq!(filtered, [int(0), Value::Null]);
    }

    #[test]
    fn all_null_columns_aggregate_to_null_and_zero() {
        let rows = vec![
            vec![int(1), Value::Null, Value::Null],
            vec![int(2), Value::Null, Value::Null],
        ];
        let row = only_row(
            "SELECT COUNT(*), COUNT(x), SUM(x), AVG(x), MIN(x), MAX(x) FROM t",
            rows,
        );
        let null = Value::Null;
        assert_eq!(
            row,
            [
                int(2),
                int(0),
                null.clone(),
                null.clone(),
                null.clone(),
                null
            ]
        );
    }

    #[test]
    fn aggregates_read_the_rows_where_accepts() {
        let row = only_row("SELECT COUNT(*), SUM(x) FROM t WHERE g = 'b'", scores());
        assert_eq!(row, [int(2), int(12)]);
    }

    #[test]
    fn aggregates_combine_with_arithmetic_and_constants() {
        let row = only_row(
            "SELECT SUM(x) / COUNT(x), COUNT(*) + 1, 'n=' || COUNT(*), SUM(x + id) FROM t",
            scores(),
        );
        assert_eq!(row, [int(7), int(6), text("n=5"), int(30)]);
    }

    #[test]
    fn repeated_aggregates_and_distinct_calls_work() {
        let rows = vec![
            vec![int(1), text("a"), int(2)],
            vec![int(2), text("a"), int(2)],
            vec![int(3), text("a"), int(3)],
        ];
        let row = only_row(
            "SELECT COUNT(DISTINCT x), COUNT(x), SUM(DISTINCT x), SUM(x), count(x) FROM t",
            rows,
        );
        assert_eq!(row, [int(2), int(3), int(5), int(7), int(3)]);
    }

    #[test]
    fn aggregates_work_without_a_table() {
        let result = run(&select("SELECT COUNT(*), MAX(2 + 3)"), Source::no_table()).unwrap();
        assert_eq!(result.rows, [vec![int(1), int(5)]]);
    }

    #[test]
    fn result_columns_are_named_by_alias_or_call() {
        let result = run_on("SELECT COUNT(*) AS n, sum(x) FROM t", scores()).unwrap();
        assert_eq!(result.columns, ["n", "sum(x)"]);
    }

    #[test]
    fn order_by_and_limit_apply_to_the_aggregate_row() {
        let rows = |sql| run_on(sql, scores()).unwrap().rows;
        assert_eq!(
            rows("SELECT COUNT(*) FROM t ORDER BY COUNT(*) LIMIT 1").len(),
            1
        );
        assert!(rows("SELECT COUNT(*) FROM t LIMIT 0").is_empty());
        assert!(rows("SELECT COUNT(*) FROM t OFFSET 1").is_empty());
    }

    #[test]
    fn misused_aggregates_are_refused() {
        for sql in [
            "SELECT id FROM t WHERE COUNT(*) > 1",
            "SELECT SUM(COUNT(x)) FROM t",
            "SELECT MAX(x + MIN(id)) FROM t",
            "SELECT COUNT(*) FROM t WHERE false AND SUM(x) > 0",
        ] {
            assert!(
                matches!(
                    run_on(sql, Vec::new()),
                    Err(EngineError::Eval(EvalError::MisusedAggregate(_)))
                ),
                "{sql}"
            );
        }
    }

    #[test]
    fn plain_columns_next_to_aggregates_need_grouping() {
        for sql in [
            "SELECT id, COUNT(*) FROM t",
            "SELECT COUNT(*) + id FROM t",
            "SELECT COUNT(*) FROM t ORDER BY id",
            "SELECT * , COUNT(*) FROM t",
        ] {
            assert!(
                matches!(run_on(sql, Vec::new()), Err(EngineError::Invalid(_))),
                "{sql}"
            );
        }
    }

    #[test]
    fn bad_aggregate_arguments_are_reported_even_without_rows() {
        assert!(matches!(
            run_on("SELECT SUM(nope) FROM t", Vec::new()),
            Err(EngineError::Eval(EvalError::NoSuchColumn(_)))
        ));
        assert!(matches!(
            run_on("SELECT SUM(*) FROM t", Vec::new()),
            Err(EngineError::Invalid(_))
        ));
        assert!(matches!(
            run_on("SELECT SUM(g) FROM t", scores()),
            Err(EngineError::Eval(EvalError::TypeMismatch(_)))
        ));
    }

    fn all(sql: &str) -> Vec<Row> {
        run_on(sql, scores()).unwrap().rows
    }

    #[test]
    fn group_by_gives_one_row_per_key_in_key_order() {
        let rows =
            all("SELECT g, COUNT(*), COUNT(x), SUM(x), AVG(x), MIN(x), MAX(x) FROM t GROUP BY g");
        assert_eq!(
            rows,
            [
                vec![
                    Value::Null,
                    int(1),
                    int(0),
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null
                ],
                vec![
                    text("a"),
                    int(2),
                    int(1),
                    int(10),
                    real(10.0),
                    int(10),
                    int(10)
                ],
                vec![
                    text("b"),
                    int(2),
                    int(2),
                    int(12),
                    real(6.0),
                    int(5),
                    int(7)
                ],
            ]
        );
    }

    #[test]
    fn null_keys_share_one_group() {
        let mut rows = scores();
        rows.push(vec![int(6), Value::Null, int(1)]);
        let result = run_on("SELECT g, COUNT(*) FROM t GROUP BY g", rows)
            .unwrap()
            .rows;
        assert_eq!(result[0], [Value::Null, int(2)]);
        assert_eq!(result.len(), 3);
    }

    #[test]
    fn group_by_over_no_rows_gives_no_rows() {
        let result = run_on("SELECT g, COUNT(*) FROM t GROUP BY g", Vec::new()).unwrap();
        assert_eq!(result.columns, ["g", "COUNT(*)"]);
        assert!(result.rows.is_empty());
        assert!(all("SELECT g, COUNT(*) FROM t WHERE id > 99 GROUP BY g").is_empty());
    }

    #[test]
    fn having_keeps_the_groups_it_accepts() {
        let rows = all("SELECT g, SUM(x) FROM t GROUP BY g HAVING COUNT(x) > 1");
        assert_eq!(rows, [vec![text("b"), int(12)]]);
        let rows = all("SELECT g FROM t GROUP BY g HAVING g IS NOT NULL AND MAX(x) >= 10");
        assert_eq!(rows, [vec![text("a")]]);
    }

    #[test]
    fn having_without_group_by_treats_the_table_as_one_group() {
        assert_eq!(
            all("SELECT COUNT(*) FROM t HAVING COUNT(*) > 4"),
            [vec![int(5)]]
        );
        assert!(all("SELECT COUNT(*) FROM t HAVING COUNT(*) > 5").is_empty());
    }

    #[test]
    fn group_by_accepts_expressions_aliases_and_positions() {
        let by_expr = all("SELECT id % 2, COUNT(*) FROM t GROUP BY id % 2");
        assert_eq!(by_expr, [vec![int(0), int(2)], vec![int(1), int(3)]]);
        let by_alias = all("SELECT id % 2 AS odd, COUNT(*) FROM t GROUP BY odd");
        assert_eq!(by_alias, by_expr);
        let by_position = all("SELECT id % 2, COUNT(*) FROM t GROUP BY 1");
        assert_eq!(by_position, by_expr);
    }

    #[test]
    fn group_by_several_keys() {
        let rows = vec![
            vec![int(1), text("a"), int(1)],
            vec![int(2), text("a"), int(2)],
            vec![int(3), text("a"), int(1)],
            vec![int(4), text("b"), int(1)],
        ];
        let result = run_on("SELECT g, x, COUNT(*) FROM t GROUP BY g, x", rows)
            .unwrap()
            .rows;
        assert_eq!(
            result,
            [
                vec![text("a"), int(1), int(2)],
                vec![text("a"), int(2), int(1)],
                vec![text("b"), int(1), int(1)],
            ]
        );
    }

    #[test]
    fn grouped_rows_order_and_cut_by_aggregates() {
        let rows = all(
            "SELECT g, COUNT(x) AS n FROM t WHERE g IS NOT NULL GROUP BY g ORDER BY n DESC, g DESC LIMIT 1",
        );
        assert_eq!(rows, [vec![text("b"), int(2)]]);
        let rows = all("SELECT g FROM t GROUP BY g ORDER BY SUM(x) DESC");
        assert_eq!(rows, [vec![text("b")], vec![text("a")], vec![Value::Null]]);
        let rows = all("SELECT g FROM t GROUP BY g ORDER BY g LIMIT 1 OFFSET 1");
        assert_eq!(rows, [vec![text("a")]]);
    }

    #[test]
    fn grouped_expressions_mix_keys_and_aggregates() {
        let rows =
            all("SELECT g || '!', SUM(x) / COUNT(x), COUNT(*) + 1 FROM t WHERE g = 'b' GROUP BY g");
        assert_eq!(rows, [vec![text("b!"), int(6), int(3)]]);
    }

    #[test]
    fn grouping_errors_are_reported() {
        for sql in [
            "SELECT g, x FROM t GROUP BY g",
            "SELECT g FROM t GROUP BY g HAVING x > 1",
            "SELECT g FROM t GROUP BY g ORDER BY x",
            "SELECT * FROM t GROUP BY g",
            "SELECT g FROM t GROUP BY 4",
            "SELECT g FROM t GROUP BY 0",
        ] {
            assert!(
                matches!(run_on(sql, scores()), Err(EngineError::Invalid(_))),
                "{sql}"
            );
        }
        for sql in [
            "SELECT g FROM t GROUP BY COUNT(*)",
            "SELECT COUNT(*) AS n FROM t GROUP BY n",
        ] {
            assert!(
                matches!(
                    run_on(sql, scores()),
                    Err(EngineError::Eval(EvalError::MisusedAggregate(_)))
                ),
                "{sql}"
            );
        }
        assert!(matches!(
            run_on("SELECT g FROM t GROUP BY nope", Vec::new()),
            Err(EngineError::Eval(EvalError::NoSuchColumn(_)))
        ));
    }
}
