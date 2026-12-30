use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::{
  storage::{
    StorageError,
    fs_atomic::{self, Checked},
  },
  types::{NodeId, Term},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HardState {
  pub current_term: Term,
  pub voted_for: Option<NodeId>,
}

impl Default for HardState {
  fn default() -> Self {
    Self {
      current_term: Term::zero(),
      voted_for: None,
    }
  }
}

impl HardState {
  /// A missing file means a new node. A corrupt one is an error: resetting it
  /// could let us vote twice.
  pub fn load(path: &Path) -> Result<Self, StorageError> {
    let payload = match fs_atomic::read_checksummed(path)? {
      Checked::Missing => return Ok(Self::default()),
      Checked::Corrupt(reason) => {
        return Err(StorageError::CorruptHardState { reason });
      }
      Checked::Payload(payload) => payload,
    };

    serde_json::from_slice(&payload)
      .map_err(|_| StorageError::CorruptHardState { reason: "not json" })
  }

  pub fn store(&self, path: &Path) -> Result<(), StorageError> {
    let payload = serde_json::to_vec(self)
      .map_err(|e| StorageError::codec("hard state", e))?;
    fs_atomic::write_checksummed(path, &payload)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn round_trips() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("state");
    let state = HardState {
      current_term: Term(9),
      voted_for: Some(NodeId(2)),
    };
    state.store(&path).expect("store");
    assert_eq!(HardState::load(&path).expect("load"), state);
  }

  #[test]
  fn absent_is_a_fresh_node() {
    let dir = tempfile::tempdir().expect("temp dir");
    assert_eq!(
      HardState::load(&dir.path().join("state")).expect("load"),
      HardState::default()
    );
  }

  #[test]
  fn damage_is_refused_rather_than_reset() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("state");
    HardState {
      current_term: Term(9),
      voted_for: Some(NodeId(2)),
    }
    .store(&path)
    .expect("store");

    let mut bytes = std::fs::read(&path).expect("read");
    let last = bytes.len() - 2;
    bytes[last] ^= 0xff;
    std::fs::write(&path, &bytes).expect("write");

    assert!(matches!(
      HardState::load(&path),
      Err(StorageError::CorruptHardState { .. })
    ));
  }
}
