//! Table rows stored in a chain of pages.
//!
//! Each table keeps its rows in a linked chain of pages that starts at the
//! table's root page. Every page has a 20 byte header, all little-endian: the
//! bytes `BROW`, the `u64` number of the next page (0 ends the chain, since
//! page 0 always belongs to the catalog), a `u16` row count, a `u16` payload
//! length and a CRC-32 of the header up to the checksum plus the payload. The
//! payload is the rows back to back, each a `u16` length and then the bytes
//! from [`encode_row`].
//!
//! This is a heap: rows stay in insertion order and a full read scans the
//! chain. A [`RowId`] names one row's page and slot, so an index can read a
//! row without walking the chain. When a rewrite needs fewer pages, the extra pages stay in the chain
//! with no rows, so no page is lost. Pages are written straight to the pager
//! and synced; they do not go through the write-ahead log yet.

use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    fmt, io,
};

use crate::{
    pager::{PAGE_SIZE, PageSource, Pager},
    types::{TypeError, Value, decode_row, encode_row},
    wal::crc32,
};

const MAGIC: &[u8; 4] = b"BROW";
const HEADER_LEN: usize = 20;
const PAYLOAD_MAX: usize = PAGE_SIZE - HEADER_LEN;

/// The largest encoded row that fits on one page.
pub const MAX_ROW_LEN: usize = PAYLOAD_MAX - 2;

/// One row: a value for each column, in column order.
pub type Row = Vec<Value>;

/// Where a row is stored: its page and its position on that page.
///
/// A row keeps its id until the table is rewritten, which may move it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RowId {
    pub page: u64,
    pub slot: u16,
}

/// Why a table storage operation failed.
#[derive(Debug)]
pub enum TableError {
    Io(io::Error),
    /// A page in the chain is damaged or was not written by Bedrock.
    Corrupt(String),
    /// An encoded row of this many bytes does not fit on one page.
    RowTooLarge(usize),
    Type(TypeError),
}

impl fmt::Display for TableError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TableError::Io(error) => write!(f, "table I/O error: {error}"),
            TableError::Corrupt(reason) => write!(f, "table data is damaged: {reason}"),
            TableError::RowTooLarge(len) => write!(
                f,
                "row is {len} bytes, more than the {MAX_ROW_LEN} bytes a page holds"
            ),
            TableError::Type(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for TableError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            TableError::Io(error) => Some(error),
            TableError::Type(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for TableError {
    fn from(error: io::Error) -> TableError {
        TableError::Io(error)
    }
}

impl From<TypeError> for TableError {
    fn from(error: TypeError) -> TableError {
        TableError::Type(error)
    }
}

fn corrupt<T>(reason: &str) -> Result<T, TableError> {
    Err(TableError::Corrupt(reason.to_string()))
}

/// One decoded page: the next page and the encoded rows it holds.
struct RowPage {
    next: u64,
    rows: Vec<Vec<u8>>,
}

fn build_page(next: u64, rows: &[Vec<u8>]) -> [u8; PAGE_SIZE] {
    let mut page = [0; PAGE_SIZE];
    page[..4].copy_from_slice(MAGIC);
    page[4..12].copy_from_slice(&next.to_le_bytes());
    page[12..14].copy_from_slice(&(rows.len() as u16).to_le_bytes());
    let mut pos = HEADER_LEN;
    for row in rows {
        page[pos..pos + 2].copy_from_slice(&(row.len() as u16).to_le_bytes());
        pos += 2;
        page[pos..pos + row.len()].copy_from_slice(row);
        pos += row.len();
    }
    page[14..16].copy_from_slice(&((pos - HEADER_LEN) as u16).to_le_bytes());
    let crc = checksum(&page, pos);
    page[16..20].copy_from_slice(&crc.to_le_bytes());
    page
}

fn checksum(page: &[u8; PAGE_SIZE], end: usize) -> u32 {
    let mut covered = page[..16].to_vec();
    covered.extend_from_slice(&page[HEADER_LEN..end]);
    crc32(&covered)
}

fn read_u16(bytes: &[u8]) -> usize {
    u16::from_le_bytes([bytes[0], bytes[1]]) as usize
}

fn parse_page(page: &[u8; PAGE_SIZE]) -> Result<RowPage, TableError> {
    if &page[..4] != MAGIC {
        return corrupt("page is not a table page");
    }
    let next = u64::from_le_bytes(page[4..12].try_into().unwrap());
    let count = read_u16(&page[12..14]);
    let used = read_u16(&page[14..16]);
    if used > PAYLOAD_MAX {
        return corrupt("payload length is out of range");
    }
    let end = HEADER_LEN + used;
    if page[16..20] != checksum(page, end).to_le_bytes() {
        return corrupt("checksum does not match");
    }
    let mut rows = Vec::with_capacity(count);
    let mut pos = HEADER_LEN;
    for _ in 0..count {
        if pos + 2 > end {
            return corrupt("row length runs past the payload");
        }
        let len = read_u16(&page[pos..pos + 2]);
        pos += 2;
        if pos + len > end {
            return corrupt("row runs past the payload");
        }
        rows.push(page[pos..pos + len].to_vec());
        pos += len;
    }
    if pos != end {
        return corrupt("bytes left after the last row");
    }
    Ok(RowPage { next, rows })
}

fn payload_len(rows: &[Vec<u8>]) -> usize {
    rows.iter().map(|row| 2 + row.len()).sum()
}

/// Read every page of a chain, checking that it stays inside the file and
/// never loops.
fn read_chain<P: PageSource + ?Sized>(
    pager: &P,
    root: u64,
) -> Result<Vec<(u64, RowPage)>, TableError> {
    let mut pages = Vec::new();
    let mut seen = HashSet::new();
    let mut number = root;
    let mut buf = [0; PAGE_SIZE];
    loop {
        if number == 0 || number >= pager.page_count() {
            return corrupt("table chain leaves the file");
        }
        if !seen.insert(number) {
            return corrupt("table chain loops");
        }
        pager.read_page(number, &mut buf)?;
        let page = parse_page(&buf)?;
        let next = page.next;
        pages.push((number, page));
        if next == 0 {
            return Ok(pages);
        }
        number = next;
    }
}

fn encode(row: &[Value]) -> Result<Vec<u8>, TableError> {
    let bytes = encode_row(row)?;
    if bytes.len() > MAX_ROW_LEN {
        return Err(TableError::RowTooLarge(bytes.len()));
    }
    Ok(bytes)
}

/// Split encoded rows into page payloads, filling each page in order.
fn pack(rows: Vec<Vec<u8>>) -> Vec<Vec<Vec<u8>>> {
    let mut pages: Vec<Vec<Vec<u8>>> = Vec::new();
    let mut current = Vec::new();
    for row in rows {
        if payload_len(&current) + 2 + row.len() > PAYLOAD_MAX {
            pages.push(std::mem::take(&mut current));
        }
        current.push(row);
    }
    if !current.is_empty() {
        pages.push(current);
    }
    pages
}

/// Append an empty table page and return its number, for a new table root.
pub fn create(pager: &mut Pager) -> Result<u64, TableError> {
    let root = pager.append_page(&build_page(0, &[]))?;
    pager.sync()?;
    Ok(root)
}

/// Read every row of the table in storage order.
pub fn scan<P: PageSource + ?Sized>(pager: &P, root: u64) -> Result<Vec<Row>, TableError> {
    let mut rows = Vec::new();
    for (_, page) in read_chain(pager, root)? {
        for bytes in page.rows {
            rows.push(decode_row(&bytes)?);
        }
    }
    Ok(rows)
}

/// Read every row of the table in storage order, each with its id.
pub fn scan_ids<P: PageSource + ?Sized>(
    pager: &P,
    root: u64,
) -> Result<Vec<(RowId, Row)>, TableError> {
    let mut rows = Vec::new();
    for (page, contents) in read_chain(pager, root)? {
        for (slot, bytes) in contents.rows.iter().enumerate() {
            let id = RowId {
                page,
                slot: slot as u16,
            };
            rows.push((id, decode_row(bytes)?));
        }
    }
    Ok(rows)
}

/// Read the rows with the given ids, in the order given.
///
/// Only the pages those rows are on are read, each one once. An id that
/// names a page that is not a table page, or a slot past the page's last
/// row, is an error.
pub fn fetch<P: PageSource + ?Sized>(pager: &P, ids: &[RowId]) -> Result<Vec<Row>, TableError> {
    let mut pages: HashMap<u64, RowPage> = HashMap::new();
    let mut rows = Vec::with_capacity(ids.len());
    let mut buf = [0; PAGE_SIZE];
    for id in ids {
        let page = match pages.entry(id.page) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                if id.page == 0 || id.page >= pager.page_count() {
                    return corrupt("row id leaves the file");
                }
                pager.read_page(id.page, &mut buf)?;
                entry.insert(parse_page(&buf)?)
            }
        };
        let Some(bytes) = page.rows.get(usize::from(id.slot)) else {
            return corrupt("row id names a missing row");
        };
        rows.push(decode_row(bytes)?);
    }
    Ok(rows)
}

/// Add rows to the end of the table.
///
/// Rows go on the last page while they fit, then on new pages. New pages are
/// written before the page that links to them, so the chain never points at
/// a page that was not written. Returns the id of each new row, in order.
pub fn insert(pager: &mut Pager, root: u64, rows: &[Row]) -> Result<Vec<RowId>, TableError> {
    let encoded = rows
        .iter()
        .map(|row| encode(row))
        .collect::<Result<Vec<_>, _>>()?;
    let (last_number, last) = read_chain(pager, root)?
        .pop()
        .expect("a chain has at least one page");
    let mut last_rows = last.rows;
    let mut ids = Vec::with_capacity(rows.len());
    let mut rest = Vec::new();
    for row in encoded {
        if rest.is_empty() && payload_len(&last_rows) + 2 + row.len() <= PAYLOAD_MAX {
            ids.push(RowId {
                page: last_number,
                slot: last_rows.len() as u16,
            });
            last_rows.push(row);
        } else {
            rest.push(row);
        }
    }
    let chunks = pack(rest);
    let mut numbers = vec![0; chunks.len()];
    let mut next = 0;
    for (i, chunk) in chunks.iter().enumerate().rev() {
        next = pager.append_page(&build_page(next, chunk))?;
        numbers[i] = next;
    }
    ids.extend(chunk_ids(&chunks, &numbers));
    pager.write_page(last_number, &build_page(next, &last_rows))?;
    pager.sync()?;
    Ok(ids)
}

/// The id of each row in page payloads stored on the matching pages.
fn chunk_ids<'a>(
    chunks: &'a [Vec<Vec<u8>>],
    numbers: &'a [u64],
) -> impl Iterator<Item = RowId> + 'a {
    chunks.iter().zip(numbers).flat_map(|(chunk, &page)| {
        (0..chunk.len()).map(move |slot| RowId {
            page,
            slot: slot as u16,
        })
    })
}

/// Replace every row of the table with `rows`, in order.
///
/// Pages already in the chain are reused and more are appended when needed.
/// The tail is written first, so the root never points at an unwritten page.
/// Returns the new id of each row, in order.
pub fn rewrite(pager: &mut Pager, root: u64, rows: &[Row]) -> Result<Vec<RowId>, TableError> {
    let encoded = rows
        .iter()
        .map(|row| encode(row))
        .collect::<Result<Vec<_>, _>>()?;
    let chunks = pack(encoded);
    let mut numbers: Vec<u64> = read_chain(pager, root)?
        .into_iter()
        .map(|(number, _)| number)
        .collect();
    while numbers.len() < chunks.len() {
        numbers.push(pager.append_page(&build_page(0, &[]))?);
    }
    for (i, &number) in numbers.iter().enumerate().rev() {
        let next = numbers.get(i + 1).copied().unwrap_or(0);
        let payload = chunks.get(i).map_or(&[][..], Vec::as_slice);
        pager.write_page(number, &build_page(next, payload))?;
    }
    pager.sync()?;
    Ok(chunk_ids(&chunks, &numbers).collect())
}

/// The page numbers of a table's chain, in order.
pub fn pages<P: PageSource + ?Sized>(pager: &P, root: u64) -> Result<Vec<u64>, TableError> {
    Ok(read_chain(pager, root)?
        .into_iter()
        .map(|(number, _)| number)
        .collect())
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
                std::env::temp_dir().join(format!("bedrock-table-{}-{id}", std::process::id()));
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

    /// A pager with page 0 taken, the way the catalog takes it.
    fn pager(temp: &TempDir) -> Pager {
        let mut pager = Pager::create(temp.db()).unwrap();
        pager.append_page(&[0; PAGE_SIZE]).unwrap();
        pager
    }

    fn row(id: i64, name: &str) -> Row {
        vec![Value::Integer(id), Value::Text(name.to_string())]
    }

    #[test]
    fn rows_survive_close_and_reopen() {
        let temp = TempDir::new();
        let root = {
            let mut pager = pager(&temp);
            let root = create(&mut pager).unwrap();
            insert(&mut pager, root, &[row(1, "ada"), row(2, "bob")]).unwrap();
            insert(&mut pager, root, &[vec![Value::Null, Value::Real(1.5)]]).unwrap();
            root
        };
        let pager = Pager::open(temp.db()).unwrap();
        assert_eq!(
            scan(&pager, root).unwrap(),
            vec![
                row(1, "ada"),
                row(2, "bob"),
                vec![Value::Null, Value::Real(1.5)]
            ]
        );
    }

    #[test]
    fn many_rows_spill_onto_more_pages_in_order() {
        let temp = TempDir::new();
        let mut pager = pager(&temp);
        let root = create(&mut pager).unwrap();
        let rows: Vec<Row> = (0..600).map(|i| row(i, "a fairly long name")).collect();
        for chunk in rows.chunks(50) {
            insert(&mut pager, root, chunk).unwrap();
        }
        assert!(pages(&pager, root).unwrap().len() > 3);
        assert_eq!(scan(&pager, root).unwrap(), rows);
    }

    #[test]
    fn rewrite_replaces_rows_and_keeps_every_page() {
        let temp = TempDir::new();
        let mut pager = pager(&temp);
        let root = create(&mut pager).unwrap();
        let rows: Vec<Row> = (0..400).map(|i| row(i, "padding padding")).collect();
        insert(&mut pager, root, &rows).unwrap();
        let before = pages(&pager, root).unwrap();
        rewrite(&mut pager, root, &[row(7, "kept")]).unwrap();
        assert_eq!(scan(&pager, root).unwrap(), vec![row(7, "kept")]);
        assert_eq!(pages(&pager, root).unwrap(), before);
        rewrite(&mut pager, root, &rows).unwrap();
        assert_eq!(scan(&pager, root).unwrap(), rows);
        rewrite(&mut pager, root, &[]).unwrap();
        assert!(scan(&pager, root).unwrap().is_empty());
    }

    #[test]
    fn row_ids_from_writes_match_scans_and_fetch_their_rows() {
        let temp = TempDir::new();
        let mut pager = pager(&temp);
        let root = create(&mut pager).unwrap();
        let rows: Vec<Row> = (0..700).map(|i| row(i, "a fairly long name")).collect();
        let mut ids = Vec::new();
        for chunk in rows.chunks(90) {
            ids.extend(insert(&mut pager, root, chunk).unwrap());
        }
        let scanned = scan_ids(&pager, root).unwrap();
        assert_eq!(scanned.iter().map(|(id, _)| *id).collect::<Vec<_>>(), ids);
        assert_eq!(
            scanned.into_iter().map(|(_, row)| row).collect::<Vec<_>>(),
            rows
        );
        let picked = [ids[650], ids[3], ids[400], ids[3]];
        assert_eq!(
            fetch(&pager, &picked).unwrap(),
            vec![
                rows[650].clone(),
                rows[3].clone(),
                rows[400].clone(),
                rows[3].clone()
            ]
        );

        let kept: Vec<Row> = rows.iter().step_by(3).cloned().collect();
        let ids = rewrite(&mut pager, root, &kept).unwrap();
        assert_eq!(fetch(&pager, &ids).unwrap(), kept);
        let scanned: Vec<RowId> = scan_ids(&pager, root)
            .unwrap()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(scanned, ids);
    }

    #[test]
    fn fetch_rejects_ids_that_name_no_row() {
        let temp = TempDir::new();
        let mut pager = pager(&temp);
        let root = create(&mut pager).unwrap();
        insert(&mut pager, root, &[row(1, "ada")]).unwrap();
        for id in [
            RowId {
                page: root,
                slot: 1,
            },
            RowId { page: 0, slot: 0 },
            RowId { page: 99, slot: 0 },
        ] {
            assert!(matches!(fetch(&pager, &[id]), Err(TableError::Corrupt(_))));
        }
    }

    #[test]
    fn rejects_a_row_too_large_for_a_page() {
        let temp = TempDir::new();
        let mut pager = pager(&temp);
        let root = create(&mut pager).unwrap();
        let big = vec![Value::Blob(vec![0; PAGE_SIZE])];
        assert!(matches!(
            insert(&mut pager, root, &[big]),
            Err(TableError::RowTooLarge(_))
        ));
        let fits = vec![Value::Blob(vec![1; MAX_ROW_LEN - 9])];
        insert(&mut pager, root, std::slice::from_ref(&fits)).unwrap();
        assert_eq!(scan(&pager, root).unwrap(), vec![fits]);
    }

    /// A page source that counts the pages read through it.
    struct Counting<'a> {
        pager: &'a Pager,
        reads: std::cell::Cell<usize>,
    }

    impl PageSource for Counting<'_> {
        fn page_count(&self) -> u64 {
            self.pager.page_count()
        }

        fn read_page(&self, number: u64, page: &mut [u8; PAGE_SIZE]) -> io::Result<()> {
            self.reads.set(self.reads.get() + 1);
            self.pager.read_page(number, page)
        }
    }

    #[test]
    fn reads_work_through_any_page_source() {
        let temp = TempDir::new();
        let mut pager = pager(&temp);
        let root = create(&mut pager).unwrap();
        let rows: Vec<Row> = (0..300).map(|i| row(i, "a fairly long name")).collect();
        let ids = insert(&mut pager, root, &rows).unwrap();
        let source = Counting {
            pager: &pager,
            reads: std::cell::Cell::new(0),
        };
        assert_eq!(scan(&source, root).unwrap(), rows);
        let chain = pages(&source, root).unwrap().len();
        assert_eq!(source.reads.get(), 2 * chain);
        assert_eq!(fetch(&source, &ids[..1]).unwrap(), rows[..1]);
        assert_eq!(scan_ids(&source, root).unwrap().len(), rows.len());
    }

    #[test]
    fn damaged_pages_and_bad_chains_are_errors() {
        let temp = TempDir::new();
        let mut pager = pager(&temp);
        let root = create(&mut pager).unwrap();
        insert(&mut pager, root, &[row(1, "ada")]).unwrap();
        let mut page = [0; PAGE_SIZE];
        pager.read_page(root, &mut page).unwrap();

        let mut flipped = page;
        flipped[HEADER_LEN + 3] ^= 1;
        pager.write_page(root, &flipped).unwrap();
        assert!(matches!(scan(&pager, root), Err(TableError::Corrupt(_))));

        pager.write_page(root, &build_page(root, &[])).unwrap();
        assert!(matches!(scan(&pager, root), Err(TableError::Corrupt(_))));

        pager.write_page(root, &build_page(99, &[])).unwrap();
        assert!(matches!(scan(&pager, root), Err(TableError::Corrupt(_))));

        assert!(matches!(scan(&pager, 0), Err(TableError::Corrupt(_))));
    }
}
