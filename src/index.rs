//! Secondary indexes: the keys an index stores and the keys a lookup reads.
//!
//! An index is a B-tree whose keys are a row's indexed values followed by the
//! row's [`RowId`], with empty values. The row id makes every key distinct,
//! so any number of rows can share an indexed value. Values are encoded so
//! that comparing keys as bytes orders them the way [`Value::compare`] orders
//! the values of one column.
//!
//! Each value is a tag byte, 0 for `NULL` and 1 for anything else, then:
//!
//! - `INTEGER`: the `i64` with its sign bit flipped, big-endian.
//! - `REAL`: the `f64` bits, flipped so negative numbers come first. `-0.0`
//!   is stored as `0.0` and every NaN as one NaN that sorts after infinity.
//! - `TEXT` and `BLOB`: the bytes, with each zero byte written as 0, 255,
//!   and then a 0, 0 terminator, so a shorter string sorts first.
//!
//! The row id follows as a big-endian `u64` page and `u16` slot. A column
//! holds only its declared type or `NULL`, so numbers of different types
//! never meet in one index.

use crate::{
    ast::{BinaryOp, Expr},
    btree::MAX_KEY_LEN,
    catalog::{IndexSchema, TableSchema},
    eval::{Scope, eval},
    table::RowId,
    types::{ColumnType, Value},
};

const NULL_TAG: u8 = 0;
const VALUE_TAG: u8 = 1;
const ROW_ID_LEN: usize = 10;

/// The most bytes a row's encoded indexed values may take.
pub const MAX_VALUES_LEN: usize = MAX_KEY_LEN - ROW_ID_LEN;

/// Append the order-preserving encoding of one value.
pub fn encode_value(value: &Value, out: &mut Vec<u8>) {
    match value {
        Value::Null => out.push(NULL_TAG),
        Value::Integer(n) => {
            out.push(VALUE_TAG);
            out.extend_from_slice(&((*n as u64) ^ (1 << 63)).to_be_bytes());
        }
        Value::Real(r) => {
            out.push(VALUE_TAG);
            out.extend_from_slice(&real_bits(*r).to_be_bytes());
        }
        Value::Text(text) => {
            out.push(VALUE_TAG);
            escape(text.as_bytes(), out);
        }
        Value::Blob(bytes) => {
            out.push(VALUE_TAG);
            escape(bytes, out);
        }
    }
}

fn real_bits(r: f64) -> u64 {
    let r = if r == 0.0 {
        0.0
    } else if r.is_nan() {
        f64::NAN
    } else {
        r
    };
    let bits = r.to_bits();
    if bits >> 63 == 1 {
        !bits
    } else {
        bits | (1 << 63)
    }
}

fn escape(bytes: &[u8], out: &mut Vec<u8>) {
    for &byte in bytes {
        out.push(byte);
        if byte == 0 {
            out.push(0xFF);
        }
    }
    out.extend_from_slice(&[0, 0]);
}

/// The row positions of an index's columns.
pub fn columns(schema: &TableSchema, index: &IndexSchema) -> Vec<usize> {
    index
        .columns
        .iter()
        .filter_map(|name| schema.column_index(name))
        .collect()
}

/// The encoded indexed values of a row, without its row id.
pub fn values_key(columns: &[usize], row: &[Value]) -> Vec<u8> {
    let mut key = Vec::new();
    for &column in columns {
        encode_value(&row[column], &mut key);
    }
    key
}

/// The full index key of a row: its indexed values and its row id.
pub fn key(columns: &[usize], row: &[Value], id: RowId) -> Vec<u8> {
    let mut key = values_key(columns, row);
    key.extend_from_slice(&id.page.to_be_bytes());
    key.extend_from_slice(&id.slot.to_be_bytes());
    key
}

/// The row id at the end of an index key, or `None` for a key too short to
/// hold one.
pub fn row_id(key: &[u8]) -> Option<RowId> {
    let start = key.len().checked_sub(ROW_ID_LEN)?;
    let page = u64::from_be_bytes(key[start..start + 8].try_into().ok()?);
    let slot = u16::from_be_bytes(key[start + 8..].try_into().ok()?);
    Some(RowId { page, slot })
}

/// The smallest byte string greater than every string that starts with
/// `prefix`, or `None` when no such string exists.
fn prefix_end(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut end = prefix.to_vec();
    while let Some(last) = end.pop() {
        if last != 0xFF {
            end.push(last + 1);
            return Some(end);
        }
    }
    None
}

/// The index keys a lookup reads: from `start` up to, but not including,
/// `end`. No `end` means the range runs to the last key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyRange {
    pub start: Vec<u8>,
    pub end: Option<Vec<u8>>,
}

impl KeyRange {
    /// Whether `key` falls inside the range.
    pub fn contains(&self, key: &[u8]) -> bool {
        key >= self.start.as_slice() && self.end.as_deref().is_none_or(|end| key < end)
    }
}

/// An index lookup that finds every row a `WHERE` clause can accept.
///
/// The lookup may also find rows the clause rejects, so the caller still
/// filters what it reads.
#[derive(Debug, Clone, PartialEq)]
pub struct Lookup {
    pub index: String,
    pub root: u64,
    pub range: KeyRange,
    /// The conditions the range comes from, such as `a = ?` or `b > ?`.
    pub terms: Vec<String>,
}

/// One usable condition on a column.
#[derive(Debug, Clone, PartialEq)]
enum Condition {
    /// The column equals the value, or is `NULL` when the value is `NULL`.
    Equal(Value),
    /// The column is above the value, or at it when `inclusive`.
    Above { value: Value, inclusive: bool },
    /// The column is below the value, or at it when `inclusive`.
    Below { value: Value, inclusive: bool },
}

impl Condition {
    fn term(&self, column: &str) -> String {
        match self {
            Condition::Equal(Value::Null) => format!("{column} IS NULL"),
            Condition::Equal(_) => format!("{column} = ?"),
            Condition::Above { inclusive, .. } => {
                format!("{column} {} ?", if *inclusive { ">=" } else { ">" })
            }
            Condition::Below { inclusive, .. } => {
                format!("{column} {} ?", if *inclusive { "<=" } else { "<" })
            }
        }
    }
}

/// Pick the index lookup that narrows a `WHERE` clause the most, if any
/// index helps.
///
/// Only conditions joined by `AND` at the top of the clause count. Each must
/// compare a column of this table with a constant: `=`, `<`, `<=`, `>`, `>=`,
/// `BETWEEN` or `IS NULL`. An index serves equality on its leading columns
/// and then a range on the next one. More equal columns win, then a range,
/// then the index created first. `table` is the name the query uses for the
/// table. Indexes without a root page are skipped, and so is every index when
/// a constant fails to evaluate, so the full scan reports the error.
pub fn plan(
    schema: &TableSchema,
    table: &str,
    indexes: &[IndexSchema],
    where_clause: Option<&Expr>,
) -> Option<Lookup> {
    let mut conditions = Vec::new();
    collect(where_clause?, schema, table, &mut conditions).ok()?;
    let mut best: Option<((usize, bool), Lookup)> = None;
    for index in indexes {
        let Some(root) = index.root_page else {
            continue;
        };
        let Some((score, range, terms)) = narrow(schema, index, &conditions) else {
            continue;
        };
        if best.as_ref().is_none_or(|(top, _)| score > *top) {
            let lookup = Lookup {
                index: index.name.clone(),
                root,
                range,
                terms,
            };
            best = Some((score, lookup));
        }
    }
    best.map(|(_, lookup)| lookup)
}

type Score = (usize, bool);

/// The key range an index gives for the conditions, with its score and terms.
fn narrow(
    schema: &TableSchema,
    index: &IndexSchema,
    conditions: &[(usize, Condition)],
) -> Option<(Score, KeyRange, Vec<String>)> {
    let on = |column: usize| conditions.iter().filter(move |(c, _)| *c == column);
    let mut prefix = Vec::new();
    let mut terms = Vec::new();
    let mut equal = 0;
    let mut next = None;
    for column in columns(schema, index) {
        let name = &schema.columns[column].name;
        match on(column).find(|(_, c)| matches!(c, Condition::Equal(_))) {
            Some((_, condition @ Condition::Equal(value))) => {
                encode_value(value, &mut prefix);
                terms.push(condition.term(name));
                equal += 1;
            }
            _ => {
                next = Some(column);
                break;
            }
        }
    }
    let mut range = KeyRange {
        start: prefix.clone(),
        end: prefix_end(&prefix),
    };
    let mut ranged = false;
    for (column, condition) in next.into_iter().flat_map(on) {
        let name = &schema.columns[*column].name;
        let (value, inclusive, above) = match condition {
            Condition::Above { value, inclusive } => (value, *inclusive, true),
            Condition::Below { value, inclusive } => (value, *inclusive, false),
            Condition::Equal(_) => continue,
        };
        if !ranged {
            let mut first_value = prefix.clone();
            first_value.push(VALUE_TAG);
            range.start = range.start.max(first_value);
            ranged = true;
        }
        let mut bound = prefix.clone();
        encode_value(value, &mut bound);
        let past = || prefix_end(&bound).expect("an encoded value has a byte below 0xFF");
        if above {
            range.start = range
                .start
                .max(if inclusive { bound.clone() } else { past() });
        } else {
            let end = if inclusive { past() } else { bound.clone() };
            range.end = Some(range.end.map_or(end.clone(), |old| old.min(end)));
        }
        terms.push(condition.term(name));
    }
    (equal > 0 || ranged).then_some(((equal, ranged), range, terms))
}

/// Gather the usable conditions from `AND`ed parts of a clause. Fails when a
/// constant cannot be evaluated.
fn collect(
    expr: &Expr,
    schema: &TableSchema,
    table: &str,
    out: &mut Vec<(usize, Condition)>,
) -> Result<(), ()> {
    match expr {
        Expr::Binary {
            op: BinaryOp::And,
            left,
            right,
        } => {
            collect(left, schema, table, out)?;
            collect(right, schema, table, out)
        }
        Expr::Binary { op, left, right } => {
            let (column, op, value) = match (
                column_of(left, schema, table),
                column_of(right, schema, table),
            ) {
                (Some(column), None) => (column, *op, constant(right)?),
                (None, Some(column)) => (column, flip(*op), constant(left)?),
                _ => return Ok(()),
            };
            let Some(value) = value else {
                return Ok(());
            };
            let condition = match op {
                BinaryOp::Eq => Condition::Equal(value),
                BinaryOp::Gt => Condition::Above {
                    value,
                    inclusive: false,
                },
                BinaryOp::GtEq => Condition::Above {
                    value,
                    inclusive: true,
                },
                BinaryOp::Lt => Condition::Below {
                    value,
                    inclusive: false,
                },
                BinaryOp::LtEq => Condition::Below {
                    value,
                    inclusive: true,
                },
                _ => return Ok(()),
            };
            push(schema, column, condition, out);
            Ok(())
        }
        Expr::Between {
            expr,
            low,
            high,
            negated: false,
        } => {
            let Some(column) = column_of(expr, schema, table) else {
                return Ok(());
            };
            let (Some(low), Some(high)) = (constant(low)?, constant(high)?) else {
                return Ok(());
            };
            let above = Condition::Above {
                value: low,
                inclusive: true,
            };
            let below = Condition::Below {
                value: high,
                inclusive: true,
            };
            push(schema, column, above, out);
            push(schema, column, below, out);
            Ok(())
        }
        Expr::IsNull {
            expr,
            negated: false,
        } => {
            if let Some(column) = column_of(expr, schema, table) {
                out.push((column, Condition::Equal(Value::Null)));
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Keep a condition after turning its value into the column's type. A value
/// that cannot be stored in the column exactly gives no usable condition.
fn push(
    schema: &TableSchema,
    column: usize,
    condition: Condition,
    out: &mut Vec<(usize, Condition)>,
) {
    let column_type = schema.columns[column].column_type;
    let condition = match condition {
        Condition::Equal(value) => fit(value, column_type, true).map(Condition::Equal),
        Condition::Above { value, inclusive } => {
            fit(value, column_type, false).map(|value| Condition::Above { value, inclusive })
        }
        Condition::Below { value, inclusive } => {
            fit(value, column_type, false).map(|value| Condition::Below { value, inclusive })
        }
    };
    if let Some(condition) = condition {
        out.push((column, condition));
    }
}

/// The same number as a value of the column's type, or `None`. A `NULL`
/// never compares true, a NaN would need special ordering rules, and a real
/// only stands in for an integer in an equality.
fn fit(value: Value, column_type: ColumnType, equality: bool) -> Option<Value> {
    const LIMIT: f64 = 9_223_372_036_854_775_808.0;
    match (value, column_type) {
        (Value::Integer(n), ColumnType::Integer) => Some(Value::Integer(n)),
        (Value::Real(r), ColumnType::Real) if !r.is_nan() => Some(Value::Real(r)),
        (Value::Integer(n), ColumnType::Real) if n.unsigned_abs() <= 1 << 53 => {
            Some(Value::Real(n as f64))
        }
        (Value::Real(r), ColumnType::Integer)
            if equality && r.fract() == 0.0 && (-LIMIT..LIMIT).contains(&r) =>
        {
            Some(Value::Integer(r as i64))
        }
        (Value::Text(text), ColumnType::Text) => Some(Value::Text(text)),
        (Value::Blob(bytes), ColumnType::Blob) => Some(Value::Blob(bytes)),
        _ => None,
    }
}

/// The comparison with its sides swapped, so `5 < a` reads as `a > 5`.
fn flip(op: BinaryOp) -> BinaryOp {
    match op {
        BinaryOp::Lt => BinaryOp::Gt,
        BinaryOp::LtEq => BinaryOp::GtEq,
        BinaryOp::Gt => BinaryOp::Lt,
        BinaryOp::GtEq => BinaryOp::LtEq,
        other => other,
    }
}

/// The position of a column of this table that `expr` names.
fn column_of(expr: &Expr, schema: &TableSchema, table: &str) -> Option<usize> {
    match expr {
        Expr::Column {
            table: qualifier,
            name,
        } if qualifier
            .as_deref()
            .is_none_or(|q| q.eq_ignore_ascii_case(table)) =>
        {
            schema.column_index(name)
        }
        _ => None,
    }
}

/// The value of an expression that names no column, `Ok(None)` for one
/// that does, or an error when evaluating it fails.
fn constant(expr: &Expr) -> Result<Option<Value>, ()> {
    if names_a_column(expr) {
        return Ok(None);
    }
    eval(expr, &Scope::empty(), &[]).map(Some).map_err(|_| ())
}

fn names_a_column(expr: &Expr) -> bool {
    matches!(expr, Expr::Column { .. } | Expr::Placeholder)
        || expr.children().into_iter().any(names_a_column)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ast::Statement, catalog::Catalog, parser::parse_statement};

    fn encoded(value: &Value) -> Vec<u8> {
        let mut out = Vec::new();
        encode_value(value, &mut out);
        out
    }

    fn check_order(values: &[Value]) {
        for a in values {
            for b in values {
                assert_eq!(encoded(a).cmp(&encoded(b)), a.compare(b), "{a:?} vs {b:?}");
            }
        }
    }

    #[test]
    fn integers_encode_in_numeric_order() {
        let mut values = vec![Value::Null];
        for n in [i64::MIN, i64::MIN + 1, -1000, -1, 0, 1, 255, 256, i64::MAX] {
            values.push(Value::Integer(n));
        }
        check_order(&values);
    }

    #[test]
    fn reals_encode_in_numeric_order_with_zero_and_nan_folded() {
        let mut values = vec![Value::Null];
        for r in [
            f64::NEG_INFINITY,
            -1e300,
            -2.5,
            -f64::MIN_POSITIVE,
            -0.0,
            0.0,
            f64::MIN_POSITIVE,
            1.0,
            1e300,
            f64::INFINITY,
            f64::NAN,
            -f64::NAN,
        ] {
            values.push(Value::Real(r));
        }
        check_order(&values);
        assert_eq!(encoded(&Value::Real(-0.0)), encoded(&Value::Real(0.0)));
    }

    #[test]
    fn text_and_blobs_encode_in_byte_order_even_with_zero_bytes() {
        let texts = [
            "", "\0", "\0\0", "\u{1}", "a", "a\0", "a\0b", "a\u{1}", "ab", "b", "\u{ff}",
        ];
        let mut values = vec![Value::Null];
        values.extend(texts.iter().map(|t| Value::Text(t.to_string())));
        check_order(&values);
        let mut blobs = vec![Value::Null];
        for bytes in [
            &[][..],
            &[0],
            &[0, 0],
            &[0, 255],
            &[1],
            &[255],
            &[255, 0],
            &[255, 255],
        ] {
            blobs.push(Value::Blob(bytes.to_vec()));
        }
        check_order(&blobs);
    }

    #[test]
    fn row_ids_round_trip_through_keys() {
        let id = RowId {
            page: 0x0102_0304_0506,
            slot: 513,
        };
        let row = vec![Value::Text("x".into()), Value::Integer(4)];
        let key = key(&[1, 0], &row, id);
        assert_eq!(row_id(&key), Some(id));
        assert!(key.starts_with(&values_key(&[1, 0], &row)));
        assert_eq!(row_id(&[1, 2, 3]), None);
    }

    #[test]
    fn prefix_end_skips_trailing_ff_bytes() {
        assert_eq!(prefix_end(&[1, 2]), Some(vec![1, 3]));
        assert_eq!(prefix_end(&[1, 0xFF, 0xFF]), Some(vec![2]));
        assert_eq!(prefix_end(&[0xFF]), None);
        assert_eq!(prefix_end(&[]), None);
    }

    fn catalog() -> Catalog {
        let mut catalog = Catalog::new();
        for sql in [
            "CREATE TABLE t (a INTEGER, b TEXT, c REAL, d INTEGER)",
            "CREATE INDEX t_a ON t (a)",
            "CREATE INDEX t_bc ON t (b, c)",
            "CREATE INDEX t_c ON t (c)",
        ] {
            match parse_statement(sql).unwrap() {
                Statement::CreateTable(stmt) => {
                    catalog.add_table(&stmt).unwrap();
                }
                Statement::CreateIndex(stmt) => {
                    catalog.add_index(&stmt).unwrap();
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        catalog
    }

    fn lookup(sql_where: &str) -> Option<Lookup> {
        let catalog = catalog();
        let schema = catalog.table("t").unwrap();
        let indexes: Vec<IndexSchema> = catalog
            .indexes()
            .iter()
            .cloned()
            .enumerate()
            .map(|(i, mut index)| {
                index.root_page = Some(10 + i as u64);
                index
            })
            .collect();
        let select =
            match parse_statement(&format!("SELECT * FROM t AS x WHERE {sql_where}")).unwrap() {
                Statement::Select(select) => select,
                other => panic!("unexpected {other:?}"),
            };
        plan(schema, "x", &indexes, select.where_clause.as_ref())
    }

    fn uses(sql_where: &str) -> Option<(String, Vec<String>)> {
        lookup(sql_where).map(|lookup| (lookup.index, lookup.terms))
    }

    fn some(index: &str, terms: &[&str]) -> Option<(String, Vec<String>)> {
        Some((
            index.to_string(),
            terms.iter().map(|t| t.to_string()).collect(),
        ))
    }

    #[test]
    fn plan_picks_the_index_that_narrows_most() {
        assert_eq!(uses("a = 3"), some("t_a", &["a = ?"]));
        assert_eq!(uses("3 = x.a AND d = 1"), some("t_a", &["a = ?"]));
        assert_eq!(
            uses("a > 1 AND a <= 2 + 3"),
            some("t_a", &["a > ?", "a <= ?"])
        );
        assert_eq!(uses("5 > a"), some("t_a", &["a < ?"]));
        assert_eq!(
            uses("a BETWEEN 1 AND 4"),
            some("t_a", &["a >= ?", "a <= ?"])
        );
        assert_eq!(uses("a IS NULL"), some("t_a", &["a IS NULL"]));
        assert_eq!(
            uses("c > 1 AND b = 'x' AND c < 2"),
            some("t_bc", &["b = ?", "c > ?", "c < ?"])
        );
        assert_eq!(uses("c > 1 AND a = 2"), some("t_a", &["a = ?"]));
        assert_eq!(uses("c = 1"), some("t_c", &["c = ?"]));
        assert_eq!(uses("c = 1 AND b = 'x'"), some("t_bc", &["b = ?", "c = ?"]));
    }

    #[test]
    fn plan_ignores_conditions_an_index_cannot_serve() {
        for clause in [
            "d = 1",
            "a = 1 OR a = 2",
            "a != 1",
            "NOT a = 1",
            "a = d",
            "a + 1 = 2",
            "a = NULL",
            "a = 'one'",
            "a > 1.5",
            "a = 1.5",
            "a IS NOT NULL",
            "a NOT BETWEEN 1 AND 2",
            "a IN (1, 2)",
            "y.a = 1",
            "c = 0.0 / 0.0",
        ] {
            assert_eq!(uses(clause), None, "{clause}");
        }
        assert_eq!(uses("a = 2.0"), some("t_a", &["a = ?"]));
        assert_eq!(uses("c >= 2"), some("t_c", &["c >= ?"]));
    }

    #[test]
    fn plan_gives_up_when_a_constant_fails() {
        assert_eq!(uses("a = 1 AND d = 1 + 'x'"), None);
    }

    #[test]
    fn plan_skips_indexes_that_have_no_tree_yet() {
        let catalog = catalog();
        let schema = catalog.table("t").unwrap();
        let select = match parse_statement("SELECT * FROM t WHERE a = 1").unwrap() {
            Statement::Select(select) => select,
            other => panic!("unexpected {other:?}"),
        };
        assert_eq!(
            plan(schema, "t", catalog.indexes(), select.where_clause.as_ref()),
            None
        );
    }

    #[test]
    fn ranges_hold_exactly_the_matching_keys() {
        let id = RowId { page: 7, slot: 3 };
        let key_of = |a: Value| key(&[0], &[a], id);
        let range = |clause: &str| lookup(clause).unwrap().range;
        let values: Vec<Value> = std::iter::once(Value::Null)
            .chain((-3..=3).map(Value::Integer))
            .chain([Value::Integer(i64::MIN), Value::Integer(i64::MAX)])
            .collect();
        for (clause, accepts) in [
            ("a = 1", &(|n: i64| n == 1) as &dyn Fn(i64) -> bool),
            ("a > 1", &|n| n > 1),
            ("a >= 1", &|n| n >= 1),
            ("a < 1", &|n| n < 1),
            ("a <= -1", &|n| n <= -1),
            ("a > -2 AND a < 2", &|n| -2 < n && n < 2),
            ("a > 2 AND a < 0", &|_| false),
        ] {
            let range = range(clause);
            for value in &values {
                let expected = match value {
                    Value::Integer(n) => accepts(*n),
                    _ => false,
                };
                assert_eq!(
                    range.contains(&key_of(value.clone())),
                    expected,
                    "{clause} with {value:?}"
                );
            }
        }
        let nulls = range("a IS NULL");
        assert!(nulls.contains(&key_of(Value::Null)));
        assert!(!nulls.contains(&key_of(Value::Integer(i64::MIN))));
    }
}
