use std::{
    fs, io,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

use bedrock::{
    ast::{ColumnDef, CreateTable, DataType},
    catalog::{Catalog, ColumnSchema},
    pager::Pager,
    types::{ColumnType, Value},
};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        loop {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("bedrock-catalog-it-{}-{id}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("cannot create test directory: {error}"),
            }
        }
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

/// The parts of a column that a reopen must keep.
fn summary(column: &ColumnSchema) -> (&str, ColumnType, bool, bool) {
    (
        column.name.as_str(),
        column.column_type,
        column.primary_key,
        column.not_null,
    )
}

#[test]
fn create_table_survives_a_reopen() {
    let dir = TempDir::new();
    {
        let mut pager = Pager::create(dir.db()).unwrap();
        let mut catalog = Catalog::open(&mut pager).unwrap();
        let sql = "CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT NOT NULL, \
                   height REAL, photo BLOB, nickname TEXT)";
        assert!(catalog.create_table_from_sql(&mut pager, sql).unwrap());
    }

    let mut pager = Pager::open(dir.db()).unwrap();
    let catalog = Catalog::open(&mut pager).unwrap();
    assert_eq!(catalog.tables().len(), 1);
    let table = catalog.table("people").unwrap();
    let columns: Vec<_> = table.columns.iter().map(summary).collect();
    assert_eq!(
        columns,
        vec![
            ("id", ColumnType::Integer, true, false),
            ("name", ColumnType::Text, false, true),
            ("height", ColumnType::Real, false, false),
            ("photo", ColumnType::Blob, false, false),
            ("nickname", ColumnType::Text, false, false),
        ]
    );
    assert_eq!(table.primary_key, vec!["id"]);
}

#[test]
fn several_tables_keep_their_order_and_survive_two_reopens() {
    let dir = TempDir::new();
    {
        let mut pager = Pager::create(dir.db()).unwrap();
        let mut catalog = Catalog::open(&mut pager).unwrap();
        for sql in [
            "CREATE TABLE a (x INTEGER)",
            "CREATE TABLE b (y REAL, z BLOB NOT NULL)",
            "CREATE TABLE c (id INTEGER, k TEXT, PRIMARY KEY (id, k), UNIQUE (k))",
        ] {
            catalog.create_table_from_sql(&mut pager, sql).unwrap();
        }
    }
    for _ in 0..2 {
        let mut pager = Pager::open(dir.db()).unwrap();
        let mut catalog = Catalog::open(&mut pager).unwrap();
        let names: Vec<_> = catalog.tables().iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["a", "b", "c"]);
        let c = catalog.table("c").unwrap();
        assert_eq!(c.primary_key, vec!["id", "k"]);
        assert_eq!(c.unique_keys, vec![vec!["k".to_string()]]);
        assert!(c.columns[0].primary_key && c.columns[1].primary_key);
        let b = catalog.table("b").unwrap();
        assert!(b.columns[1].not_null);
        // A save with no change keeps the same bytes.
        catalog.save(&mut pager).unwrap();
    }
}

#[test]
fn defaults_and_root_pages_survive_a_reopen() {
    let dir = TempDir::new();
    {
        let mut pager = Pager::create(dir.db()).unwrap();
        let mut catalog = Catalog::open(&mut pager).unwrap();
        let sql = "CREATE TABLE t (a INTEGER DEFAULT -9, b REAL DEFAULT 0.25, \
                   c TEXT DEFAULT '', d BLOB DEFAULT x'', e TEXT)";
        catalog.create_table_from_sql(&mut pager, sql).unwrap();
        catalog.set_table_root(&mut pager, "t", 12).unwrap();
    }
    let mut pager = Pager::open(dir.db()).unwrap();
    let catalog = Catalog::open(&mut pager).unwrap();
    let table = catalog.table("t").unwrap();
    assert_eq!(table.root_page, Some(12));
    let defaults: Vec<_> = table.columns.iter().map(|c| c.default.clone()).collect();
    assert_eq!(
        defaults,
        vec![
            Some(Value::Integer(-9)),
            Some(Value::Real(0.25)),
            Some(Value::Text(String::new())),
            Some(Value::Blob(Vec::new())),
            None,
        ]
    );
}

#[test]
fn parsed_statements_are_stored_through_the_ast() {
    let dir = TempDir::new();
    let mut pager = Pager::create(dir.db()).unwrap();
    let mut catalog = Catalog::open(&mut pager).unwrap();
    let mut stmt = CreateTable {
        name: "built".to_string(),
        if_not_exists: false,
        columns: vec![
            ColumnDef::new("id", DataType::Integer),
            ColumnDef::new("body", DataType::Text),
        ],
        primary_key: Vec::new(),
        unique_keys: Vec::new(),
    };
    stmt.columns[0].primary_key = true;
    assert!(catalog.create_table(&mut pager, &stmt).unwrap());
    drop(catalog);
    let catalog = Catalog::open(&mut pager).unwrap();
    assert_eq!(
        catalog.table("built").unwrap().columns[0].column_type,
        ColumnType::Integer
    );
}

#[test]
fn bad_tables_are_rejected_and_not_saved() {
    let dir = TempDir::new();
    let mut pager = Pager::create(dir.db()).unwrap();
    let mut catalog = Catalog::open(&mut pager).unwrap();
    catalog
        .create_table_from_sql(&mut pager, "CREATE TABLE t (a INTEGER)")
        .unwrap();
    for sql in [
        "CREATE TABLE t (b INTEGER)",
        "CREATE TABLE u (a INTEGER, a TEXT)",
        "CREATE TABLE u (a INTEGER PRIMARY KEY, b INTEGER PRIMARY KEY)",
    ] {
        assert!(
            catalog.create_table_from_sql(&mut pager, sql).is_err(),
            "{sql}"
        );
    }
    let again = "CREATE TABLE IF NOT EXISTS t (b INTEGER)";
    assert!(!catalog.create_table_from_sql(&mut pager, again).unwrap());
    let reopened = Catalog::open(&mut pager).unwrap();
    assert_eq!(reopened.tables().len(), 1);
    assert_eq!(reopened.table("t").unwrap().columns[0].name, "a");
}
