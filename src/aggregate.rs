//! Aggregate functions: which calls are aggregates, and how each one folds
//! a group of values into a single value.

use crate::ast::Expr;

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

/// Whether an aggregate call appears anywhere in `expr`.
pub fn contains_aggregate(expr: &Expr) -> bool {
    is_aggregate_call(expr) || expr.children().into_iter().any(contains_aggregate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_expression;

    fn expr(sql: &str) -> Expr {
        parse_expression(sql).unwrap()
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
    }
}
