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
    Sum,
    Avg,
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
            "SUM" => Kind::Sum,
            "AVG" => Kind::Avg,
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

/// Sums of the numbers seen so far. Integers add exactly while they fit in
/// an `i64`; `int_as_real` keeps a float copy for when they stop fitting.
#[derive(Debug, Clone, PartialEq)]
struct Total {
    count: i64,
    int: Option<i64>,
    int_as_real: f64,
    real: f64,
    saw_real: bool,
}

impl Total {
    fn new() -> Total {
        Total {
            count: 0,
            int: Some(0),
            int_as_real: 0.0,
            real: 0.0,
            saw_real: false,
        }
    }

    fn add(&mut self, name: &str, value: &Value) -> Result<(), EvalError> {
        match value {
            Value::Integer(n) => {
                self.int = self.int.and_then(|sum| sum.checked_add(*n));
                self.int_as_real += *n as f64;
            }
            Value::Real(r) => {
                self.real += r;
                self.saw_real = true;
            }
            other => {
                return Err(EvalError::TypeMismatch(format!(
                    "{name} needs numbers, found {}",
                    other.column_type().map_or("NULL", |kind| kind.name())
                )));
            }
        }
        self.count += 1;
        Ok(())
    }

    fn as_real(&self) -> f64 {
        self.int.map_or(self.int_as_real, |sum| sum as f64) + self.real
    }
}

/// The running result of one aggregate over one group.
#[derive(Debug, Clone, PartialEq)]
pub struct Accumulator {
    kind: Kind,
    state: State,
}

#[derive(Debug, Clone, PartialEq)]
enum State {
    Count(i64),
    Total(Total),
    /// The smallest or largest value so far, and which one is wanted.
    Extreme(Option<Value>, Ordering),
}

impl Accumulator {
    pub fn new(call: &Call) -> Accumulator {
        let state = match call.kind {
            Kind::CountStar | Kind::Count => State::Count(0),
            Kind::Sum | Kind::Avg => State::Total(Total::new()),
            Kind::Min => State::Extreme(None, Ordering::Less),
            Kind::Max => State::Extreme(None, Ordering::Greater),
        };
        Accumulator {
            kind: call.kind,
            state,
        }
    }

    /// Fold in the value of the call's argument for one row. `NULL` is
    /// ignored by everything except `COUNT(*)`, which counts the row anyway.
    /// `SUM` and `AVG` refuse text and blobs.
    pub fn add(&mut self, value: &Value) -> Result<(), EvalError> {
        if value.is_null() && self.kind != Kind::CountStar {
            return Ok(());
        }
        match &mut self.state {
            State::Count(count) => *count += 1,
            State::Total(total) => {
                let name = if self.kind == Kind::Sum { "SUM" } else { "AVG" };
                total.add(name, value)?;
            }
            State::Extreme(best, wanted) => {
                if best
                    .as_ref()
                    .is_none_or(|best| value.compare(best) == *wanted)
                {
                    *best = Some(value.clone());
                }
            }
        }
        Ok(())
    }

    /// The result for the rows added so far. `SUM` stays an integer unless
    /// a real was added, and fails if the integers overflow. `AVG` is
    /// always a real.
    pub fn finish(self) -> Result<Value, EvalError> {
        Ok(match self.state {
            State::Count(count) => Value::Integer(count),
            State::Extreme(best, _) => best.unwrap_or(Value::Null),
            State::Total(total) if total.count == 0 => Value::Null,
            State::Total(total) if self.kind == Kind::Avg => {
                Value::Real(total.as_real() / total.count as f64)
            }
            State::Total(total) if total.saw_real => Value::Real(total.as_real()),
            State::Total(total) => Value::Integer(total.int.ok_or(EvalError::Overflow)?),
        })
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

    fn try_fold(sql: &str, values: &[Value]) -> Result<Value, EvalError> {
        let mut acc = Accumulator::new(&call(sql));
        for value in values {
            acc.add(value)?;
        }
        acc.finish()
    }

    fn fold(sql: &str, values: &[Value]) -> Value {
        try_fold(sql, values).unwrap()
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
        assert_eq!(call("sum(x)").kind, Kind::Sum);
        assert_eq!(call("Avg(x)").kind, Kind::Avg);
        assert_eq!(call("Min(x)").kind, Kind::Min);
        assert_eq!(call("MAX(x)").kind, Kind::Max);
    }

    #[test]
    fn malformed_calls_are_refused() {
        for sql in [
            "min(*)",
            "sum(*)",
            "count(distinct *)",
            "count()",
            "avg(a, b)",
        ] {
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

    #[test]
    fn sum_of_integers_is_an_integer() {
        let values = [int(4), Value::Null, int(-1), int(10)];
        assert_eq!(fold("sum(x)", &values), int(13));
    }

    #[test]
    fn sum_with_a_real_is_a_real() {
        let values = [int(1), Value::Real(0.5), Value::Null, int(2)];
        assert_eq!(fold("sum(x)", &values), Value::Real(3.5));
        assert_eq!(fold("sum(x)", &[Value::Real(1.5)]), Value::Real(1.5));
    }

    #[test]
    fn sum_and_avg_are_null_without_values() {
        assert_eq!(fold("sum(x)", &[]), Value::Null);
        assert_eq!(fold("sum(x)", &[Value::Null, Value::Null]), Value::Null);
        assert_eq!(fold("avg(x)", &[]), Value::Null);
        assert_eq!(fold("avg(x)", &[Value::Null]), Value::Null);
    }

    #[test]
    fn sum_cancels_to_zero_rather_than_null() {
        assert_eq!(fold("sum(x)", &[int(3), int(-3)]), int(0));
    }

    #[test]
    fn avg_divides_by_the_non_null_count() {
        let values = [int(1), Value::Null, int(2), int(4), Value::Null];
        assert_eq!(fold("avg(x)", &values), Value::Real(7.0 / 3.0));
        assert_eq!(fold("avg(x)", &[int(5)]), Value::Real(5.0));
        assert_eq!(
            fold("avg(x)", &[int(1), Value::Real(2.0)]),
            Value::Real(1.5)
        );
    }

    #[test]
    fn integer_sums_fail_on_overflow_but_real_sums_do_not() {
        let big = [int(i64::MAX), int(1)];
        assert_eq!(try_fold("sum(x)", &big), Err(EvalError::Overflow));
        let mixed = [int(i64::MAX), int(1), Value::Real(0.0)];
        assert_eq!(fold("sum(x)", &mixed), Value::Real(i64::MAX as f64 + 1.0));
        assert_eq!(
            fold("avg(x)", &big),
            Value::Real(i64::MAX as f64 / 2.0 + 0.5)
        );
    }

    #[test]
    fn sum_and_avg_refuse_text_and_blobs() {
        for sql in ["sum(x)", "avg(x)"] {
            assert!(matches!(
                try_fold(sql, &[int(1), text("a")]),
                Err(EvalError::TypeMismatch(_))
            ));
            assert!(matches!(
                try_fold(sql, &[Value::Blob(vec![1])]),
                Err(EvalError::TypeMismatch(_))
            ));
        }
        assert_eq!(fold("min(x)", &[text("a")]), text("a"));
    }
}
