//! Column types and the values stored in rows.
//!
//! Bedrock has four column types: `INTEGER›, `REAL›, `TEXT› and `BLOB›. A
//! value of any type can also be `NULL› unless its column is `NOT NULL›.

use std::{cmp::Ordering, fmt};

use crate::ast::{DataType, Literal};

/// The declared type of a column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ColumnType {
    Integer,
    Real,
    Text,
    Blob,
}

impl ColumnType {
    /// The column type for a type name parsed from SQL.
    pub fn from_ast(data_type: DataType) -> ColumnType {
        match data_type {
            DataType::Integer => ColumnType::Integer,
            DataType::Real => ColumnType::Real,
            DataType::Text => ColumnType::Text,
            DataType::Blob => ColumnType::Blob,
        }
    }

    /// The syntax tree type for this column type.
    pub fn to_ast(self) -> DataType {
        match self {
            ColumnType::Integer => DataType::Integer,
            ColumnType::Real => DataType::Real,
            ColumnType::Text => DataType::Text,
            ColumnType::Blob => DataType::Blob,
        }
    }

    /// The SQL name of the type.
    pub fn name(self) -> &'static str {
        match self {
            ColumnType::Integer => "INTEGER",
            ColumnType::Real => "REAL",
            ColumnType::Text => "TEXT",
            ColumnType::Blob => "BLOB",
        }
    }
}

impl From<DataType> for ColumnType {
    fn from(data_type: DataType) -> ColumnType {
        ColumnType::from_ast(data_type)
    }
}

impl fmt::Display for ColumnType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// One stored value.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl Value {
    /// The type of the value, or `None› for `NULL›.
    pub fn column_type(&self) -> Option<ColumnType> {
        match self {
            Value::Null => None,
            Value::Integer(_) => Some(ColumnType::Integer),
            Value::Real(_) => Some(ColumnType::Real),
            Value::Text(_) => Some(ColumnType::Text),
            Value::Blob(_) => Some(ColumnType::Blob),
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    /// The value a SQL literal stands for. Booleans become the integers 0 and 1.
    pub fn from_literal(literal: &Literal) -> Value {
        match literal {
            Literal::Integer(v) => Value::Integer(*v),
            Literal::Real(v) => Value::Real(*v),
            Literal::Text(v) => Value::Text(v.clone()),
            Literal::Blob(v) => Value::Blob(v.clone()),
            Literal::Null => Value::Null,
            Literal::Boolean(v) => Value::Integer(i64::from(*v)),
        }
    }
}

/// Why a value was rejected or could not be decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypeError {
    /// `NULL› was given for a column that does not allow it.
    NullNotAllowed,
    /// The value has a different type than the column.
    Mismatch {
        expected: ColumnType,
        found: ColumnType,
    },
    /// The value is too long to store.
    TooLarge,
    /// Stored bytes do not form a value.
    Decode(&'static str),
}

impl fmt::Display for TypeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TypeError::NullNotAllowed => f.write_str("NULL is not allowed here"),
            TypeError::Mismatch { expected, found } => {
                write!(f, "expected {expected} but found {found}")
            }
            TypeError::TooLarge => f.write_str("value is too large to store"),
            TypeError::Decode(reason) => write!(f, "cannot decode value: {reason}"),
        }
    }
}

impl std::error::Error for TypeError {}

impl Value {
    /// Check a value against a column and return the value to store.
    ///
    /// An integer given to a `REAL› column is widened to a real. Every other
    /// type difference is an error, and `NULL› is an error when `not_null› is
    /// set.
    pub fn into_column(self, column_type: ColumnType, not_null: bool) -> Result<Value, TypeError> {
        match (self, column_type) {
            (Value::Null, _) if not_null => Err(TypeError::NullNotAllowed),
            (Value::Null, _) => Ok(Value::Null),
            (Value::Integer(v), ColumnType::Real) => Ok(Value::Real(v as f64)),
            (value, expected) => match value.column_type() {
                Some(found) if found == expected => Ok(value),
                Some(found) => Err(TypeError::Mismatch { expected, found }),
                None => Ok(value),
            },
        }
    }
}

const TAG_NULL: u8 = 0;

impl ColumnType {
    /// The byte that stands for this type in stored data. Zero is `NULL›.
    pub(crate) fn tag(self) -> u8 {
        match self {
            ColumnType::Integer => 1,
            ColumnType::Real => 2,
            ColumnType::Text => 3,
            ColumnType::Blob => 4,
        }
    }

    pub(crate) fn from_tag(tag: u8) -> Option<ColumnType> {
        match tag {
            1 => Some(ColumnType::Integer),
            2 => Some(ColumnType::Real),
            3 => Some(ColumnType::Text),
            4 => Some(ColumnType::Blob),
            _ => None,
        }
    }
}

impl Value {
    fn tag(&self) -> u8 {
        self.column_type().map_or(TAG_NULL, ColumnType::tag)
    }

    /// Append the stored form of the value to `out›.
    ///
    /// One tag byte comes first. Integers and reals follow as 8 little-endian
    /// bytes (reals as their IEEE 754 bit pattern), and text and blobs as a
    /// little-endian `u32› length and then the bytes.
    pub fn encode(&self, out: &mut Vec<u8>) -> Result<(), TypeError> {
        match self {
            Value::Null => {}
            Value::Integer(v) => {
                out.push(self.tag());
                out.extend_from_slice(&v.to_le_bytes());
                return Ok(());
            }
            Value::Real(v) => {
                out.push(self.tag());
                out.extend_from_slice(&v.to_bits().to_le_bytes());
                return Ok(());
            }
            Value::Text(v) => return self.encode_bytes(v.as_bytes(), out),
            Value::Blob(v) => return self.encode_bytes(v, out),
        }
        out.push(TAG_NULL);
        Ok(())
    }

    fn encode_bytes(&self, bytes: &[u8], out: &mut Vec<u8>) -> Result<(), TypeError> {
        let len = u32::try_from(bytes.len()).map_err(|_| TypeError::TooLarge)?;
        out.push(self.tag());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(bytes);
        Ok(())
    }

    /// Read one value from the start of `buf›. Returns it with the number of
    /// bytes it used.
    pub fn decode(buf: &[u8]) -> Result<(Value, usize), TypeError> {
        let (&tag, rest) = buf
            .split_first()
            .ok_or(TypeError::Decode("no bytes for a value"))?;
        if tag == TAG_NULL {
            return Ok((Value::Null, 1));
        }
        match ColumnType::from_tag(tag) {
            Some(ColumnType::Integer) => Ok((Value::Integer(i64::from_le_bytes(fixed(rest)?)), 9)),
            Some(ColumnType::Real) => Ok((
                Value::Real(f64::from_bits(u64::from_le_bytes(fixed(rest)?))),
                9,
            )),
            Some(kind) => {
                let len = u32::from_le_bytes(fixed(rest)?) as usize;
                let body = rest
                    .get(4..)
                    .and_then(|bytes| bytes.get(..len))
                    .ok_or(TypeError::Decode("value ends early"))?;
                let value = if kind == ColumnType::Text {
                    let text = std::str::from_utf8(body)
                        .map_err(|_| TypeError::Decode("text is not valid UTF-8"))?;
                    Value::Text(text.to_string())
                } else {
                    Value::Blob(body.to_vec())
                };
                Ok((value, 5 + len))
            }
            None => Err(TypeError::Decode("unknown value tag")),
        }
    }
}

fn fixed<const N: usize>(buf: &[u8]) -> Result<[u8; N], TypeError> {
    buf.get(..N)
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or(TypeError::Decode("value ends early"))
}

/// Encode a row: a little-endian `u32› value count and then each value.
pub fn encode_row(values: &[Value]) -> Result<Vec<u8>, TypeError> {
    let count = u32::try_from(values.len()).map_err(|_| TypeError::TooLarge)?;
    let mut out = count.to_le_bytes().to_vec();
    for value in values {
        value.encode(&mut out)?;
    }
    Ok(out)
}

/// Decode a row written by `encode_row›. Extra bytes after the last value are
/// an error.
pub fn decode_row(buf: &[u8]) -> Result<Vec<Value>, TypeError> {
    let count = u32::from_le_bytes(fixed(buf)?);
    let mut pos = 4;
    let mut values = Vec::new();
    for _ in 0..count {
        let (value, used) = Value::decode(&buf[pos..])?;
        values.push(value);
        pos += used;
    }
    if pos != buf.len() {
        return Err(TypeError::Decode("bytes left after the last value"));
    }
    Ok(values)
}

impl Value {
    fn rank(&self) -> u8 {
        match self {
            Value::Null => 0,
            Value::Integer(_) | Value::Real(_) => 1,
            Value::Text(_) => 2,
            Value::Blob(_) => 3,
        }
    }

    /// A total order over all values, for sorting and comparing keys.
    ///
    /// `NULL› sorts first, then numbers, then text, then blobs. Integers and
    /// reals compare by numeric value, exactly, even for integers too large
    /// for an `f64›. `NaN› sorts after every other number and equals itself,
    /// and `-0.0› equals `0.0›. Text compares by bytes.
    pub fn compare(&self, other: &Value) -> Ordering {
        match (self, other) {
            (Value::Integer(a), Value::Integer(b)) => a.cmp(b),
            (Value::Real(a), Value::Real(b)) => compare_reals(*a, *b),
            (Value::Integer(a), Value::Real(b)) => compare_integer_real(*a, *b),
            (Value::Real(a), Value::Integer(b)) => compare_integer_real(*b, *a).reverse(),
            (Value::Text(a), Value::Text(b)) => a.cmp(b),
            (Value::Blob(a), Value::Blob(b)) => a.cmp(b),
            _ => self.rank().cmp(&other.rank()),
        }
    }
}

fn compare_reals(a: f64, b: f64) -> Ordering {
    match (a.is_nan(), b.is_nan()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => a.partial_cmp(&b).unwrap_or(Ordering::Equal),
    }
}

fn compare_integer_real(int: i64, real: f64) -> Ordering {
    const LIMIT: f64 = 9_223_372_036_854_775_808.0;
    if real.is_nan() || real >= LIMIT {
        return Ordering::Less;
    }
    if real < -LIMIT {
        return Ordering::Greater;
    }
    let whole = real.trunc();
    match int.cmp(&(whole as i64)) {
        Ordering::Equal => 0.0f64
            .partial_cmp(&(real - whole))
            .unwrap_or(Ordering::Equal),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ast_types_map_both_ways() {
        for data_type in [
            DataType::Integer,
            DataType::Real,
            DataType::Text,
            DataType::Blob,
        ] {
            assert_eq!(ColumnType::from_ast(data_type).to_ast(), data_type);
            assert_eq!(ColumnType::from(data_type), ColumnType::from_ast(data_type));
        }
    }

    #[test]
    fn names_are_sql_keywords() {
        assert_eq!(ColumnType::Integer.to_string(), "INTEGER");
        assert_eq!(ColumnType::Real.to_string(), "REAL");
        assert_eq!(ColumnType::Text.to_string(), "TEXT");
        assert_eq!(ColumnType::Blob.to_string(), "BLOB");
    }

    #[test]
    fn literals_become_values() {
        assert_eq!(
            Value::from_literal(&Literal::Integer(-7)),
            Value::Integer(-7)
        );
        assert_eq!(Value::from_literal(&Literal::Real(1.5)), Value::Real(1.5));
        assert_eq!(
            Value::from_literal(&Literal::Text("hi".to_string())),
            Value::Text("hi".to_string())
        );
        assert_eq!(
            Value::from_literal(&Literal::Blob(vec![1, 2])),
            Value::Blob(vec![1, 2])
        );
        assert_eq!(Value::from_literal(&Literal::Null), Value::Null);
        assert_eq!(
            Value::from_literal(&Literal::Boolean(true)),
            Value::Integer(1)
        );
        assert_eq!(
            Value::from_literal(&Literal::Boolean(false)),
            Value::Integer(0)
        );
    }

    #[test]
    fn values_report_their_type() {
        assert_eq!(Value::Null.column_type(), None);
        assert!(Value::Null.is_null());
        assert_eq!(Value::Integer(1).column_type(), Some(ColumnType::Integer));
        assert_eq!(Value::Real(1.0).column_type(), Some(ColumnType::Real));
        assert_eq!(
            Value::Text(String::new()).column_type(),
            Some(ColumnType::Text)
        );
        assert_eq!(
            Value::Blob(Vec::new()).column_type(),
            Some(ColumnType::Blob)
        );
        assert!(!Value::Integer(0).is_null());
    }

    #[test]
    fn matching_types_pass_unchanged() {
        let cases = [
            (Value::Integer(i64::MIN), ColumnType::Integer),
            (Value::Real(-0.5), ColumnType::Real),
            (Value::Text(String::new()), ColumnType::Text),
            (Value::Blob(Vec::new()), ColumnType::Blob),
        ];
        for (value, column_type) in cases {
            assert_eq!(value.clone().into_column(column_type, true), Ok(value));
        }
    }

    #[test]
    fn null_follows_the_not_null_flag() {
        assert_eq!(
            Value::Null.into_column(ColumnType::Text, false),
            Ok(Value::Null)
        );
        assert_eq!(
            Value::Null.into_column(ColumnType::Text, true),
            Err(TypeError::NullNotAllowed)
        );
    }

    #[test]
    fn integers_widen_to_real_but_nothing_else_converts() {
        assert_eq!(
            Value::Integer(3).into_column(ColumnType::Real, false),
            Ok(Value::Real(3.0))
        );
        assert_eq!(
            Value::Real(3.0).into_column(ColumnType::Integer, false),
            Err(TypeError::Mismatch {
                expected: ColumnType::Integer,
                found: ColumnType::Real
            })
        );
        assert_eq!(
            Value::Text("1".to_string()).into_column(ColumnType::Integer, false),
            Err(TypeError::Mismatch {
                expected: ColumnType::Integer,
                found: ColumnType::Text
            })
        );
        assert_eq!(
            Value::Blob(vec![1]).into_column(ColumnType::Text, false),
            Err(TypeError::Mismatch {
                expected: ColumnType::Text,
                found: ColumnType::Blob
            })
        );
    }

    #[test]
    fn type_errors_read_plainly() {
        let error = TypeError::Mismatch {
            expected: ColumnType::Integer,
            found: ColumnType::Text,
        };
        assert_eq!(error.to_string(), "expected INTEGER but found TEXT");
    }

    fn round_trip(value: &Value) -> Value {
        let mut bytes = Vec::new();
        value.encode(&mut bytes).unwrap();
        let (decoded, used) = Value::decode(&bytes).unwrap();
        assert_eq!(used, bytes.len());
        decoded
    }

    #[test]
    fn every_type_round_trips() {
        let values = [
            Value::Null,
            Value::Integer(0),
            Value::Integer(-1),
            Value::Integer(i64::MIN),
            Value::Integer(i64::MAX),
            Value::Real(0.0),
            Value::Real(-2.5e300),
            Value::Real(f64::INFINITY),
            Value::Real(f64::NEG_INFINITY),
            Value::Real(f64::MIN_POSITIVE / 2.0),
            Value::Text(String::new()),
            Value::Text("héllo, 世界".to_string()),
            Value::Blob(Vec::new()),
            Value::Blob((0..=255).collect()),
        ];
        for value in values {
            assert_eq!(round_trip(&value), value);
        }
    }

    #[test]
    fn special_reals_keep_their_bits() {
        let negative_zero = round_trip(&Value::Real(-0.0));
        match negative_zero {
            Value::Real(v) => assert_eq!(v.to_bits(), (-0.0f64).to_bits()),
            other => panic!("unexpected {other:?}"),
        }
        match round_trip(&Value::Real(f64::NAN)) {
            Value::Real(v) => assert!(v.is_nan()),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn decode_stops_after_one_value() {
        let mut bytes = Vec::new();
        Value::Integer(5).encode(&mut bytes).unwrap();
        Value::Text("x".to_string()).encode(&mut bytes).unwrap();
        let (first, used) = Value::decode(&bytes).unwrap();
        assert_eq!(first, Value::Integer(5));
        let (second, _) = Value::decode(&bytes[used..]).unwrap();
        assert_eq!(second, Value::Text("x".to_string()));
    }

    #[test]
    fn bad_bytes_are_errors_not_panics() {
        assert!(Value::decode(&[]).is_err());
        assert!(Value::decode(&[9]).is_err());
        assert!(Value::decode(&[1, 0, 0]).is_err());
        assert!(Value::decode(&[3, 5, 0, 0, 0, b'a']).is_err());
        assert!(Value::decode(&[3, 255, 255, 255, 255]).is_err());
        assert!(Value::decode(&[3, 2, 0, 0, 0, 0xff, 0xfe]).is_err());
    }

    #[test]
    fn rows_round_trip() {
        let row = vec![
            Value::Integer(42),
            Value::Null,
            Value::Text("name".to_string()),
            Value::Blob(vec![0, 1]),
            Value::Real(2.25),
        ];
        let bytes = encode_row(&row).unwrap();
        assert_eq!(decode_row(&bytes).unwrap(), row);
        assert_eq!(decode_row(&encode_row(&[]).unwrap()).unwrap(), Vec::new());
    }

    #[test]
    fn damaged_rows_are_errors() {
        let bytes = encode_row(&[Value::Integer(1), Value::Integer(2)]).unwrap();
        assert!(decode_row(&bytes[..bytes.len() - 1]).is_err());
        let mut extra = bytes.clone();
        extra.push(0);
        assert!(decode_row(&extra).is_err());
        assert!(decode_row(&[1, 0]).is_err());
        assert!(decode_row(&[255, 255, 255, 255]).is_err());
    }

    #[test]
    fn tags_round_trip_and_reject_unknown_bytes() {
        for column_type in [
            ColumnType::Integer,
            ColumnType::Real,
            ColumnType::Text,
            ColumnType::Blob,
        ] {
            assert_eq!(ColumnType::from_tag(column_type.tag()), Some(column_type));
        }
        assert_eq!(ColumnType::from_tag(0), None);
        assert_eq!(ColumnType::from_tag(5), None);
    }

    #[test]
    fn kinds_sort_null_numbers_text_blob() {
        let ordered = [
            Value::Null,
            Value::Integer(i64::MIN),
            Value::Real(0.5),
            Value::Integer(1),
            Value::Real(f64::INFINITY),
            Value::Real(f64::NAN),
            Value::Text(String::new()),
            Value::Text("a".to_string()),
            Value::Text("b".to_string()),
            Value::Blob(Vec::new()),
            Value::Blob(vec![0]),
        ];
        for (i, a) in ordered.iter().enumerate() {
            for (j, b) in ordered.iter().enumerate() {
                assert_eq!(a.compare(b), i.cmp(&j), "{a:?} vs {b:?}");
            }
        }
    }

    #[test]
    fn integers_and_reals_compare_exactly() {
        assert_eq!(
            Value::Integer(3).compare(&Value::Real(3.0)),
            Ordering::Equal
        );
        assert_eq!(
            Value::Real(3.0).compare(&Value::Integer(3)),
            Ordering::Equal
        );
        assert_eq!(Value::Integer(3).compare(&Value::Real(3.5)), Ordering::Less);
        assert_eq!(
            Value::Integer(-3).compare(&Value::Real(-3.5)),
            Ordering::Greater
        );
        let big = i64::MAX;
        assert_eq!(
            Value::Integer(big).compare(&Value::Real(big as f64)),
            Ordering::Less
        );
        assert_eq!(
            Value::Integer(big).compare(&Value::Integer(big - 1)),
            Ordering::Greater
        );
        assert_eq!(
            Value::Integer(i64::MIN).compare(&Value::Real(-9_223_372_036_854_775_808.0)),
            Ordering::Equal
        );
        assert_eq!(
            Value::Integer(i64::MIN).compare(&Value::Real(f64::NEG_INFINITY)),
            Ordering::Greater
        );
    }

    #[test]
    fn zero_signs_and_nan_are_stable() {
        assert_eq!(
            Value::Real(-0.0).compare(&Value::Real(0.0)),
            Ordering::Equal
        );
        assert_eq!(
            Value::Real(-0.0).compare(&Value::Integer(0)),
            Ordering::Equal
        );
        assert_eq!(
            Value::Real(f64::NAN).compare(&Value::Real(f64::NAN)),
            Ordering::Equal
        );
        assert_eq!(
            Value::Integer(1).compare(&Value::Real(f64::NAN)),
            Ordering::Less
        );
        assert_eq!(
            Value::Real(f64::NAN).compare(&Value::Integer(i64::MAX)),
            Ordering::Greater
        );
    }

    #[test]
    fn text_compares_by_bytes() {
        let upper = Value::Text("Z".to_string());
        let lower = Value::Text("a".to_string());
        assert_eq!(upper.compare(&lower), Ordering::Less);
        assert_eq!(lower.compare(&lower.clone()), Ordering::Equal);
    }
}
