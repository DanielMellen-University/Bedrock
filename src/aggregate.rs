//! Aggregate functions: which calls are aggregates, and how each one folds
//! a group of values into a single value.

use std::cmp::Ordering;

use crate::{ast::Expr, engine::EngineError, eval::EvalError, types::Value};

/// The aggregate function names, in upper case.
const NAMES: [&str; 5] = ["COUNT", "SUM", "AVG", "MIN", "MAX"];

/// Whether a function name is an aggregate. Names match without regard to
/// ASCII case.
pub fn is_aggregate_name(name: &str) -> bool {
    NAMES.iter().any(|known| known.eq_ignore_ascii_case(name))
}

/// Whether `expr` is a call to an aggregate function.
pub fn is_aggregate_call(expr: &Expr) -> bool {
    matches!(expr, Expr::Function { name, .. } if is_aggregate_name(name))
}

/// The first aggregate call in `expr`, going outside in and left to right.
pub fn find_aggregate(expr: &Expr) -> Option<&Expr> {
    if is_aggregate_call(expr) {
        return Some(expr);
    }
    expr.children().into_iter().find_map(find_aggregate)
}

/// Whether an aggregate call appears anywhere in `expr`.
pub fn contains_aggregate(expr: &Expr) -> bool {
    find_aggregate(expr).is_some()
}

/// Which aggregate function a call runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// `COUNT(*)`: every row, `NULL` or not.
    CountStar,
    /// `COUNT(expr)`: the rows where `expr` is not `NULL`.
    Count,
    Min,
    Max,
}

/// A validated aggregate call: the function and the expression it reads.
#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    pub kind: Kind,
    /// The expression whose values are folded. `None` for `COUNT(*)`.
    pub arg: Option<Expr>,
    pub distinct: bool,
}

impl Call {
    /// Read an aggregate call from its syntax tree. The argument must be
    /// one expression with no aggregate inside it, or `*` for `COUNT`.
    pub fn from_expr(expr: &Expr) -> Result<Call, EngineError> {
        let Expr::Function {
            name,
            args,
            distinct,
            star,
        } = expr
        else {
            return Err(EngineError::Invalid("not an aggregate call".into()));
        };
        let name = name.to_ascii_uppercase();
        if *star {
            if name != "COUNT" || *distinct {
                return Err(EngineError::Invalid(format!("{name}(*) is not allowed")));
            }
            return Ok(Call {
                kind: Kind::CountStar,
                arg: None,
                distinct: false,
            });
        }
        let [arg] = args.as_slice() else {
            return Err(EngineError::Invalid(format!(
                "{name} takes exactly one argument"
            )));
        };
        if let Some(Expr::Function { name: inner, .. }) = find_aggregate(arg) {
            return Err(EvalError::MisusedAggregate(inner.to_ascii_uppercase()).into());
        }
        let kind = match name.as_str() {
            "COUNT" => Kind::Count,
            "MIN" => Kind::Min,
            "MAX" => Kind::Max,
            _ => return Err(EngineError::Invalid(format!("{name} is not an aggregate"))),
        };
        Ok(Call {
            kind,
            arg: Some(arg.clone()),
            distinct: *distinct,
        })
    }
}

/// The running result of one aggregate over one group.
#[derive(Debug, Clone, PartialEq)]
pub enum Accumulator {
    Count(i64),
    /// The smallest or largest value so far, and which one is wanted.
    Extreme(Option<Value>, Ordering),
}

impl Accumulator {
    pub fn new(call: &Call) -> Accumulator {
        match call.kind {
            Kind::CountStar | Kind::Count => Accumulator::Count(0),
            Kind::Min => Accumulator::Extreme(None, Ordering::Less),
            Kind::Max => Accumulator::Extreme(None, Ordering::Greater),
        }
    }

    /// Fold in the value of the call's argument for one row. `NULL` is
    /// ignored by everything except `COUNT(*)`, which counts the row anyway.
    pub fn add(&mut self, kind: Kind, value: &Value) {
        if value.is_null() && kind != Kind::CountStar {
            return;
        }
        match self {
            Accumulator::Count(count) => *count += 1,
            Accumulator::Extreme(best, wanted) => {
                if best
                    .as_ref()
                    .is_none_or(|best| value.compare(best) == *wanted)
                {
                    *best = Some(value.clone());
                }
            }
        }
    }

    /// The result for the rows added so far.
    pub fn finish(self) -> Value {
        match self {
            Accumulator::Count(count) => Value::Integer(count),
            Accumulator::Extreme(best, _) => best.unwrap_or(Value::Null),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_expression;

    fn expr(sql: &str) -> Expr {
        parse_expression(sql).unwrap()
    }

    fn call(sql: &str) -> Call {
        Call::from_expr(&expr(sql)).unwrap()
    }

    fn fold(sql: &str, values: &[Value]) -> Value {
        let call = call(sql);
        let mut acc = Accumulator::new(&call);
        for value in values {
            acc.add(call.kind, value);
        }
        acc.finish()
    }

    fn int(n: i64) -> Value {
        Value::Integer(n)
    }

    fn text(s: &str) -> Value {
        Value::Text(s.to_string())
    }

    #[test]
    fn names_match_in_any_case() {
        for name in ["count", "Sum", "AVG", "min", "MAX"] {
            assert!(is_aggregate_name(name), "{name}");
        }
        for name in ["total", "abs", "counts", ""] {
            assert!(!is_aggregate_name(name), "{name}");
        }
    }

    #[test]
    fn aggregates_are_found_at_any_depth() {
        assert!(contains_aggregate(&expr("count(*)")));
        assert!(contains_aggregate(&expr("1 + sum(x) * 2")));
        assert!(contains_aggregate(&expr("x IN (1, max(y))")));
        assert!(contains_aggregate(&expr("NOT (min(x) IS NULL)")));
        assert!(!contains_aggregate(&expr("x + abs(y)")));
        assert!(!contains_aggregate(&expr("1")));
        assert_eq!(
            find_aggregate(&expr("1 + min(x) + max(y)")),
            Some(&expr("min(x)"))
        );
    }

    #[test]
    fn calls_read_their_kind_and_argument() {
        assert_eq!(call("COUNT(*)").kind, Kind::CountStar);
        assert_eq!(call("count(*)").arg, None);
        let count = call("count(x + 1)");
        assert_eq!(count.kind, Kind::Count);
        assert_eq!(count.arg, Some(expr("x + 1")));
        assert_eq!(call("Min(x)").kind, Kind::Min);
        assert_eq!(call("MAX(x)").kind, Kind::Max);
    }

    #[test]
    fn malformed_calls_are_refused() {
        for sql in ["min(*)", "count(distinct *)", "count()", "max(a, b)"] {
            assert!(
                matches!(Call::from_expr(&expr(sql)), Err(EngineError::Invalid(_))),
                "{sql}"
            );
        }
        assert!(matches!(
            Call::from_expr(&expr("max(count(x))")),
            Err(EngineError::Eval(EvalError::MisusedAggregate(name))) if name == "COUNT"
        ));
        assert!(Call::from_expr(&expr("x + 1")).is_err());
    }

    #[test]
    fn count_star_counts_nulls_and_count_skips_them() {
        let values = [int(1), Value::Null, int(3), Value::Null];
        assert_eq!(fold("count(*)", &values), int(4));
        assert_eq!(fold("count(x)", &values), int(2));
        assert_eq!(fold("count(*)", &[]), int(0));
        assert_eq!(fold("count(x)", &[Value::Null]), int(0));
    }

    #[test]
    fn min_and_max_skip_nulls_and_follow_value_order() {
        let values = [Value::Null, int(4), Value::Real(2.5), int(9), Value::Null];
        assert_eq!(fold("min(x)", &values), Value::Real(2.5));
        assert_eq!(fold("max(x)", &values), int(9));
        let words = [text("pear"), text("apple"), text("fig")];
        assert_eq!(fold("min(x)", &words), text("apple"));
        assert_eq!(fold("max(x)", &words), text("pear"));
        let blobs = [Value::Blob(vec![2]), Value::Blob(vec![1, 9])];
        assert_eq!(fold("min(x)", &blobs), Value::Blob(vec![1, 9]));
        assert_eq!(fold("max(x)", &blobs), Value::Blob(vec![2]));
    }

    #[test]
    fn min_and_max_are_null_without_values() {
        assert_eq!(fold("min(x)", &[]), Value::Null);
        assert_eq!(fold("max(x)", &[Value::Null, Value::Null]), Value::Null);
    }
}
