//! On-disk format: `docs/storage-format.md`.

pub mod error;
pub mod fs_atomic;
pub mod hard_state;
pub mod log;
pub mod manifest;
pub mod memory;
pub mod progress;
pub mod record;
pub mod segment;
pub mod segmented;

pub use error::StorageError;
pub use hard_state::HardState;
pub use memory::MemStorage;
pub use segmented::SegmentedStorage;

use crate::types::{LogEntry, LogIndex, NodeId, Term};

/// Writes are not durable until `sync`.
pub trait RaftStorage<A: Clone + Eq>: Send + 'static {
  fn node_id(&self) -> NodeId;

  fn hard_state(&self) -> HardState;

  fn first_index(&self) -> LogIndex;
  fn last_index(&self) -> LogIndex;
  fn last_term(&self) -> Term;
  fn term_at(&self, index: LogIndex) -> Option<Term>;
  fn entry_at(
    &self,
    index: LogIndex,
  ) -> Result<Option<LogEntry<A>>, StorageError>;
  /// `max_bytes` counts encoded payloads. The first entry is returned even if
  /// it is larger, or an oversized entry could never be sent.
  fn entries_from(
    &self,
    from: LogIndex,
    max_entries: usize,
    max_bytes: u64,
  ) -> Result<Vec<LogEntry<A>>, StorageError>;

  fn stage_hard_state(&mut self, hard_state: HardState);
  fn stage_append(
    &mut self,
    entries: &[LogEntry<A>],
  ) -> Result<LogIndex, StorageError>;
  fn stage_truncate_suffix(
    &mut self,
    from: LogIndex,
  ) -> Result<(), StorageError>;

  /// Ignores the commit floor.
  fn is_dirty(&self) -> bool;
  fn sync(&mut self) -> Result<(), StorageError>;

  /// The log cannot be truncated at or below this.
  fn commit_floor(&self) -> LogIndex;
  fn note_commit(&mut self, index: LogIndex);
  /// Never call this on the way to a reply.
  fn flush_commit_hint(&mut self) -> Result<(), StorageError>;
}

pub(crate) fn check_truncate(
  from: LogIndex,
  first_index: LogIndex,
  floor: LogIndex,
) -> Result<(), StorageError> {
  if from == LogIndex::ZERO || from < first_index {
    return Err(StorageError::TruncateBelowFloor { from, first_index });
  }
  if from <= floor {
    return Err(StorageError::TruncateBelowCommitted { from, floor });
  }
  Ok(())
}
