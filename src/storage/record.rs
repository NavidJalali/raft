use crate::types::{LogIndex, Term};

/// `len | crc | index | term | kind | pad`
pub const RECORD_HEADER_BYTES: usize = 28;

pub const MAX_RECORD_BYTES: u32 = 8 * 1024 * 1024;

const KIND_DATA: u8 = 0;
const KIND_NOOP: u8 = 1;

/// `2` is reserved for a configuration change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
  Data,
  Noop,
}

impl EntryKind {
  pub fn code(self) -> u8 {
    match self {
      EntryKind::Data => KIND_DATA,
      EntryKind::Noop => KIND_NOOP,
    }
  }

  pub fn from_code(code: u8) -> Option<Self> {
    match code {
      KIND_DATA => Some(EntryKind::Data),
      KIND_NOOP => Some(EntryKind::Noop),
      _ => None,
    }
  }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
  pub index: LogIndex,
  pub term: Term,
  pub kind: EntryKind,
  pub payload: Vec<u8>,
}

#[derive(Debug)]
pub enum Decoded {
  Record { record: Record, bytes: usize },
  Partial,
  Invalid(&'static str),
  UnknownKind(u8),
}

pub fn encoded_len(payload_len: usize) -> u64 {
  RECORD_HEADER_BYTES as u64 + payload_len as u64
}

pub fn encode(record: &Record, out: &mut Vec<u8>) {
  let start = out.len();
  let len = record.payload.len() as u32;

  out.extend_from_slice(&len.to_le_bytes());
  out.extend_from_slice(&0u32.to_le_bytes()); // checksum, filled in below
  out.extend_from_slice(&record.index.0.to_le_bytes());
  out.extend_from_slice(&record.term.0.to_le_bytes());
  out.push(record.kind.code());
  out.extend_from_slice(&[0u8; 3]);
  out.extend_from_slice(&record.payload);

  let checksum = checksum_of(&out[start..]);
  out[start + 4..start + 8].copy_from_slice(&checksum.to_le_bytes());
}

fn checksum_of(record_bytes: &[u8]) -> u32 {
  let mut hasher = crc32fast::Hasher::new();
  hasher.update(&record_bytes[0..4]);
  hasher.update(&record_bytes[8..]);
  hasher.finalize()
}

pub fn decode(bytes: &[u8]) -> Decoded {
  if bytes.len() < RECORD_HEADER_BYTES {
    return Decoded::Partial;
  }

  let len = u32::from_le_bytes(header_word(bytes, 0));
  if len > MAX_RECORD_BYTES {
    return Decoded::Invalid("record length out of range");
  }

  let total = RECORD_HEADER_BYTES + len as usize;
  if bytes.len() < total {
    return Decoded::Partial;
  }

  let expected = u32::from_le_bytes(header_word(bytes, 4));
  if checksum_of(&bytes[..total]) != expected {
    return Decoded::Invalid("checksum mismatch");
  }

  if bytes[25..28] != [0u8; 3] {
    return Decoded::Invalid("reserved bytes are not zero");
  }

  let Some(kind) = EntryKind::from_code(bytes[24]) else {
    return Decoded::UnknownKind(bytes[24]);
  };

  Decoded::Record {
    record: Record {
      index: LogIndex(u64::from_le_bytes(header_long(bytes, 8))),
      term: Term(u64::from_le_bytes(header_long(bytes, 16))),
      kind,
      payload: bytes[RECORD_HEADER_BYTES..total].to_vec(),
    },
    bytes: total,
  }
}

pub fn peek_header(bytes: &[u8]) -> Option<(u32, LogIndex, Term, u8)> {
  if bytes.len() < RECORD_HEADER_BYTES {
    return None;
  }
  Some((
    u32::from_le_bytes(header_word(bytes, 0)),
    LogIndex(u64::from_le_bytes(header_long(bytes, 8))),
    Term(u64::from_le_bytes(header_long(bytes, 16))),
    bytes[24],
  ))
}

fn header_word(bytes: &[u8], at: usize) -> [u8; 4] {
  bytes[at..at + 4]
    .try_into()
    .expect("caller checked the header length")
}

fn header_long(bytes: &[u8], at: usize) -> [u8; 8] {
  bytes[at..at + 8]
    .try_into()
    .expect("caller checked the header length")
}

#[cfg(test)]
mod tests {
  use super::*;

  fn record() -> Record {
    Record {
      index: LogIndex(7),
      term: Term(3),
      kind: EntryKind::Data,
      payload: b"{\"Put\":[\"a\",\"b\"]}".to_vec(),
    }
  }

  #[test]
  fn round_trips() {
    let mut bytes = Vec::new();
    encode(&record(), &mut bytes);
    assert_eq!(bytes.len() as u64, encoded_len(record().payload.len()));

    match decode(&bytes) {
      Decoded::Record {
        record: decoded,
        bytes: used,
      } => {
        assert_eq!(decoded, record());
        assert_eq!(used, bytes.len());
      }
      other => panic!("expected a record, got {:?}", other),
    }
  }

  #[test]
  fn trailing_bytes_are_left_alone() {
    let mut bytes = Vec::new();
    encode(&record(), &mut bytes);
    let boundary = bytes.len();
    bytes.extend_from_slice(b"and then some");

    match decode(&bytes) {
      Decoded::Record { bytes: used, .. } => assert_eq!(used, boundary),
      other => panic!("expected a record, got {:?}", other),
    }
  }

  #[test]
  fn every_flipped_bit_is_caught() {
    let mut original = Vec::new();
    encode(&record(), &mut original);

    for byte in 0..original.len() {
      for bit in 0..8 {
        let mut damaged = original.clone();
        damaged[byte] ^= 1 << bit;
        if damaged == original {
          continue;
        }
        match decode(&damaged) {
          Decoded::Record {
            record: decoded, ..
          } => {
            panic!("byte {} bit {} was accepted as {:?}", byte, bit, decoded)
          }
          Decoded::Partial | Decoded::Invalid(_) | Decoded::UnknownKind(_) => {}
        }
      }
    }
  }

  #[test]
  fn a_short_buffer_is_partial_not_a_panic() {
    let mut bytes = Vec::new();
    encode(&record(), &mut bytes);

    for cut in 0..bytes.len() {
      assert!(matches!(decode(&bytes[..cut]), Decoded::Partial));
    }
  }

  #[test]
  fn an_absurd_length_is_rejected_without_allocating() {
    let mut bytes = vec![0u8; RECORD_HEADER_BYTES];
    bytes[0..4].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(
      decode(&bytes),
      Decoded::Invalid("record length out of range")
    ));
  }

  #[test]
  fn an_unknown_kind_is_not_guessed_at() {
    let mut bytes = Vec::new();
    encode(
      &Record {
        kind: EntryKind::Data,
        ..record()
      },
      &mut bytes,
    );
    bytes[24] = 2;
    let checksum = checksum_of(&bytes);
    bytes[4..8].copy_from_slice(&checksum.to_le_bytes());

    assert!(matches!(decode(&bytes), Decoded::UnknownKind(2)));
  }
}
