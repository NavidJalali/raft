use std::path::PathBuf;

use thiserror::Error;

use crate::types::{LogIndex, NodeId};

#[derive(Debug, Error)]
pub enum StorageError {
  #[error("io error on {path}")]
  Io {
    path: PathBuf,
    #[source]
    source: std::io::Error,
  },

  #[error("could not encode or decode {what}")]
  Codec {
    what: String,
    #[source]
    source: serde_json::Error,
  },

  #[error(
    "data directory belongs to node {stored:?}, configured as {configured:?}"
  )]
  NodeIdMismatch { stored: NodeId, configured: NodeId },

  #[error("unsupported storage format version {found}, expected {expected}")]
  UnsupportedVersion { found: u32, expected: u32 },

  #[error(
    "{path} has log segments with records but no manifest; refusing to guess \
     what they are"
  )]
  MissingManifest { path: PathBuf },

  #[error("manifest is unreadable: {reason}")]
  CorruptManifest { reason: &'static str },

  #[error("hard state is unreadable: {reason}")]
  CorruptHardState { reason: &'static str },

  #[error("segment {segment} has an unreadable header: {reason}")]
  CorruptSegmentHeader { segment: u64, reason: &'static str },

  #[error("corrupt record in segment {segment} at offset {offset}: {reason}")]
  CorruptRecord {
    segment: u64,
    offset: u64,
    reason: &'static str,
  },

  #[error("unknown entry kind {kind} in segment {segment} at offset {offset}")]
  UnknownEntryKind { segment: u64, offset: u64, kind: u8 },

  #[error(
    "log gap: segment {segment} starts at {found}, log ends at {expected}"
  )]
  LogGap {
    segment: u64,
    found: LogIndex,
    expected: LogIndex,
  },

  #[error(
    "truncating a torn tail to {would_truncate_to} would discard entries up \
     to {commit_floor}, which are committed"
  )]
  CommittedEntryLost {
    commit_floor: LogIndex,
    would_truncate_to: LogIndex,
  },

  #[error(
    "refusing to truncate from {from}: entries up to {floor} are committed"
  )]
  TruncateBelowCommitted { from: LogIndex, floor: LogIndex },

  #[error("refusing to truncate from {from}: the log starts at {first_index}")]
  TruncateBelowFloor {
    from: LogIndex,
    first_index: LogIndex,
  },

  #[error("index {index} was compacted away; the log starts at {first_index}")]
  IndexCompacted {
    index: LogIndex,
    first_index: LogIndex,
  },
}

impl StorageError {
  pub fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
    StorageError::Io {
      path: path.into(),
      source,
    }
  }

  pub fn codec(what: impl Into<String>, source: serde_json::Error) -> Self {
    StorageError::Codec {
      what: what.into(),
      source,
    }
  }
}
