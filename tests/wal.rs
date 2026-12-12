use std::{
    fs,
    io::{self, Write},
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

use bedrock::{
    pager::{PAGE_SIZE, Pager},
    wal::{HEADER_LEN, LogRecord, Record, Wal, WalPager},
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
