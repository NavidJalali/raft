use std::path::{Path, PathBuf};

use tracing::warn;

use crate::{
  storage::{
    StorageError, fs_atomic,
    manifest::Manifest,
    record::{self, Decoded, RECORD_HEADER_BYTES, Record},
    segment::{Located, SEGMENT_HEADER_BYTES, Segment, TrailingReason},
  },
  types::{LogIndex, Term},
};

pub const DEFAULT_SEGMENT_TARGET_BYTES: u64 = 8 * 1024 * 1024;

/// Keeps offsets in memory, not payloads.
pub struct SegmentedLog {
  log_dir: PathBuf,
  manifest_path: PathBuf,
  manifest: Manifest,
  segments: Vec<Segment>,
  index: Vec<Located>,
  first_index: LogIndex,
  segment_target_bytes: u64,
  dirty: bool,
  scratch: Vec<u8>,
}

impl SegmentedLog {
  pub fn open(
    log_dir: PathBuf,
    manifest_path: PathBuf,
    manifest: Manifest,
    commit_floor: LogIndex,
    segment_target_bytes: u64,
  ) -> Result<Self, StorageError> {
    if manifest.segments.is_empty() {
      return Err(StorageError::CorruptManifest {
        reason: "names no segments",
      });
    }

    let mut segments = Vec::with_capacity(manifest.segments.len());
    for (ordinal, base) in manifest.segments.iter().enumerate() {
      let base = LogIndex(*base);
      let path = log_dir.join(Segment::file_name(base));
      let is_active = ordinal + 1 == manifest.segments.len();
      let short = std::fs::metadata(&path)
        .map(|metadata| metadata.len() < SEGMENT_HEADER_BYTES)
        .unwrap_or(false);

      // A torn header on the active segment can be rebuilt from the manifest.
      if is_active && short {
        if commit_floor >= base {
          return Err(StorageError::CommittedEntryLost {
            commit_floor,
            would_truncate_to: base.saturating_prev(),
          });
        }
        warn!(
          "Rebuilding the header of segment {}, which a crash left incomplete",
          base
        );
        segments.push(Segment::create(&log_dir, base)?);
      } else {
        segments.push(Segment::open(path)?);
      }
    }

    let first_index = segments[0].base_index;
    let mut index: Vec<Located> = Vec::new();
    let mut expected_base = first_index;

    for ordinal in 0..segments.len() {
      let is_active = ordinal + 1 == segments.len();
      let segment = &segments[ordinal];

      if segment.base_index != expected_base {
        return Err(StorageError::LogGap {
          segment: segment.base_index.0,
          found: segment.base_index,
          expected: expected_base,
        });
      }

      let scanned = segment.scan()?;
      for (_, term, offset, len) in &scanned.records {
        index.push(Located {
          term: *term,
          segment: ordinal,
          offset: *offset,
          len: *len,
        });
      }
      expected_base = LogIndex(first_index.0 + index.len() as u64);

      let Some(trailing) = scanned.trailing else {
        continue;
      };

      // Written by a newer version, not corrupt.
      if let TrailingReason::UnknownKind(kind) = trailing.reason {
        return Err(StorageError::UnknownEntryKind {
          segment: segment.base_index.0,
          offset: trailing.offset,
          kind,
        });
      }

      if !is_active {
        // Valid records follow, so this is not a torn write. Do not truncate.
        return Err(StorageError::CorruptRecord {
          segment: segment.base_index.0,
          offset: trailing.offset,
          reason: match trailing.reason {
            TrailingReason::Partial => "sealed segment ends mid-record",
            TrailingReason::Invalid(reason) => reason,
            TrailingReason::UnknownKind(_) => unreachable!("handled above"),
          },
        });
      }

      let last_good = expected_base.saturating_prev();
      let last_term = index.last().map(|l| l.term).unwrap_or(Term::zero());

      if segment.has_valid_record_after(
        trailing.offset,
        last_good,
        last_term,
      )? {
        return Err(StorageError::CorruptRecord {
          segment: segment.base_index.0,
          offset: trailing.offset,
          reason: "valid records follow the damage, so this is not a torn tail",
        });
      }

      if commit_floor > last_good {
        return Err(StorageError::CommittedEntryLost {
          commit_floor,
          would_truncate_to: last_good,
        });
      }

      warn!(
        "Discarding {} bytes of torn tail in segment {} at offset {}; the log now ends at {}",
        trailing.bytes, segment.base_index, trailing.offset, last_good
      );
      let segment = &mut segments[ordinal];
      segment.truncate(scanned.end)?;
      segment.sync()?;
    }

    Ok(Self {
      log_dir,
      manifest_path,
      manifest,
      segments,
      index,
      first_index,
      segment_target_bytes,
      dirty: false,
      scratch: Vec::new(),
    })
  }

  /// The manifest is written last, so a crash here just starts over.
  pub fn initialize(
    log_dir: &Path,
    manifest_path: &Path,
    mut manifest: Manifest,
  ) -> Result<(), StorageError> {
    Segment::create(log_dir, LogIndex::FIRST)?;
    fs_atomic::sync_dir(log_dir)?;
    manifest.segments = vec![LogIndex::FIRST.0];
    manifest.store(manifest_path)
  }

  pub fn first_index(&self) -> LogIndex {
    self.first_index
  }

  pub fn last_index(&self) -> LogIndex {
    LogIndex(self.first_index.0 + self.index.len() as u64).saturating_prev()
  }

  pub fn last_term(&self) -> Term {
    self
      .index
      .last()
      .map(|located| located.term)
      .unwrap_or(self.manifest.snapshot_last_term)
  }

  pub fn term_at(&self, index: LogIndex) -> Option<Term> {
    self.located(index).map(|located| located.term)
  }

  pub fn payload_len(&self, index: LogIndex) -> Option<u64> {
    self.located(index).map(|located| u64::from(located.len))
  }

  pub fn is_dirty(&self) -> bool {
    self.dirty
  }

  pub fn record_at(
    &self,
    index: LogIndex,
  ) -> Result<Option<Record>, StorageError> {
    if index < self.first_index {
      return Err(StorageError::IndexCompacted {
        index,
        first_index: self.first_index,
      });
    }
    let Some(located) = self.located(index) else {
      return Ok(None);
    };

    let segment = &self.segments[located.segment];
    let bytes = segment
      .read_at(located.offset, RECORD_HEADER_BYTES + located.len as usize)?;

    match record::decode(&bytes) {
      Decoded::Record { record, .. } if record.index == index => {
        Ok(Some(record))
      }
      Decoded::Record { .. } => Err(StorageError::CorruptRecord {
        segment: segment.base_index.0,
        offset: located.offset,
        reason: "record index does not match the offset index",
      }),
      Decoded::UnknownKind(kind) => Err(StorageError::UnknownEntryKind {
        segment: segment.base_index.0,
        offset: located.offset,
        kind,
      }),
      Decoded::Partial | Decoded::Invalid(_) => {
        Err(StorageError::CorruptRecord {
          segment: segment.base_index.0,
          offset: located.offset,
          reason: "record failed to decode on read",
        })
      }
    }
  }

  /// Does not fsync. Call `sync`.
  pub fn append(
    &mut self,
    entries: impl IntoIterator<Item = (Term, record::EntryKind, Vec<u8>)>,
  ) -> Result<LogIndex, StorageError> {
    let ordinal = self.segments.len() - 1;
    let mut pending: Vec<Located> = Vec::new();
    self.scratch.clear();

    let mut next = self.last_index().next();
    let mut offset = self.segments[ordinal].size();
    for (term, kind, payload) in entries {
      let len = payload.len() as u32;
      record::encode(
        &Record {
          index: next,
          term,
          kind,
          payload,
        },
        &mut self.scratch,
      );
      pending.push(Located {
        term,
        segment: ordinal,
        offset,
        len,
      });
      offset += record::encoded_len(len as usize);
      next = next.next();
    }

    if pending.is_empty() {
      return Ok(self.last_index());
    }

    let scratch = std::mem::take(&mut self.scratch);
    let result = self.segments[ordinal].append(&scratch);
    self.scratch = scratch;
    result?;

    self.index.extend(pending);
    self.dirty = true;
    Ok(self.last_index())
  }

  /// Updates the manifest before deleting files.
  pub fn truncate_from(&mut self, from: LogIndex) -> Result<(), StorageError> {
    if from > self.last_index() {
      return Ok(());
    }

    let located = *self
      .located(from)
      .expect("from is within the log, checked above");
    let keep = located.segment + 1;

    if keep < self.segments.len() {
      self.manifest.segments.truncate(keep);
      self.manifest.store(&self.manifest_path)?;
      for segment in self.segments.drain(keep..) {
        segment.remove()?;
      }
      fs_atomic::sync_dir(&self.log_dir)?;
    }

    self.segments[located.segment].truncate(located.offset)?;
    self
      .index
      .truncate(from.distance_from(self.first_index) as usize);
    self.dirty = true;
    Ok(())
  }

  pub fn sync(&mut self) -> Result<(), StorageError> {
    if !self.dirty {
      return Ok(());
    }

    for segment in &self.segments {
      segment.sync()?;
    }
    self.dirty = false;

    let active = self.segments.last().expect("a log always has one segment");
    if active.size() >= self.segment_target_bytes {
      let base = self.last_index().next();
      self.segments.push(Segment::create(&self.log_dir, base)?);
      fs_atomic::sync_dir(&self.log_dir)?;
      self.manifest.segments.push(base.0);
      self.manifest.store(&self.manifest_path)?;
    }

    Ok(())
  }

  pub fn segment_count(&self) -> usize {
    self.segments.len()
  }

  fn located(&self, index: LogIndex) -> Option<&Located> {
    if index < self.first_index || index > self.last_index() {
      return None;
    }
    self
      .index
      .get(index.distance_from(self.first_index) as usize)
  }
}
