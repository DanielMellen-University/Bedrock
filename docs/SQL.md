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

## SQL engine and shell

`bedrock::engine::Database` opens a database file and runs SQL against it.
`CREATE TABLE`, `DROP TABLE`, `CREATE INDEX`, `DROP INDEX`, `INSERT`,
`SELECT ... WHERE`, `UPDATE` and `DELETE` are supported. `SELECT` can sort and cut its rows with `ORDER BY`,
`LIMIT` and `OFFSET`, fold them with `COUNT`, `SUM`, `AVG`, `MIN`, `MAX`
and `GROUP BY`, and join tables with `INNER JOIN` and `LEFT JOIN`.

```rust
let mut db = Database::open_or_create("shop.db")?;
db.execute_sql("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT, price REAL)")?;
db.execute_sql("INSERT INTO items VALUES (1, 'lamp', 24.5), (2, 'desk', 180)")?;
let cheap = db.query("SELECT name FROM items WHERE price < 100")?;
let top = db.query("SELECT name FROM items ORDER BY price DESC LIMIT 1")?;
let stats = db.query("SELECT COUNT(*), AVG(price) FROM items")?;
```

Each table keeps its rows in a chain of pages that starts at the root page
recorded in the catalog. Rows are stored in insertion order. A query scans the
whole chain unless an index can answer its `WHERE` clause. `INSERT` checks
the column count, the types, `NOT NULL` and every `PRIMARY KEY` and `UNIQUE`
key before anything is written, and `UPDATE` checks the same for the changed
rows. Every statement is synced to disk before it returns, so its changes
survive closing and reopening the file.

### Expressions

Expressions support `=`, `!=`, `<`, `<=`, `>`, `>=`, `AND`, `OR`,
`NOT`, `IS [NOT] NULL`, `IN`, `BETWEEN`, `LIKE`, `||`, unary minus and
`+ - * / %`. Comparisons with `NULL` are unknown, and `WHERE` keeps only rows
whose condition is true. Integer math fails on overflow, and division by zero
gives `NULL`. `SELECT DISTINCT` parses but returns a "not supported yet" error.

### Ordering and limits

`ORDER BY` sorts by one or more terms, each `ASC` (the default) or `DESC`. A
term can be a column, an expression, a select-list alias or the 1-based
position of an output column. Values sort by `Value::compare`, so `NULL` comes
first when ascending and last when descending, and rows that tie keep their
table order. `LIMIT` keeps at most that many rows and `OFFSET` skips rows
first; both run after `WHERE` and `ORDER BY` and must be non-negative
integers. `LIMIT 0` returns no rows. Both also work in the `SELECT` of an
`INSERT ... SELECT`.

### Aggregates and grouping

Aggregates fold the rows a query reads into one value per group:

| Call | Result |
| --- | --- |
| `COUNT(*)` | every row, including rows of `NULL`s |
| `COUNT(x)` | the rows where `x` is not `NULL` |
| `SUM(x)` | the total, an `INTEGER` unless a `REAL` is added; fails on integer overflow |
| `AVG(x)` | the mean, always a `REAL` |
| `MIN(x)`, `MAX(x)` | the smallest or largest by `Value::compare`, so any type works |

All but `COUNT(*)` skip `NULL` values, and `SUM`, `AVG`, `MIN` and `MAX` give
`NULL` when there is nothing to fold. `SUM` and `AVG` accept only numbers.
`DISTINCT` inside a call, as in `COUNT(DISTINCT x)`, folds each distinct value
once. Without `GROUP BY` the whole table is one group, so an empty table still
returns one row: `COUNT` is 0 and the rest are `NULL`.

`GROUP BY` takes columns or expressions, a select-list alias, or the 1-based
position of an output column. `NULL` keys fall into one group, groups come out
in key order, and an empty input gives no groups. `HAVING` filters groups
after they are folded. The select list, `HAVING` and `ORDER BY` can mix
aggregates and grouping expressions, as in `SUM(qty) / COUNT(qty)`. An
aggregate in `WHERE`, an aggregate inside another, and a plain column that is
neither grouped nor inside an aggregate are errors.

```sql
SELECT region, COUNT(*) AS orders, SUM(qty) AS units
FROM sales
WHERE price IS NOT NULL
GROUP BY region
HAVING SUM(qty) >= 10
ORDER BY units DESC
LIMIT 3;
```

### Joining tables

`JOIN` (or `INNER JOIN`) keeps the row pairs its `ON` condition accepts.
`LEFT JOIN` (or `LEFT OUTER JOIN`) also keeps each left row that matched
nothing, with `NULL` in every column of the right table. `CROSS JOIN` pairs
every row with every row. Joins chain left to right, so an `ON` condition can
read the tables before it but not the ones after.

```sql
SELECT c.name, COUNT(o.id) AS orders, SUM(o.total) AS spent
FROM customers AS c
LEFT JOIN orders o ON o.customer_id = c.id AND o.total > 10
WHERE c.city = 'Calgary'
GROUP BY c.name
ORDER BY spent DESC;
```

A table can take an alias, with or without `AS`, and is then named only by
that alias. A table joined to itself needs one, since two tables may not
share a name. Columns are named `alias.col`, or just `col` when only one
table has it; a bare name that more than one table has is an "ambiguous
column name" error. `SELECT *` lists every column of every table in join
order and `SELECT c.*` lists one table's columns.

`ON` runs during the join and `WHERE` runs on the joined rows. That matters
for `LEFT JOIN`: a condition on the right table in `ON` keeps the left row
with `NULL`s, while the same condition in `WHERE` drops it. `NULL` never
equals `NULL`, so rows with `NULL` join keys match nothing. Grouping,
`HAVING`, `ORDER BY` and `LIMIT` then work on the joined rows as they do on
one table.

Each join checks candidate row pairs with a nested loop. The engine reuses a candidate row buffer and produces only the matched rows, plus padded rows for unmatched left joins. The first table can still use an index for its `WHERE`
conditions, and `Database::explain` gives one line per table:

```text
SEARCH customers AS c USING INDEX customers_city (city = ?)
LEFT JOIN SCAN orders AS o
```

A dropped table's pages are not reused.

### Shell and scripts

The `bedrock` binary is an interactive shell on one file, which it creates if
needed:

```sh
cargo run -- shop.db
```

```text
bedrock> SELECT id, name FROM items WHERE price < 100;
id | name
---+-----
1  | lamp
(1 row)
```

Statements end with a semicolon and may span lines. `.help` lists what is
supported and `.quit` or `.exit` leaves. Shell extras: `.tables` lists
tables, `.schema [TABLE]` prints the `CREATE TABLE` and `CREATE INDEX`
statements for one table or all of them, `.timer on|off` prints how long each statement takes, and
`.import FILE TABLE` imports a CSV file whose first row names the columns
to fill (quoted fields, `NULL` for unquoted empty fields, one statement so
a bad row imports nothing). Piped input runs as a script with
no prompts, so `cargo run -- shop.db < setup.sql` works too. A failed
statement prints an error and the session goes on; a script with any error
exits with status 1.

## Secondary indexes

`CREATE [UNIQUE] INDEX name ON table (col, ...)` builds a B-tree over the
rows already in the table, and `DROP INDEX` removes it. The definition
and the tree's root page live in the catalog, so indexes survive closing and
reopening the file.

```sql
CREATE TABLE orders (id INTEGER PRIMARY KEY, customer TEXT, total REAL);
CREATE INDEX orders_customer ON orders (customer, total);
SELECT id FROM orders WHERE customer = 'ada' AND total >= 50;
```

Each index key is the row's indexed values followed by the row's location
(its page and slot), so many rows can share a value. Values are encoded so
that comparing keys as bytes sorts them the way `Value::compare` does:
`NULL` first, numbers by value, text and blobs by bytes.

Every `INSERT`, `UPDATE` and `DELETE` keeps the table's indexes in step.
Before anything is written, each key is checked to fit in a tree node (about
1000 bytes of indexed values) and `UNIQUE` indexes reject duplicates the way
`UNIQUE` columns do, with `NULL`s allowed to repeat. A rewrite after an
`UPDATE` or `DELETE` can move rows, so the index then deletes the keys
that no longer match a row and inserts the new ones.

A `SELECT` uses an index when its `WHERE` clause has `AND`ed conditions
that compare a column with a constant: `=`, `<`, `<=`, `>`, `>=`, `BETWEEN` or
`IS NULL`. An index serves equality on its leading columns and then a range
on the next one, and the index matching the most columns wins. The lookup
reads only the index pages on the way and the table pages that hold the
matching rows; the full `WHERE` still runs on those rows. Without
`ORDER BY`, rows found through an index come back in index order.
The Rust method `Database::explain` shows the choice without running the query. `EXPLAIN` is not a statement accepted by the shell:

```rust
assert_eq!(
    db.explain("SELECT id FROM orders WHERE customer = 'ada' AND total >= 50")?,
    "SEARCH orders USING INDEX orders_customer (customer = ? AND total >= ?)"
);
assert_eq!(db.explain("SELECT id FROM orders WHERE total > 10")?, "SCAN orders");
```

`tests/index.rs` runs hundreds of random `WHERE` clauses against two
copies of the same table, one indexed and one not, through inserts, updates
and deletes, and checks that both return the same rows. Another test damages
a table page and shows that an index lookup that never needs that page still
works while a full scan fails.
