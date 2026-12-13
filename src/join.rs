//! Joins: combining the rows of two sources into one.
//!
//! Each join is a nested loop. Every left row is paired with every right
//! row, and the `ON` condition keeps the pairs it accepts. A `LEFT JOIN`
//! also keeps each left row that matched nothing, with `NULL` in every
//! right column. `WHERE` runs later over the joined rows, so it can drop
//! those padded rows while `ON` cannot.

use crate::{
    ast::{Expr, JoinKind},
    engine::EngineError,
    eval::is_true,
    query::{Source, check},
    types::Value,
};

/// Join `right` onto `left`. The joined rows hold the left columns and
/// then the right ones, and come out in left order, then right order. The
/// condition is checked against the joined columns before any row is read,
/// so unknown or ambiguous names are reported even when a side is empty.
pub fn join(
    left: Source,
    kind: JoinKind,
    right: Source,
    on: Option<&Expr>,
) -> Result<Source, EngineError> {
    let scope = left.scope.extended(right.scope.columns().iter().cloned());
    if let Some(on) = on {
        check(on, &scope)?;
    }
    let width = right.scope.columns().len();
    let mut rows = Vec::new();
    for left_row in left.rows {
        let start = left_row.len();
        let mut row = left_row;
        let mut matched = false;
        for right_row in &right.rows {
            row.truncate(start);
            row.extend(right_row.iter().cloned());
            let keep = match on {
                Some(on) => is_true(on, &scope, &row)?,
                None => true,
            };
            if keep {
                matched = true;
                rows.push(row.clone());
            }
        }
        if !matched && kind == JoinKind::Left {
            row.truncate(start);
            row.extend(std::iter::repeat_n(Value::Null, width));
            rows.push(row);
        }
    }
    Ok(Source { scope, rows })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        eval::{EvalError, Scope},
        parse_expression,
        table::Row,
    };

    fn int(n: i64) -> Value {
        Value::Integer(n)
    }

    fn users() -> Source {
        Source {
            scope: Scope::for_table("u", ["id", "name"]),
            rows: vec![
                vec![int(1), Value::Text("ada".into())],
                vec![int(2), Value::Text("bob".into())],
                vec![Value::Null, Value::Text("nil".into())],
            ],
        }
    }

    fn orders() -> Source {
        Source {
            scope: Scope::for_table("o", ["id", "user_id"]),
            rows: vec![
                vec![int(10), int(1)],
                vec![int(11), int(1)],
                vec![int(12), Value::Null],
            ],
        }
    }

    fn run(kind: JoinKind, on: Option<&str>) -> Result<Source, EngineError> {
        let on = on.map(|sql| parse_expression(sql).unwrap());
        join(users(), kind, orders(), on.as_ref())
    }

    fn pairs(rows: &[Row]) -> Vec<(Value, Value)> {
        rows.iter()
            .map(|row| (row[0].clone(), row[2].clone()))
            .collect()
    }

    #[test]
    fn inner_join_keeps_matching_pairs_in_order() {
        let joined = run(JoinKind::Inner, Some("o.user_id = u.id")).unwrap();
        assert_eq!(joined.scope.columns().len(), 4);
        assert_eq!(pairs(&joined.rows), [(int(1), int(10)), (int(1), int(11))]);
    }

    #[test]
    fn left_join_pads_unmatched_rows_with_null() {
        let joined = run(JoinKind::Left, Some("o.user_id = u.id")).unwrap();
        assert_eq!(
            joined.rows,
            [
                vec![int(1), Value::Text("ada".into()), int(10), int(1)],
                vec![int(1), Value::Text("ada".into()), int(11), int(1)],
                vec![int(2), Value::Text("bob".into()), Value::Null, Value::Null],
                vec![
                    Value::Null,
                    Value::Text("nil".into()),
                    Value::Null,
                    Value::Null
                ],
            ]
        );
    }

    #[test]
    fn null_keys_never_match() {
        let joined = run(JoinKind::Inner, Some("o.user_id = u.id OR u.id IS NULL")).unwrap();
        assert_eq!(joined.rows.len(), 5);
        let strict = run(JoinKind::Inner, Some("o.user_id = u.id")).unwrap();
        assert!(strict.rows.iter().all(|row| row[0] != Value::Null));
    }

    #[test]
    fn cross_join_pairs_every_row() {
        let joined = run(JoinKind::Cross, None).unwrap();
        assert_eq!(joined.rows.len(), 9);
    }

    #[test]
    fn empty_sides_give_no_rows_or_padded_rows() {
        let empty = Source {
            scope: orders().scope,
            rows: Vec::new(),
        };
        let on = parse_expression("o.user_id = u.id").unwrap();
        let inner = join(users(), JoinKind::Inner, empty, Some(&on)).unwrap();
        assert!(inner.rows.is_empty());
        let empty = Source {
            scope: orders().scope,
            rows: Vec::new(),
        };
        let left = join(users(), JoinKind::Left, empty, Some(&on)).unwrap();
        assert_eq!(left.rows.len(), 3);
        assert!(left.rows.iter().all(|row| row[2] == Value::Null));
    }

    #[test]
    fn bad_conditions_are_reported_before_rows_are_read() {
        assert!(matches!(
            run(JoinKind::Inner, Some("id = 1")),
            Err(EngineError::Eval(EvalError::AmbiguousColumn(_)))
        ));
        assert!(matches!(
            run(JoinKind::Left, Some("o.nope = u.id")),
            Err(EngineError::Eval(EvalError::NoSuchColumn(_)))
        ));
        assert!(matches!(
            run(JoinKind::Inner, Some("COUNT(*) > 1")),
            Err(EngineError::Eval(EvalError::MisusedAggregate(_)))
        ));
    }
}
