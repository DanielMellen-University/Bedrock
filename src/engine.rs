//! The database engine: runs SQL statements against tables stored in one file.
//!
//! A [`Database`] owns the file's pager and catalog. Table rows live in page
//! chains from [`crate::table`]. Each secondary index is a B-tree from
//! [`crate::index`] kept in step with its table by every write, and a
//! `SELECT` whose `WHERE` an index can serve reads only the rows the index
//! points at. Joins pair each row of the first table with the rows of the
//! next, through [`crate::join`]. Every statement writes straight to the file
//! and syncs before it returns. The write-ahead log is not wired in yet, so a
//! crash in the middle of a statement can leave it half applied.

use std::{
    collections::{BTreeSet, HashSet},
    fmt, io,
    ops::Bound,
    path::Path,
};

use crate::{
    ast::{CreateIndex, Delete, Insert, JoinKind, Select, Statement, TableRef, Update},
    btree::{BTree, BTreeError},
    buffer_pool::{PagerReader, PagerWriter},
    catalog::{Catalog, CatalogError, IndexSchema, TableSchema},
    eval::{EvalError, Scope, eval},
    index::{self, Lookup},
    join,
    pager::{PageSource, Pager},
    parser::{ParseError, parse_sql, parse_statement},
    query::{self, Source},
    table::{self, Row, RowId, TableError},
    types::{TypeError, Value, encode_row},
};

/// Why a statement failed.
#[derive(Debug)]
pub enum EngineError {
    Io(io::Error),
    Parse(ParseError),
    Catalog(CatalogError),
    Storage(TableError),
    /// An index B-tree could not be read or written.
    Index(BTreeError),
    Eval(EvalError),
    /// A value does not fit its column.
    Type {
        column: String,
        error: TypeError,
    },
    /// A row breaks a `PRIMARY KEY` or `UNIQUE` constraint.
    Constraint(String),
    /// The statement does not fit the table, such as the wrong number of values.
    Invalid(String),
    /// Valid SQL that the engine does not run yet.
    Unsupported(String),
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EngineError::Io(error) => write!(f, "I/O error: {error}"),
            EngineError::Parse(error) => write!(f, "{error}"),
            EngineError::Catalog(error) => write!(f, "{error}"),
            EngineError::Storage(error) => write!(f, "{error}"),
            EngineError::Index(error) => write!(f, "{error}"),
            EngineError::Eval(error) => write!(f, "{error}"),
            EngineError::Type { column, error } => write!(f, "column {column}: {error}"),
            EngineError::Constraint(reason) => write!(f, "constraint failed: {reason}"),
            EngineError::Invalid(reason) => f.write_str(reason),
            EngineError::Unsupported(what) => write!(f, "{what} is not supported yet"),
        }
    }
}

impl std::error::Error for EngineError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            EngineError::Io(error) => Some(error),
            EngineError::Parse(error) => Some(error),
            EngineError::Catalog(error) => Some(error),
            EngineError::Storage(error) => Some(error),
            EngineError::Index(error) => Some(error),
            EngineError::Eval(error) => Some(error),
            EngineError::Type { error, .. } => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for EngineError {
    fn from(error: io::Error) -> EngineError {
        EngineError::Io(error)
    }
}

impl From<ParseError> for EngineError {
    fn from(error: ParseError) -> EngineError {
        EngineError::Parse(error)
    }
}

impl From<CatalogError> for EngineError {
    fn from(error: CatalogError) -> EngineError {
        EngineError::Catalog(error)
    }
}

impl From<TableError> for EngineError {
    fn from(error: TableError) -> EngineError {
        EngineError::Storage(error)
    }
}

impl From<BTreeError> for EngineError {
    fn from(error: BTreeError) -> EngineError {
        EngineError::Index(error)
    }
}

impl From<EvalError> for EngineError {
    fn from(error: EvalError) -> EngineError {
        EngineError::Eval(error)
    }
}

/// The rows a query returned, with a name for each column.
#[derive(Debug, Clone, PartialEq)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Row>,
}

/// What one statement did.
#[derive(Debug, Clone, PartialEq)]
pub enum ExecResult {
    /// `created` is false when `IF NOT EXISTS` found the table already there.
    CreatedTable {
        name: String,
        created: bool,
    },
    /// `dropped` is false when `IF EXISTS` found no table.
    DroppedTable {
        name: String,
        dropped: bool,
    },
    /// `created` is false when `IF NOT EXISTS` found the index already there.
    CreatedIndex {
        name: String,
        created: bool,
    },
    /// `dropped` is false when `IF EXISTS` found no index.
    DroppedIndex {
        name: String,
        dropped: bool,
    },
    Inserted(usize),
    Updated(usize),
    Deleted(usize),
    Rows(QueryResult),
}

/// An open database file.
pub struct Database {
    pager: Pager,
    catalog: Catalog,
}

impl Database {
    /// Create a new database file, refusing to overwrite an existing path.
    pub fn create(path: impl AsRef<Path>) -> Result<Database, EngineError> {
        let mut pager = Pager::create(path)?;
        let mut catalog = Catalog::new();
        catalog.save(&mut pager)?;
        Ok(Database { pager, catalog })
    }

    /// Open an existing database file.
    pub fn open(path: impl AsRef<Path>) -> Result<Database, EngineError> {
        let mut pager = Pager::open(path)?;
        let mut catalog = Catalog::open(&pager)?;
        if pager.page_count() == 0 {
            catalog.save(&mut pager)?;
        }
        Ok(Database { pager, catalog })
    }

    /// Open the file at `path`, creating it first if it does not exist.
    pub fn open_or_create(path: impl AsRef<Path>) -> Result<Database, EngineError> {
        if path.as_ref().exists() {
            Database::open(path)
        } else {
            Database::create(path)
        }
    }

    /// The table and index definitions.
    pub fn catalog(&self) -> &Catalog {
        &self.catalog
    }

    pub(crate) fn pager(&self) -> &Pager {
        &self.pager
    }

    pub(crate) fn pager_mut(&mut self) -> &mut Pager {
        &mut self.pager
    }

    /// Read the catalog again from its pages, after they were put back.
    pub(crate) fn reload_catalog(&mut self) -> Result<(), EngineError> {
        self.catalog = Catalog::open(&self.pager)?;
        Ok(())
    }

    /// Run SQL text holding one or more statements separated by `;`.
    ///
    /// Statements run in order and each one is saved before the next starts.
    /// The first error stops the rest, and statements before it stay applied.
    pub fn execute_sql(&mut self, sql: &str) -> Result<Vec<ExecResult>, EngineError> {
        let mut results = Vec::new();
        for statement in parse_sql(sql)? {
            results.push(self.execute(&statement)?);
        }
        Ok(results)
    }

    /// Run a single `SELECT` and return its rows.
    pub fn query(&self, sql: &str) -> Result<QueryResult, EngineError> {
        match parse_statement(sql)? {
            Statement::Select(select) => self.select(&select),
            _ => Err(EngineError::Invalid(
                "query needs a SELECT statement".into(),
            )),
        }
    }

    /// Run one parsed `SELECT` through a shared reference, so concurrent
    /// readers can run at the same time. Anything else is an error; writes
    /// go through [`Database::execute`].
    pub fn execute_read(&self, statement: &Statement) -> Result<ExecResult, EngineError> {
        match statement {
            Statement::Select(select) => Ok(ExecResult::Rows(self.select(select)?)),
            _ => Err(EngineError::Invalid(
                "execute_read needs a SELECT statement".into(),
            )),
        }
    }

    /// Run one parsed statement.
    pub fn execute(&mut self, statement: &Statement) -> Result<ExecResult, EngineError> {
        match statement {
            Statement::CreateTable(create) => {
                let created = self.catalog.create_table(&mut self.pager, create)?;
                Ok(ExecResult::CreatedTable {
                    name: create.name.clone(),
                    created,
                })
            }
            Statement::DropTable { name, if_exists } => {
                let dropped = self.catalog.drop_table(&mut self.pager, name, *if_exists)?;
                Ok(ExecResult::DroppedTable {
                    name: name.clone(),
                    dropped,
                })
            }
            Statement::Insert(insert) => self.insert(insert),
            Statement::Select(select) => Ok(ExecResult::Rows(self.select(select)?)),
            Statement::Update(update) => self.update(update),
            Statement::Delete(delete) => self.delete(delete),
            Statement::CreateIndex(create) => self.create_index(create),
            Statement::DropIndex { name, if_exists } => {
                let dropped = self.catalog.drop_index(&mut self.pager, name, *if_exists)?;
                Ok(ExecResult::DroppedIndex {
                    name: name.clone(),
                    dropped,
                })
            }
        }
    }
}

impl Database {
    /// A read-only view of the latest pages and catalog.
    pub(crate) fn view(&self) -> View<'_> {
        View {
            pages: &self.pager,
            catalog: &self.catalog,
        }
    }

    fn schema(&self, name: &str) -> Result<TableSchema, EngineError> {
        self.view().schema(name)
    }

    /// Every stored row of the table.
    fn rows(&self, schema: &TableSchema) -> Result<Vec<Row>, EngineError> {
        self.view().rows(schema)
    }

    fn select(&self, select: &Select) -> Result<QueryResult, EngineError> {
        self.view().select(select)
    }

    /// How a `SELECT` would read its tables: `SCAN t` for a full scan, or
    /// `SEARCH t USING INDEX i (a = ?)` for an index lookup, listing the
    /// conditions the index serves. A `SELECT` with no `FROM` gives
    /// `NO TABLE`. A join adds one line per joined table, such as
    /// `LEFT JOIN SCAN orders AS o`, and every line names its alias. Only the
    /// first table can use an index; joined tables are scanned for each of
    /// its rows. Nothing runs, but a join's column names are still checked.
    pub fn explain(&self, sql: &str) -> Result<String, EngineError> {
        self.view().explain(sql)
    }

    /// The table's root page, allocating it on first use.
    fn root(&mut self, schema: &TableSchema) -> Result<u64, EngineError> {
        if let Some(root) = schema.root_page {
            return Ok(root);
        }
        let root = table::create(&mut self.pager)?;
        self.catalog
            .set_table_root(&mut self.pager, &schema.name, root)?;
        Ok(root)
    }

    fn insert(&mut self, stmt: &Insert) -> Result<ExecResult, EngineError> {
        let schema = self.schema(&stmt.table)?;
        let targets = if stmt.columns.is_empty() {
            (0..schema.columns.len()).collect()
        } else {
            column_positions(&schema, &stmt.columns)?
        };
        let given = match &stmt.select {
            Some(select) => self.select(select)?.rows,
            None => stmt
                .rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|expr| eval(expr, &Scope::empty(), &[]))
                        .collect::<Result<Row, _>>()
                })
                .collect::<Result<Vec<_>, _>>()?,
        };
        let mut rows = Vec::with_capacity(given.len());
        for values in given {
            if values.len() != targets.len() {
                return Err(EngineError::Invalid(format!(
                    "{} values given for {} columns",
                    values.len(),
                    targets.len()
                )));
            }
            let mut row: Row = schema
                .columns
                .iter()
                .map(|column| column.default.clone().unwrap_or(Value::Null))
                .collect();
            for (&index, value) in targets.iter().zip(values) {
                row[index] = value;
            }
            rows.push(coerce(&schema, row)?);
        }
        let indexes = self.indexes(&schema);
        check_index_keys(&indexes, rows.iter())?;
        let keys = unique_keys(&schema, &indexes);
        if !keys.is_empty() {
            let existing = self.rows(&schema)?;
            check_unique(&schema, &keys, existing.iter().chain(&rows))?;
        }
        let root = self.root(&schema)?;
        let ids = table::insert(&mut self.pager, root, &rows)?;
        for index in &indexes {
            self.add_to_index(index, &rows, &ids)?;
        }
        Ok(ExecResult::Inserted(rows.len()))
    }
}

/// An index of one table with the row positions of its columns.
struct TableIndex {
    schema: IndexSchema,
    columns: Vec<usize>,
}

impl Database {
    /// The indexes on a table.
    fn indexes(&self, table: &TableSchema) -> Vec<TableIndex> {
        self.catalog
            .indexes_for_table(&table.name)
            .map(|schema| TableIndex {
                columns: index::columns(table, schema),
                schema: schema.clone(),
            })
            .collect()
    }

    fn create_index(&mut self, stmt: &CreateIndex) -> Result<ExecResult, EngineError> {
        let created = self.catalog.create_index(&mut self.pager, stmt)?;
        if created && let Err(error) = self.build_index(&stmt.name) {
            self.catalog
                .drop_index(&mut self.pager, &stmt.name, false)?;
            return Err(error);
        }
        Ok(ExecResult::CreatedIndex {
            name: stmt.name.clone(),
            created,
        })
    }

    /// Fill an index from every row of its table and record its root page.
    ///
    /// The rows are checked before any page is written: every key must fit
    /// and a `UNIQUE` index must find no duplicate.
    fn build_index(&mut self, name: &str) -> Result<(), EngineError> {
        let schema = self
            .catalog
            .index(name)
            .cloned()
            .ok_or_else(|| CatalogError::NoSuchIndex(name.to_string()))?;
        let table = self.schema(&schema.table)?;
        let rows = match table.root_page {
            Some(root) => table::scan_ids(&self.pager, root)?,
            None => Vec::new(),
        };
        let index = TableIndex {
            columns: index::columns(&table, &schema),
            schema,
        };
        let indexes = std::slice::from_ref(&index);
        check_index_keys(indexes, rows.iter().map(|(_, row)| row))?;
        if index.schema.unique {
            check_unique(
                &table,
                std::slice::from_ref(&index.columns),
                rows.iter().map(|(_, row)| row),
            )?;
        }
        let mut pages = PagerWriter::new(&mut self.pager);
        let tree = BTree::create(&mut pages)?;
        for (id, row) in &rows {
            tree.insert(&mut pages, &index::key(&index.columns, row, *id), &[])?;
        }
        pages.flush()?;
        self.catalog
            .set_index_root(&mut self.pager, name, tree.root())?;
        Ok(())
    }

    /// Add new rows to an index. An index with no tree yet is built from the
    /// whole table, which already holds the new rows.
    fn add_to_index(
        &mut self,
        index: &TableIndex,
        rows: &[Row],
        ids: &[RowId],
    ) -> Result<(), EngineError> {
        let Some(root) = index.schema.root_page else {
            return self.build_index(&index.schema.name);
        };
        let mut pages = PagerWriter::new(&mut self.pager);
        let tree = BTree::open(&mut pages, root)?;
        for (row, id) in rows.iter().zip(ids) {
            tree.insert(&mut pages, &index::key(&index.columns, row, *id), &[])?;
        }
        pages.flush()?;
        Ok(())
    }

    /// Bring an index in line with a table that was just rewritten: delete
    /// the keys no row has any more and insert the new ones. Rows that kept
    /// their place keep their keys, so nothing is written for them.
    fn sync_index(
        &mut self,
        index: &TableIndex,
        rows: &[Row],
        ids: &[RowId],
    ) -> Result<(), EngineError> {
        let Some(root) = index.schema.root_page else {
            return self.build_index(&index.schema.name);
        };
        let wanted: BTreeSet<Vec<u8>> = rows
            .iter()
            .zip(ids)
            .map(|(row, id)| index::key(&index.columns, row, *id))
            .collect();
        let mut pages = PagerWriter::new(&mut self.pager);
        let tree = BTree::open(&mut pages, root)?;
        let stored: BTreeSet<Vec<u8>> = tree
            .entries(&mut pages)?
            .into_iter()
            .map(|(key, _)| key)
            .collect();
        for key in stored.difference(&wanted) {
            tree.delete(&mut pages, key)?;
        }
        for key in wanted.difference(&stored) {
            tree.insert(&mut pages, key, &[])?;
        }
        pages.flush()?;
        Ok(())
    }
}

/// Fail if a row's indexed values are too long for an index key.
fn check_index_keys<'a>(
    indexes: &[TableIndex],
    rows: impl Iterator<Item = &'a Row>,
) -> Result<(), EngineError> {
    for row in rows {
        for index in indexes {
            let len = index::values_key(&index.columns, row).len();
            if len > index::MAX_VALUES_LEN {
                return Err(EngineError::Invalid(format!(
                    "index {}: key of {len} bytes is longer than the {} bytes an index key holds",
                    index.schema.name,
                    index::MAX_VALUES_LEN
                )));
            }
        }
    }
    Ok(())
}

/// The row positions of the named columns. Unknown and repeated names are
/// errors.
fn column_positions<S: AsRef<str>>(
    schema: &TableSchema,
    names: &[S],
) -> Result<Vec<usize>, EngineError> {
    let mut positions = Vec::with_capacity(names.len());
    for name in names {
        let name = name.as_ref();
        let index = schema
            .column_index(name)
            .ok_or_else(|| CatalogError::NoSuchColumn {
                table: schema.name.clone(),
                column: name.to_string(),
            })?;
        if positions.contains(&index) {
            return Err(EngineError::Invalid(format!(
                "column {name} is given twice"
            )));
        }
        positions.push(index);
    }
    Ok(positions)
}

/// Check each value against its column and return the row to store.
fn coerce(schema: &TableSchema, row: Row) -> Result<Row, EngineError> {
    row.into_iter()
        .zip(&schema.columns)
        .map(|(value, column)| {
            value
                .into_column(column.column_type, !column.accepts_null())
                .map_err(|error| EngineError::Type {
                    column: format!("{}.{}", schema.name, column.name),
                    error,
                })
        })
        .collect()
}

/// The column sets whose values must be unique: the primary key, each
/// `UNIQUE` column, each table-level `UNIQUE` list and each `UNIQUE` index.
fn unique_keys(schema: &TableSchema, indexes: &[TableIndex]) -> Vec<Vec<usize>> {
    let named = std::iter::once(&schema.primary_key)
        .filter(|key| !key.is_empty())
        .chain(&schema.unique_keys)
        .map(|names| {
            names
                .iter()
                .filter_map(|name| schema.column_index(name))
                .collect::<Vec<_>>()
        });
    let single = schema
        .columns
        .iter()
        .enumerate()
        .filter(|(_, column)| column.unique)
        .map(|(index, _)| vec![index]);
    let indexed = indexes
        .iter()
        .filter(|index| index.schema.unique)
        .map(|index| index.columns.clone());
    let mut keys: Vec<Vec<usize>> = Vec::new();
    for key in named.chain(single).chain(indexed) {
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    keys
}

/// Fail if two rows share a value for any unique key. Keys holding a `NULL`
/// never clash, as in standard SQL.
fn check_unique<'a>(
    schema: &TableSchema,
    keys: &[Vec<usize>],
    rows: impl Iterator<Item = &'a Row> + Clone,
) -> Result<(), EngineError> {
    for key in keys {
        let mut seen = HashSet::new();
        for row in rows.clone() {
            let values: Row = key
                .iter()
                .map(|&index| match row[index] {
                    Value::Real(0.0) => Value::Real(0.0),
                    ref value => value.clone(),
                })
                .collect();
            if values.iter().any(Value::is_null) {
                continue;
            }
            let bytes = encode_row(&values).map_err(TableError::from)?;
            if !seen.insert(bytes) {
                let names: Vec<&str> = key
                    .iter()
                    .map(|&index| schema.columns[index].name.as_str())
                    .collect();
                return Err(EngineError::Constraint(format!(
                    "duplicate value for {}({})",
                    schema.name,
                    names.join(", ")
                )));
            }
        }
    }
    Ok(())
}

/// A read-only view of a database: pages to read and the catalog that names
/// them. A [`Database`] reads through a view of its own pager, and a
/// snapshot reads through a view of the pages as they were when it began.
#[derive(Clone, Copy)]
pub(crate) struct View<'a> {
    pub(crate) pages: &'a dyn PageSource,
    pub(crate) catalog: &'a Catalog,
}

impl View<'_> {
    pub(crate) fn schema(&self, name: &str) -> Result<TableSchema, EngineError> {
        self.catalog
            .table(name)
            .cloned()
            .ok_or_else(|| CatalogError::NoSuchTable(name.to_string()).into())
    }

    /// Every stored row of the table.
    pub(crate) fn rows(&self, schema: &TableSchema) -> Result<Vec<Row>, EngineError> {
        match schema.root_page {
            Some(root) => Ok(table::scan(self.pages, root)?),
            None => Ok(Vec::new()),
        }
    }
}

impl View<'_> {
    /// Run a `SELECT` against these pages and this catalog.
    pub(crate) fn select(&self, select: &Select) -> Result<QueryResult, EngineError> {
        query::check_supported(select)?;
        let Some(from) = &select.from else {
            return query::run(select, Source::no_table());
        };
        let schema = self.schema(&from.name)?;
        let rows = match self.lookup(&schema, from.effective_name(), select) {
            Some(lookup) => self.index_rows(&lookup)?,
            None => self.rows(&schema)?,
        };
        let mut source = Source {
            scope: scope_for(&schema, from.effective_name()),
            rows,
        };
        for clause in &select.joins {
            let schema = self.schema(&clause.table.name)?;
            let right = Source {
                scope: scope_for(&schema, clause.table.effective_name()),
                rows: self.rows(&schema)?,
            };
            source = join::join(source, clause.kind, right, clause.on.as_ref())?;
        }
        query::run(select, source)
    }

    /// The index lookup a `SELECT` on this table should use, if any.
    fn lookup(&self, schema: &TableSchema, name: &str, select: &Select) -> Option<Lookup> {
        let indexes: Vec<IndexSchema> = self
            .catalog
            .indexes_for_table(&schema.name)
            .cloned()
            .collect();
        index::plan(schema, name, &indexes, select.where_clause.as_ref())
    }

    /// The rows whose index keys fall in the lookup's range, in index order.
    /// Only the index pages on the way and the table pages holding those rows
    /// are read.
    fn index_rows(&self, lookup: &Lookup) -> Result<Vec<Row>, EngineError> {
        let mut pages = PagerReader::new(self.pages);
        let tree = BTree::open(&mut pages, lookup.root)?;
        let end = match &lookup.range.end {
            Some(end) => Bound::Excluded(end.as_slice()),
            None => Bound::Unbounded,
        };
        let entries = tree.range(&mut pages, Bound::Included(&lookup.range.start), end)?;
        let ids = entries
            .iter()
            .map(|(key, _)| index::row_id(key))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| {
                TableError::Corrupt(format!("index {} has a key with no row id", lookup.index))
            })?;
        Ok(table::fetch(self.pages, &ids)?)
    }

    pub(crate) fn explain(&self, sql: &str) -> Result<String, EngineError> {
        let Statement::Select(select) = parse_statement(sql)? else {
            return Err(EngineError::Invalid(
                "explain needs a SELECT statement".into(),
            ));
        };
        query::check_supported(&select)?;
        let Some(from) = &select.from else {
            return Ok("NO TABLE".into());
        };
        let schema = self.schema(&from.name)?;
        let name = if select.joins.is_empty() {
            schema.name.clone()
        } else {
            named(&schema, from)
        };
        let mut lines = vec![match self.lookup(&schema, from.effective_name(), &select) {
            Some(lookup) => format!(
                "SEARCH {name} USING INDEX {} ({})",
                lookup.index,
                lookup.terms.join(" AND ")
            ),
            None => format!("SCAN {name}"),
        }];
        let mut scope = scope_for(&schema, from.effective_name());
        for clause in &select.joins {
            let schema = self.schema(&clause.table.name)?;
            scope = scope.extended(
                scope_for(&schema, clause.table.effective_name())
                    .columns()
                    .iter()
                    .cloned(),
            );
            if let Some(on) = &clause.on {
                query::check(on, &scope)?;
            }
            let kind = match clause.kind {
                JoinKind::Inner => "INNER",
                JoinKind::Left => "LEFT",
                JoinKind::Cross => "CROSS",
            };
            lines.push(format!(
                "{kind} JOIN SCAN {}",
                named(&schema, &clause.table)
            ));
        }
        if !select.joins.is_empty()
            && let Some(condition) = &select.where_clause
        {
            query::check(condition, &scope)?;
        }
        Ok(lines.join("\n"))
    }
}

/// A table's name as `explain` prints it in a join: with `AS alias` when the
/// query gives it one.
fn named(schema: &TableSchema, table: &TableRef) -> String {
    match &table.alias {
        Some(alias) => format!("{} AS {alias}", schema.name),
        None => schema.name.clone(),
    }
}

/// The columns of a table as an expression sees them, under `name`.
fn scope_for(schema: &TableSchema, name: &str) -> Scope {
    Scope::for_table(
        name,
        schema.columns.iter().map(|column| column.name.as_str()),
    )
}

impl Database {
    /// Apply `SET` to each matching row. Every assignment reads the row as it
    /// was before the statement, so `SET a = b, b = a` swaps the two.
    fn update(&mut self, stmt: &Update) -> Result<ExecResult, EngineError> {
        let schema = self.schema(&stmt.table)?;
        let scope = scope_for(&schema, &schema.name);
        let names: Vec<&str> = stmt
            .assignments
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        let targets = column_positions(&schema, &names)?;
        for expr in stmt
            .where_clause
            .iter()
            .chain(stmt.assignments.iter().map(|(_, expr)| expr))
        {
            query::check(expr, &scope)?;
        }
        let mut rows = self.rows(&schema)?;
        let mut count = 0;
        for row in &mut rows {
            if !query::matches(stmt.where_clause.as_ref(), &scope, row)? {
                continue;
            }
            let mut changed = row.clone();
            for (&index, (_, expr)) in targets.iter().zip(&stmt.assignments) {
                changed[index] = eval(expr, &scope, row)?;
            }
            *row = coerce(&schema, changed)?;
            count += 1;
        }
        if count > 0 {
            let indexes = self.indexes(&schema);
            check_index_keys(&indexes, rows.iter())?;
            check_unique(&schema, &unique_keys(&schema, &indexes), rows.iter())?;
            let root = self.root(&schema)?;
            let ids = table::rewrite(&mut self.pager, root, &rows)?;
            for index in &indexes {
                self.sync_index(index, &rows, &ids)?;
            }
        }
        Ok(ExecResult::Updated(count))
    }
}

impl Database {
    fn delete(&mut self, stmt: &Delete) -> Result<ExecResult, EngineError> {
        let schema = self.schema(&stmt.table)?;
        let scope = scope_for(&schema, &schema.name);
        if let Some(condition) = &stmt.where_clause {
            query::check(condition, &scope)?;
        }
        let rows = self.rows(&schema)?;
        let total = rows.len();
        let mut kept = Vec::with_capacity(total);
        for row in rows {
            if !query::matches(stmt.where_clause.as_ref(), &scope, &row)? {
                kept.push(row);
            }
        }
        let count = total - kept.len();
        if count > 0 {
            let root = self.root(&schema)?;
            let ids = table::rewrite(&mut self.pager, root, &kept)?;
            for index in &self.indexes(&schema) {
                self.sync_index(index, &kept, &ids)?;
            }
        }
        Ok(ExecResult::Deleted(count))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        path::PathBuf,
        sync::atomic::{AtomicUsize, Ordering},
    };

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("bedrock-engine-{}-{id}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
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

    fn run(db: &mut Database, sql: &str) -> ExecResult {
        db.execute_sql(sql).unwrap().pop().unwrap()
    }

    #[test]
    fn tables_are_created_and_dropped() {
        let temp = TempDir::new();
        let mut db = Database::create(temp.db()).unwrap();
        assert_eq!(
            run(&mut db, "CREATE TABLE t (id INTEGER)"),
            ExecResult::CreatedTable {
                name: "t".into(),
                created: true
            }
        );
        assert_eq!(
            run(&mut db, "CREATE TABLE IF NOT EXISTS t (id INTEGER)"),
            ExecResult::CreatedTable {
                name: "t".into(),
                created: false
            }
        );
        drop(db);
        let mut db = Database::open(temp.db()).unwrap();
        assert!(db.catalog().table("t").is_some());
        assert_eq!(
            run(&mut db, "DROP TABLE t"),
            ExecResult::DroppedTable {
                name: "t".into(),
                dropped: true
            }
        );
        assert!(matches!(
            db.execute_sql("DROP TABLE t"),
            Err(EngineError::Catalog(CatalogError::NoSuchTable(_)))
        ));
    }

    /// Every key stored in an index's tree.
    fn stored_keys(db: &Database, name: &str) -> Vec<Vec<u8>> {
        let root = db.catalog().index(name).unwrap().root_page.unwrap();
        let mut pages = crate::buffer_pool::PagerReader::new(&db.pager);
        let tree = BTree::open(&mut pages, root).unwrap();
        tree.check(&mut pages).unwrap();
        tree.entries(&mut pages)
            .unwrap()
            .into_iter()
            .map(|(key, _)| key)
            .collect()
    }

    /// The keys an index should hold for the table's rows right now.
    fn expected_keys(db: &Database, name: &str) -> Vec<Vec<u8>> {
        let index = db.catalog().index(name).unwrap();
        let schema = db.catalog().table(&index.table).unwrap();
        let columns = index::columns(schema, index);
        let mut keys: Vec<Vec<u8>> = table::scan_ids(&db.pager, schema.root_page.unwrap())
            .unwrap()
            .iter()
            .map(|(id, row)| index::key(&columns, row, *id))
            .collect();
        keys.sort();
        keys
    }

    fn assert_index_matches(db: &Database, name: &str) {
        assert_eq!(stored_keys(db, name), expected_keys(db, name), "{name}");
    }

    #[test]
    fn indexes_follow_inserts_updates_and_deletes() {
        let temp = TempDir::new();
        let mut db = Database::create(temp.db()).unwrap();
        run(&mut db, "CREATE TABLE t (id INTEGER, tag TEXT, score REAL)");
        let values: Vec<String> = (0..300)
            .map(|i| format!("({i}, 'tag{}', {})", i % 7, i % 11))
            .collect();
        run(
            &mut db,
            &format!("INSERT INTO t VALUES {}", values.join(", ")),
        );
        assert_eq!(
            run(&mut db, "CREATE INDEX t_tag ON t (tag, score)"),
            ExecResult::CreatedIndex {
                name: "t_tag".into(),
                created: true
            }
        );
        run(&mut db, "CREATE INDEX t_score ON t (score)");
        assert_eq!(
            run(&mut db, "CREATE INDEX IF NOT EXISTS t_score ON t (id)"),
            ExecResult::CreatedIndex {
                name: "t_score".into(),
                created: false
            }
        );
        assert_eq!(stored_keys(&db, "t_tag").len(), 300);
        for sql in [
            "INSERT INTO t VALUES (300, NULL, NULL), (301, 'tag1', 2.5)",
            "UPDATE t SET score = score + 100 WHERE id % 5 = 0",
            "UPDATE t SET tag = 'moved' WHERE id < 20",
            "DELETE FROM t WHERE id % 3 = 0",
            "DELETE FROM t WHERE tag = 'tag2'",
            "UPDATE t SET id = id",
            "DELETE FROM t WHERE id = -1",
        ] {
            run(&mut db, sql);
            assert_index_matches(&db, "t_tag");
            assert_index_matches(&db, "t_score");
        }
        drop(db);
        let mut db = Database::open(temp.db()).unwrap();
        assert_index_matches(&db, "t_tag");
        run(&mut db, "INSERT INTO t VALUES (500, 'tag3', 1.0)");
        assert_index_matches(&db, "t_tag");
        run(&mut db, "DELETE FROM t");
        assert!(stored_keys(&db, "t_tag").is_empty());
        assert_eq!(
            run(&mut db, "DROP INDEX t_tag"),
            ExecResult::DroppedIndex {
                name: "t_tag".into(),
                dropped: true
            }
        );
        assert_eq!(
            run(&mut db, "DROP INDEX IF EXISTS t_tag"),
            ExecResult::DroppedIndex {
                name: "t_tag".into(),
                dropped: false
            }
        );
        assert!(matches!(
            db.execute_sql("DROP INDEX t_tag"),
            Err(EngineError::Catalog(CatalogError::NoSuchIndex(_)))
        ));
    }

    #[test]
    fn an_index_on_an_empty_table_fills_as_rows_arrive() {
        let temp = TempDir::new();
        let mut db = Database::create(temp.db()).unwrap();
        run(&mut db, "CREATE TABLE t (id INTEGER, name TEXT)");
        run(&mut db, "CREATE INDEX t_name ON t (name)");
        assert!(db.catalog().index("t_name").unwrap().root_page.is_some());
        run(&mut db, "INSERT INTO t VALUES (1, 'b'), (2, 'a'), (3, 'b')");
        assert_index_matches(&db, "t_name");
        assert!(matches!(
            db.execute_sql("CREATE INDEX bad ON t (nope)"),
            Err(EngineError::Catalog(CatalogError::NoSuchColumn { .. }))
        ));
        assert!(matches!(
            db.execute_sql("CREATE INDEX bad ON missing (id)"),
            Err(EngineError::Catalog(CatalogError::NoSuchTable(_)))
        ));
    }

    #[test]
    fn an_index_left_without_a_tree_is_rebuilt_on_the_next_write() {
        let temp = TempDir::new();
        let mut db = Database::create(temp.db()).unwrap();
        run(&mut db, "CREATE TABLE t (id INTEGER)");
        run(&mut db, "INSERT INTO t VALUES (3), (1), (2)");
        let stmt = match parse_statement("CREATE INDEX t_id ON t (id)").unwrap() {
            Statement::CreateIndex(stmt) => stmt,
            other => panic!("unexpected {other:?}"),
        };
        db.catalog.create_index(&mut db.pager, &stmt).unwrap();
        assert_eq!(db.catalog().index("t_id").unwrap().root_page, None);
        run(&mut db, "INSERT INTO t VALUES (4)");
        assert_index_matches(&db, "t_id");
        assert_eq!(stored_keys(&db, "t_id").len(), 4);
    }

    #[test]
    fn unique_indexes_reject_duplicates_but_allow_nulls() {
        let temp = TempDir::new();
        let mut db = Database::create(temp.db()).unwrap();
        run(&mut db, "CREATE TABLE t (id INTEGER, email TEXT)");
        run(
            &mut db,
            "INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'a'), (4, NULL), (5, NULL)",
        );
        assert!(matches!(
            db.execute_sql("CREATE UNIQUE INDEX t_email ON t (email)"),
            Err(EngineError::Constraint(_))
        ));
        assert!(db.catalog().index("t_email").is_none());
        run(&mut db, "DELETE FROM t WHERE id = 3");
        run(&mut db, "CREATE UNIQUE INDEX t_email ON t (email)");
        run(&mut db, "INSERT INTO t VALUES (6, NULL), (7, 'c')");
        for sql in [
            "INSERT INTO t VALUES (8, 'a')",
            "INSERT INTO t VALUES (8, 'd'), (9, 'd')",
            "UPDATE t SET email = 'b' WHERE id = 1",
        ] {
            assert!(
                matches!(db.execute_sql(sql), Err(EngineError::Constraint(_))),
                "{sql}"
            );
        }
        assert_index_matches(&db, "t_email");
        assert_eq!(stored_keys(&db, "t_email").len(), 6);
    }

    #[test]
    fn keys_too_long_for_an_index_are_rejected_before_writing() {
        let temp = TempDir::new();
        let mut db = Database::create(temp.db()).unwrap();
        run(&mut db, "CREATE TABLE t (id INTEGER, body TEXT)");
        let long = "x".repeat(index::MAX_VALUES_LEN);
        run(&mut db, &format!("INSERT INTO t VALUES (1, '{long}')"));
        assert!(matches!(
            db.execute_sql("CREATE INDEX t_body ON t (body)"),
            Err(EngineError::Invalid(_))
        ));
        assert!(db.catalog().index("t_body").is_none());
        run(&mut db, "DELETE FROM t");
        run(&mut db, "CREATE INDEX t_body ON t (body)");
        let fits = "y".repeat(index::MAX_VALUES_LEN - 3);
        run(&mut db, &format!("INSERT INTO t VALUES (2, '{fits}')"));
        for sql in [
            format!("INSERT INTO t VALUES (3, 'short'), (4, '{long}')"),
            format!("UPDATE t SET body = '{long}'"),
        ] {
            assert!(
                matches!(db.execute_sql(&sql), Err(EngineError::Invalid(_))),
                "{sql}"
            );
        }
        assert_eq!(db.query("SELECT id FROM t").unwrap().rows.len(), 1);
        assert_index_matches(&db, "t_body");
    }

    #[test]
    fn open_or_create_makes_the_file_once() {
        let temp = TempDir::new();
        Database::open_or_create(temp.db())
            .unwrap()
            .execute_sql("CREATE TABLE t (id INTEGER)")
            .unwrap();
        let db = Database::open_or_create(temp.db()).unwrap();
        assert_eq!(db.catalog().tables().len(), 1);
        assert!(Database::create(temp.db()).is_err());
    }

    #[test]
    fn insert_checks_values_and_stores_rows() {
        let temp = TempDir::new();
        let mut db = Database::create(temp.db()).unwrap();
        run(
            &mut db,
            "CREATE TABLE t (id INTEGER NOT NULL, score REAL, tag TEXT DEFAULT 'x')",
        );
        assert_eq!(
            run(&mut db, "INSERT INTO t VALUES (1, 2, 'a'), (2, 1.5, NULL)"),
            ExecResult::Inserted(2)
        );
        assert_eq!(
            run(&mut db, "INSERT INTO t (score, id) VALUES (-1, 3)"),
            ExecResult::Inserted(1)
        );
        assert!(matches!(
            db.execute_sql("INSERT INTO t VALUES (1, 2)"),
            Err(EngineError::Invalid(_))
        ));
        assert!(matches!(
            db.execute_sql("INSERT INTO t (id) VALUES (NULL)"),
            Err(EngineError::Type { .. })
        ));
        assert!(matches!(
            db.execute_sql("INSERT INTO t (id) VALUES ('one')"),
            Err(EngineError::Type { .. })
        ));
        assert!(matches!(
            db.execute_sql("INSERT INTO t (id, id) VALUES (1, 2)"),
            Err(EngineError::Invalid(_))
        ));
        let root = db.catalog().table("t").unwrap().root_page.unwrap();
        assert_eq!(
            table::scan(&db.pager, root).unwrap(),
            vec![
                vec![Value::Integer(1), Value::Real(2.0), Value::Text("a".into())],
                vec![Value::Integer(2), Value::Real(1.5), Value::Null],
                vec![
                    Value::Integer(3),
                    Value::Real(-1.0),
                    Value::Text("x".into())
                ],
            ]
        );
    }

    #[test]
    fn keys_reject_duplicates_but_allow_nulls() {
        let temp = TempDir::new();
        let mut db = Database::create(temp.db()).unwrap();
        run(
            &mut db,
            "CREATE TABLE t (id INTEGER PRIMARY KEY, email TEXT UNIQUE, a INTEGER, b INTEGER, UNIQUE (a, b))",
        );
        run(
            &mut db,
            "INSERT INTO t VALUES (1, 'x', 1, 1), (2, NULL, 1, 2)",
        );
        run(
            &mut db,
            "INSERT INTO t VALUES (3, NULL, NULL, 1), (4, NULL, NULL, 1)",
        );
        for sql in [
            "INSERT INTO t VALUES (1, 'y', 9, 9)",
            "INSERT INTO t VALUES (5, 'x', 9, 9)",
            "INSERT INTO t VALUES (5, 'z', 1, 2)",
            "INSERT INTO t VALUES (6, 'p', 7, 7), (6, 'q', 8, 8)",
        ] {
            assert!(
                matches!(db.execute_sql(sql), Err(EngineError::Constraint(_))),
                "{sql}"
            );
        }
        assert!(matches!(
            db.execute_sql("INSERT INTO t VALUES (NULL, 'n', 0, 0)"),
            Err(EngineError::Type { .. })
        ));
        let root = db.catalog().table("t").unwrap().root_page.unwrap();
        assert_eq!(table::scan(&db.pager, root).unwrap().len(), 4);
    }

    #[test]
    fn composite_primary_key_columns_may_repeat_alone() {
        let temp = TempDir::new();
        let mut db = Database::create(temp.db()).unwrap();
        run(
            &mut db,
            "CREATE TABLE t (a INTEGER, b INTEGER, PRIMARY KEY (a, b))",
        );
        run(&mut db, "INSERT INTO t VALUES (1, 1), (1, 2), (2, 1)");
        assert!(matches!(
            db.execute_sql("INSERT INTO t VALUES (1, 2)"),
            Err(EngineError::Constraint(_))
        ));
    }

    #[test]
    fn select_filters_and_projects() {
        let temp = TempDir::new();
        let mut db = Database::create(temp.db()).unwrap();
        run(
            &mut db,
            "CREATE TABLE t (id INTEGER, name TEXT, age INTEGER)",
        );
        run(
            &mut db,
            "INSERT INTO t VALUES (1, 'ada', 36), (2, 'bob', NULL), (3, 'cy', 20)",
        );
        let result = db
            .query("SELECT name, age + 1 AS next, id * 2 FROM t WHERE age > 25 OR id = 2")
            .unwrap();
        assert_eq!(result.columns, vec!["name", "next", "id * 2"]);
        assert_eq!(
            result.rows,
            vec![
                vec![
                    Value::Text("ada".into()),
                    Value::Integer(37),
                    Value::Integer(2)
                ],
                vec![Value::Text("bob".into()), Value::Null, Value::Integer(4)],
            ]
        );
        let all = db
            .query("SELECT * FROM t AS p WHERE p.age IS NULL")
            .unwrap();
        assert_eq!(all.columns, vec!["id", "name", "age"]);
        assert_eq!(all.rows.len(), 1);
        assert_eq!(
            db.query("SELECT 1 + 2").unwrap().rows,
            vec![vec![Value::Integer(3)]]
        );
        run(&mut db, "CREATE TABLE copy (id INTEGER, name TEXT)");
        assert_eq!(
            run(
                &mut db,
                "INSERT INTO copy SELECT id, name FROM t WHERE id < 3"
            ),
            ExecResult::Inserted(2)
        );
    }

    fn ids(db: &mut Database, sql: &str) -> Vec<i64> {
        db.query(sql)
            .unwrap()
            .rows
            .iter()
            .map(|row| match row[0] {
                Value::Integer(n) => n,
                _ => panic!("expected an integer"),
            })
            .collect()
    }

    fn scores_db(temp: &TempDir) -> Database {
        let mut db = Database::create(temp.db()).unwrap();
        run(
            &mut db,
            "CREATE TABLE t (id INTEGER, name TEXT, score INTEGER)",
        );
        run(
            &mut db,
            "INSERT INTO t VALUES (1, 'ada', 30), (2, 'bob', NULL), (3, 'cy', 10), (4, 'di', 30)",
        );
        db
    }

    #[test]
    fn select_orders_rows_and_cuts_them_to_a_count() {
        let temp = TempDir::new();
        let mut db = scores_db(&temp);
        assert_eq!(
            ids(&mut db, "SELECT id FROM t ORDER BY score"),
            [2, 3, 1, 4]
        );
        assert_eq!(
            ids(&mut db, "SELECT id FROM t ORDER BY score DESC, id DESC"),
            [4, 1, 3, 2]
        );
        assert_eq!(
            ids(
                &mut db,
                "SELECT id FROM t ORDER BY score DESC, id DESC LIMIT 2"
            ),
            [4, 1]
        );
        assert_eq!(
            ids(&mut db, "SELECT id FROM t ORDER BY id LIMIT 2 OFFSET 1"),
            [2, 3]
        );
        assert_eq!(ids(&mut db, "SELECT id FROM t LIMIT 2"), [1, 2]);
        assert_eq!(ids(&mut db, "SELECT id FROM t LIMIT 0"), Vec::<i64>::new());
        assert_eq!(ids(&mut db, "SELECT id FROM t LIMIT 99"), [1, 2, 3, 4]);
    }

    #[test]
    fn order_by_filters_first_and_accepts_aliases_and_positions() {
        let temp = TempDir::new();
        let mut db = scores_db(&temp);
        assert_eq!(
            ids(
                &mut db,
                "SELECT id FROM t WHERE score IS NOT NULL ORDER BY name DESC LIMIT 2"
            ),
            [4, 3]
        );
        assert_eq!(
            ids(
                &mut db,
                "SELECT id, score * 2 AS double FROM t ORDER BY double DESC, 1"
            ),
            [1, 4, 3, 2]
        );
        assert_eq!(
            ids(&mut db, "SELECT id FROM t ORDER BY 1 DESC LIMIT 1"),
            [4]
        );
    }

    #[test]
    fn order_by_and_limit_work_inside_insert_select() {
        let temp = TempDir::new();
        let mut db = scores_db(&temp);
        run(&mut db, "CREATE TABLE top (id INTEGER)");
        assert_eq!(
            run(
                &mut db,
                "INSERT INTO top SELECT id FROM t ORDER BY score DESC, id LIMIT 2"
            ),
            ExecResult::Inserted(2)
        );
        assert_eq!(ids(&mut db, "SELECT id FROM top"), [1, 4]);
    }

    #[test]
    fn bad_order_by_and_limit_are_rejected_before_any_row_is_returned() {
        let temp = TempDir::new();
        let db = scores_db(&temp);
        assert!(matches!(
            db.query("SELECT id FROM t ORDER BY nope"),
            Err(EngineError::Eval(EvalError::NoSuchColumn(_)))
        ));
        for sql in [
            "SELECT id FROM t ORDER BY 3",
            "SELECT id FROM t LIMIT -1",
            "SELECT id FROM t LIMIT 1 OFFSET -1",
            "SELECT id FROM t LIMIT 'x'",
        ] {
            assert!(
                matches!(db.query(sql), Err(EngineError::Invalid(_))),
                "{sql}"
            );
        }
        let empty = db.query("SELECT id FROM t WHERE id > 99 ORDER BY nope");
        assert!(empty.is_err());
    }

    #[test]
    fn select_reports_bad_columns_and_unsupported_clauses() {
        let temp = TempDir::new();
        let mut db = Database::create(temp.db()).unwrap();
        run(&mut db, "CREATE TABLE t (id INTEGER)");
        assert!(matches!(
            db.query("SELECT nope FROM t"),
            Err(EngineError::Eval(EvalError::NoSuchColumn(_)))
        ));
        assert!(matches!(
            db.query("SELECT id FROM t WHERE nope = 1"),
            Err(EngineError::Eval(EvalError::NoSuchColumn(_)))
        ));
        for sql in [
            "SELECT DISTINCT id FROM t",
            "SELECT * FROM t JOIN t ON t.id = t.id",
            "SELECT * FROM t AS a JOIN t AS A ON a.id = a.id",
            "SELECT 1 JOIN t ON 1 = 1",
        ] {
            assert!(db.query(sql).is_err(), "{sql}");
        }
        assert!(matches!(
            db.query("SELECT * FROM missing"),
            Err(EngineError::Catalog(CatalogError::NoSuchTable(_)))
        ));
    }

    #[test]
    fn update_changes_matching_rows_and_keeps_keys_unique() {
        let temp = TempDir::new();
        let mut db = Database::create(temp.db()).unwrap();
        run(
            &mut db,
            "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER NOT NULL)",
        );
        run(
            &mut db,
            "INSERT INTO t VALUES (1, 10, 100), (2, 20, 200), (3, NULL, 300)",
        );
        assert_eq!(
            run(&mut db, "UPDATE t SET a = b, b = a + 1 WHERE id = 1"),
            ExecResult::Updated(1)
        );
        assert_eq!(
            run(&mut db, "UPDATE t SET b = b + 1 WHERE a > 50"),
            ExecResult::Updated(1)
        );
        assert_eq!(
            run(&mut db, "UPDATE t SET b = 0 WHERE a = 999"),
            ExecResult::Updated(0)
        );
        assert!(matches!(
            db.execute_sql("UPDATE t SET id = 2 WHERE id = 1"),
            Err(EngineError::Constraint(_))
        ));
        assert!(matches!(
            db.execute_sql("UPDATE t SET b = a WHERE id = 3"),
            Err(EngineError::Type { .. })
        ));
        assert!(db.execute_sql("UPDATE t SET nope = 1").is_err());
        assert_eq!(run(&mut db, "UPDATE t SET a = -a"), ExecResult::Updated(3));
        assert_eq!(
            db.query("SELECT a, b FROM t").unwrap().rows,
            vec![
                vec![Value::Integer(-100), Value::Integer(12)],
                vec![Value::Integer(-20), Value::Integer(200)],
                vec![Value::Null, Value::Integer(300)],
            ]
        );
    }

    #[test]
    fn delete_removes_matching_rows() {
        let temp = TempDir::new();
        let mut db = Database::create(temp.db()).unwrap();
        run(&mut db, "CREATE TABLE t (id INTEGER, flag INTEGER)");
        assert_eq!(run(&mut db, "DELETE FROM t"), ExecResult::Deleted(0));
        run(
            &mut db,
            "INSERT INTO t VALUES (1, 1), (2, NULL), (3, 0), (4, 1)",
        );
        assert_eq!(
            run(&mut db, "DELETE FROM t WHERE flag = 1"),
            ExecResult::Deleted(2)
        );
        assert_eq!(
            run(&mut db, "DELETE FROM t WHERE NOT flag = 1"),
            ExecResult::Deleted(1)
        );
        assert_eq!(
            db.query("SELECT id FROM t").unwrap().rows,
            vec![vec![Value::Integer(2)]]
        );
        assert!(db.execute_sql("DELETE FROM t WHERE nope = 1").is_err());
        assert_eq!(run(&mut db, "DELETE FROM t"), ExecResult::Deleted(1));
        assert!(db.query("SELECT * FROM t").unwrap().rows.is_empty());
    }
}
