use std::{
    cell::{Cell, RefCell},
    fs,
    io::{self, Write},
    path::PathBuf,
    rc::Rc,
    sync::atomic::{AtomicUsize, Ordering},
};

use bedrock::{
    pager::{PAGE_SIZE, Pager},
    wal::{HEADER_LEN, LogIo, LogRecord, Page, PageStore, Record, Wal, WalPager},
};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        loop {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("bedrock-wal-it-{}-{id}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("cannot create test directory: {error}"),
            }
        }
    }

    fn log(&self) -> PathBuf {
        self.0.join("test.wal")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn page(seed: u8) -> Box<[u8; PAGE_SIZE]> {
    Box::new(std::array::from_fn(|i| {
        (i as u8).wrapping_mul(seed | 1).wrapping_add(seed)
    }))
}

#[test]
fn header_is_created_validated_and_reopened() {
    let temp = TempDir::new();
    let path = temp.log();
    drop(Wal::create(&path).unwrap());
    let bytes = fs::read(&path).unwrap();
    assert_eq!(bytes.len(), HEADER_LEN);
    assert_eq!(&bytes[..16], b"BEDROCKW\x01\x00\x00\x00\x00\x10\x00\x00");
    let mut wal = Wal::open(&path).unwrap();
    assert!(wal.read_all().unwrap().is_empty());
}

#[test]
fn bad_magic_version_and_page_size_are_rejected() {
    let temp = TempDir::new();
    let path = temp.log();
    drop(Wal::create(&path).unwrap());
    let valid = fs::read(&path).unwrap();
    for (name, byte) in [("magic", 3), ("version", 8), ("page size", 13)] {
        let mut invalid = valid.clone();
        invalid[byte] ^= 0x20;
        fs::write(&path, &invalid).unwrap();
        let error = Wal::open(&path).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{name}");
    }
    let mut not_a_log = valid;
    not_a_log[..8].copy_from_slice(b"BEDROCK\0");
    fs::write(&path, &not_a_log).unwrap();
    assert_eq!(
        Wal::open(&path).err().unwrap().to_string(),
        "invalid log magic"
    );
}

#[test]
fn every_record_kind_survives_close_and_reopen_byte_for_byte() {
    let temp = TempDir::new();
    let path = temp.log();
    let records = vec![
        Record::Begin { tx_id: 1 },
        Record::Begin { tx_id: 2 },
        Record::PageWrite {
            tx_id: 1,
            page_number: 0,
            before: page(1),
            after: page(2),
        },
        Record::PageWrite {
            tx_id: 2,
            page_number: 7,
            before: page(3),
            after: page(4),
        },
        Record::Commit { tx_id: 1 },
        Record::Abort { tx_id: 2 },
    ];
    {
        let mut wal = Wal::create(&path).unwrap();
        for (i, record) in records.iter().enumerate() {
            assert_eq!(wal.append(record).unwrap(), i as u64 + 1);
        }
        wal.sync().unwrap();
        assert_eq!(wal.flushed_lsn(), 6);
    }
    let mut wal = Wal::open(&path).unwrap();
    let expected: Vec<LogRecord> = records
        .into_iter()
        .enumerate()
        .map(|(i, record)| LogRecord {
            lsn: i as u64 + 1,
            record,
        })
        .collect();
    assert_eq!(wal.read_all().unwrap(), expected);
    assert_eq!(wal.append(&Record::Begin { tx_id: 3 }).unwrap(), 7);
}

fn log_with_three_records(path: &PathBuf) -> (Vec<u8>, usize) {
    let mut wal = Wal::create(path).unwrap();
    wal.append(&Record::Begin { tx_id: 1 }).unwrap();
    wal.append(&Record::PageWrite {
        tx_id: 1,
        page_number: 0,
        before: page(5),
        after: page(6),
    })
    .unwrap();
    wal.sync().unwrap();
    let before_last = fs::read(path).unwrap().len();
    wal.append(&Record::Commit { tx_id: 1 }).unwrap();
    wal.sync().unwrap();
    (fs::read(path).unwrap(), before_last)
}

#[test]
fn a_flipped_bit_in_an_inner_record_is_reported() {
    let temp = TempDir::new();
    let path = temp.log();
    let (bytes, _) = log_with_three_records(&path);
    for offset in [HEADER_LEN + 2, HEADER_LEN + 40, HEADER_LEN + 2000] {
        let mut damaged = bytes.clone();
        damaged[offset] ^= 0x04;
        fs::write(&path, &damaged).unwrap();
        assert_eq!(
            Wal::open(&path).err().unwrap().kind(),
            io::ErrorKind::InvalidData,
            "byte {offset}"
        );
    }
}

#[test]
fn a_truncated_final_record_is_dropped_and_earlier_records_remain() {
    let temp = TempDir::new();
    let path = temp.log();
    let (bytes, before_last) = log_with_three_records(&path);
    for cut in [before_last + 1, before_last + 15, bytes.len() - 1] {
        fs::write(&path, &bytes[..cut]).unwrap();
        let mut wal = Wal::open(&path).unwrap();
        let records = wal.read_all().unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[1].lsn, 2);
        assert_eq!(wal.discarded_tail_len(), (cut - before_last) as u64);
        assert_eq!(fs::read(&path).unwrap().len(), before_last);
    }
}

#[test]
fn a_corrupted_final_record_is_dropped_like_a_torn_write() {
    let temp = TempDir::new();
    let path = temp.log();
    let (mut bytes, before_last) = log_with_three_records(&path);
    let last = bytes.len() - 1;
    bytes[last] ^= 0xff;
    fs::write(&path, &bytes).unwrap();
    let mut wal = Wal::open(&path).unwrap();
    assert_eq!(wal.read_all().unwrap().len(), 2);
    assert_eq!(wal.discarded_tail_len(), (bytes.len() - before_last) as u64);
}

#[test]
fn appending_after_a_dropped_tail_continues_the_lsn_sequence() {
    let temp = TempDir::new();
    let path = temp.log();
    let (bytes, before_last) = log_with_three_records(&path);
    let mut torn = bytes[..before_last].to_vec();
    torn.write_all(&bytes[before_last..before_last + 9])
        .unwrap();
    fs::write(&path, torn).unwrap();
    let mut wal = Wal::open(&path).unwrap();
    assert_eq!(wal.append(&Record::Abort { tx_id: 1 }).unwrap(), 3);
    wal.sync().unwrap();
    drop(wal);
    let records = Wal::open(&path).unwrap().read_all().unwrap();
    assert_eq!(records.len(), 3);
    assert_eq!(records[2].record, Record::Abort { tx_id: 1 });
}

#[test]
fn a_database_and_log_work_together_on_real_files() {
    let temp = TempDir::new();
    let mut pager = Pager::create(temp.0.join("test.db")).unwrap();
    pager.append_page(&[1; PAGE_SIZE]).unwrap();
    let mut db = WalPager::new(pager, Wal::create(temp.log()).unwrap());
    db.begin(1).unwrap();
    db.log_page_write(1, 0, &[1; PAGE_SIZE], &[2; PAGE_SIZE])
        .unwrap();
    db.write_page(0, &[2; PAGE_SIZE]).unwrap();
    db.commit(1).unwrap();
    db.sync_store().unwrap();
    drop(db);
    let mut pager = Pager::open(temp.0.join("test.db")).unwrap();
    let mut data = [0; PAGE_SIZE];
    pager.read_page(0, &mut data).unwrap();
    assert_eq!(data, [2; PAGE_SIZE]);
    let records = Wal::open(temp.log()).unwrap().read_all().unwrap();
    assert_eq!(records.len(), 3);
    assert!(matches!(
        records[1].record,
        Record::PageWrite { page_number: 0, .. }
    ));
}

// In-memory log and page store that record every write and sync in order.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
    LogWrite,
    LogSync,
    PageWrite(u64),
}

#[derive(Default)]
struct LogBytes {
    written: Vec<u8>,
    durable: Vec<u8>,
}

struct MemLog {
    bytes: Rc<RefCell<LogBytes>>,
    events: Rc<RefCell<Vec<Event>>>,
    fail_sync: Rc<Cell<bool>>,
}

impl LogIo for MemLog {
    fn size(&mut self) -> io::Result<u64> {
        Ok(self.bytes.borrow().written.len() as u64)
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let bytes = self.bytes.borrow();
        let start = offset as usize;
        let slice = bytes
            .written
            .get(start..start + buf.len())
            .ok_or(io::ErrorKind::UnexpectedEof)?;
        buf.copy_from_slice(slice);
        Ok(())
    }

    fn write_at(&mut self, offset: u64, data: &[u8]) -> io::Result<()> {
        let mut bytes = self.bytes.borrow_mut();
        let end = offset as usize + data.len();
        if bytes.written.len() < end {
            bytes.written.resize(end, 0);
        }
        bytes.written[offset as usize..end].copy_from_slice(data);
        self.events.borrow_mut().push(Event::LogWrite);
        Ok(())
    }

    fn set_len(&mut self, len: u64) -> io::Result<()> {
        self.bytes.borrow_mut().written.truncate(len as usize);
        Ok(())
    }

    fn sync(&mut self) -> io::Result<()> {
        if self.fail_sync.get() {
            return Err(io::Error::other("disk full"));
        }
        let mut bytes = self.bytes.borrow_mut();
        bytes.durable = bytes.written.clone();
        self.events.borrow_mut().push(Event::LogSync);
        Ok(())
    }
}

/// Log records that would survive a power cut right now.
fn durable_records(bytes: &Rc<RefCell<LogBytes>>) -> Vec<LogRecord> {
    let durable = bytes.borrow().durable.clone();
    let copy = MemLog {
        bytes: Rc::new(RefCell::new(LogBytes {
            written: durable.clone(),
            durable,
        })),
        events: Rc::default(),
        fail_sync: Rc::default(),
    };
    Wal::open_in(copy).unwrap().read_all().unwrap()
}

struct MemStore {
    pages: Vec<Box<Page>>,
    log: Rc<RefCell<LogBytes>>,
    events: Rc<RefCell<Vec<Event>>>,
}

impl PageStore for MemStore {
    fn page_count(&self) -> u64 {
        self.pages.len() as u64
    }

    fn read_page(&mut self, number: u64, page: &mut Page) -> io::Result<()> {
        *page = *self.pages[number as usize];
        Ok(())
    }

    fn write_page(&mut self, number: u64, page: &Page) -> io::Result<()> {
        // The moment a page reaches the store, its log record must already
        // be in the durable part of the log.
        let logged = durable_records(&self.log).into_iter().any(|entry| {
            matches!(
                entry.record,
                Record::PageWrite { page_number, ref after, .. }
                    if page_number == number && **after == *page
            )
        });
        assert!(
            logged,
            "page {number} reached the store before its log record was durable"
        );
        self.events.borrow_mut().push(Event::PageWrite(number));
        *self.pages[number as usize] = *page;
        Ok(())
    }

    fn sync(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Rig {
    db: WalPager<MemStore, MemLog>,
    events: Rc<RefCell<Vec<Event>>>,
    log: Rc<RefCell<LogBytes>>,
    fail_sync: Rc<Cell<bool>>,
}

fn rig(pages: u8) -> Rig {
    let events: Rc<RefCell<Vec<Event>>> = Rc::default();
    let log: Rc<RefCell<LogBytes>> = Rc::default();
    let fail_sync: Rc<Cell<bool>> = Rc::default();
    let wal = Wal::create_in(MemLog {
        bytes: log.clone(),
        events: events.clone(),
        fail_sync: fail_sync.clone(),
    })
    .unwrap();
    let store = MemStore {
        pages: (0..pages).map(page).collect(),
        log: log.clone(),
        events: events.clone(),
    };
    events.borrow_mut().clear();
    Rig {
        db: WalPager::new(store, wal),
        events,
        log,
        fail_sync,
    }
}

#[test]
fn log_records_are_written_and_synced_before_their_pages() {
    let mut rig = rig(3);
    let db = &mut rig.db;
    db.begin(1).unwrap();
    db.log_page_write(1, 1, &page(1), &page(50)).unwrap();
    db.log_page_write(1, 2, &page(2), &page(60)).unwrap();
    assert_eq!(*rig.events.borrow(), [Event::LogWrite; 3]);
    assert!(durable_records(&rig.log).is_empty());
    db.write_page(1, &page(50)).unwrap();
    db.write_page(2, &page(60)).unwrap();
    assert_eq!(
        *rig.events.borrow(),
        [
            Event::LogWrite,
            Event::LogWrite,
            Event::LogWrite,
            Event::LogSync,
            Event::PageWrite(1),
            Event::PageWrite(2),
        ]
    );
}

#[test]
fn a_page_with_no_log_record_never_reaches_the_store() {
    let mut rig = rig(2);
    let db = &mut rig.db;
    db.begin(1).unwrap();
    assert!(db.write_page(0, &page(99)).is_err());
    db.log_page_write(1, 0, &page(0), &page(10)).unwrap();
    assert!(db.write_page(0, &page(11)).is_err());
    assert!(db.write_page(1, &page(10)).is_err());
    assert!(
        !rig.events
            .borrow()
            .iter()
            .any(|e| matches!(e, Event::PageWrite(_)))
    );
    assert_eq!(*db.store().pages[0], *page(0));
}

#[test]
fn a_log_that_cannot_sync_blocks_the_page_write() {
    let mut rig = rig(1);
    let db = &mut rig.db;
    db.begin(1).unwrap();
    db.log_page_write(1, 0, &page(0), &page(70)).unwrap();
    rig.fail_sync.set(true);
    assert!(db.write_page(0, &page(70)).is_err());
    assert_eq!(db.flushed_lsn(), 0);
    assert!(
        !rig.events
            .borrow()
            .iter()
            .any(|e| matches!(e, Event::PageWrite(_)))
    );
    assert_eq!(*db.store().pages[0], *page(0));
    rig.fail_sync.set(false);
    db.write_page(0, &page(70)).unwrap();
    assert_eq!(db.flushed_lsn(), 2);
    assert_eq!(*db.store().pages[0], *page(70));
}

#[test]
fn a_crash_before_the_sync_loses_the_change_on_both_sides() {
    let mut rig = rig(1);
    rig.db.begin(1).unwrap();
    rig.db.log_page_write(1, 0, &page(0), &page(80)).unwrap();
    // Power cut here: the record is written but was never synced.
    assert!(durable_records(&rig.log).is_empty());
    assert_eq!(*rig.db.store().pages[0], *page(0));
}

#[test]
fn a_crash_after_the_page_write_finds_its_record_with_both_images() {
    let mut rig = rig(2);
    rig.db.begin(7).unwrap();
    rig.db.log_page_write(7, 1, &page(1), &page(90)).unwrap();
    rig.db.write_page(1, &page(90)).unwrap();
    // Power cut before the commit record: recovery has to undo page 1.
    let records = durable_records(&rig.log);
    assert_eq!(
        records.iter().map(|r| r.lsn).collect::<Vec<_>>(),
        [1, 2],
        "begin and the page change"
    );
    assert_eq!(
        records[1].record,
        Record::PageWrite {
            tx_id: 7,
            page_number: 1,
            before: page(1),
            after: page(90),
        }
    );
    assert_eq!(*rig.db.store().pages[1], *page(90));
}

#[test]
fn every_change_in_a_long_transaction_has_a_record_before_its_page() {
    let mut rig = rig(4);
    let db = &mut rig.db;
    db.begin(1).unwrap();
    let mut current: Vec<Box<Page>> = (0..4).map(page).collect();
    for step in 0..40u8 {
        let number = u64::from(step % 4);
        let after = page(100 + step);
        db.log_page_write(1, number, &current[number as usize], &after)
            .unwrap();
        db.write_page(number, &after).unwrap();
        current[number as usize] = after;
    }
    db.commit(1).unwrap();
    let records = durable_records(&rig.log);
    let writes = records
        .iter()
        .filter(|r| matches!(r.record, Record::PageWrite { .. }))
        .count();
    assert_eq!(writes, 40);
    assert_eq!(records.len(), 42);
    assert!(
        records
            .windows(2)
            .all(|pair| pair[1].lsn == pair[0].lsn + 1)
    );
    let events = rig.events.borrow();
    let page_writes = events
        .iter()
        .filter(|e| matches!(e, Event::PageWrite(_)))
        .count();
    assert_eq!(page_writes, 40);
    for (number, expected) in current.iter().enumerate() {
        assert_eq!(*db.store().pages[number], **expected);
    }
}
