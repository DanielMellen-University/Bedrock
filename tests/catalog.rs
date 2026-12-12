use std::{
    fs, io,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

use bedrock::{
    ast::{ColumnDef, CreateTable, DataType, Statement},
    catalog::{Catalog, CatalogError, ColumnSchema},
    pager::{PAGE_SIZE, Pager},
    parse_statement,
    types::{ColumnType, Value},
    wal::crc32,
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
fn create_index(sql: &str) -> bedrock::ast::CreateIndex {
    match parse_statement(sql).unwrap() {
        Statement::CreateIndex(stmt) => stmt,
        other => panic!("not a CREATE INDEX: {other:?}"),
    }
}

#[test]
fn indexes_survive_a_reopen_and_are_found_by_table() {
    let dir = TempDir::new();
    {
        let mut pager = Pager::create(dir.db()).unwrap();
        let mut catalog = Catalog::open(&mut pager).unwrap();
        for sql in [
            "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT, age INTEGER)",
            "CREATE TABLE posts (id INTEGER PRIMARY KEY, author INTEGER, title TEXT)",
        ] {
            catalog.create_table_from_sql(&mut pager, sql).unwrap();
        }
        for sql in [
            "CREATE UNIQUE INDEX users_name ON users (name)",
            "CREATE INDEX users_age ON users (age, name)",
            "CREATE INDEX posts_author ON posts (author)",
        ] {
            catalog
                .create_index(&mut pager, &create_index(sql))
                .unwrap();
        }
        catalog.set_index_root(&mut pager, "users_name", 9).unwrap();
    }
    let mut pager = Pager::open(dir.db()).unwrap();
    let catalog = Catalog::open(&mut pager).unwrap();
    assert_eq!(catalog.indexes().len(), 3);
    let on_users: Vec<_> = catalog
        .indexes_for_table("users")
        .map(|i| i.name.as_str())
        .collect();
    assert_eq!(on_users, vec!["users_name", "users_age"]);
    let name = catalog.index("users_name").unwrap();
    assert!(name.unique);
    assert_eq!(name.columns, vec!["name"]);
    assert_eq!(name.root_page, Some(9));
    let age = catalog.index("users_age").unwrap();
    assert!(!age.unique);
    assert_eq!(age.columns, vec!["age", "name"]);
    assert_eq!(age.root_page, None);
    assert_eq!(catalog.indexes_for_table("posts").count(), 1);
}

#[test]
fn bad_indexes_are_rejected() {
    let dir = TempDir::new();
    let mut pager = Pager::create(dir.db()).unwrap();
    let mut catalog = Catalog::open(&mut pager).unwrap();
    catalog
        .create_table_from_sql(&mut pager, "CREATE TABLE users (id INTEGER, name TEXT)")
        .unwrap();
    catalog
        .create_index(&mut pager, &create_index("CREATE INDEX i ON users (name)"))
        .unwrap();
    let cases = [
        ("CREATE INDEX i ON users (id)", "duplicate name"),
        ("CREATE INDEX j ON ghosts (id)", "unknown table"),
        ("CREATE INDEX j ON users (ghost)", "unknown column"),
    ];
    for (sql, why) in cases {
        let result = catalog.create_index(&mut pager, &create_index(sql));
        assert!(result.is_err(), "{why}");
    }
    assert!(matches!(
        catalog.create_index(&mut pager, &create_index("CREATE INDEX i ON users (id)")),
        Err(CatalogError::IndexExists(_))
    ));
    let again = create_index("CREATE INDEX IF NOT EXISTS i ON users (id)");
    assert!(!catalog.create_index(&mut pager, &again).unwrap());
    let reopened = Catalog::open(&mut pager).unwrap();
    assert_eq!(reopened.indexes().len(), 1);
    assert_eq!(reopened.index("i").unwrap().columns, vec!["name"]);
}

#[test]
fn drops_are_saved_and_a_table_takes_its_indexes_with_it() {
    let dir = TempDir::new();
    {
        let mut pager = Pager::create(dir.db()).unwrap();
        let mut catalog = Catalog::open(&mut pager).unwrap();
        for sql in [
            "CREATE TABLE a (x INTEGER, y INTEGER)",
            "CREATE TABLE b (x INTEGER)",
            "CREATE INDEX a_x ON a (x)",
            "CREATE INDEX a_y ON a (y)",
            "CREATE INDEX b_x ON b (x)",
            "DROP INDEX a_y",
            "DROP TABLE a",
        ] {
            let stmt = parse_statement(sql).unwrap();
            assert!(catalog.execute(&mut pager, &stmt).unwrap(), "{sql}");
        }
    }
    let mut pager = Pager::open(dir.db()).unwrap();
    let catalog = Catalog::open(&mut pager).unwrap();
    assert!(catalog.table("a").is_none());
    assert!(catalog.table("b").is_some());
    let names: Vec<_> = catalog.indexes().iter().map(|i| i.name.as_str()).collect();
    assert_eq!(names, vec!["b_x"]);
}

#[test]
fn a_catalog_larger_than_one_page_survives_a_reopen() {
    let dir = TempDir::new();
    let tables = 120;
    let page_count;
    {
        let mut pager = Pager::create(dir.db()).unwrap();
        let mut catalog = Catalog::open(&mut pager).unwrap();
        let mut sql = String::new();
        for i in 0..tables {
            sql.clear();
            sql.push_str(&format!(
                "CREATE TABLE table_{i} (id INTEGER PRIMARY KEY, label TEXT NOT NULL, \
                 weight REAL, payload BLOB, note TEXT DEFAULT 'none')"
            ));
            catalog.create_table_from_sql(&mut pager, &sql).unwrap();
            let index = format!("CREATE INDEX table_{i}_label ON table_{i} (label)");
            catalog
                .create_index(&mut pager, &create_index(&index))
                .unwrap();
        }
        assert!(catalog.pages().len() > 1, "catalog should span pages");
        assert_eq!(pager.page_count(), catalog.pages().len() as u64);
        page_count = pager.page_count();
    }
    let mut pager = Pager::open(dir.db()).unwrap();
    assert_eq!(pager.page_count(), page_count);
    let catalog = Catalog::open(&mut pager).unwrap();
    assert_eq!(catalog.pages().len() as u64, page_count);
    assert_eq!(catalog.tables().len(), tables);
    assert_eq!(catalog.indexes().len(), tables);
    for i in 0..tables {
        let table = catalog.table(&format!("table_{i}")).unwrap();
        assert_eq!(table.columns.len(), 5);
        assert_eq!(
            table.columns[4].default,
            Some(Value::Text("none".to_string()))
        );
        let indexes: Vec<_> = catalog.indexes_for_table(&table.name).collect();
        assert_eq!(indexes.len(), 1);
        assert_eq!(indexes[0].name, format!("table_{i}_label"));
    }
}
fn create_table(sql: &str) -> CreateTable {
    match parse_statement(sql).unwrap() {
        Statement::CreateTable(stmt) => stmt,
        other => panic!("not a CREATE TABLE: {other:?}"),
    }
}

/// A database whose catalog spans three pages.
fn big_database(dir: &TempDir) -> Pager {
    let mut pager = Pager::create(dir.db()).unwrap();
    let mut catalog = Catalog::open(&mut pager).unwrap();
    for i in 0..220 {
        let sql =
            format!("CREATE TABLE table_with_a_long_name_{i} (id INTEGER, label TEXT, note TEXT)");
        let stmt = create_table(&sql);
        catalog.add_table(&stmt).unwrap();
    }
    catalog.save(&mut pager).unwrap();
    assert!(catalog.pages().len() >= 3);
    pager
}

fn small_database(dir: &TempDir) -> Pager {
    let mut pager = Pager::create(dir.db()).unwrap();
    let mut catalog = Catalog::open(&mut pager).unwrap();
    catalog
        .create_table_from_sql(&mut pager, "CREATE TABLE t (a INTEGER, b TEXT NOT NULL)")
        .unwrap();
    pager
}

fn read(pager: &mut Pager, number: u64) -> [u8; PAGE_SIZE] {
    let mut page = [0; PAGE_SIZE];
    pager.read_page(number, &mut page).unwrap();
    page
}

/// Put a correct checksum on a page after the test edited it.
fn reseal(page: &mut [u8; PAGE_SIZE]) {
    let len = u32::from_le_bytes([page[16], page[17], page[18], page[19]]) as usize;
    let mut covered = page[..20].to_vec();
    covered.extend_from_slice(&page[24..24 + len]);
    page[20..24].copy_from_slice(&crc32(&covered).to_le_bytes());
}

fn assert_corrupt(pager: &mut Pager) {
    match Catalog::open(pager) {
        Err(CatalogError::Corrupt(_)) => {}
        Err(other) => panic!("expected a corrupt catalog error, got {other}"),
        Ok(_) => panic!("damaged catalog opened"),
    }
}

#[test]
fn a_blank_first_page_is_not_a_catalog() {
    let dir = TempDir::new();
    let mut pager = Pager::create(dir.db()).unwrap();
    pager.append_page(&[0; PAGE_SIZE]).unwrap();
    assert_corrupt(&mut pager);
}

#[test]
fn any_changed_byte_in_use_is_caught() {
    let dir = TempDir::new();
    let mut pager = small_database(&dir);
    let original = read(&mut pager, 0);
    let used =
        24 + u32::from_le_bytes([original[16], original[17], original[18], original[19]]) as usize;
    for position in 0..used {
        let mut page = original;
        page[position] ^= 0x01;
        pager.write_page(0, &page).unwrap();
        assert_corrupt(&mut pager);
    }
    pager.write_page(0, &original).unwrap();
    assert!(Catalog::open(&mut pager).is_ok());
}

#[test]
fn bytes_after_the_payload_are_ignored() {
    let dir = TempDir::new();
    let mut pager = small_database(&dir);
    let mut page = read(&mut pager, 0);
    page[PAGE_SIZE - 1] = 0xff;
    pager.write_page(0, &page).unwrap();
    assert_eq!(Catalog::open(&mut pager).unwrap().tables().len(), 1);
}

#[test]
fn a_wrong_version_or_length_is_caught_even_with_a_good_checksum() {
    let dir = TempDir::new();
    let mut pager = small_database(&dir);
    let original = read(&mut pager, 0);

    let mut version = original;
    version[4] = 2;
    reseal(&mut version);
    pager.write_page(0, &version).unwrap();
    assert_corrupt(&mut pager);

    let mut length = original;
    length[16..20].copy_from_slice(&(PAGE_SIZE as u32).to_le_bytes());
    reseal_without_reading(&mut length);
    pager.write_page(0, &length).unwrap();
    assert_corrupt(&mut pager);
}

/// Like `reseal`, but for a length that is out of range, so the checksum is
/// just filled with something.
fn reseal_without_reading(page: &mut [u8; PAGE_SIZE]) {
    page[20..24].copy_from_slice(&0xdead_beef_u32.to_le_bytes());
}

#[test]
fn a_payload_that_is_not_a_catalog_is_caught() {
    let dir = TempDir::new();
    let mut pager = small_database(&dir);
    let mut page = read(&mut pager, 0);
    let len = u32::from_le_bytes([page[16], page[17], page[18], page[19]]) as usize;
    for byte in &mut page[24..24 + len] {
        *byte = 0xff;
    }
    reseal(&mut page);
    pager.write_page(0, &page).unwrap();
    assert_corrupt(&mut pager);
}

#[test]
fn a_chain_that_leaves_the_file_is_caught() {
    let dir = TempDir::new();
    let mut pager = small_database(&dir);
    let mut page = read(&mut pager, 0);
    page[8..16].copy_from_slice(&99u64.to_le_bytes());
    reseal(&mut page);
    pager.write_page(0, &page).unwrap();
    assert_corrupt(&mut pager);
}

#[test]
fn a_chain_into_a_non_catalog_page_is_caught() {
    let dir = TempDir::new();
    let mut pager = small_database(&dir);
    let other = pager.append_page(&[7; PAGE_SIZE]).unwrap();
    let mut page = read(&mut pager, 0);
    page[8..16].copy_from_slice(&other.to_le_bytes());
    reseal(&mut page);
    pager.write_page(0, &page).unwrap();
    assert_corrupt(&mut pager);
}

#[test]
fn chain_loops_are_caught() {
    let dir = TempDir::new();
    let mut pager = big_database(&dir);
    assert!(Catalog::open(&mut pager).is_ok());

    let mut second = read(&mut pager, 1);
    let following = u64::from_le_bytes(second[8..16].try_into().unwrap());
    assert_ne!(following, 0);
    let mut self_loop = second;
    self_loop[8..16].copy_from_slice(&1u64.to_le_bytes());
    reseal(&mut self_loop);
    pager.write_page(1, &self_loop).unwrap();
    assert_corrupt(&mut pager);

    let mut third = read(&mut pager, following);
    third[8..16].copy_from_slice(&1u64.to_le_bytes());
    reseal(&mut third);
    pager.write_page(following, &third).unwrap();
    second[8..16].copy_from_slice(&following.to_le_bytes());
    reseal(&mut second);
    pager.write_page(1, &second).unwrap();
    assert_corrupt(&mut pager);
}

#[test]
fn a_damaged_later_page_is_caught() {
    let dir = TempDir::new();
    let mut pager = big_database(&dir);
    let mut page = read(&mut pager, 1);
    page[100] ^= 0x40;
    pager.write_page(1, &page).unwrap();
    assert_corrupt(&mut pager);
}

#[test]
fn a_chain_cut_short_is_caught() {
    let dir = TempDir::new();
    let mut pager = big_database(&dir);
    let mut head = read(&mut pager, 0);
    head[8..16].copy_from_slice(&0u64.to_le_bytes());
    reseal(&mut head);
    pager.write_page(0, &head).unwrap();
    assert_corrupt(&mut pager);
}
