//! Byte-level building blocks for journal records.
//!
//! Integers are little-endian. Byte strings carry a `u64` length prefix.

/// Appends values to a byte buffer.
#[derive(Default)]
pub(crate) struct Writer(pub Vec<u8>);

impl Writer {
    pub fn u8(&mut self, value: u8) -> &mut Self {
        self.0.push(value);
        self
    }

    pub fn u64(&mut self, value: u64) -> &mut Self {
        self.0.extend_from_slice(&value.to_le_bytes());
        self
    }

    pub fn bytes(&mut self, value: &[u8]) -> &mut Self {
        self.u64(value.len() as u64);
        self.0.extend_from_slice(value);
        self
    }
}

/// Reads values back out of a byte slice. Every read returns `None` when
/// the slice is too short, so a cut-off record never panics.
pub(crate) struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Reader { bytes, at: 0 }
    }

    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        let end = self.at.checked_add(len)?;
        let slice = self.bytes.get(self.at..end)?;
        self.at = end;
        Some(slice)
    }

    pub fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }

    pub fn u64(&mut self) -> Option<u64> {
        let raw = self.take(8)?;
        Some(u64::from_le_bytes(raw.try_into().ok()?))
    }

    pub fn bytes(&mut self) -> Option<Vec<u8>> {
        let len = usize::try_from(self.u64()?).ok()?;
        self.take(len).map(<[u8]>::to_vec)
    }

    /// True when every byte has been read.
    pub fn done(&self) -> bool {
        self.at == self.bytes.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_round_trip() {
        let mut w = Writer::default();
        w.u8(7).u64(u64::MAX).bytes(b"abc").bytes(b"");
        let mut r = Reader::new(&w.0);
        assert_eq!(r.u8(), Some(7));
        assert_eq!(r.u64(), Some(u64::MAX));
        assert_eq!(r.bytes(), Some(b"abc".to_vec()));
        assert_eq!(r.bytes(), Some(Vec::new()));
        assert!(r.done());
    }

    #[test]
    fn short_input_reads_as_none() {
        let mut r = Reader::new(&[1, 2, 3]);
        assert_eq!(r.u64(), None);
        let mut w = Writer::default();
        w.u64(10).0.extend_from_slice(b"abc");
        assert_eq!(Reader::new(&w.0).bytes(), None);
    }

    #[test]
    fn a_huge_length_does_not_overflow() {
        let mut w = Writer::default();
        w.u64(u64::MAX);
        assert_eq!(Reader::new(&w.0).bytes(), None);
    }
}
