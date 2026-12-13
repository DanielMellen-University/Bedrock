//! The interactive SQL shell behind the `bedrock` binary.
//!
//! The shell gathers input lines until a statement ends with `;`, runs it and
//! prints the result. A line that starts with a dot is a shell command when no
//! statement is in progress. A failed statement prints an error and the
//! session goes on.

use std::{
    fs,
    io::{self, BufRead, Write},
    time::Instant,
};

use crate::{
    ast::{Expr, Insert, Literal, Statement},
    catalog::{Catalog, TableSchema},
    engine::{Database, ExecResult, QueryResult},
    lexer::{TokenKind, lex},
    parser::parse_sql,
    types::{ColumnType, Value},
};

const HELP: &str = "\
Enter SQL statements ending with a semicolon. Supported statements:
  CREATE TABLE, DROP TABLE, CREATE INDEX, DROP INDEX,
  INSERT, SELECT ... WHERE, UPDATE, DELETE
Shell commands:
  .help              Show this help
  .tables            List tables
  .schema [TABLE]    Show CREATE TABLE and CREATE INDEX for one table, or all
  .timer on|off      Print how long each statement takes
  .import FILE TABLE Import a CSV file with a header row into TABLE
  .quit              Leave the shell (.exit works too)
";

/// Run a session until the input ends or a `.quit` command.
///
/// Results go to `out` and errors to `err`. When `interactive` is set a
/// prompt is printed before each line. Returns whether every statement and
/// command succeeded.
pub fn run(
    db: &mut Database,
    input: impl BufRead,
    out: &mut impl Write,
    err: &mut impl Write,
    interactive: bool,
) -> io::Result<bool> {
    let mut ok = true;
    let mut timer = false;
    let mut buffer = String::new();
    let mut lines = input.lines();
    loop {
        if interactive {
            let prompt = if buffer.trim().is_empty() {
                "bedrock> "
            } else {
                "   ...> "
            };
            write!(out, "{prompt}")?;
            out.flush()?;
        }
        let Some(line) = lines.next() else {
            break;
        };
        let line = line?;
        if buffer.trim().is_empty() && line.trim_start().starts_with('.') {
            buffer.clear();
            let mut parts = line.split_whitespace();
            let command = parts.next().unwrap_or("");
            let args: Vec<&str> = parts.collect();
            match command {
                ".quit" | ".exit" => return Ok(ok),
                ".help" => out.write_all(HELP.as_bytes())?,
                ".tables" => {
                    let tables = db.catalog().tables();
                    if tables.is_empty() {
                        writeln!(out, "(no tables)")?;
                    }
                    for table in tables {
                        writeln!(out, "{}", table.name)?;
                    }
                }
                ".schema" => match args.as_slice() {
                    [] => {
                        let tables = db.catalog().tables();
                        if tables.is_empty() {
                            writeln!(out, "(no tables)")?;
                        }
                        for table in tables {
                            write_schema(out, db.catalog(), table)?;
                        }
                    }
                    [name] => match db.catalog().table(name) {
                        Some(table) => write_schema(out, db.catalog(), table)?,
                        None => {
                            writeln!(err, "Error: no such table: {name}")?;
                            ok = false;
                        }
                    },
                    _ => {
                        writeln!(err, "Error: usage: .schema [TABLE]")?;
                        ok = false;
                    }
                },
                ".timer" => match args.as_slice() {
                    ["on"] => {
                        timer = true;
                        writeln!(out, "Timer on")?;
                    }
                    ["off"] => {
                        timer = false;
                        writeln!(out, "Timer off")?;
                    }
                    _ => {
                        writeln!(err, "Error: usage: .timer on|off")?;
                        ok = false;
                    }
                },
                ".import" => match args.as_slice() {
                    [file, table] => {
                        let started = Instant::now();
                        match import_csv(db, file, table) {
                            Ok(imported) => {
                                writeln!(out, "Imported {}", count(imported))?;
                                if timer {
                                    writeln!(out, "{}", elapsed(started))?;
                                }
                            }
                            Err(message) => {
                                writeln!(err, "Error: {message}")?;
                                ok = false;
                            }
                        }
                    }
                    _ => {
                        writeln!(err, "Error: usage: .import FILE TABLE")?;
                        ok = false;
                    }
                },
                other => {
                    writeln!(err, "Error: unknown command {other}, try .help")?;
                    ok = false;
                }
            }
            continue;
        }
        buffer.push_str(&line);
        buffer.push('\n');
        if statement_complete(&buffer) {
            ok &= run_sql(db, &buffer, out, err, timer)?;
            buffer.clear();
        }
    }
    if !buffer.trim().is_empty() {
        ok &= run_sql(db, &buffer, out, err, timer)?;
    }
    if interactive {
        writeln!(out)?;
    }
    Ok(ok)
}

/// Whether the text ends with a `;` outside any string or comment. Text that
/// does not lex is complete once it ends with `;`, so its error is shown,
/// unless a string or comment is still open.
fn statement_complete(sql: &str) -> bool {
    match lex(sql) {
        Ok(tokens) => tokens
            .iter()
            .rev()
            .find(|token| token.kind != TokenKind::Eof)
            .is_some_and(|token| token.kind == TokenKind::Semicolon),
        Err(error) => !error.message.contains("unterminated") && sql.trim_end().ends_with(';'),
    }
}

/// Run every statement in `sql`, stopping at the first error. With `timer`
/// set, each statement is followed by how long it took.
fn run_sql(
    db: &mut Database,
    sql: &str,
    out: &mut impl Write,
    err: &mut impl Write,
    timer: bool,
) -> io::Result<bool> {
    let statements = match parse_sql(sql) {
        Ok(statements) => statements,
        Err(error) => {
            writeln!(err, "Error: {error}")?;
            return Ok(false);
        }
    };
    for statement in &statements {
        let started = Instant::now();
        match db.execute(statement) {
            Ok(result) => {
                writeln!(out, "{}", format_result(&result))?;
                if timer {
                    writeln!(out, "{}", elapsed(started))?;
                }
            }
            Err(error) => {
                writeln!(err, "Error: {error}")?;
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn elapsed(started: Instant) -> String {
    format!("Time: {:.3} ms", started.elapsed().as_secs_f64() * 1000.0)
}

/// Print the statements that rebuild a table and its indexes.
fn write_schema(out: &mut impl Write, catalog: &Catalog, table: &TableSchema) -> io::Result<()> {
    writeln!(out, "{}", schema_sql(table))?;
    for index in catalog.indexes_for_table(&table.name) {
        let unique = if index.unique { "UNIQUE " } else { "" };
        writeln!(
            out,
            "CREATE {unique}INDEX {} ON {} ({});",
            index.name,
            index.table,
            index.columns.join(", ")
        )?;
    }
    Ok(())
}

/// The `CREATE TABLE` statement that rebuilds `table`, as `.schema` prints it.
fn schema_sql(table: &TableSchema) -> String {
    let mut parts: Vec<String> = table
        .columns
        .iter()
        .map(|column| {
            let mut part = format!("{} {}", column.name, column.column_type);
            if column.primary_key && table.primary_key.len() == 1 {
                part.push_str(" PRIMARY KEY");
            }
            if column.not_null {
                part.push_str(" NOT NULL");
            }
            if column.unique {
                part.push_str(" UNIQUE");
            }
            if let Some(default) = &column.default {
                part.push_str(&format!(" DEFAULT {}", literal(default)));
            }
            part
        })
        .collect();
    if table.primary_key.len() > 1 {
        parts.push(format!("PRIMARY KEY ({})", table.primary_key.join(", ")));
    }
    for key in &table.unique_keys {
        parts.push(format!("UNIQUE ({})", key.join(", ")));
    }
    format!("CREATE TABLE {} ({});", table.name, parts.join(", "))
}

/// A value as a SQL literal, for `.schema` defaults.
fn literal(value: &Value) -> String {
    match value {
        Value::Text(text) => format!("'{}'", text.replace('\'', "''")),
        other => format_value(other),
    }
}

/// Import the CSV file at `file` into `table`, returning the row count.
///
/// The first record is a header naming the columns to fill, in any order;
/// columns it leaves out take their defaults. Fields convert to the column
/// type. An unquoted empty field is `NULL`; a quoted empty field is empty
/// text. The whole file inserts as one statement, so a bad row imports
/// nothing.
fn import_csv(db: &mut Database, file: &str, table: &str) -> Result<usize, String> {
    let schema = db
        .catalog()
        .table(table)
        .cloned()
        .ok_or_else(|| format!("no such table: {table}"))?;
    let text = fs::read_to_string(file).map_err(|error| format!("cannot read {file}: {error}"))?;
    let records = parse_csv(&text)?;
    let Some((header, rows)) = records.split_first() else {
        return Err(format!("{file} is empty, expected a header row"));
    };
    let mut columns = Vec::with_capacity(header.len());
    for field in header {
        let name = field.text.trim();
        let column = schema
            .column(name)
            .ok_or_else(|| format!("no such column: {table}.{name}"))?;
        if columns.iter().any(|seen: &&str| *seen == column.name) {
            return Err(format!("column {name} is given twice in the header"));
        }
        columns.push(column.name.as_str());
    }
    let mut values = Vec::with_capacity(rows.len());
    for (index, row) in rows.iter().enumerate() {
        if row.len() != header.len() {
            return Err(format!(
                "row {} has {} fields, expected {}",
                index + 2,
                row.len(),
                header.len()
            ));
        }
        let mut converted = Vec::with_capacity(row.len());
        for (field, name) in row.iter().zip(&columns) {
            let column = schema.column(name).expect("header column checked above");
            converted.push(
                csv_value(field, column.column_type)
                    .map_err(|message| format!("row {}, column {name}: {message}", index + 2))?,
            );
        }
        values.push(converted);
    }
    let statement = Statement::Insert(Insert {
        table: table.to_string(),
        columns: columns.iter().map(|name| name.to_string()).collect(),
        rows: values,
        select: None,
    });
    match db.execute(&statement) {
        Ok(ExecResult::Inserted(imported)) => Ok(imported),
        Ok(_) => Err("import did not insert".to_string()),
        Err(error) => Err(error.to_string()),
    }
}

/// One CSV field as a literal of the column's type.
fn csv_value(field: &CsvField, column_type: ColumnType) -> Result<Expr, String> {
    if field.text.is_empty() && !field.quoted {
        return Ok(Expr::Literal(Literal::Null));
    }
    let literal = match column_type {
        ColumnType::Integer => Literal::Integer(
            field
                .text
                .trim()
                .parse()
                .map_err(|_| format!("{:?} is not an integer", field.text))?,
        ),
        ColumnType::Real => Literal::Real(
            field
                .text
                .trim()
                .parse()
                .map_err(|_| format!("{:?} is not a real number", field.text))?,
        ),
        ColumnType::Text => Literal::Text(field.text.clone()),
        ColumnType::Blob => return Err("CSV import does not support BLOB columns".to_string()),
    };
    Ok(Expr::Literal(literal))
}

/// One CSV field: its text, and whether it was quoted.
struct CsvField {
    text: String,
    quoted: bool,
}

/// Parse CSV text into records of fields.
///
/// Quoted fields may hold commas, line breaks and doubled quotes. Blank
/// lines are skipped. An unterminated quote or text after a closing quote
/// is an error naming the record.
fn parse_csv(text: &str) -> Result<Vec<Vec<CsvField>>, String> {
    let mut records = Vec::new();
    let mut record: Vec<CsvField> = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut in_quotes = false;
    let mut after_quote = false;
    let mut chars = text.chars().peekable();
    let end_field = |record: &mut Vec<CsvField>, field: &mut String, quoted: &mut bool| {
        record.push(CsvField {
            text: std::mem::take(field),
            quoted: std::mem::take(quoted),
        });
    };
    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                    after_quote = true;
                }
            } else {
                field.push(ch);
            }
        } else if after_quote {
            match ch {
                ',' => {
                    end_field(&mut record, &mut field, &mut quoted);
                    after_quote = false;
                }
                '\r' => {}
                '\n' => {
                    end_field(&mut record, &mut field, &mut quoted);
                    after_quote = false;
                    records.push(std::mem::take(&mut record));
                }
                other => {
                    return Err(format!(
                        "record {}: unexpected {other:?} after closing quote",
                        records.len() + 1
                    ));
                }
            }
        } else {
            match ch {
                '"' if field.is_empty() => {
                    quoted = true;
                    in_quotes = true;
                }
                ',' => end_field(&mut record, &mut field, &mut quoted),
                '\r' => {}
                '\n' => {
                    if !record.is_empty() || !field.is_empty() || quoted {
                        end_field(&mut record, &mut field, &mut quoted);
                        records.push(std::mem::take(&mut record));
                    }
                }
                other => field.push(other),
            }
        }
    }
    if in_quotes {
        return Err(format!(
            "record {}: unterminated quoted field",
            records.len() + 1
        ));
    }
    if after_quote || !record.is_empty() || !field.is_empty() || quoted {
        end_field(&mut record, &mut field, &mut quoted);
        records.push(record);
    }
    Ok(records)
}

fn count(n: usize) -> String {
    if n == 1 {
        "1 row".to_string()
    } else {
        format!("{n} rows")
    }
}

/// The text the shell prints for a statement's result.
pub fn format_result(result: &ExecResult) -> String {
    match result {
        ExecResult::CreatedTable {
            name,
            created: true,
        } => format!("Created table {name}"),
        ExecResult::CreatedTable { name, .. } => format!("Table {name} already exists"),
        ExecResult::DroppedTable {
            name,
            dropped: true,
        } => format!("Dropped table {name}"),
        ExecResult::DroppedTable { name, .. } => format!("No table {name} to drop"),
        ExecResult::CreatedIndex {
            name,
            created: true,
        } => format!("Created index {name}"),
        ExecResult::CreatedIndex { name, .. } => format!("Index {name} already exists"),
        ExecResult::DroppedIndex {
            name,
            dropped: true,
        } => format!("Dropped index {name}"),
        ExecResult::DroppedIndex { name, .. } => format!("No index {name} to drop"),
        ExecResult::Inserted(n) => format!("Inserted {}", count(*n)),
        ExecResult::Updated(n) => format!("Updated {}", count(*n)),
        ExecResult::Deleted(n) => format!("Deleted {}", count(*n)),
        ExecResult::Rows(result) => format_table(result),
    }
}

/// A query result as a table: a header, a rule, one line per row and a row
/// count. Columns are padded to line up, except the last.
pub fn format_table(result: &QueryResult) -> String {
    let cells: Vec<Vec<String>> = result
        .rows
        .iter()
        .map(|row| row.iter().map(format_value).collect())
        .collect();
    let mut widths: Vec<usize> = result
        .columns
        .iter()
        .map(|name| name.chars().count())
        .collect();
    for row in &cells {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let line = |values: &[String]| {
        let last = values.len().saturating_sub(1);
        values
            .iter()
            .zip(&widths)
            .enumerate()
            .map(|(i, (value, &width))| {
                if i == last {
                    value.clone()
                } else {
                    format!("{value:<width$}")
                }
            })
            .collect::<Vec<_>>()
            .join(" | ")
    };
    let rule = widths
        .iter()
        .map(|&width| "-".repeat(width))
        .collect::<Vec<_>>()
        .join("-+-");
    let mut text = format!("{}\n{rule}\n", line(&result.columns));
    for row in &cells {
        text.push_str(&line(row));
        text.push('\n');
    }
    text.push_str(&format!("({})", count(result.rows.len())));
    text
}

/// One value as the shell prints it. Whole reals keep a `.0` so they read
/// differently from integers, and blobs print as hex literals.
pub fn format_value(value: &Value) -> String {
    match value {
        Value::Null => "NULL".to_string(),
        Value::Integer(v) => v.to_string(),
        Value::Real(v) if v.is_finite() && v.fract() == 0.0 && v.abs() < 1e15 => {
            format!("{v:.1}")
        }
        Value::Real(v) => v.to_string(),
        Value::Text(v) => v.clone(),
        Value::Blob(v) => {
            let hex: String = v.iter().map(|b| format!("{b:02X}")).collect();
            format!("X'{hex}'")
        }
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
                std::env::temp_dir().join(format!("bedrock-shell-{}-{id}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn session(script: &str, interactive: bool) -> (bool, String, String) {
        let temp = TempDir::new();
        let mut db = Database::create(temp.0.join("test.db")).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let ok = run(&mut db, script.as_bytes(), &mut out, &mut err, interactive).unwrap();
        (
            ok,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn statements_print_status_lines_and_tables() {
        let (ok, out, err) = session(
            "CREATE TABLE t (id INTEGER, name TEXT);\n\
             INSERT INTO t VALUES (1, 'Ada'), (22, NULL);\n\
             SELECT id, name\n  FROM t;\n\
             UPDATE t SET name = 'Bo' WHERE id = 22; DELETE FROM t WHERE id = 1;\n",
            false,
        );
        assert!(ok, "{err}");
        assert_eq!(
            out,
            "Created table t\n\
             Inserted 2 rows\n\
             id | name\n\
             ---+-----\n\
             1  | Ada\n\
             22 | NULL\n\
             (2 rows)\n\
             Updated 1 row\n\
             Deleted 1 row\n"
        );
    }

    #[test]
    fn errors_are_reported_and_the_session_goes_on() {
        let (ok, out, err) = session(
            "SELEC 1;\nSELECT * FROM missing;\n.bogus\nSELECT 'still here' AS msg;\n",
            false,
        );
        assert!(!ok);
        assert_eq!(out, "msg\n----------\nstill here\n(1 row)\n");
        assert_eq!(err.lines().count(), 3);
        assert!(err.lines().all(|line| line.starts_with("Error: ")));
    }

    #[test]
    fn commands_and_prompts() {
        let (ok, out, _) = session(".help\nSELECT 1\n;\n.quit\nSELECT 2;\n", true);
        assert!(ok);
        assert!(out.starts_with("bedrock> Enter SQL statements"));
        assert!(out.contains("bedrock>    ...> 1\n-\n1\n(1 row)\nbedrock> "));
        assert!(!out.contains('2'));
    }

    #[test]
    fn semicolons_inside_strings_do_not_end_a_statement() {
        let (ok, out, err) = session("SELECT 'a;\nb' AS s;\nSELECT 3 -- trailing;\n;", false);
        assert!(ok, "{err}");
        assert_eq!(out, "s\n----\na;\nb\n(1 row)\n3\n-\n3\n(1 row)\n");
    }

    #[test]
    fn index_statements_print_results_and_show_in_schema() {
        let (ok, out, err) = session(
            "CREATE TABLE items (id INTEGER, name TEXT, price REAL);\n\
             CREATE INDEX items_price ON items (price);\n\
             CREATE UNIQUE INDEX items_name ON items (name, id);\n\
             CREATE INDEX IF NOT EXISTS items_price ON items (id);\n\
             .schema items\n\
             DROP INDEX items_price;\n\
             DROP INDEX IF EXISTS items_price;\n\
             .schema\n",
            false,
        );
        assert!(ok, "{err}");
        assert_eq!(
            out,
            "Created table items\n\
             Created index items_price\n\
             Created index items_name\n\
             Index items_price already exists\n\
             CREATE TABLE items (id INTEGER, name TEXT, price REAL);\n\
             CREATE INDEX items_price ON items (price);\n\
             CREATE UNIQUE INDEX items_name ON items (name, id);\n\
             Dropped index items_price\n\
             No index items_price to drop\n\
             CREATE TABLE items (id INTEGER, name TEXT, price REAL);\n\
             CREATE UNIQUE INDEX items_name ON items (name, id);\n"
        );
    }

    #[test]
    fn tables_and_schema_list_what_exists() {
        let (ok, out, err) = session(
            ".tables\n.schema\n\
             CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE, price REAL DEFAULT 1.5, tag TEXT DEFAULT 'x''y');\n\
             CREATE TABLE pair (a INTEGER, b INTEGER, PRIMARY KEY (a, b), UNIQUE (b, a));\n\
             .tables\n.schema items\n.schema pair\n.schema missing\n",
            false,
        );
        assert!(!ok);
        assert_eq!(
            out,
            "(no tables)\n\
             (no tables)\n\
             Created table items\n\
             Created table pair\n\
             items\n\
             pair\n\
             CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE, price REAL DEFAULT 1.5, tag TEXT DEFAULT 'x''y');\n\
             CREATE TABLE pair (a INTEGER, b INTEGER, PRIMARY KEY (a, b), UNIQUE (b, a));\n"
        );
        assert_eq!(err, "Error: no such table: missing\n");
    }

    #[test]
    fn timer_prints_a_time_line_per_statement() {
        let (ok, out, err) = session(
            ".timer on\nSELECT 1;\n.timer off\nSELECT 2;\n.timer bogus\n",
            false,
        );
        assert!(!ok);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[0], "Timer on");
        assert_eq!(&lines[1..4], ["1", "-", "1"]);
        assert_eq!(lines[4], "(1 row)");
        assert!(
            lines[5].starts_with("Time: ") && lines[5].ends_with(" ms"),
            "{}",
            lines[5]
        );
        assert_eq!(&lines[6..], ["Timer off", "2", "-", "2", "(1 row)"]);
        assert_eq!(err, "Error: usage: .timer on|off\n");
    }

    #[test]
    fn import_reads_csv_with_header_quotes_and_nulls() {
        let temp = TempDir::new();
        let csv = temp.0.join("items.csv");
        fs::write(
            &csv,
            "name,id,price,note\r\n\
             \"lamp, small\",1,24.5,\"say \"\"hi\"\"\"\n\
             desk,2,,\n\
             stool,3,10,\"\"\n\
             \n\
             chair,4,75,plain\n",
        )
        .unwrap();
        let mut db = Database::create(temp.0.join("test.db")).unwrap();
        let script = format!(
            "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL, price REAL, note TEXT DEFAULT 'none');\n\
             .import {} items\n\
             SELECT id, name, price, note FROM items ORDER BY id;\n",
            csv.display()
        );
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let ok = run(&mut db, script.as_bytes(), &mut out, &mut err, false).unwrap();
        assert!(ok, "{}", String::from_utf8(err).unwrap());
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Created table items\n\
             Imported 4 rows\n\
             id | name        | price | note\n\
             ---+-------------+-------+---------\n\
             1  | lamp, small | 24.5  | say \"hi\"\n\
             2  | desk        | NULL  | NULL\n\
             3  | stool       | 10.0  | \n\
             4  | chair       | 75.0  | plain\n\
             (4 rows)\n"
        );
    }

    #[test]
    fn import_errors_import_nothing() {
        let temp = TempDir::new();
        let csv = temp.0.join("bad.csv");
        fs::write(&csv, "id,name\n1,ok\nnope,bad\n").unwrap();
        let mut db = Database::create(temp.0.join("test.db")).unwrap();
        let script = format!(
            "CREATE TABLE items (id INTEGER, name TEXT);\n\
             .import {} items\n\
             .import {} missing\n\
             .import {} items\n\
             SELECT COUNT(*) FROM items;\n",
            csv.display(),
            csv.display(),
            temp.0.join("nope.csv").display()
        );
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let ok = run(&mut db, script.as_bytes(), &mut out, &mut err, false).unwrap();
        assert!(!ok);
        let err = String::from_utf8(err).unwrap();
        assert!(
            err.contains("row 3, column id: \"nope\" is not an integer"),
            "{err}"
        );
        assert!(err.contains("no such table: missing"), "{err}");
        assert!(err.contains("cannot read"), "{err}");
        assert!(String::from_utf8(out).unwrap().ends_with("0\n(1 row)\n"));
    }

    #[test]
    fn csv_parser_rejects_bad_quoting() {
        assert!(parse_csv("a,b\n\"open,2\n").is_err());
        assert!(parse_csv("a\n\"x\"junk\n").is_err());
        let records = parse_csv("a,b\n\"x\ny\",2").unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[1][0].text, "x\ny");
        assert!(records[1][0].quoted);
    }

    #[test]
    fn values_print_by_type() {
        assert_eq!(format_value(&Value::Real(2.0)), "2.0");
        assert_eq!(format_value(&Value::Real(0.25)), "0.25");
        assert_eq!(format_value(&Value::Blob(vec![0xab, 1])), "X'AB01'");
        assert_eq!(format_value(&Value::Null), "NULL");
    }
}
