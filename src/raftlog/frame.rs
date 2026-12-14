//! The journal file format.
//!
//! All integers are little-endian. The file starts with a 32 byte header:
//! eight magic bytes, a `u32` format version, sixteen reserved zero bytes
//! and a CRC-32 of the first 28 bytes. Frames follow back to back:
//!
//! | Bytes | Field |
//! | --- | --- |
//! | 4 | CRC-32 of the length field and the payload |
//! | 4 | payload length |
//! | n | payload, one [`super::record::Record`] |
//!
//! A crash can only damage the end of the file, so a bad last frame is
//! dropped on open. A bad frame with more data after it is corruption.

use super::{RaftLogError, Result};
use crate::wal::crc32;

pub(crate) const HEADER_LEN: usize = 32;
const MAGIC: &[u8; 8] = b"BEDROCKR";
const VERSION: u32 = 1;
const FRAME_HEADER_LEN: usize = 8;

pub(crate) fn header() -> [u8; HEADER_LEN] {
    let mut bytes = [0; HEADER_LEN];
    bytes[..8].copy_from_slice(MAGIC);
    bytes[8..12].copy_from_slice(&VERSION.to_le_bytes());
    let crc = crc32(&bytes[..28]);
    bytes[28..].copy_from_slice(&crc.to_le_bytes());
    bytes
}

/// True when `bytes` is the start of a valid header, which is what a crash
/// while creating the journal leaves behind.
pub(crate) fn is_header_prefix(bytes: &[u8]) -> bool {
    bytes.len() <= HEADER_LEN && bytes == &header()[..bytes.len()]
}

/// Checks a full header.
pub(crate) fn check_header(bytes: &[u8]) -> Result<()> {
    if bytes.len() != HEADER_LEN || &bytes[..8] != MAGIC {
        return Err(RaftLogError::corrupt(0, "not a raft log journal"));
    }
    let version = u32::from_le_bytes(bytes[8..12].try_into().expect("four bytes"));
    if version != VERSION {
        return Err(RaftLogError::corrupt(
            8,
            format!("unsupported journal version {version}"),
        ));
    }
    let crc = u32::from_le_bytes(bytes[28..].try_into().expect("four bytes"));
    if crc != crc32(&bytes[..28]) {
        return Err(RaftLogError::corrupt(28, "header checksum mismatch"));
    }
    Ok(())
}

/// Wraps a payload in a frame.
pub(crate) fn encode_frame(payload: &[u8]) -> Result<Vec<u8>> {
    let len = u32::try_from(payload.len()).map_err(|_| RaftLogError::Io {
        action: "encode a record".into(),
        error: "record is larger than 4 GiB".into(),
    })?;
    let mut frame = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
    frame.extend_from_slice(&[0; 4]);
    frame.extend_from_slice(&len.to_le_bytes());
    frame.extend_from_slice(payload);
    let crc = crc32(&frame[4..]);
    frame[..4].copy_from_slice(&crc.to_le_bytes());
    Ok(frame)
}

/// The whole frames found in a journal body.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Scan {
    pub payloads: Vec<Vec<u8>>,
    /// Bytes of `body` the frames cover. Anything after is a torn tail.
    pub valid_len: usize,
}

/// Reads frames from `body`, the journal after its header. `base` is the
/// file offset of `body`, used in error messages.
pub(crate) fn scan(body: &[u8], base: u64) -> Result<Scan> {
    let mut payloads = Vec::new();
    let mut at = 0;
    while at < body.len() {
        let rest = &body[at..];
        if rest.len() < FRAME_HEADER_LEN {
            break;
        }
        let crc = u32::from_le_bytes(rest[..4].try_into().expect("four bytes"));
        let len = u32::from_le_bytes(rest[4..8].try_into().expect("four bytes")) as usize;
        let end = FRAME_HEADER_LEN + len;
        if end > rest.len() {
            break;
        }
        if crc32(&rest[4..end]) != crc {
            if at + end == body.len() {
                break;
            }
            return Err(RaftLogError::corrupt(
                base + at as u64,
                "bad checksum before the last record",
            ));
        }
        if len == 0 {
            return Err(RaftLogError::corrupt(base + at as u64, "empty record"));
        }
        payloads.push(rest[FRAME_HEADER_LEN..end].to_vec());
        at += end;
    }
    Ok(Scan {
        payloads,
        valid_len: at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(payloads: &[&[u8]]) -> Vec<u8> {
        payloads
            .iter()
            .flat_map(|p| encode_frame(p).unwrap())
            .collect()
    }

    #[test]
    fn the_header_checks_out() {
        assert_eq!(check_header(&header()), Ok(()));
        assert_eq!(&header()[..8], b"BEDROCKR");
    }

    #[test]
    fn a_damaged_header_is_rejected() {
        for at in [0, 8, 13, 30] {
            let mut bytes = header();
            bytes[at] ^= 1;
            assert!(check_header(&bytes).is_err(), "byte {at}");
        }
        assert!(check_header(&header()[..10]).is_err());
    }

    #[test]
    fn header_prefixes_are_recognised() {
        let full = header();
        assert!(is_header_prefix(&[]));
        assert!(is_header_prefix(&full[..17]));
        assert!(is_header_prefix(&full));
        assert!(!is_header_prefix(b"garbage"));
    }

    #[test]
    fn frames_scan_back_in_order() {
        let bytes = body(&[b"one", b"two", b"three"]);
        let found = scan(&bytes, 32).unwrap();
        assert_eq!(
            found.payloads,
            [b"one".to_vec(), b"two".to_vec(), b"three".to_vec()]
        );
        assert_eq!(found.valid_len, bytes.len());
    }

    #[test]
    fn a_cut_last_frame_is_a_torn_tail_at_every_length() {
        let two = body(&[b"one", b"two"]);
        let three = body(&[b"one", b"two", b"three"]);
        for cut in two.len()..three.len() {
            let found = scan(&three[..cut], 32).unwrap();
            assert_eq!(found.payloads.len(), 2, "cut at {cut}");
            assert_eq!(found.valid_len, two.len(), "cut at {cut}");
        }
    }

    #[test]
    fn a_bad_checksum_on_the_last_frame_is_a_torn_tail() {
        let mut bytes = body(&[b"one", b"two"]);
        *bytes.last_mut().unwrap() ^= 0xff;
        let found = scan(&bytes, 32).unwrap();
        assert_eq!(found.payloads, [b"one".to_vec()]);
        assert_eq!(found.valid_len, body(&[b"one"]).len());
    }

    #[test]
    fn a_bad_checksum_before_the_last_frame_is_corruption() {
        let mut bytes = body(&[b"one", b"two"]);
        bytes[9] ^= 0xff;
        let err = scan(&bytes, 32).unwrap_err();
        assert_eq!(
            err,
            RaftLogError::corrupt(32, "bad checksum before the last record")
        );
    }

    #[test]
    fn an_empty_frame_is_corruption() {
        let bytes = body(&[b""]);
        assert!(scan(&bytes, 0).is_err());
    }
}
