//! The catalog: table and index definitions kept inside the database file.

use std::{fmt, io};

use crate::{
    ast::{CreateIndex, CreateTable, Expr, UnaryOp},
    parser::ParseError,
    types::{ColumnType, Value},
};

/// Why a catalog operation failed.
#[derive(Debug)]
pub enum CatalogError {
    Io(io::Error),
    Parse(ParseError),
    /// The stored catalog is damaged or was not written by Bedrock.
    Corrupt(String),
    /// A name or list is too long to store.
    TooLarge(&'static str),
    /// The statement is not a `CREATE› or `DROP› of a table or index.
    NotDdl,
    TableExists(String),
    IndexExists(String),
    NoSuchTable(String),
    NoSuchIndex(String),
    NoSuchColumn {
        table: String,
        column: String,
    },
    DuplicateColumn {
        table: String,
        column: String,
    },
    /// A table or index was defined with no columns.
    NoColumns(String),
    MultiplePrimaryKeys(String),
    BadDefault {
        table: String,
        column: String,
        reason: String,
    },
}

impl fmt::Display for CatalogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CatalogError::Io(error) => write!(f, "catalog I/O error: {error}"),
            CatalogError::Parse(error) => write!(f, "{error}"),
            CatalogError::Corrupt(reason) => write!(f, "catalog is damaged: {reason}"),
            CatalogError::TooLarge(what) => write!(f, "{what} is too large to store"),
            CatalogError::NotDdl => {
                f.write_str("statement is not a CREATE or DROP of a table or index")
            }
            CatalogError::TableExists(name) => write!(f, "table {name} already exists"),
            CatalogError::IndexExists(name) => write!(f, "index {name} already exists"),
            CatalogError::NoSuchTable(name) => write!(f, "no such table: {name}"),
            CatalogError::NoSuchIndex(name) => write!(f, "no such index: {name}"),
            CatalogError::NoSuchColumn { table, column } => {
                write!(f, "no such column: {table}.{column}")
            }
            CatalogError::DuplicateColumn { table, column } => {
                write!(f, "column {column} appears twice in {table}")
            }
            CatalogError::NoColumns(name) => write!(f, "{name} has no columns"),
            CatalogError::MultiplePrimaryKeys(table) => {
                write!(f, "table {table} has more than one primary key")
            }
            CatalogError::BadDefault {
                table,
                column,
                reason,
            } => write!(f, "bad default for {table}.{column}: {reason}"),
        }
    }
}

impl std::error::Error for CatalogError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            CatalogError::Io(error) => Some(error),
            CatalogError::Parse(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for CatalogError {
    fn from(error: io::Error) -> CatalogError {
        CatalogError::Io(error)
    }
}

impl From<ParseError> for CatalogError {
    fn from(error: ParseError) -> CatalogError {
        CatalogError::Parse(error)
    }
}

/// One column of a stored table.
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnSchema {
    pub name: String,
    pub column_type: ColumnType,
    pub primary_key: bool,
    pub not_null: bool,
    pub unique: bool,
    /// The `DEFAULT› value, which must be a literal.
    pub default: Option<Value>,
}

impl ColumnSchema {
    /// Whether `NULL› may be stored. Primary key columns never allow it.
    pub fn accepts_null(&self) -> bool {
        !self.not_null && !self.primary_key
    }
}

/// A stored table definition.
#[derive(Debug, Clone, PartialEq)]
pub struct TableSchema {
    pub name: String,
    pub columns: Vec<ColumnSchema>,
    /// The primary key columns in key order. Empty when there is none.
    pub primary_key: Vec<String>,
    /// Table-level `UNIQUE› constraints, each a list of column names.
    pub unique_keys: Vec<Vec<String>>,
    /// The first page of the table's B-tree, once one exists.
    pub root_page: Option<u64>,
}

impl TableSchema {
    pub fn column(&self, name: &str) -> Option<&ColumnSchema> {
        self.columns.iter().find(|column| same(&column.name, name))
    }

    /// The position of a column in the table, for addressing row values.
    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.columns
            .iter()
            .position(|column| same(&column.name, name))
    }
}

/// A stored index definition.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexSchema {
    pub name: String,
    pub table: String,
    pub columns: Vec<String>,
    pub unique: bool,
    /// The first page of the index's B-tree, once one exists.
    pub root_page: Option<u64>,
}

fn same(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// Find each name among the columns and return the stored spelling. Unknown
/// and repeated names are errors.
fn resolve_columns(
    table: &str,
    columns: &[ColumnSchema],
    names: &[String],
) -> Result<Vec<String>, CatalogError> {
    let mut resolved: Vec<String> = Vec::with_capacity(names.len());
    for name in names {
        let column = columns
            .iter()
            .find(|column| same(&column.name, name))
            .ok_or_else(|| CatalogError::NoSuchColumn {
                table: table.to_string(),
                column: name.clone(),
            })?;
        if resolved.contains(&column.name) {
            return Err(CatalogError::DuplicateColumn {
                table: table.to_string(),
                column: name.clone(),
            });
        }
        resolved.push(column.name.clone());
    }
    Ok(resolved)
}

/// The value of a `DEFAULT› expression: a literal, optionally signed.
fn default_value(expr: &Expr) -> Result<Value, String> {
    match expr {
        Expr::Literal(literal) => Ok(Value::from_literal(literal)),
        Expr::Unary { op, expr } if matches!(op, UnaryOp::Neg | UnaryOp::Pos) => {
            let negate = matches!(op, UnaryOp::Neg);
            match (default_value(expr)?, negate) {
                (value @ (Value::Integer(_) | Value::Real(_)), false) => Ok(value),
                (Value::Integer(v), true) => v
                    .checked_neg()
                    .map(Value::Integer)
                    .ok_or_else(|| "integer is out of range".to_string()),
                (Value::Real(v), true) => Ok(Value::Real(-v)),
                _ => Err("a sign needs a number".to_string()),
            }
        }
        _ => Err("only literal values are supported".to_string()),
    }
}

fn build_table(stmt: &CreateTable) -> Result<TableSchema, CatalogError> {
    if stmt.columns.is_empty() {
        return Err(CatalogError::NoColumns(stmt.name.clone()));
    }
    let mut columns: Vec<ColumnSchema> = Vec::with_capacity(stmt.columns.len());
    for def in &stmt.columns {
        if columns.iter().any(|column| same(&column.name, &def.name)) {
            return Err(CatalogError::DuplicateColumn {
                table: stmt.name.clone(),
                column: def.name.clone(),
            });
        }
        let column_type = ColumnType::from_ast(def.data_type);
        let default = match &def.default {
            None => None,
            Some(expr) => {
                let bad = |reason: String| CatalogError::BadDefault {
                    table: stmt.name.clone(),
                    column: def.name.clone(),
                    reason,
                };
                let value = default_value(expr).map_err(bad)?;
                let required = def.not_null || def.primary_key;
                let value = value.into_column(column_type, required).map_err(|error| {
                    CatalogError::BadDefault {
                        table: stmt.name.clone(),
                        column: def.name.clone(),
                        reason: error.to_string(),
                    }
                })?;
                Some(value)
            }
        };
        columns.push(ColumnSchema {
            name: def.name.clone(),
            column_type,
            primary_key: def.primary_key,
            not_null: def.not_null,
            unique: def.unique,
            default,
        });
    }

    let inline = columns.iter().filter(|column| column.primary_key).count();
    let primary_key = if !stmt.primary_key.is_empty() {
        if inline > 0 {
            return Err(CatalogError::MultiplePrimaryKeys(stmt.name.clone()));
        }
        let names = resolve_columns(&stmt.name, &columns, &stmt.primary_key)?;
        for column in &mut columns {
            column.primary_key = names.contains(&column.name);
        }
        names
    } else if inline > 1 {
        return Err(CatalogError::MultiplePrimaryKeys(stmt.name.clone()));
    } else {
        columns
            .iter()
            .filter(|column| column.primary_key)
            .map(|column| column.name.clone())
            .collect()
    };

    let unique_keys = stmt
        .unique_keys
        .iter()
        .map(|key| {
            if key.is_empty() {
                return Err(CatalogError::NoColumns(stmt.name.clone()));
            }
            resolve_columns(&stmt.name, &columns, key)
        })
        .collect::<Result<Vec<_>, _>>()?;

    Ok(TableSchema {
        name: stmt.name.clone(),
        columns,
        primary_key,
        unique_keys,
        root_page: None,
    })
}

/// All table and index definitions in a database.
#[derive(Debug, Clone, Default)]
pub struct Catalog {
    tables: Vec<TableSchema>,
    indexes: Vec<IndexSchema>,
}

impl Catalog {
    /// An empty catalog that is not tied to any file.
    pub fn new() -> Catalog {
        Catalog::default()
    }

    /// Tables in the order they were created.
    pub fn tables(&self) -> &[TableSchema] {
        &self.tables
    }

    /// Indexes in the order they were created.
    pub fn indexes(&self) -> &[IndexSchema] {
        &self.indexes
    }

    pub fn table(&self, name: &str) -> Option<&TableSchema> {
        self.tables.iter().find(|table| same(&table.name, name))
    }

    /// Add a table in memory. Nothing is written until the catalog is saved.
    ///
    /// Returns `false› without changing anything when the table exists and
    /// the statement says `IF NOT EXISTS›.
    pub fn add_table(&mut self, stmt: &CreateTable) -> Result<bool, CatalogError> {
        if self.table(&stmt.name).is_some() {
            return if stmt.if_not_exists {
                Ok(false)
            } else {
                Err(CatalogError::TableExists(stmt.name.clone()))
            };
        }
        let table = build_table(stmt)?;
        self.tables.push(table);
        Ok(true)
    }
}

impl Catalog {
    pub fn index(&self, name: &str) -> Option<&IndexSchema> {
        self.indexes.iter().find(|index| same(&index.name, name))
    }

    /// The indexes on one table, in the order they were created.
    pub fn indexes_for_table<'a>(
        &'a self,
        table: &'a str,
    ) -> impl Iterator<Item = &'a IndexSchema> {
        self.indexes
            .iter()
            .filter(move |index| same(&index.table, table))
    }

    /// Add an index in memory. The table and every column must exist.
    ///
    /// Returns `false› without changing anything when the index exists and
    /// the statement says `IF NOT EXISTS›.
    pub fn add_index(&mut self, stmt: &CreateIndex) -> Result<bool, CatalogError> {
        if self.index(&stmt.name).is_some() {
            return if stmt.if_not_exists {
                Ok(false)
            } else {
                Err(CatalogError::IndexExists(stmt.name.clone()))
            };
        }
        let table = self
            .table(&stmt.table)
            .ok_or_else(|| CatalogError::NoSuchTable(stmt.table.clone()))?;
        if stmt.columns.is_empty() {
            return Err(CatalogError::NoColumns(stmt.name.clone()));
        }
        let columns = resolve_columns(&table.name, &table.columns, &stmt.columns)?;
        let table = table.name.clone();
        self.indexes.push(IndexSchema {
            name: stmt.name.clone(),
            table,
            columns,
            unique: stmt.unique,
            root_page: None,
        });
        Ok(true)
    }

    /// Remove a table and its indexes in memory.
    ///
    /// A missing table is an error unless `if_exists› is set, in which case
    /// the result is `false›.
    pub fn remove_table(&mut self, name: &str, if_exists: bool) -> Result<bool, CatalogError> {
        let Some(position) = self.tables.iter().position(|table| same(&table.name, name)) else {
            return if if_exists {
                Ok(false)
            } else {
                Err(CatalogError::NoSuchTable(name.to_string()))
            };
        };
        let removed = self.tables.remove(position);
        self.indexes
            .retain(|index| !same(&index.table, &removed.name));
        Ok(true)
    }

    /// Remove an index in memory.
    ///
    /// A missing index is an error unless `if_exists› is set, in which case
    /// the result is `false›.
    pub fn remove_index(&mut self, name: &str, if_exists: bool) -> Result<bool, CatalogError> {
        let Some(position) = self
            .indexes
            .iter()
            .position(|index| same(&index.name, name))
        else {
            return if if_exists {
                Ok(false)
            } else {
                Err(CatalogError::NoSuchIndex(name.to_string()))
            };
        };
        self.indexes.remove(position);
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ast::Statement, parser::parse_statement};

    fn create_table(sql: &str) -> CreateTable {
        match parse_statement(sql).unwrap() {
            Statement::CreateTable(stmt) => stmt,
            other => panic!("not a CREATE TABLE: {other:?}"),
        }
    }

    fn create_index(sql: &str) -> CreateIndex {
        match parse_statement(sql).unwrap() {
            Statement::CreateIndex(stmt) => stmt,
            other => panic!("not a CREATE INDEX: {other:?}"),
        }
    }

    #[test]
    fn table_columns_and_constraints_are_kept() {
        let mut catalog = Catalog::new();
        let stmt = create_table(
            "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL, score REAL, \
             photo BLOB, email TEXT UNIQUE)",
        );
        assert!(catalog.add_table(&stmt).unwrap());
        let table = catalog.table("users").unwrap();
        let shape: Vec<_> = table
            .columns
            .iter()
            .map(|c| {
                (
                    c.name.as_str(),
                    c.column_type,
                    c.primary_key,
                    c.not_null,
                    c.unique,
                )
            })
            .collect();
        assert_eq!(
            shape,
            vec![
                ("id", ColumnType::Integer, true, false, false),
                ("name", ColumnType::Text, false, true, false),
                ("score", ColumnType::Real, false, false, false),
                ("photo", ColumnType::Blob, false, false, false),
                ("email", ColumnType::Text, false, false, true),
            ]
        );
        assert_eq!(table.primary_key, vec!["id"]);
        assert_eq!(table.root_page, None);
        assert!(!table.column("id").unwrap().accepts_null());
        assert!(!table.column("name").unwrap().accepts_null());
        assert!(table.column("score").unwrap().accepts_null());
        assert_eq!(table.column_index("photo"), Some(3));
        assert_eq!(table.column_index("missing"), None);
    }

    #[test]
    fn table_level_keys_are_resolved_and_marked() {
        let mut catalog = Catalog::new();
        let stmt = create_table(
            "CREATE TABLE t (A INTEGER, b INTEGER, c TEXT, PRIMARY KEY (a, B), UNIQUE (c))",
        );
        catalog.add_table(&stmt).unwrap();
        let table = catalog.table("t").unwrap();
        assert_eq!(table.primary_key, vec!["A", "b"]);
        assert_eq!(table.unique_keys, vec![vec!["c".to_string()]]);
        assert!(table.columns[0].primary_key && table.columns[1].primary_key);
        assert!(!table.columns[2].primary_key);
    }

    #[test]
    fn names_match_without_regard_to_case() {
        let mut catalog = Catalog::new();
        catalog
            .add_table(&create_table("CREATE TABLE Users (Id INTEGER)"))
            .unwrap();
        assert_eq!(catalog.table("uSERS").unwrap().name, "Users");
        assert!(catalog.table("user").is_none());
        assert!(matches!(
            catalog.add_table(&create_table("CREATE TABLE USERS (x INTEGER)")),
            Err(CatalogError::TableExists(_))
        ));
        assert_eq!(catalog.tables().len(), 1);
    }

    #[test]
    fn if_not_exists_skips_an_existing_table() {
        let mut catalog = Catalog::new();
        catalog
            .add_table(&create_table("CREATE TABLE t (a INTEGER)"))
            .unwrap();
        let again = create_table("CREATE TABLE IF NOT EXISTS t (b TEXT)");
        assert!(!catalog.add_table(&again).unwrap());
        assert_eq!(catalog.table("t").unwrap().columns[0].name, "a");
    }

    #[test]
    fn bad_tables_are_rejected() {
        let mut catalog = Catalog::new();
        let duplicate = create_table("CREATE TABLE t (a INTEGER, A TEXT)");
        assert!(matches!(
            catalog.add_table(&duplicate),
            Err(CatalogError::DuplicateColumn { .. })
        ));
        let empty = CreateTable {
            name: "t".to_string(),
            if_not_exists: false,
            columns: Vec::new(),
            primary_key: Vec::new(),
            unique_keys: Vec::new(),
        };
        assert!(matches!(
            catalog.add_table(&empty),
            Err(CatalogError::NoColumns(_))
        ));
        let two = create_table("CREATE TABLE t (a INTEGER PRIMARY KEY, b INTEGER PRIMARY KEY)");
        assert!(matches!(
            catalog.add_table(&two),
            Err(CatalogError::MultiplePrimaryKeys(_))
        ));
        let both =
            create_table("CREATE TABLE t (a INTEGER PRIMARY KEY, b INTEGER, PRIMARY KEY (b))");
        assert!(matches!(
            catalog.add_table(&both),
            Err(CatalogError::MultiplePrimaryKeys(_))
        ));
        let missing = create_table("CREATE TABLE t (a INTEGER, PRIMARY KEY (nope))");
        assert!(matches!(
            catalog.add_table(&missing),
            Err(CatalogError::NoSuchColumn { .. })
        ));
        let repeated = create_table("CREATE TABLE t (a INTEGER, PRIMARY KEY (a, a))");
        assert!(matches!(
            catalog.add_table(&repeated),
            Err(CatalogError::DuplicateColumn { .. })
        ));
        let unique = create_table("CREATE TABLE t (a INTEGER, UNIQUE (b))");
        assert!(matches!(
            catalog.add_table(&unique),
            Err(CatalogError::NoSuchColumn { .. })
        ));
        assert!(catalog.tables().is_empty());
    }

    #[test]
    fn defaults_are_checked_against_the_column() {
        let mut catalog = Catalog::new();
        let stmt = create_table(
            "CREATE TABLE t (a INTEGER DEFAULT -5, b REAL DEFAULT 2, c TEXT DEFAULT 'x', \
             d BLOB DEFAULT x'0102', e INTEGER DEFAULT NULL, f INTEGER DEFAULT +7)",
        );
        catalog.add_table(&stmt).unwrap();
        let defaults: Vec<_> = catalog
            .table("t")
            .unwrap()
            .columns
            .iter()
            .map(|c| c.default.clone())
            .collect();
        assert_eq!(
            defaults,
            vec![
                Some(Value::Integer(-5)),
                Some(Value::Real(2.0)),
                Some(Value::Text("x".to_string())),
                Some(Value::Blob(vec![1, 2])),
                Some(Value::Null),
                Some(Value::Integer(7)),
            ]
        );
        for sql in [
            "CREATE TABLE u (a INTEGER DEFAULT 'text')",
            "CREATE TABLE u (a INTEGER NOT NULL DEFAULT NULL)",
            "CREATE TABLE u (a INTEGER DEFAULT 1 + 2)",
            "CREATE TABLE u (a INTEGER DEFAULT -'x')",
            "CREATE TABLE u (a TEXT DEFAULT b)",
        ] {
            assert!(
                matches!(
                    catalog.add_table(&create_table(sql)),
                    Err(CatalogError::BadDefault { .. })
                ),
                "{sql}"
            );
        }
    }

    fn catalog_with_users() -> Catalog {
        let mut catalog = Catalog::new();
        catalog
            .add_table(&create_table(
                "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT, age INTEGER)",
            ))
            .unwrap();
        catalog
    }

    #[test]
    fn indexes_are_stored_with_the_table_spelling() {
        let mut catalog = catalog_with_users();
        let stmt = create_index("CREATE UNIQUE INDEX by_name ON USERS (NAME, age)");
        assert!(catalog.add_index(&stmt).unwrap());
        let index = catalog.index("BY_NAME").unwrap();
        assert_eq!(index.table, "users");
        assert_eq!(index.columns, vec!["name", "age"]);
        assert!(index.unique);
        assert_eq!(index.root_page, None);
        assert_eq!(catalog.indexes_for_table("users").count(), 1);
        assert_eq!(catalog.indexes_for_table("other").count(), 0);
    }

    #[test]
    fn bad_indexes_are_rejected() {
        let mut catalog = catalog_with_users();
        catalog
            .add_index(&create_index("CREATE INDEX i ON users (name)"))
            .unwrap();
        assert!(matches!(
            catalog.add_index(&create_index("CREATE INDEX i ON users (age)")),
            Err(CatalogError::IndexExists(_))
        ));
        assert!(matches!(
            catalog.add_index(&create_index("CREATE INDEX j ON nowhere (a)")),
            Err(CatalogError::NoSuchTable(_))
        ));
        assert!(matches!(
            catalog.add_index(&create_index("CREATE INDEX j ON users (nope)")),
            Err(CatalogError::NoSuchColumn { .. })
        ));
        assert!(matches!(
            catalog.add_index(&create_index("CREATE INDEX j ON users (age, AGE)")),
            Err(CatalogError::DuplicateColumn { .. })
        ));
        assert_eq!(catalog.indexes().len(), 1);
    }

    #[test]
    fn if_not_exists_skips_an_existing_index() {
        let mut catalog = catalog_with_users();
        catalog
            .add_index(&create_index("CREATE INDEX i ON users (name)"))
            .unwrap();
        let again = create_index("CREATE INDEX IF NOT EXISTS i ON users (age)");
        assert!(!catalog.add_index(&again).unwrap());
        assert_eq!(catalog.index("i").unwrap().columns, vec!["name"]);
    }

    #[test]
    fn dropping_a_table_drops_its_indexes() {
        let mut catalog = catalog_with_users();
        catalog
            .add_table(&create_table("CREATE TABLE other (x INTEGER)"))
            .unwrap();
        catalog
            .add_index(&create_index("CREATE INDEX a ON users (name)"))
            .unwrap();
        catalog
            .add_index(&create_index("CREATE INDEX b ON other (x)"))
            .unwrap();
        assert!(catalog.remove_table("USERS", false).unwrap());
        assert!(catalog.table("users").is_none());
        assert!(catalog.index("a").is_none());
        assert!(catalog.index("b").is_some());
        assert!(matches!(
            catalog.remove_table("users", false),
            Err(CatalogError::NoSuchTable(_))
        ));
        assert!(!catalog.remove_table("users", true).unwrap());
    }

    #[test]
    fn dropping_an_index_keeps_the_table() {
        let mut catalog = catalog_with_users();
        catalog
            .add_index(&create_index("CREATE INDEX a ON users (name)"))
            .unwrap();
        assert!(catalog.remove_index("a", false).unwrap());
        assert!(catalog.table("users").is_some());
        assert!(matches!(
            catalog.remove_index("a", false),
            Err(CatalogError::NoSuchIndex(_))
        ));
        assert!(!catalog.remove_index("a", true).unwrap());
    }
}
