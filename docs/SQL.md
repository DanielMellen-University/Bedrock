# SQL and shell reference

The [quick start](../README.md#quick-start) runs a complete, disposable SQL session. This page describes the subset the engine accepts.

Back to the [Bedrock README](../README.md).

## Catalog and types

Bedrock stores four column types, `INTEGER` (`i64`), `REAL` (`f64`), `TEXT`
and `BLOB`, and any value can be `NULL`. `bedrock::types` has `ColumnType`
and `Value`. A value is checked against its column with `into_column`, which
widens an integer to a real and otherwise refuses a different type or a
`NULL` in a `NOT NULL` column. `Value::encode` and `encode_row` give the
stored bytes, and `Value::compare` is a total order: `NULL`, then numbers,
then text, then blobs.

`bedrock::catalog::Catalog` keeps every table and index definition inside the
database file. It lives in a chain of pages that starts at page 0, so it has
to be the first thing written to a new file. Each page
carries a magic, a version, the next page and a CRC-32; a catalog bigger than
one page takes more pages from the end of the file. Opening a file with a
damaged page, a chain that loops or leaves the file, or a payload that does not
decode returns `CatalogError::Corrupt`, never a panic.

```rust
let mut pager = Pager::create("app.db")?;
let mut catalog = Catalog::open(&mut pager)?;
catalog.create_table_from_sql(
    &mut pager,
    "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL)",
)?;
// Later, after reopening the file:
let catalog = Catalog::open(&mut Pager::open("app.db")?)?;
let users = catalog.table("users").unwrap();
```

`create_table`, `create_index`, `drop_table` and `drop_index` change the
catalog and save it in one call. Names are matched without regard to case.
Duplicate tables, indexes and columns, unknown tables and columns, empty
column lists and more than one primary key are errors, and `IF NOT EXISTS`
and `IF EXISTS` are honored. Dropping a table drops its indexes. Defaults must
be literals. Catalog writes go straight to the pager and do not use the
write-ahead log yet.
