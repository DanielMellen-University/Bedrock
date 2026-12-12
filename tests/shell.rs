use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("bedrock-shell-test-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn db(&self) -> PathBuf {
        self.0.join("shop.db")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Run the shell binary with `args` and `script` on standard input.
fn bedrock(args: &[&Path], script: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_bedrock"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // The shell may exit before reading everything, such as on a bad file.
    let _ = child.stdin.take().unwrap().write_all(script.as_bytes());
    child.wait_with_output().unwrap()
}

fn stdout(output: &Output) -> &str {
    std::str::from_utf8(&output.stdout).unwrap()
}

fn stderr(output: &Output) -> &str {
    std::str::from_utf8(&output.stderr).unwrap()
}

const SCRIPT: &str = "\
-- A small shop inventory.
CREATE TABLE items (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    price REAL,
    stock INTEGER
);
INSERT INTO items VALUES (1, 'lamp', 24.5, 10);
INSERT INTO items VALUES (2, 'desk', 180, 2), (3, 'chair', 75, 0), (4, 'rug', NULL, 5);
SELECT id, name, price FROM items WHERE price > 50 OR price IS NULL;
UPDATE items SET stock = stock + 10, price = price * 2 WHERE stock < 3;
DELETE FROM items WHERE name = 'rug';
SELECT * FROM items;
";

const EXPECTED: &str = "\
Created table items
Inserted 1 row
Inserted 3 rows
id | name  | price
---+-------+------
2  | desk  | 180.0
3  | chair | 75.0
4  | rug   | NULL
(3 rows)
Updated 2 rows
Deleted 1 row
id | name  | price | stock
---+-------+-------+------
1  | lamp  | 24.5  | 10
2  | desk  | 360.0 | 12
3  | chair | 150.0 | 10
(3 rows)
";

#[test]
fn scripted_session_prints_expected_rows_and_persists() {
    let temp = TempDir::new();
    let db = temp.db();
    let first = bedrock(&[&db], SCRIPT);
    assert!(first.status.success(), "stderr: {}", stderr(&first));
    assert_eq!(stdout(&first), EXPECTED);
    assert_eq!(stderr(&first), "");

    let second = bedrock(
        &[&db],
        "SELECT name, stock FROM items WHERE stock >= 10 AND NOT name = 'desk';\n.quit\n",
    );
    assert!(second.status.success(), "stderr: {}", stderr(&second));
    assert_eq!(
        stdout(&second),
        "name  | stock\n------+------\nlamp  | 10\nchair | 10\n(2 rows)\n"
    );
}

#[test]
fn a_bad_statement_is_reported_and_later_statements_still_run() {
    let temp = TempDir::new();
    let output = bedrock(
        &[&temp.db()],
        "CREATE TABLE t (id INTEGER PRIMARY KEY);\n\
         INSERT INTO t VALUES (1);\n\
         INSERT INTO t VALUES (1);\n\
         SELECT nope FROM t;\n\
         SELECT id FROM t WHERE id = 1;\n",
    );
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stdout(&output),
        "Created table t\nInserted 1 row\nid\n--\n1\n(1 row)\n"
    );
    let errors: Vec<&str> = stderr(&output).lines().collect();
    assert_eq!(errors.len(), 2);
    assert!(
        errors[0].starts_with("Error: constraint failed"),
        "{}",
        errors[0]
    );
    assert_eq!(errors[1], "Error: no such column: nope");
}

#[test]
fn bad_arguments_print_usage() {
    for args in [vec![], vec!["a.db", "b.db"], vec!["--db"]] {
        let output = Command::new(env!("CARGO_BIN_EXE_bedrock"))
            .args(&args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(stderr(&output).starts_with("usage: bedrock"));
    }
    let help = Command::new(env!("CARGO_BIN_EXE_bedrock"))
        .arg("--help")
        .output()
        .unwrap();
    assert!(help.status.success());
    assert!(stdout(&help).starts_with("usage: bedrock"));
}

#[test]
fn a_file_that_is_not_a_database_is_refused() {
    let temp = TempDir::new();
    fs::write(temp.db(), b"not a database").unwrap();
    let output = bedrock(&[&temp.db()], "SELECT 1;\n");
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).starts_with("bedrock: cannot open"));
}

#[test]
fn order_by_and_limit_print_sorted_rows() {
    let temp = TempDir::new();
    let output = bedrock(
        &[&temp.db()],
        "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT, price REAL);\n\
         INSERT INTO items VALUES (1, 'lamp', 24.5), (2, 'desk', 180), (3, 'chair', 75), (4, 'rug', NULL);\n\
         SELECT name, price FROM items ORDER BY price DESC LIMIT 3;\n\
         SELECT name AS item FROM items WHERE price IS NOT NULL ORDER BY item LIMIT 2 OFFSET 1;\n\
         SELECT id FROM items ORDER BY id LIMIT 0;\n",
    );
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stderr(&output), "");
    assert_eq!(
        stdout(&output),
        "Created table items\n\
         Inserted 4 rows\n\
         name  | price\n\
         ------+------\n\
         desk  | 180.0\n\
         chair | 75.0\n\
         lamp  | 24.5\n\
         (3 rows)\n\
         item\n\
         ----\n\
         desk\n\
         lamp\n\
         (2 rows)\n\
         id\n\
         --\n\
         (0 rows)\n"
    );
}

#[test]
fn aggregates_print_one_row_per_group() {
    let temp = TempDir::new();
    let output = bedrock(
        &[&temp.db()],
        "CREATE TABLE items (id INTEGER PRIMARY KEY, kind TEXT, price REAL, qty INTEGER);\n\
         INSERT INTO items VALUES (1, 'lamp', 24.5, 2), (2, 'lamp', 30, NULL), (3, 'desk', 180, 1), (4, NULL, NULL, 4), (5, 'desk', 150, 3);\n\
         SELECT COUNT(*), COUNT(qty), SUM(qty), AVG(price), MIN(kind), MAX(price) FROM items;\n\
         SELECT kind, COUNT(*) AS n, SUM(qty) AS units FROM items GROUP BY kind HAVING COUNT(*) > 1 ORDER BY n DESC, kind;\n\
         SELECT COUNT(*) FROM items WHERE id > 9;\n\
         SELECT kind, COUNT(*) FROM items WHERE id > 9 GROUP BY kind;\n",
    );
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stderr(&output), "");
    assert_eq!(
        stdout(&output),
        "Created table items\n\
         Inserted 5 rows\n\
         COUNT(*) | COUNT(qty) | SUM(qty) | AVG(price) | MIN(kind) | MAX(price)\n\
         ---------+------------+----------+------------+-----------+-----------\n\
         5        | 4          | 10       | 96.125     | desk      | 180.0\n\
         (1 row)\n\
         kind | n | units\n\
         -----+---+------\n\
         desk | 2 | 4\n\
         lamp | 2 | 2\n\
         (2 rows)\n\
         COUNT(*)\n\
         --------\n\
         0\n\
         (1 row)\n\
         kind | COUNT(*)\n\
         -----+---------\n\
         (0 rows)\n"
    );
}

#[test]
fn an_ungrouped_column_is_reported_and_the_session_goes_on() {
    let temp = TempDir::new();
    let output = bedrock(
        &[&temp.db()],
        "CREATE TABLE t (id INTEGER, v INTEGER);\n\
         INSERT INTO t VALUES (1, 5);\n\
         SELECT id, SUM(v) FROM t;\n\
         SELECT SUM(v) FROM t;\n",
    );
    assert!(stderr(&output).contains("column id must appear in the GROUP BY clause"));
    assert!(stdout(&output).ends_with("SUM(v)\n------\n5\n(1 row)\n"));
}

#[test]
fn shell_extras_work_in_a_scripted_session() {
    let temp = TempDir::new();
    let csv = temp.0.join("items.csv");
    fs::write(&csv, "id,name,price\n1,lamp,24.5\n2,desk,180\n").unwrap();
    let script = format!(
        "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL, price REAL);\n\
         .tables\n\
         .schema items\n\
         .import {} items\n\
         .timer on\n\
         SELECT name FROM items ORDER BY id;\n\
         .timer off\n\
         .quit\n",
        csv.display()
    );
    let output = bedrock(&[&temp.db()], &script);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stderr(&output), "");
    let out = stdout(&output);
    assert!(
        out.starts_with(
            "Created table items\n\
             items\n\
             CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL, price REAL);\n\
             Imported 2 rows\n\
             Timer on\n\
             name\n\
             ----\n\
             lamp\n\
             desk\n\
             (2 rows)\n\
             Time: "
        ),
        "{out}"
    );
    assert!(out.ends_with(" ms\nTimer off\n"), "{out}");
}
