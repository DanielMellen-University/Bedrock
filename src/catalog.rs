//! The catalog: table and index definitions kept inside the database file.
//!
//! The catalog lives in a chain of pages that starts at page 0, so it is always
//! found without a pointer. Each page has a 24 byte header, all little-endian:
//! the bytes `BCAT`, a `u32` format version, the `u64` number of the next page
//! in the chain (0 ends the chain, since page 0 is never a later link), a `u32`
//! payload length and a CRC-32 of the header up to the checksum plus the
//! payload. The payloads of all pages joined together are the catalog bytes
//! written by [`Catalog::to_bytes`]. When the catalog grows it takes more
//! pages from the end of the file. When it shrinks the extra pages stay in the
//! chain with empty payloads, so no page is lost.
//!
//! Names are matched without regard to ASCII case, and the spelling used when
//! the table or column was created is kept.
//!
//! Catalog changes are written straight to the pager and synced. They do not
//! go through the write-ahead log yet.

use std::{fmt, io};

use crate::{
    ast::{CreateIndex, CreateTable, Expr, Statement, UnaryOp},
    pager::{PAGE_SIZE, Pager},
    parser::{ParseError, parse_statement},
    types::{ColumnType, Value},
    wal::crc32,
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
    /// The statement is not a `CREATE` or `DROP` of a table or index.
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
    /// The `DEFAULT` value, which must be a literal.
    pub default: Option<Value>,
}

impl ColumnSchema {
    /// Whether `NULL` may be stored. Primary key columns never allow it.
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
    /// Table-level `UNIQUE` constraints, each a list of column names.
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

/// The value of a `DEFAULT` expression: a literal, optionally signed.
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
    chain: Vec<u64>,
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
    /// Returns `false` without changing anything when the table exists and
    /// the statement says `IF NOT EXISTS`.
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
    /// Returns `false` without changing anything when the index exists and
    /// the statement says `IF NOT EXISTS`.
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
    /// A missing table is an error unless `if_exists` is set, in which case
    /// the result is `false`.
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
    /// A missing index is an error unless `if_exists` is set, in which case
    /// the result is `false`.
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

const FLAG_PRIMARY_KEY: u8 = 1;
const FLAG_NOT_NULL: u8 = 2;
const FLAG_UNIQUE: u8 = 4;

fn put_count(out: &mut Vec<u8>, count: usize) -> Result<(), CatalogError> {
    let count = u32::try_from(count).map_err(|_| CatalogError::TooLarge("list"))?;
    out.extend_from_slice(&count.to_le_bytes());
    Ok(())
}

fn put_str(out: &mut Vec<u8>, text: &str) -> Result<(), CatalogError> {
    put_count(out, text.len()).map_err(|_| CatalogError::TooLarge("name"))?;
    out.extend_from_slice(text.as_bytes());
    Ok(())
}

fn put_strs(out: &mut Vec<u8>, texts: &[String]) -> Result<(), CatalogError> {
    put_count(out, texts.len())?;
    for text in texts {
        put_str(out, text)?;
    }
    Ok(())
}

fn put_root(out: &mut Vec<u8>, root: Option<u64>) {
    match root {
        None => out.push(0),
        Some(page) => {
            out.push(1);
            out.extend_from_slice(&page.to_le_bytes());
        }
    }
}

fn put_table(out: &mut Vec<u8>, table: &TableSchema) -> Result<(), CatalogError> {
    put_str(out, &table.name)?;
    put_root(out, table.root_page);
    put_count(out, table.columns.len())?;
    for column in &table.columns {
        put_str(out, &column.name)?;
        out.push(column.column_type.tag());
        let mut flags = 0;
        if column.primary_key {
            flags |= FLAG_PRIMARY_KEY;
        }
        if column.not_null {
            flags |= FLAG_NOT_NULL;
        }
        if column.unique {
            flags |= FLAG_UNIQUE;
        }
        out.push(flags);
        match &column.default {
            None => out.push(0),
            Some(value) => {
                out.push(1);
                value
                    .encode(out)
                    .map_err(|_| CatalogError::TooLarge("default value"))?;
            }
        }
    }
    put_strs(out, &table.primary_key)?;
    put_count(out, table.unique_keys.len())?;
    for key in &table.unique_keys {
        put_strs(out, key)?;
    }
    Ok(())
}

fn put_index(out: &mut Vec<u8>, index: &IndexSchema) -> Result<(), CatalogError> {
    put_str(out, &index.name)?;
    put_str(out, &index.table)?;
    out.push(u8::from(index.unique));
    put_root(out, index.root_page);
    put_strs(out, &index.columns)
}

fn corrupt<T>(reason: &str) -> Result<T, CatalogError> {
    Err(CatalogError::Corrupt(reason.to_string()))
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], CatalogError> {
        let end = self
            .pos
            .checked_add(len)
            .filter(|&end| end <= self.buf.len());
        let Some(end) = end else {
            return corrupt("catalog data ends early");
        };
        let bytes = &self.buf[self.pos..end];
        self.pos = end;
        Ok(bytes)
    }

    fn u8(&mut self) -> Result<u8, CatalogError> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, CatalogError> {
        let mut bytes = [0; 4];
        bytes.copy_from_slice(self.take(4)?);
        Ok(u32::from_le_bytes(bytes))
    }

    fn count(&mut self) -> Result<usize, CatalogError> {
        Ok(self.u32()? as usize)
    }

    fn string(&mut self) -> Result<String, CatalogError> {
        let len = self.count()?;
        match std::str::from_utf8(self.take(len)?) {
            Ok(text) => Ok(text.to_string()),
            Err(_) => corrupt("a name is not valid UTF-8"),
        }
    }

    fn strings(&mut self) -> Result<Vec<String>, CatalogError> {
        let count = self.count()?;
        let mut texts = Vec::new();
        for _ in 0..count {
            texts.push(self.string()?);
        }
        Ok(texts)
    }

    fn root(&mut self) -> Result<Option<u64>, CatalogError> {
        match self.u8()? {
            0 => Ok(None),
            1 => {
                let mut bytes = [0; 8];
                bytes.copy_from_slice(self.take(8)?);
                Ok(Some(u64::from_le_bytes(bytes)))
            }
            _ => corrupt("bad root page flag"),
        }
    }

    fn column(&mut self) -> Result<ColumnSchema, CatalogError> {
        let name = self.string()?;
        let Some(column_type) = ColumnType::from_tag(self.u8()?) else {
            return corrupt("unknown column type");
        };
        let flags = self.u8()?;
        if flags & !(FLAG_PRIMARY_KEY | FLAG_NOT_NULL | FLAG_UNIQUE) != 0 {
            return corrupt("unknown column flags");
        }
        let default = match self.u8()? {
            0 => None,
            1 => {
                let (value, used) = Value::decode(&self.buf[self.pos..])
                    .map_err(|error| CatalogError::Corrupt(error.to_string()))?;
                self.pos += used;
                Some(value)
            }
            _ => return corrupt("bad default flag"),
        };
        Ok(ColumnSchema {
            name,
            column_type,
            primary_key: flags & FLAG_PRIMARY_KEY != 0,
            not_null: flags & FLAG_NOT_NULL != 0,
            unique: flags & FLAG_UNIQUE != 0,
            default,
        })
    }

    fn table(&mut self) -> Result<TableSchema, CatalogError> {
        let name = self.string()?;
        let root_page = self.root()?;
        let column_count = self.count()?;
        let mut columns = Vec::new();
        for _ in 0..column_count {
            columns.push(self.column()?);
        }
        let primary_key = self.strings()?;
        let key_count = self.count()?;
        let mut unique_keys = Vec::new();
        for _ in 0..key_count {
            unique_keys.push(self.strings()?);
        }
        Ok(TableSchema {
            name,
            columns,
            primary_key,
            unique_keys,
            root_page,
        })
    }

    fn index(&mut self) -> Result<IndexSchema, CatalogError> {
        let name = self.string()?;
        let table = self.string()?;
        let unique = match self.u8()? {
            0 => false,
            1 => true,
            _ => return corrupt("bad unique flag"),
        };
        let root_page = self.root()?;
        let columns = self.strings()?;
        Ok(IndexSchema {
            name,
            table,
            columns,
            unique,
            root_page,
        })
    }
}

impl Catalog {
    /// The catalog as bytes: a `u32` table count and the tables, then a `u32`
    /// index count and the indexes. Text is a `u32` length and UTF-8 bytes.
    pub fn to_bytes(&self) -> Result<Vec<u8>, CatalogError> {
        let mut out = Vec::new();
        put_count(&mut out, self.tables.len())?;
        for table in &self.tables {
            put_table(&mut out, table)?;
        }
        put_count(&mut out, self.indexes.len())?;
        for index in &self.indexes {
            put_index(&mut out, index)?;
        }
        Ok(out)
    }

    /// Read a catalog written by [`Catalog::to_bytes`]. Damaged or inconsistent
    /// bytes give `CatalogError::Corrupt`.
    pub fn from_bytes(bytes: &[u8]) -> Result<Catalog, CatalogError> {
        let mut reader = Reader { buf: bytes, pos: 0 };
        let mut catalog = Catalog::new();
        for _ in 0..reader.count()? {
            catalog.tables.push(reader.table()?);
        }
        for _ in 0..reader.count()? {
            catalog.indexes.push(reader.index()?);
        }
        if reader.pos != bytes.len() {
            return corrupt("bytes left after the last index");
        }
        catalog.check()?;
        Ok(catalog)
    }

    /// Check what the byte format cannot: unique names and references.
    fn check(&self) -> Result<(), CatalogError> {
        for (i, table) in self.tables.iter().enumerate() {
            if self.tables[..i]
                .iter()
                .any(|other| same(&other.name, &table.name))
            {
                return corrupt("two tables share a name");
            }
            if table.columns.is_empty() {
                return corrupt("a table has no columns");
            }
            for (j, column) in table.columns.iter().enumerate() {
                if table.columns[..j]
                    .iter()
                    .any(|other| same(&other.name, &column.name))
                {
                    return corrupt("two columns share a name");
                }
            }
            let keys = std::iter::once(&table.primary_key).chain(&table.unique_keys);
            for key in keys {
                if key.iter().any(|name| table.column(name).is_none()) {
                    return corrupt("a key names a missing column");
                }
            }
        }
        for (i, index) in self.indexes.iter().enumerate() {
            if self.indexes[..i]
                .iter()
                .any(|other| same(&other.name, &index.name))
            {
                return corrupt("two indexes share a name");
            }
            let Some(table) = self.table(&index.table) else {
                return corrupt("an index names a missing table");
            };
            if index.columns.is_empty()
                || index
                    .columns
                    .iter()
                    .any(|name| table.column(name).is_none())
            {
                return corrupt("an index names a missing column");
            }
        }
        Ok(())
    }
}

const PAGE_MAGIC: &[u8; 4] = b"BCAT";
const PAGE_VERSION: u32 = 1;
const PAGE_HEADER_LEN: usize = 24;
const PAYLOAD_MAX: usize = PAGE_SIZE - PAGE_HEADER_LEN;

fn page_checksum(page: &[u8; PAGE_SIZE], payload_len: usize) -> u32 {
    let mut covered = page[..20].to_vec();
    covered.extend_from_slice(&page[PAGE_HEADER_LEN..PAGE_HEADER_LEN + payload_len]);
    crc32(&covered)
}

fn build_page(next: u64, payload: &[u8]) -> [u8; PAGE_SIZE] {
    let mut page = [0; PAGE_SIZE];
    page[..4].copy_from_slice(PAGE_MAGIC);
    page[4..8].copy_from_slice(&PAGE_VERSION.to_le_bytes());
    page[8..16].copy_from_slice(&next.to_le_bytes());
    page[16..20].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    page[PAGE_HEADER_LEN..PAGE_HEADER_LEN + payload.len()].copy_from_slice(payload);
    let checksum = page_checksum(&page, payload.len());
    page[20..24].copy_from_slice(&checksum.to_le_bytes());
    page
}

/// Check a catalog page and return the next page number and the payload.
fn parse_page(page: &[u8; PAGE_SIZE]) -> Result<(u64, &[u8]), CatalogError> {
    if &page[..4] != PAGE_MAGIC {
        return corrupt("page is not a catalog page");
    }
    if page[4..8] != PAGE_VERSION.to_le_bytes() {
        return corrupt("unsupported catalog version");
    }
    let payload_len = u32::from_le_bytes([page[16], page[17], page[18], page[19]]) as usize;
    if payload_len > PAYLOAD_MAX {
        return corrupt("catalog page length is out of range");
    }
    let stored = u32::from_le_bytes([page[20], page[21], page[22], page[23]]);
    if stored != page_checksum(page, payload_len) {
        return corrupt("catalog page checksum does not match");
    }
    let mut next = [0; 8];
    next.copy_from_slice(&page[8..16]);
    Ok((
        u64::from_le_bytes(next),
        &page[PAGE_HEADER_LEN..PAGE_HEADER_LEN + payload_len],
    ))
}

impl Catalog {
    /// Read the catalog from a database file. A file with no pages yet has an
    /// empty catalog. Page 0 of any other file must be a catalog page.
    pub fn open(pager: &mut Pager) -> Result<Catalog, CatalogError> {
        if pager.page_count() == 0 {
            return Ok(Catalog::new());
        }
        let mut bytes = Vec::new();
        let mut chain: Vec<u64> = Vec::new();
        let mut page = [0; PAGE_SIZE];
        let mut number = 0;
        loop {
            if number >= pager.page_count() {
                return corrupt("catalog chain leaves the file");
            }
            if chain.contains(&number) {
                return corrupt("catalog chain loops");
            }
            pager.read_page(number, &mut page)?;
            let (next, payload) = parse_page(&page)?;
            bytes.extend_from_slice(payload);
            chain.push(number);
            if next == 0 {
                break;
            }
            number = next;
        }
        let mut catalog = Catalog::from_bytes(&bytes)?;
        catalog.chain = chain;
        Ok(catalog)
    }

    /// Write the catalog to the file and sync it.
    ///
    /// Pages already in the chain are reused. More are appended when the
    /// catalog no longer fits. The tail of the chain is written first, so the
    /// head page never points at a page that was not written.
    pub fn save(&mut self, pager: &mut Pager) -> Result<(), CatalogError> {
        let bytes = self.to_bytes()?;
        let chunks: Vec<&[u8]> = bytes.chunks(PAYLOAD_MAX).collect();
        if self.chain.is_empty() && pager.page_count() > 0 {
            return corrupt("page 0 belongs to something other than the catalog");
        }
        let mut pages = self.chain.clone();
        while pages.len() < chunks.len() {
            pages.push(pager.append_page(&[0; PAGE_SIZE])?);
        }
        for (i, &number) in pages.iter().enumerate().rev() {
            let next = pages.get(i + 1).copied().unwrap_or(0);
            let payload = chunks.get(i).copied().unwrap_or(&[]);
            pager.write_page(number, &build_page(next, payload))?;
        }
        pager.sync()?;
        self.chain = pages;
        Ok(())
    }

    /// The pages the catalog occupies, in chain order.
    pub fn pages(&self) -> &[u64] {
        &self.chain
    }
}

type Contents = (Vec<TableSchema>, Vec<IndexSchema>);

impl Catalog {
    fn contents(&self) -> Contents {
        (self.tables.clone(), self.indexes.clone())
    }

    /// Save, and put the old definitions back if the write fails.
    fn save_or_undo(&mut self, pager: &mut Pager, undo: Contents) -> Result<(), CatalogError> {
        let result = self.save(pager);
        if result.is_err() {
            (self.tables, self.indexes) = undo;
        }
        result
    }

    /// Create a table and save the catalog. Returns `false` when the table
    /// exists and the statement says `IF NOT EXISTS`.
    pub fn create_table(
        &mut self,
        pager: &mut Pager,
        stmt: &CreateTable,
    ) -> Result<bool, CatalogError> {
        let undo = self.contents();
        let created = self.add_table(stmt)?;
        if created {
            self.save_or_undo(pager, undo)?;
        }
        Ok(created)
    }

    /// Parse one `CREATE TABLE` statement and create the table.
    pub fn create_table_from_sql(
        &mut self,
        pager: &mut Pager,
        sql: &str,
    ) -> Result<bool, CatalogError> {
        match parse_statement(sql)? {
            Statement::CreateTable(stmt) => self.create_table(pager, &stmt),
            _ => Err(CatalogError::NotDdl),
        }
    }

    /// Create an index and save the catalog. Returns `false` when the index
    /// exists and the statement says `IF NOT EXISTS`.
    pub fn create_index(
        &mut self,
        pager: &mut Pager,
        stmt: &CreateIndex,
    ) -> Result<bool, CatalogError> {
        let undo = self.contents();
        let created = self.add_index(stmt)?;
        if created {
            self.save_or_undo(pager, undo)?;
        }
        Ok(created)
    }

    /// Drop a table and its indexes, then save the catalog.
    pub fn drop_table(
        &mut self,
        pager: &mut Pager,
        name: &str,
        if_exists: bool,
    ) -> Result<bool, CatalogError> {
        let undo = self.contents();
        let dropped = self.remove_table(name, if_exists)?;
        if dropped {
            self.save_or_undo(pager, undo)?;
        }
        Ok(dropped)
    }

    /// Drop an index, then save the catalog.
    pub fn drop_index(
        &mut self,
        pager: &mut Pager,
        name: &str,
        if_exists: bool,
    ) -> Result<bool, CatalogError> {
        let undo = self.contents();
        let dropped = self.remove_index(name, if_exists)?;
        if dropped {
            self.save_or_undo(pager, undo)?;
        }
        Ok(dropped)
    }

    /// Run a `CREATE TABLE`, `CREATE INDEX`, `DROP TABLE` or `DROP INDEX`
    /// statement. Returns whether the catalog changed. Other statements are
    /// `CatalogError::NotDdl`.
    pub fn execute(&mut self, pager: &mut Pager, stmt: &Statement) -> Result<bool, CatalogError> {
        match stmt {
            Statement::CreateTable(stmt) => self.create_table(pager, stmt),
            Statement::CreateIndex(stmt) => self.create_index(pager, stmt),
            Statement::DropTable { name, if_exists } => self.drop_table(pager, name, *if_exists),
            Statement::DropIndex { name, if_exists } => self.drop_index(pager, name, *if_exists),
            _ => Err(CatalogError::NotDdl),
        }
    }

    /// Record the first page of a table's B-tree and save the catalog.
    pub fn set_table_root(
        &mut self,
        pager: &mut Pager,
        name: &str,
        page: u64,
    ) -> Result<(), CatalogError> {
        let undo = self.contents();
        let table = self
            .tables
            .iter_mut()
            .find(|table| same(&table.name, name))
            .ok_or_else(|| CatalogError::NoSuchTable(name.to_string()))?;
        table.root_page = Some(page);
        self.save_or_undo(pager, undo)
    }

    /// Record the first page of an index's B-tree and save the catalog.
    pub fn set_index_root(
        &mut self,
        pager: &mut Pager,
        name: &str,
        page: u64,
    ) -> Result<(), CatalogError> {
        let undo = self.contents();
        let index = self
            .indexes
            .iter_mut()
            .find(|index| same(&index.name, name))
            .ok_or_else(|| CatalogError::NoSuchIndex(name.to_string()))?;
        index.root_page = Some(page);
        self.save_or_undo(pager, undo)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ast::Statement, parser::parse_statement};
    use std::{
        fs,
        path::PathBuf,
        sync::atomic::{AtomicUsize, Ordering},
    };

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

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("bedrock-catalog-{}-{id}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn db(&self) -> PathBuf {
            self.0.join("test.db")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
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

    fn busy_catalog() -> Catalog {
        let mut catalog = catalog_with_users();
        catalog
            .add_table(&create_table(
                "CREATE TABLE misc (a INTEGER DEFAULT -3, b REAL DEFAULT 1.5, c TEXT DEFAULT 'é', \
                 d BLOB DEFAULT x'00ff', e TEXT NOT NULL, f INTEGER, PRIMARY KEY (a, e), \
                 UNIQUE (b, c), UNIQUE (d))",
            ))
            .unwrap();
        catalog
            .add_index(&create_index("CREATE UNIQUE INDEX i ON misc (e, f)"))
            .unwrap();
        catalog
            .add_index(&create_index("CREATE INDEX j ON users (name)"))
            .unwrap();
        catalog.tables[0].root_page = Some(7);
        catalog.indexes[1].root_page = Some(u64::MAX);
        catalog
    }

    #[test]
    fn bytes_round_trip() {
        let catalog = busy_catalog();
        let bytes = catalog.to_bytes().unwrap();
        let back = Catalog::from_bytes(&bytes).unwrap();
        assert_eq!(back.tables(), catalog.tables());
        assert_eq!(back.indexes(), catalog.indexes());
        assert_eq!(back.to_bytes().unwrap(), bytes);
    }

    #[test]
    fn an_empty_catalog_round_trips() {
        let bytes = Catalog::new().to_bytes().unwrap();
        let back = Catalog::from_bytes(&bytes).unwrap();
        assert!(back.tables().is_empty() && back.indexes().is_empty());
    }

    #[test]
    fn every_truncation_is_an_error() {
        let bytes = busy_catalog().to_bytes().unwrap();
        for len in 0..bytes.len() {
            assert!(
                matches!(
                    Catalog::from_bytes(&bytes[..len]),
                    Err(CatalogError::Corrupt(_))
                ),
                "length {len}"
            );
        }
    }

    #[test]
    fn extra_bytes_are_an_error() {
        let mut bytes = busy_catalog().to_bytes().unwrap();
        bytes.push(0);
        assert!(matches!(
            Catalog::from_bytes(&bytes),
            Err(CatalogError::Corrupt(_))
        ));
    }

    #[test]
    fn inconsistent_definitions_are_an_error() {
        let mut missing_table = busy_catalog();
        missing_table.indexes[0].table = "gone".to_string();
        let mut missing_column = busy_catalog();
        missing_column.indexes[0].columns = vec!["gone".to_string()];
        let mut repeated = busy_catalog();
        repeated.tables.push(repeated.tables[0].clone());
        let mut bad_key = busy_catalog();
        bad_key.tables[0].primary_key = vec!["gone".to_string()];
        for catalog in [missing_table, missing_column, repeated, bad_key] {
            let bytes = catalog.to_bytes().unwrap();
            assert!(matches!(
                Catalog::from_bytes(&bytes),
                Err(CatalogError::Corrupt(_))
            ));
        }
    }

    #[test]
    fn unknown_column_types_and_flags_are_an_error() {
        let mut catalog = Catalog::new();
        catalog
            .add_table(&create_table("CREATE TABLE t (a INTEGER)"))
            .unwrap();
        let bytes = catalog.to_bytes().unwrap();
        // 4 byte count, 4 + 1 byte name, 1 byte root flag, 4 byte column
        // count, 4 + 1 byte column name, then the type and the flags.
        let type_at = 4 + 5 + 1 + 4 + 5;
        let mut bad_type = bytes.clone();
        bad_type[type_at] = 9;
        let mut bad_flags = bytes;
        bad_flags[type_at + 1] = 0x80;
        for damaged in [bad_type, bad_flags] {
            assert!(matches!(
                Catalog::from_bytes(&damaged),
                Err(CatalogError::Corrupt(_))
            ));
        }
    }

    #[test]
    fn a_new_file_has_an_empty_catalog() {
        let dir = TempDir::new();
        let mut pager = Pager::create(dir.db()).unwrap();
        let catalog = Catalog::open(&mut pager).unwrap();
        assert!(catalog.tables().is_empty());
        assert!(catalog.pages().is_empty());
        assert_eq!(pager.page_count(), 0);
    }

    #[test]
    fn the_first_save_takes_page_zero_and_reopens() {
        let dir = TempDir::new();
        let mut pager = Pager::create(dir.db()).unwrap();
        let mut catalog = catalog_with_users();
        catalog.save(&mut pager).unwrap();
        assert_eq!(catalog.pages(), &[0]);
        drop(pager);
        let mut pager = Pager::open(dir.db()).unwrap();
        let back = Catalog::open(&mut pager).unwrap();
        assert_eq!(back.tables(), catalog.tables());
        assert_eq!(back.pages(), &[0]);
    }

    #[test]
    fn a_big_catalog_spans_pages_and_shrinking_keeps_them_linked() {
        let dir = TempDir::new();
        let mut pager = Pager::create(dir.db()).unwrap();
        let mut catalog = Catalog::new();
        for i in 0..150 {
            let sql = format!(
                "CREATE TABLE table_number_{i} (id INTEGER PRIMARY KEY, name TEXT, note TEXT)"
            );
            catalog.add_table(&create_table(&sql)).unwrap();
        }
        catalog.save(&mut pager).unwrap();
        let pages = catalog.pages().to_vec();
        assert!(pages.len() > 1);
        assert_eq!(pager.page_count(), pages.len() as u64);
        let back = Catalog::open(&mut pager).unwrap();
        assert_eq!(back.tables(), catalog.tables());
        assert_eq!(back.pages(), pages);

        for i in 10..150 {
            catalog
                .remove_table(&format!("table_number_{i}"), false)
                .unwrap();
        }
        catalog.save(&mut pager).unwrap();
        assert_eq!(catalog.pages(), pages);
        assert_eq!(pager.page_count(), pages.len() as u64);
        let back = Catalog::open(&mut pager).unwrap();
        assert_eq!(back.tables().len(), 10);
        assert_eq!(back.pages(), pages);
    }

    #[test]
    fn other_data_in_page_zero_is_not_a_catalog() {
        let dir = TempDir::new();
        let mut pager = Pager::create(dir.db()).unwrap();
        pager.append_page(&[0; PAGE_SIZE]).unwrap();
        assert!(matches!(
            Catalog::open(&mut pager),
            Err(CatalogError::Corrupt(_))
        ));
        let mut catalog = Catalog::new();
        assert!(matches!(
            catalog.save(&mut pager),
            Err(CatalogError::Corrupt(_))
        ));
    }

    #[test]
    fn creating_and_dropping_saves_each_time() {
        let dir = TempDir::new();
        let mut pager = Pager::create(dir.db()).unwrap();
        let mut catalog = Catalog::open(&mut pager).unwrap();
        assert!(
            catalog
                .create_table_from_sql(&mut pager, "CREATE TABLE t (a INTEGER, b TEXT)")
                .unwrap()
        );
        let stmt = create_index("CREATE INDEX i ON t (b)");
        assert!(catalog.create_index(&mut pager, &stmt).unwrap());
        assert_eq!(Catalog::open(&mut pager).unwrap().indexes().len(), 1);
        assert!(catalog.drop_index(&mut pager, "i", false).unwrap());
        assert!(Catalog::open(&mut pager).unwrap().indexes().is_empty());
        assert!(catalog.drop_table(&mut pager, "t", false).unwrap());
        assert!(Catalog::open(&mut pager).unwrap().tables().is_empty());
    }

    #[test]
    fn skipped_and_failed_changes_leave_the_catalog_alone() {
        let dir = TempDir::new();
        let mut pager = Pager::create(dir.db()).unwrap();
        let mut catalog = Catalog::open(&mut pager).unwrap();
        catalog
            .create_table_from_sql(&mut pager, "CREATE TABLE t (a INTEGER)")
            .unwrap();
        let again = "CREATE TABLE IF NOT EXISTS t (a INTEGER)";
        assert!(!catalog.create_table_from_sql(&mut pager, again).unwrap());
        assert!(
            catalog
                .create_table_from_sql(&mut pager, "CREATE TABLE t (a INTEGER)")
                .is_err()
        );
        assert!(!catalog.drop_table(&mut pager, "nope", true).unwrap());
        assert!(catalog.drop_table(&mut pager, "nope", false).is_err());
        assert!(matches!(
            catalog.create_table_from_sql(&mut pager, "CREATE TABLE ("),
            Err(CatalogError::Parse(_))
        ));
        assert_eq!(catalog.tables().len(), 1);
        assert_eq!(Catalog::open(&mut pager).unwrap().tables().len(), 1);
    }

    #[test]
    fn execute_runs_ddl_and_refuses_the_rest() {
        let dir = TempDir::new();
        let mut pager = Pager::create(dir.db()).unwrap();
        let mut catalog = Catalog::open(&mut pager).unwrap();
        for sql in [
            "CREATE TABLE t (a INTEGER, b TEXT)",
            "CREATE INDEX i ON t (a)",
            "DROP INDEX i",
            "DROP TABLE IF EXISTS t",
        ] {
            let stmt = parse_statement(sql).unwrap();
            assert!(catalog.execute(&mut pager, &stmt).unwrap(), "{sql}");
        }
        let select = parse_statement("SELECT 1").unwrap();
        assert!(matches!(
            catalog.execute(&mut pager, &select),
            Err(CatalogError::NotDdl)
        ));
        assert!(matches!(
            catalog.create_table_from_sql(&mut pager, "SELECT 1"),
            Err(CatalogError::NotDdl)
        ));
    }

    #[test]
    fn root_pages_are_saved() {
        let dir = TempDir::new();
        let mut pager = Pager::create(dir.db()).unwrap();
        let mut catalog = Catalog::open(&mut pager).unwrap();
        catalog
            .create_table_from_sql(&mut pager, "CREATE TABLE t (a INTEGER)")
            .unwrap();
        catalog
            .create_index(&mut pager, &create_index("CREATE INDEX i ON t (a)"))
            .unwrap();
        catalog.set_table_root(&mut pager, "T", 5).unwrap();
        catalog.set_index_root(&mut pager, "I", 6).unwrap();
        let back = Catalog::open(&mut pager).unwrap();
        assert_eq!(back.table("t").unwrap().root_page, Some(5));
        assert_eq!(back.index("i").unwrap().root_page, Some(6));
        assert!(catalog.set_table_root(&mut pager, "nope", 1).is_err());
        assert!(catalog.set_index_root(&mut pager, "nope", 1).is_err());
    }
}
