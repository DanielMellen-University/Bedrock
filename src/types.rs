//! Column types and the values stored in rows.
//!
//! Bedrock has four column types: `INTEGER›, `REAL›, `TEXT› and `BLOB›. A
//! value of any type can also be `NULL› unless its column is `NOT NULL›.

use std::fmt;

use crate::ast::{DataType, Literal};

/// The declared type of a column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ColumnType {
    Integer,
    Real,
    Text,
    Blob,
}

impl ColumnType {
    /// The column type for a type name parsed from SQL.
    pub fn from_ast(data_type: DataType) -> ColumnType {
        match data_type {
            DataType::Integer => ColumnType::Integer,
            DataType::Real => ColumnType::Real,
            DataType::Text => ColumnType::Text,
            DataType::Blob => ColumnType::Blob,
        }
    }

    /// The syntax tree type for this column type.
    pub fn to_ast(self) -> DataType {
        match self {
            ColumnType::Integer => DataType::Integer,
            ColumnType::Real => DataType::Real,
            ColumnType::Text => DataType::Text,
            ColumnType::Blob => DataType::Blob,
        }
    }

    /// The SQL name of the type.
    pub fn name(self) -> &'static str {
        match self {
            ColumnType::Integer => "INTEGER",
            ColumnType::Real => "REAL",
            ColumnType::Text => "TEXT",
            ColumnType::Blob => "BLOB",
        }
    }
}

impl From<DataType> for ColumnType {
    fn from(data_type: DataType) -> ColumnType {
        ColumnType::from_ast(data_type)
    }
}

impl fmt::Display for ColumnType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// One stored value.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl Value {
    /// The type of the value, or `None› for `NULL›.
    pub fn column_type(&self) -> Option<ColumnType> {
        match self {
            Value::Null => None,
            Value::Integer(_) => Some(ColumnType::Integer),
            Value::Real(_) => Some(ColumnType::Real),
            Value::Text(_) => Some(ColumnType::Text),
            Value::Blob(_) => Some(ColumnType::Blob),
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    /// The value a SQL literal stands for. Booleans become the integers 0 and 1.
    pub fn from_literal(literal: &Literal) -> Value {
        match literal {
            Literal::Integer(v) => Value::Integer(*v),
            Literal::Real(v) => Value::Real(*v),
            Literal::Text(v) => Value::Text(v.clone()),
            Literal::Blob(v) => Value::Blob(v.clone()),
            Literal::Null => Value::Null,
            Literal::Boolean(v) => Value::Integer(i64::from(*v)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ast_types_map_both_ways() {
        for data_type in [
            DataType::Integer,
            DataType::Real,
            DataType::Text,
            DataType::Blob,
        ] {
            assert_eq!(ColumnType::from_ast(data_type).to_ast(), data_type);
            assert_eq!(ColumnType::from(data_type), ColumnType::from_ast(data_type));
        }
    }

    #[test]
    fn names_are_sql_keywords() {
        assert_eq!(ColumnType::Integer.to_string(), "INTEGER");
        assert_eq!(ColumnType::Real.to_string(), "REAL");
        assert_eq!(ColumnType::Text.to_string(), "TEXT");
        assert_eq!(ColumnType::Blob.to_string(), "BLOB");
    }

    #[test]
    fn literals_become_values() {
        assert_eq!(
            Value::from_literal(&Literal::Integer(-7)),
            Value::Integer(-7)
        );
        assert_eq!(Value::from_literal(&Literal::Real(1.5)), Value::Real(1.5));
        assert_eq!(
            Value::from_literal(&Literal::Text("hi".to_string())),
            Value::Text("hi".to_string())
        );
        assert_eq!(
            Value::from_literal(&Literal::Blob(vec![1, 2])),
            Value::Blob(vec![1, 2])
        );
        assert_eq!(Value::from_literal(&Literal::Null), Value::Null);
        assert_eq!(
            Value::from_literal(&Literal::Boolean(true)),
            Value::Integer(1)
        );
        assert_eq!(
            Value::from_literal(&Literal::Boolean(false)),
            Value::Integer(0)
        );
    }

    #[test]
    fn values_report_their_type() {
        assert_eq!(Value::Null.column_type(), None);
        assert!(Value::Null.is_null());
        assert_eq!(Value::Integer(1).column_type(), Some(ColumnType::Integer));
        assert_eq!(Value::Real(1.0).column_type(), Some(ColumnType::Real));
        assert_eq!(
            Value::Text(String::new()).column_type(),
            Some(ColumnType::Text)
        );
        assert_eq!(
            Value::Blob(Vec::new()).column_type(),
            Some(ColumnType::Blob)
        );
        assert!(!Value::Integer(0).is_null());
    }
}
