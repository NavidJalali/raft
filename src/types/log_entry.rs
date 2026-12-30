use serde::{Deserialize, Serialize};

use crate::types::term::Term;

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct LogEntry<T: Sized + Clone + Eq> {
  pub data: EntryData<T>,
  pub term: Term,
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub enum EntryData<T> {
  Command(T),
  /// Appended by a new leader, because entries from older terms only commit
  /// together with one from its own.
  Noop,
}

impl<T: Serialize> EntryData<T> {
  /// What storage keeps and counts. Empty for a no-op.
  pub fn payload(&self) -> serde_json::Result<Vec<u8>> {
    match self {
      EntryData::Command(command) => serde_json::to_vec(command),
      EntryData::Noop => Ok(Vec::new()),
    }
  }
}
