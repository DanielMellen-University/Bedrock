//! Expression evaluation.
//!
//! SQL uses three-valued logic. A comparison with `NULL` is unknown, and
//! unknown is written as `NULL`. True and false are the integers 1 and 0. A
//! `WHERE` clause keeps a row only when its condition is true, so unknown
//! drops the row the same way false does.

use std::{cmp::Ordering, fmt};

use crate::{
    aggregate::is_aggregate_name,
    ast::{BinaryOp, Expr, Literal, UnaryOp},
    types::Value,
};

/// Why an expression could not be evaluated.
#[derive(Debug, Clone, PartialEq)]
pub enum EvalError {
    NoSuchColumn(String),
    AmbiguousColumn(String),
    /// An operator was given values of types it does not accept.
    TypeMismatch(String),
    /// Integer arithmetic went past the range of `i64`.
    Overflow,
    /// An aggregate function was used where one value per row is needed,
    /// such as in `WHERE` or inside another aggregate.
    MisusedAggregate(String),
    /// Valid SQL that the engine does not run yet.
    Unsupported(String),
}

impl fmt::Display for EvalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EvalError::NoSuchColumn(name) => write!(f, "no such column: {name}"),
            EvalError::AmbiguousColumn(name) => write!(f, "ambiguous column name: {name}"),
            EvalError::TypeMismatch(reason) => write!(f, "type mismatch: {reason}"),
            EvalError::Overflow => f.write_str("integer overflow"),
            EvalError::MisusedAggregate(name) => {
                write!(f, "misuse of aggregate function {name}()")
            }
            EvalError::Unsupported(what) => write!(f, "{what} is not supported yet"),
        }
    }
}

impl std::error::Error for EvalError {}

/// One column an expression can name: the table (or alias) it belongs to and
/// its own name.
#[derive(Debug, Clone, PartialEq)]
pub struct ScopeColumn {
    pub table: String,
    pub name: String,
}

/// The columns visible to an expression, in the order of the row values it is
/// evaluated against.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Scope {
    columns: Vec<ScopeColumn>,
}

impl Scope {
    /// A scope with no columns, for expressions that stand alone.
    pub fn empty() -> Scope {
        Scope::default()
    }

    /// The columns of one table, named by `table`.
    pub fn for_table<'a>(table: &str, columns: impl IntoIterator<Item = &'a str>) -> Scope {
        Scope {
            columns: columns
                .into_iter()
                .map(|name| ScopeColumn {
                    table: table.to_string(),
                    name: name.to_string(),
                })
                .collect(),
        }
    }

    /// This scope with more columns after the existing ones.
    pub fn extended(&self, extra: impl IntoIterator<Item = ScopeColumn>) -> Scope {
        let mut columns = self.columns.clone();
        columns.extend(extra);
        Scope { columns }
    }

    pub fn columns(&self) -> &[ScopeColumn] {
        &self.columns
    }

    /// The row position of a column reference. Names match without regard to
    /// ASCII case. A name that matches columns of two tables is ambiguous.
    pub fn resolve(&self, table: Option<&str>, name: &str) -> Result<usize, EvalError> {
        let mut found = self.columns.iter().enumerate().filter(|(_, column)| {
            column.name.eq_ignore_ascii_case(name)
                && table.is_none_or(|table| column.table.eq_ignore_ascii_case(table))
        });
        let full_name = || match table {
            Some(table) => format!("{table}.{name}"),
            None => name.to_string(),
        };
        let (index, _) = found
            .next()
            .ok_or_else(|| EvalError::NoSuchColumn(full_name()))?;
        if found.next().is_some() {
            return Err(EvalError::AmbiguousColumn(full_name()));
        }
        Ok(index)
    }
}

fn boolean(value: bool) -> Value {
    Value::Integer(i64::from(value))
}

fn type_name(value: &Value) -> &'static str {
    value.column_type().map_or("NULL", |kind| kind.name())
}

/// The truth of a value: `None` for `NULL` (unknown), otherwise whether the
/// number is nonzero. Text and blobs are not truth values.
pub fn truth(value: &Value) -> Result<Option<bool>, EvalError> {
    match value {
        Value::Null => Ok(None),
        Value::Integer(v) => Ok(Some(*v != 0)),
        Value::Real(v) => Ok(Some(*v != 0.0)),
        other => Err(EvalError::TypeMismatch(format!(
            "{} is not a truth value",
            type_name(other)
        ))),
    }
}

/// Evaluate `expr` against one row whose values line up with `scope`.
pub fn eval(expr: &Expr, scope: &Scope, row: &[Value]) -> Result<Value, EvalError> {
    match expr {
        Expr::Literal(literal) => Ok(Value::from_literal(literal)),
        Expr::Column { table, name } => Ok(row[scope.resolve(table.as_deref(), name)?].clone()),
        Expr::Placeholder => Err(EvalError::Unsupported("a ? placeholder".to_string())),
        Expr::Function { name, .. } if is_aggregate_name(name) => {
            Err(EvalError::MisusedAggregate(name.to_ascii_uppercase()))
        }
        Expr::Function { name, .. } => Err(EvalError::Unsupported(format!(
            "the function {}",
            name.to_ascii_uppercase()
        ))),
        Expr::Unary { op, expr } => unary(*op, eval(expr, scope, row)?),
        Expr::Binary { op, left, right } => binary(*op, left, right, scope, row),
        Expr::IsNull { expr, negated } => {
            Ok(boolean(eval(expr, scope, row)?.is_null() != *negated))
        }
        Expr::InList {
            expr,
            values,
            negated,
        } => {
            let needle = eval(expr, scope, row)?;
            let mut result = Some(false);
            if needle.is_null() {
                result = None;
            } else {
                for value in values {
                    match equals(&needle, &eval(value, scope, row)?) {
                        Some(true) => {
                            result = Some(true);
                            break;
                        }
                        Some(false) => {}
                        None => result = None,
                    }
                }
            }
            Ok(not_if(result, *negated))
        }
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => {
            let value = eval(expr, scope, row)?;
            let above = compare(&value, &eval(low, scope, row)?).map(|o| o != Ordering::Less);
            let below = compare(&value, &eval(high, scope, row)?).map(|o| o != Ordering::Greater);
            Ok(not_if(and(above, below), *negated))
        }
        Expr::Like {
            expr,
            pattern,
            negated,
        } => {
            let result = match (eval(expr, scope, row)?, eval(pattern, scope, row)?) {
                (Value::Null, _) | (_, Value::Null) => None,
                (Value::Text(text), Value::Text(pattern)) => Some(like(
                    &text.to_ascii_lowercase().chars().collect::<Vec<_>>(),
                    &pattern.to_ascii_lowercase().chars().collect::<Vec<_>>(),
                )),
                (a, b) => {
                    return Err(EvalError::TypeMismatch(format!(
                        "LIKE needs TEXT, found {} and {}",
                        type_name(&a),
                        type_name(&b)
                    )));
                }
            };
            Ok(not_if(result, *negated))
        }
    }
}

/// Whether `expr` is true for the row. Unknown counts as not true.
pub fn is_true(expr: &Expr, scope: &Scope, row: &[Value]) -> Result<bool, EvalError> {
    Ok(truth(&eval(expr, scope, row)?)? == Some(true))
}

fn tri(value: Option<bool>) -> Value {
    value.map_or(Value::Null, boolean)
}

fn not_if(value: Option<bool>, negated: bool) -> Value {
    tri(value.map(|v| v != negated))
}

fn and(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    match (a, b) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), Some(true)) => Some(true),
        _ => None,
    }
}

fn or(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    match (a, b) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), Some(false)) => Some(false),
        _ => None,
    }
}

/// Compare two values, or `None` when either is `NULL`. Values of different
/// kinds follow [`Value::compare`]: numbers before text before blobs.
fn compare(a: &Value, b: &Value) -> Option<Ordering> {
    if a.is_null() || b.is_null() {
        None
    } else {
        Some(a.compare(b))
    }
}

fn equals(a: &Value, b: &Value) -> Option<bool> {
    compare(a, b).map(|o| o == Ordering::Equal)
}

fn unary(op: UnaryOp, value: Value) -> Result<Value, EvalError> {
    match (op, value) {
        (_, Value::Null) => Ok(Value::Null),
        (UnaryOp::Not, value) => Ok(tri(truth(&value)?.map(|v| !v))),
        (UnaryOp::Neg, Value::Integer(v)) => v
            .checked_neg()
            .map(Value::Integer)
            .ok_or(EvalError::Overflow),
        (UnaryOp::Neg, Value::Real(v)) => Ok(Value::Real(-v)),
        (UnaryOp::Pos, value @ (Value::Integer(_) | Value::Real(_))) => Ok(value),
        (_, value) => Err(EvalError::TypeMismatch(format!(
            "cannot apply unary {} to {}",
            if op == UnaryOp::Neg { "-" } else { "+" },
            type_name(&value)
        ))),
    }
}

fn binary(
    op: BinaryOp,
    left: &Expr,
    right: &Expr,
    scope: &Scope,
    row: &[Value],
) -> Result<Value, EvalError> {
    let a = eval(left, scope, row)?;
    match op {
        BinaryOp::And => {
            let a = truth(&a)?;
            if a == Some(false) {
                return Ok(boolean(false));
            }
            Ok(tri(and(a, truth(&eval(right, scope, row)?)?)))
        }
        BinaryOp::Or => {
            let a = truth(&a)?;
            if a == Some(true) {
                return Ok(boolean(true));
            }
            Ok(tri(or(a, truth(&eval(right, scope, row)?)?)))
        }
        _ => {
            let b = eval(right, scope, row)?;
            apply(op, a, b)
        }
    }
}

fn apply(op: BinaryOp, a: Value, b: Value) -> Result<Value, EvalError> {
    let ordering = |test: fn(Ordering) -> bool| Ok(tri(compare(&a, &b).map(test)));
    match op {
        BinaryOp::Eq => ordering(|o| o == Ordering::Equal),
        BinaryOp::NotEq => ordering(|o| o != Ordering::Equal),
        BinaryOp::Lt => ordering(|o| o == Ordering::Less),
        BinaryOp::LtEq => ordering(|o| o != Ordering::Greater),
        BinaryOp::Gt => ordering(|o| o == Ordering::Greater),
        BinaryOp::GtEq => ordering(|o| o != Ordering::Less),
        BinaryOp::Concat => concat(a, b),
        BinaryOp::And | BinaryOp::Or => unreachable!("handled with short-circuiting"),
        _ => arithmetic(op, a, b),
    }
}

fn concat(a: Value, b: Value) -> Result<Value, EvalError> {
    fn text(value: Value) -> Result<String, EvalError> {
        match value {
            Value::Text(v) => Ok(v),
            Value::Integer(v) => Ok(v.to_string()),
            Value::Real(v) => Ok(v.to_string()),
            other => Err(EvalError::TypeMismatch(format!(
                "cannot apply || to {}",
                type_name(&other)
            ))),
        }
    }
    if a.is_null() || b.is_null() {
        return Ok(Value::Null);
    }
    Ok(Value::Text(text(a)? + &text(b)?))
}

/// Integer arithmetic stays integer and fails on overflow. Mixing in a real
/// gives a real. Dividing by zero gives `NULL`, as in SQLite.
fn arithmetic(op: BinaryOp, a: Value, b: Value) -> Result<Value, EvalError> {
    match (a, b) {
        (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
        (Value::Integer(x), Value::Integer(y)) => {
            let result = match op {
                BinaryOp::Add => x.checked_add(y),
                BinaryOp::Sub => x.checked_sub(y),
                BinaryOp::Mul => x.checked_mul(y),
                BinaryOp::Div | BinaryOp::Mod if y == 0 => return Ok(Value::Null),
                BinaryOp::Div => x.checked_div(y),
                _ => x.checked_rem(y),
            };
            result.map(Value::Integer).ok_or(EvalError::Overflow)
        }
        (a, b) => match (number(&a), number(&b)) {
            (Some(x), Some(y)) => Ok(match op {
                BinaryOp::Add => Value::Real(x + y),
                BinaryOp::Sub => Value::Real(x - y),
                BinaryOp::Mul => Value::Real(x * y),
                _ if y == 0.0 => Value::Null,
                BinaryOp::Div => Value::Real(x / y),
                _ => Value::Real(x % y),
            }),
            _ => Err(EvalError::TypeMismatch(format!(
                "cannot apply {} to {} and {}",
                op_symbol(op),
                type_name(&a),
                type_name(&b)
            ))),
        },
    }
}

fn number(value: &Value) -> Option<f64> {
    match value {
        Value::Integer(v) => Some(*v as f64),
        Value::Real(v) => Some(*v),
        _ => None,
    }
}

/// Match text against a `LIKE` pattern, where `%` is any run of characters
/// and `_` is any one character.
fn like(text: &[char], pattern: &[char]) -> bool {
    match pattern.split_first() {
        None => text.is_empty(),
        Some(('%', rest)) => (0..=text.len()).any(|skip| like(&text[skip..], rest)),
        Some((&p, rest)) => match text.split_first() {
            Some((&t, text)) if p == '_' || p == t => like(text, rest),
            _ => false,
        },
    }
}

fn op_symbol(op: BinaryOp) -> &'static str {
    match op {
        BinaryOp::Add => "+",
        BinaryOp::Sub => "-",
        BinaryOp::Mul => "*",
        BinaryOp::Div => "/",
        BinaryOp::Mod => "%",
        BinaryOp::Concat => "||",
        BinaryOp::Eq => "=",
        BinaryOp::NotEq => "!=",
        BinaryOp::Lt => "<",
        BinaryOp::LtEq => "<=",
        BinaryOp::Gt => ">",
        BinaryOp::GtEq => ">=",
        BinaryOp::And => "AND",
        BinaryOp::Or => "OR",
    }
}

/// Write an expression back as SQL text, for naming result columns that have
/// no alias. A column reference is just its name.
pub fn to_sql(expr: &Expr) -> String {
    match expr {
        Expr::Literal(literal) => literal_sql(literal),
        Expr::Column { table: _, name } => name.clone(),
        Expr::Placeholder => "?".to_string(),
        Expr::Function {
            name,
            args,
            distinct,
            star,
        } => {
            let args = if *star {
                "*".to_string()
            } else {
                args.iter().map(to_sql).collect::<Vec<_>>().join(", ")
            };
            let distinct = if *distinct { "DISTINCT " } else { "" };
            format!("{name}({distinct}{args})")
        }
        Expr::Unary { op, expr } => match op {
            UnaryOp::Neg => format!("-{}", operand(expr)),
            UnaryOp::Pos => format!("+{}", operand(expr)),
            UnaryOp::Not => format!("NOT {}", operand(expr)),
        },
        Expr::Binary { op, left, right } => {
            format!("{} {} {}", operand(left), op_symbol(*op), operand(right))
        }
        Expr::IsNull { expr, negated } => {
            let not = if *negated { "NOT " } else { "" };
            format!("{} IS {not}NULL", operand(expr))
        }
        Expr::InList {
            expr,
            values,
            negated,
        } => {
            let not = if *negated { "NOT " } else { "" };
            let values = values.iter().map(to_sql).collect::<Vec<_>>().join(", ");
            format!("{} {not}IN ({values})", operand(expr))
        }
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => {
            let not = if *negated { "NOT " } else { "" };
            format!(
                "{} {not}BETWEEN {} AND {}",
                operand(expr),
                operand(low),
                operand(high)
            )
        }
        Expr::Like {
            expr,
            pattern,
            negated,
        } => {
            let not = if *negated { "NOT " } else { "" };
            format!("{} {not}LIKE {}", operand(expr), operand(pattern))
        }
    }
}

/// An operand inside a larger expression, in parentheses unless it is a
/// single term.
fn operand(expr: &Expr) -> String {
    match expr {
        Expr::Literal(_)
        | Expr::Column { .. }
        | Expr::Placeholder
        | Expr::Function { .. }
        | Expr::Unary {
            op: UnaryOp::Neg | UnaryOp::Pos,
            ..
        } => to_sql(expr),
        _ => format!("({})", to_sql(expr)),
    }
}

fn literal_sql(literal: &Literal) -> String {
    match literal {
        Literal::Integer(v) => v.to_string(),
        Literal::Real(v) => format!("{v:?}"),
        Literal::Text(v) => format!("'{}'", v.replace('\'', "''")),
        Literal::Blob(v) => {
            let hex: String = v.iter().map(|b| format!("{b:02X}")).collect();
            format!("X'{hex}'")
        }
        Literal::Null => "NULL".to_string(),
        Literal::Boolean(true) => "TRUE".to_string(),
        Literal::Boolean(false) => "FALSE".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse_expression;

    fn people() -> Scope {
        Scope::for_table("people", ["id", "name", "age", "score"])
    }

    fn row() -> Vec<Value> {
        vec![
            Value::Integer(7),
            Value::Text("Ada".to_string()),
            Value::Null,
            Value::Real(2.5),
        ]
    }

    fn run(sql: &str) -> Result<Value, EvalError> {
        eval(&parse_expression(sql).unwrap(), &people(), &row())
    }

    fn value(sql: &str) -> Value {
        run(sql).unwrap()
    }

    #[test]
    fn columns_resolve_by_name_and_table() {
        assert_eq!(value("id"), Value::Integer(7));
        assert_eq!(value("People.NAME"), Value::Text("Ada".to_string()));
        assert_eq!(
            run("missing"),
            Err(EvalError::NoSuchColumn("missing".into()))
        );
        assert_eq!(
            run("other.id"),
            Err(EvalError::NoSuchColumn("other.id".into()))
        );
        let joined = Scope {
            columns: [people().columns, Scope::for_table("pets", ["id"]).columns].concat(),
        };
        assert_eq!(
            joined.resolve(None, "id"),
            Err(EvalError::AmbiguousColumn("id".into()))
        );
        assert_eq!(joined.resolve(Some("pets"), "id"), Ok(4));
    }

    #[test]
    fn arithmetic_follows_integer_and_real_rules() {
        assert_eq!(value("id + 3 * 2"), Value::Integer(13));
        assert_eq!(value("id / 2"), Value::Integer(3));
        assert_eq!(value("id % 4"), Value::Integer(3));
        assert_eq!(value("score * 2"), Value::Real(5.0));
        assert_eq!(value("id - score"), Value::Real(4.5));
        assert_eq!(value("-id"), Value::Integer(-7));
        assert_eq!(value("id / 0"), Value::Null);
        assert_eq!(value("age + 1"), Value::Null);
        assert_eq!(value("name || '!'"), Value::Text("Ada!".to_string()));
        assert_eq!(run("9223372036854775807 + 1"), Err(EvalError::Overflow));
        assert!(matches!(run("name + 1"), Err(EvalError::TypeMismatch(_))));
    }

    #[test]
    fn comparisons_with_null_are_unknown() {
        assert_eq!(value("id = 7"), Value::Integer(1));
        assert_eq!(value("id != 7"), Value::Integer(0));
        assert_eq!(value("id < 7.5"), Value::Integer(1));
        assert_eq!(value("id >= 8"), Value::Integer(0));
        assert_eq!(value("name > 'Ab'"), Value::Integer(1));
        assert_eq!(value("age = 1"), Value::Null);
        assert_eq!(value("age = NULL"), Value::Null);
        assert_eq!(value("age IS NULL"), Value::Integer(1));
        assert_eq!(value("id IS NOT NULL"), Value::Integer(1));
    }

    #[test]
    fn logic_is_three_valued() {
        assert_eq!(value("age = 1 AND id = 7"), Value::Null);
        assert_eq!(value("age = 1 AND id = 8"), Value::Integer(0));
        assert_eq!(value("age = 1 OR id = 7"), Value::Integer(1));
        assert_eq!(value("age = 1 OR id = 8"), Value::Null);
        assert_eq!(value("NOT (age = 1)"), Value::Null);
        assert_eq!(value("NOT id = 8"), Value::Integer(1));
        assert_eq!(value("id = 8 AND name + 1"), Value::Integer(0));
        assert!(matches!(run("name AND 1"), Err(EvalError::TypeMismatch(_))));
    }

    #[test]
    fn in_between_and_like() {
        assert_eq!(value("id IN (1, 7)"), Value::Integer(1));
        assert_eq!(value("id IN (1, NULL)"), Value::Null);
        assert_eq!(value("id NOT IN (1, 2)"), Value::Integer(1));
        assert_eq!(value("id BETWEEN 1 AND 7"), Value::Integer(1));
        assert_eq!(value("score NOT BETWEEN 1 AND 2"), Value::Integer(1));
        assert_eq!(value("name LIKE 'a%'"), Value::Integer(1));
        assert_eq!(value("name LIKE '_d_'"), Value::Integer(1));
        assert_eq!(value("name LIKE 'b%'"), Value::Integer(0));
        assert_eq!(value("age LIKE 'b%'"), Value::Null);
    }

    #[test]
    fn functions_and_placeholders_are_not_run() {
        assert!(matches!(run("abs(id)"), Err(EvalError::Unsupported(_))));
        assert!(matches!(run("id = ?"), Err(EvalError::Unsupported(_))));
    }

    #[test]
    fn aggregates_need_a_group_to_run_in() {
        assert_eq!(
            run("count(*)"),
            Err(EvalError::MisusedAggregate("COUNT".to_string()))
        );
        assert_eq!(
            run("1 + sum(id)").unwrap_err().to_string(),
            "misuse of aggregate function SUM()"
        );
    }

    #[test]
    fn where_keeps_only_true_rows() {
        let check = |sql: &str| is_true(&parse_expression(sql).unwrap(), &people(), &row());
        assert_eq!(check("id = 7"), Ok(true));
        assert_eq!(check("id = 8"), Ok(false));
        assert_eq!(check("age > 1"), Ok(false));
    }

    #[test]
    fn expressions_print_back_as_sql() {
        let sql = |text: &str| to_sql(&parse_expression(text).unwrap());
        assert_eq!(sql("price * 2"), "price * 2");
        assert_eq!(sql("(a + b) * -c"), "(a + b) * -c");
        assert_eq!(sql("name || 'it''s'"), "name || 'it''s'");
        assert_eq!(sql("x IS NOT NULL"), "x IS NOT NULL");
        assert_eq!(sql("count(*)"), "count(*)");
    }
}
