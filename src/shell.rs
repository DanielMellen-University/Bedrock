//! The interactive SQL shell behind the `bedrock` binary.
//!
//! The shell gathers input lines until a statement ends with `;`, runs it and
//! prints the result. A line that starts with a dot is a shell command when no
//! statement is in progress. A failed statement prints an error and the
//! session goes on.

use std::io::{self, BufRead, Write};

use crate::{
    engine::{Database, ExecResult, QueryResult},
    lexer::{TokenKind, lex},
    parser::parse_sql,
    types::Value,
};

const HELP: &str = "\
Enter SQL statements ending with a semicolon. Supported statements:
  CREATE TABLE, DROP TABLE, INSERT, SELECT ... WHERE, UPDATE, DELETE
Shell commands:
  .help   Show this help
  .quit   Leave the shell (.exit works too)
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
            match line.trim() {
                ".quit" | ".exit" => return Ok(ok),
                ".help" => out.write_all(HELP.as_bytes())?,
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
            ok &= run_sql(db, &buffer, out, err)?;
            buffer.clear();
        }
    }
    if !buffer.trim().is_empty() {
        ok &= run_sql(db, &buffer, out, err)?;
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

/// Run every statement in `sql`, stopping at the first error.
fn run_sql(
    db: &mut Database,
    sql: &str,
    out: &mut impl Write,
    err: &mut impl Write,
) -> io::Result<bool> {
    let statements = match parse_sql(sql) {
        Ok(statements) => statements,
        Err(error) => {
            writeln!(err, "Error: {error}")?;
            return Ok(false);
        }
    };
    for statement in &statements {
        match db.execute(statement) {
            Ok(result) => writeln!(out, "{}", format_result(&result))?,
            Err(error) => {
                writeln!(err, "Error: {error}")?;
                return Ok(false);
            }
        }
    }
    Ok(true)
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
    fn values_print_by_type() {
        assert_eq!(format_value(&Value::Real(2.0)), "2.0");
        assert_eq!(format_value(&Value::Real(0.25)), "0.25");
        assert_eq!(format_value(&Value::Blob(vec![0xab, 1])), "X'AB01'");
        assert_eq!(format_value(&Value::Null), "NULL");
    }
}
