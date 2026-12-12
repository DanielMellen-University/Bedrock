//! Write-ahead log for Bedrock data pages.
//!
//! Every change to a data page is described by a record appended here before
//! the page itself is written to the database file. Records carry full
//! before and after images of the page, so a later recovery pass can redo
//! committed transactions and undo unfinished ones without interpreting page
//! contents.
//!
//! # File format
//!
//! All integers are little-endian. The file starts with a 32 byte header:
//! eight magic bytes, a `u32` format version, a `u32` page size, twelve
//! reserved zero bytes and a CRC-32 of the first 28 bytes.
//!
//! Records follow the header back to back. Each one is a frame:
//!
//! | Bytes | Field |
//! | --- | --- |
//! | 4 | CRC-32 of everything after this field |
//! | 4 | payload length |
//! | 8 | log sequence number (LSN) |
//! | n | payload |
//!
//! LSNs start at 1 and grow by one per record. The payload starts with a
//! one byte record kind and the transaction id, followed by the page number
//! and the two page images for page writes.

const CRC_TABLE: [u32; 256] = crc_table();

const fn crc_table() -> [u32; 256] {
    let mut table = [0; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 == 1 {
                0xedb8_8320 ^ (crc >> 1)
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

/// CRC-32 (IEEE 802.3, the same checksum zlib and PNG use) of `bytes`.
pub fn crc32(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(!0u32, |crc, &byte| {
        CRC_TABLE[((crc ^ u32::from(byte)) & 0xff) as usize] ^ (crc >> 8)
    })
}

/// Log sequence number. The first record has LSN 1; zero means no record.
pub type Lsn = u64;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_published_check_values() {
        assert_eq!(crc32(b""), 0);
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        assert_eq!(crc32(b"a"), 0xe8b7_be43);
    }

    #[test]
    fn crc32_changes_when_any_bit_changes() {
        let data: Vec<u8> = (0..64).collect();
        let base = crc32(&data);
        for bit in 0..data.len() * 8 {
            let mut flipped = data.clone();
            flipped[bit / 8] ^= 1 << (bit % 8);
            assert_ne!(crc32(&flipped), base);
        }
    }
}
