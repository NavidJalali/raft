use serde::Serialize;

use crate::{
  storage::{HardState, RaftStorage, StorageError, check_truncate},
  types::{LogEntry, LogIndex, NodeId, Term},
};

/// In-memory storage for tests.
pub struct MemStorage<A: Clone + Eq> {
  node_id: NodeId,
  first_index: LogIndex,
  entries: Vec<LogEntry<A>>,
  synced: Vec<LogEntry<A>>,
  pending_hard_state: HardState,
  durable_hard_state: HardState,
  log_dirty: bool,
  commit_floor: LogIndex,
  commit_hint_dirty: bool,
}

impl<A: Clone + Eq> MemStorage<A> {
  pub fn new(node_id: NodeId) -> Self {
    Self::seeded(node_id, HardState::default(), Vec::new(), LogIndex::ZERO)
  }

  pub fn seeded(
    node_id: NodeId,
    hard_state: HardState,
    entries: Vec<LogEntry<A>>,
    commit_floor: LogIndex,
  ) -> Self {
    let commit_floor = commit_floor.min(LogIndex(entries.len() as u64));
    Self {
      node_id,
      first_index: LogIndex::FIRST,
      synced: entries.clone(),
      entries,
      pending_hard_state: hard_state,
      durable_hard_state: hard_state,
      log_dirty: false,
      commit_floor,
      commit_hint_dirty: false,
    }
  }

  /// Simulates a restart: unsynced writes are lost.
  pub fn reopen(&self) -> Self {
    Self::seeded(
      self.node_id,
      self.durable_hard_state,
      self.synced.clone(),
      self.commit_floor,
    )
  }

  fn slot(&self, index: LogIndex) -> Option<usize> {
    if index < self.first_index || index > self.last_index_of(&self.entries) {
      return None;
    }
    Some(index.distance_from(self.first_index) as usize)
  }

  fn last_index_of(&self, entries: &[LogEntry<A>]) -> LogIndex {
    LogIndex(self.first_index.0 + entries.len() as u64).saturating_prev()
  }
}

impl<A: Clone + Eq + Serialize + Send + 'static> RaftStorage<A>
  for MemStorage<A>
{
  fn node_id(&self) -> NodeId {
    self.node_id
  }

  fn hard_state(&self) -> HardState {
    self.pending_hard_state
  }

  fn first_index(&self) -> LogIndex {
    self.first_index
  }

  fn last_index(&self) -> LogIndex {
    self.last_index_of(&self.entries)
  }

  fn last_term(&self) -> Term {
    self
      .entries
      .last()
      .map(|entry| entry.term)
      .unwrap_or(Term::zero())
  }

  fn term_at(&self, index: LogIndex) -> Option<Term> {
    self.slot(index).map(|slot| self.entries[slot].term)
  }

  fn entry_at(
    &self,
    index: LogIndex,
  ) -> Result<Option<LogEntry<A>>, StorageError> {
    if index < self.first_index {
      return Err(StorageError::IndexCompacted {
        index,
        first_index: self.first_index,
      });
    }
    Ok(self.slot(index).map(|slot| self.entries[slot].clone()))
  }

  fn entries_from(
    &self,
    from: LogIndex,
    max_entries: usize,
    max_bytes: u64,
  ) -> Result<Vec<LogEntry<A>>, StorageError> {
    if from < self.first_index {
      return Err(StorageError::IndexCompacted {
        index: from,
        first_index: self.first_index,
      });
    }
    let Some(slot) = self.slot(from) else {
      return Ok(Vec::new());
    };

    let mut entries = Vec::new();
    let mut bytes = 0;
    for entry in self.entries[slot..].iter().take(max_entries) {
      let payload = entry
        .data
        .payload()
        .map_err(|e| StorageError::codec("log entry", e))?;
      bytes += payload.len() as u64;
      if bytes > max_bytes && !entries.is_empty() {
        break;
      }
      entries.push(entry.clone());
    }
    Ok(entries)
  }

  fn stage_hard_state(&mut self, hard_state: HardState) {
    self.pending_hard_state = hard_state;
  }

  fn stage_append(
    &mut self,
    entries: &[LogEntry<A>],
  ) -> Result<LogIndex, StorageError> {
    if !entries.is_empty() {
      self.entries.extend_from_slice(entries);
      self.log_dirty = true;
    }
    Ok(self.last_index())
  }

  fn stage_truncate_suffix(
    &mut self,
    from: LogIndex,
  ) -> Result<(), StorageError> {
    check_truncate(from, self.first_index, self.commit_floor)?;
    if from > self.last_index() {
      return Ok(());
    }
    self
      .entries
      .truncate(from.distance_from(self.first_index) as usize);
    self.log_dirty = true;
    Ok(())
  }

  fn is_dirty(&self) -> bool {
    self.log_dirty || self.pending_hard_state != self.durable_hard_state
  }

  fn sync(&mut self) -> Result<(), StorageError> {
    self.durable_hard_state = self.pending_hard_state;
    self.synced = self.entries.clone();
    self.log_dirty = false;
    Ok(())
  }

  fn commit_floor(&self) -> LogIndex {
    self.commit_floor
  }

  fn note_commit(&mut self, index: LogIndex) {
    if index > self.commit_floor {
      self.commit_floor = index;
      self.commit_hint_dirty = true;
    }
  }

  fn flush_commit_hint(&mut self) -> Result<(), StorageError> {
    self.commit_hint_dirty = false;
    Ok(())
  }
}
