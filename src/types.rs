//! Column types and the values stored in rows.
//!
//! Bedrock has four column types: `INTEGER›, `REAL›, `TEXT› and `BLOB›. A
//! value of any type can also be `NULL› unless its column is `NOT NULL›.

use std::fmt;

use crate::ast::DataType;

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
}
