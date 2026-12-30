use std::{
  fs::{File, OpenOptions},
  io::{Seek, SeekFrom, Write},
  path::{Path, PathBuf},
};

use crate::{
  storage::{
    StorageError, fs_atomic,
    record::{self, Decoded, MAX_RECORD_BYTES, RECORD_HEADER_BYTES},
  },
  types::{LogIndex, Term},
};

/// `magic | version | reserved | base_index | header_crc | pad`
pub const SEGMENT_HEADER_BYTES: u64 = 32;
pub const FORMAT_VERSION: u32 = 1;
const MAGIC: [u8; 8] = *b"CFRAFTLG";
const NAME_DIGITS: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Located {
  pub term: Term,
  pub segment: usize,
  pub offset: u64,
  pub len: u32,
}

pub struct Scanned {
  pub records: Vec<(LogIndex, Term, u64, u32)>,
  pub end: u64,
  pub trailing: Option<Trailing>,
}

pub struct Trailing {
  pub offset: u64,
  pub reason: TrailingReason,
  pub bytes: u64,
}

pub enum TrailingReason {
  Partial,
  Invalid(&'static str),
  UnknownKind(u8),
}

pub struct Segment {
  pub base_index: LogIndex,
  pub path: PathBuf,
  file: File,
  len: u64,
}

impl Segment {
  pub fn file_name(base_index: LogIndex) -> String {
    format!("{:0>width$}.seg", base_index.0, width = NAME_DIGITS)
  }

  pub fn parse_file_name(name: &str) -> Option<LogIndex> {
    let digits = name.strip_suffix(".seg")?;
    if digits.len() != NAME_DIGITS
      || !digits.bytes().all(|b| b.is_ascii_digit())
    {
      return None;
    }
    digits.parse::<u64>().ok().map(LogIndex)
  }

  pub fn create(
    log_dir: &Path,
    base_index: LogIndex,
  ) -> Result<Self, StorageError> {
    let path = log_dir.join(Self::file_name(base_index));
    let mut file = OpenOptions::new()
      .create(true)
      .truncate(true)
      .read(true)
      .write(true)
      .open(&path)
      .map_err(|e| StorageError::io(&path, e))?;

    let header = encode_header(base_index);
    file
      .write_all(&header)
      .map_err(|e| StorageError::io(&path, e))?;
    fs_atomic::sync_file(&file, &path)?;

    Ok(Self {
      base_index,
      path,
      file,
      len: SEGMENT_HEADER_BYTES,
    })
  }

  pub fn open(path: PathBuf) -> Result<Self, StorageError> {
    let named = path
      .file_name()
      .and_then(|name| name.to_str())
      .and_then(Self::parse_file_name);

    let file = OpenOptions::new()
      .read(true)
      .append(true)
      .open(&path)
      .map_err(|e| StorageError::io(&path, e))?;
    let len = file
      .metadata()
      .map_err(|e| StorageError::io(&path, e))?
      .len();

    let named = named.ok_or(StorageError::CorruptSegmentHeader {
      segment: 0,
      reason: "file name is not a segment name",
    })?;

    if len < SEGMENT_HEADER_BYTES {
      return Err(StorageError::CorruptSegmentHeader {
        segment: named.0,
        reason: "file is shorter than its header",
      });
    }

    let mut header = [0u8; SEGMENT_HEADER_BYTES as usize];
    read_exact_at(&file, &path, &mut header, 0)?;
    let base_index = decode_header(&header, named)?;

    Ok(Self {
      base_index,
      path,
      file,
      len,
    })
  }

  pub fn size(&self) -> u64 {
    self.len
  }

  pub fn read_at(
    &self,
    offset: u64,
    len: usize,
  ) -> Result<Vec<u8>, StorageError> {
    let mut buffer = vec![0u8; len];
    read_exact_at(&self.file, &self.path, &mut buffer, offset)?;
    Ok(buffer)
  }

  pub fn append(&mut self, bytes: &[u8]) -> Result<(), StorageError> {
    self
      .file
      .write_all(bytes)
      .map_err(|e| StorageError::io(&self.path, e))?;
    self.len += bytes.len() as u64;
    Ok(())
  }

  pub fn sync(&self) -> Result<(), StorageError> {
    fs_atomic::sync_file(&self.file, &self.path)
  }

  pub fn truncate(&mut self, len: u64) -> Result<(), StorageError> {
    self
      .file
      .set_len(len)
      .map_err(|e| StorageError::io(&self.path, e))?;
    self
      .file
      .seek(SeekFrom::Start(len))
      .map_err(|e| StorageError::io(&self.path, e))?;
    self.len = len;
    Ok(())
  }

  pub fn remove(self) -> Result<(), StorageError> {
    fs_atomic::remove_if_exists(&self.path)
  }

  pub fn scan(&self) -> Result<Scanned, StorageError> {
    let bytes = self.read_at(0, self.len as usize)?;
    let mut records = Vec::new();
    let mut cursor = SEGMENT_HEADER_BYTES as usize;
    let mut expected = self.base_index;

    loop {
      if cursor == bytes.len() {
        return Ok(Scanned {
          records,
          end: cursor as u64,
          trailing: None,
        });
      }

      let reason = match record::decode(&bytes[cursor..]) {
        Decoded::Record {
          record,
          bytes: used,
        } => {
          if record.index != expected {
            Some(TrailingReason::Invalid("record index is out of sequence"))
          } else {
            records.push((
              record.index,
              record.term,
              cursor as u64,
              record.payload.len() as u32,
            ));
            expected = expected.next();
            cursor += used;
            continue;
          }
        }
        Decoded::Partial => Some(TrailingReason::Partial),
        Decoded::Invalid(reason) => Some(TrailingReason::Invalid(reason)),
        Decoded::UnknownKind(kind) => Some(TrailingReason::UnknownKind(kind)),
      };

      let reason = reason.expect("the continue above covers the ok case");
      return Ok(Scanned {
        records,
        end: cursor as u64,
        trailing: Some(Trailing {
          offset: cursor as u64,
          reason,
          bytes: bytes.len() as u64 - cursor as u64,
        }),
      });
    }
  }

  /// True means corruption in the middle of the log rather than a torn write.
  pub fn has_valid_record_after(
    &self,
    from: u64,
    last_index: LogIndex,
    last_term: Term,
  ) -> Result<bool, StorageError> {
    let bytes = self.read_at(0, self.len as usize)?;
    let mut candidate = from as usize + 1;

    while candidate + RECORD_HEADER_BYTES <= bytes.len() {
      let window = &bytes[candidate..];
      if let Some((len, index, term, kind)) = record::peek_header(window) {
        let plausible = len <= MAX_RECORD_BYTES
          && RECORD_HEADER_BYTES + len as usize <= window.len()
          && index > last_index
          && term >= last_term
          && record::EntryKind::from_code(kind).is_some();

        if plausible && matches!(record::decode(window), Decoded::Record { .. })
        {
          return Ok(true);
        }
      }
      candidate += 1;
    }

    Ok(false)
  }
}

fn encode_header(base_index: LogIndex) -> [u8; SEGMENT_HEADER_BYTES as usize] {
  let mut header = [0u8; SEGMENT_HEADER_BYTES as usize];
  header[0..8].copy_from_slice(&MAGIC);
  header[8..12].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
  header[16..24].copy_from_slice(&base_index.0.to_le_bytes());
  let checksum = crc32fast::hash(&header[0..24]);
  header[24..28].copy_from_slice(&checksum.to_le_bytes());
  header
}

fn decode_header(
  header: &[u8],
  named: LogIndex,
) -> Result<LogIndex, StorageError> {
  let corrupt = |reason| StorageError::CorruptSegmentHeader {
    segment: named.0,
    reason,
  };

  if header[0..8] != MAGIC {
    return Err(corrupt("not a segment file"));
  }

  let checksum = u32::from_le_bytes(
    header[24..28]
      .try_into()
      .expect("the header is a fixed size"),
  );
  if crc32fast::hash(&header[0..24]) != checksum {
    return Err(corrupt("header checksum mismatch"));
  }

  let version = u32::from_le_bytes(
    header[8..12]
      .try_into()
      .expect("the header is a fixed size"),
  );
  if version != FORMAT_VERSION {
    return Err(StorageError::UnsupportedVersion {
      found: version,
      expected: FORMAT_VERSION,
    });
  }

  let base_index = LogIndex(u64::from_le_bytes(
    header[16..24]
      .try_into()
      .expect("the header is a fixed size"),
  ));
  if base_index != named {
    return Err(corrupt("header base index disagrees with the file name"));
  }

  Ok(base_index)
}

fn read_exact_at(
  file: &File,
  path: &Path,
  buffer: &mut [u8],
  offset: u64,
) -> Result<(), StorageError> {
  #[cfg(unix)]
  {
    use std::os::unix::fs::FileExt;
    file
      .read_exact_at(buffer, offset)
      .map_err(|e| StorageError::io(path, e))
  }
  #[cfg(windows)]
  {
    use std::os::windows::fs::FileExt;
    let mut written = 0;
    while written < buffer.len() {
      let read = file
        .seek_read(&mut buffer[written..], offset + written as u64)
        .map_err(|e| StorageError::io(path, e))?;
      if read == 0 {
        return Err(StorageError::io(
          path,
          std::io::Error::from(std::io::ErrorKind::UnexpectedEof),
        ));
      }
      written += read;
    }
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::storage::record::{EntryKind, Record};

  fn encoded(index: u64, term: u64, payload: &str) -> Vec<u8> {
    let mut bytes = Vec::new();
    record::encode(
      &Record {
        index: LogIndex(index),
        term: Term(term),
        kind: EntryKind::Data,
        payload: payload.as_bytes().to_vec(),
      },
      &mut bytes,
    );
    bytes
  }

  #[test]
  fn file_names_sort_in_index_order() {
    let mut names = vec![
      Segment::file_name(LogIndex(1000)),
      Segment::file_name(LogIndex(2)),
      Segment::file_name(LogIndex(30)),
    ];
    names.sort();
    assert_eq!(
      names,
      vec![
        Segment::file_name(LogIndex(2)),
        Segment::file_name(LogIndex(30)),
        Segment::file_name(LogIndex(1000)),
      ]
    );
    assert_eq!(
      Segment::parse_file_name(&Segment::file_name(LogIndex(30))),
      Some(LogIndex(30))
    );
    assert_eq!(Segment::parse_file_name("notasegment"), None);
    assert_eq!(Segment::parse_file_name("1.seg"), None);
  }

  #[test]
  fn a_non_zero_base_index_reads_back_as_absolute_indices() {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut segment =
      Segment::create(dir.path(), LogIndex(5000)).expect("create");
    segment.append(&encoded(5000, 9, "a")).expect("append");
    segment.append(&encoded(5001, 9, "b")).expect("append");

    let scanned = segment.scan().expect("scan");
    assert!(scanned.trailing.is_none());
    assert_eq!(
      scanned.records.iter().map(|r| r.0).collect::<Vec<_>>(),
      vec![LogIndex(5000), LogIndex(5001)]
    );
    assert_eq!(scanned.end, segment.size());
  }

  #[test]
  fn a_damaged_base_index_is_caught_by_the_header_checksum() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = {
      let segment = Segment::create(dir.path(), LogIndex(1)).expect("create");
      segment.path.clone()
    };

    let mut bytes = std::fs::read(&path).expect("read");
    bytes[16] = 9;
    std::fs::write(&path, &bytes).expect("write");

    assert!(matches!(
      Segment::open(path),
      Err(StorageError::CorruptSegmentHeader {
        reason: "header checksum mismatch",
        ..
      })
    ));
  }

  #[test]
  fn a_base_index_that_disagrees_with_the_name_is_caught() {
    let dir = tempfile::tempdir().expect("temp dir");
    let real = Segment::create(dir.path(), LogIndex(1)).expect("create");
    let bytes = std::fs::read(&real.path).expect("read");
    let lying = dir.path().join(Segment::file_name(LogIndex(7)));
    std::fs::write(&lying, &bytes).expect("write");

    assert!(matches!(
      Segment::open(lying),
      Err(StorageError::CorruptSegmentHeader {
        reason: "header base index disagrees with the file name",
        ..
      })
    ));
  }

  #[test]
  fn an_out_of_sequence_index_is_not_accepted() {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut segment = Segment::create(dir.path(), LogIndex(1)).expect("create");
    segment.append(&encoded(1, 1, "a")).expect("append");
    segment.append(&encoded(3, 1, "c")).expect("append");

    let scanned = segment.scan().expect("scan");
    assert_eq!(scanned.records.len(), 1);
    assert!(matches!(
      scanned.trailing.map(|t| t.reason),
      Some(TrailingReason::Invalid("record index is out of sequence"))
    ));
  }

  #[test]
  fn resync_finds_a_record_past_damage_but_not_past_a_tear() {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut segment = Segment::create(dir.path(), LogIndex(1)).expect("create");
    let first = encoded(1, 1, "a");
    let second = encoded(2, 1, "b");
    let damaged_at = SEGMENT_HEADER_BYTES;
    segment.append(&first).expect("append");
    segment.append(&second).expect("append");

    assert!(
      segment
        .has_valid_record_after(damaged_at, LogIndex::ZERO, Term::zero())
        .expect("scan")
    );

    let end = segment.size();
    assert!(
      !segment
        .has_valid_record_after(end - 1, LogIndex(2), Term(1))
        .expect("scan")
    );
  }
}
