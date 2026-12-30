use std::path::Path;

use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::{
  storage::{
    StorageError,
    fs_atomic::{self, Checked},
  },
  types::LogIndex,
};

/// Lower bound on the commit index, used to replay after a restart. Safe to
/// lose.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Progress {
  pub commit_index: LogIndex,
}

impl Progress {
  pub fn load(path: &Path) -> Result<LogIndex, StorageError> {
    let payload = match fs_atomic::read_checksummed(path)? {
      Checked::Missing => return Ok(LogIndex::ZERO),
      Checked::Corrupt(reason) => {
        warn!(
          "Ignoring unreadable commit hint ({}); the state machine will warm up from the leader instead",
          reason
        );
        return Ok(LogIndex::ZERO);
      }
      Checked::Payload(payload) => payload,
    };

    match serde_json::from_slice::<Progress>(&payload) {
      Ok(progress) => Ok(progress.commit_index),
      Err(_) => {
        warn!("Ignoring unparseable commit hint");
        Ok(LogIndex::ZERO)
      }
    }
  }

  pub fn store(
    path: &Path,
    commit_index: LogIndex,
  ) -> Result<(), StorageError> {
    let payload = serde_json::to_vec(&Progress { commit_index })
      .map_err(|e| StorageError::codec("commit hint", e))?;
    fs_atomic::write_checksummed(path, &payload)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn round_trips() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("progress");
    Progress::store(&path, LogIndex(12)).expect("store");
    assert_eq!(Progress::load(&path).expect("load"), LogIndex(12));
  }

  #[test]
  fn damage_is_ignored_because_the_value_is_only_a_hint() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("progress");
    Progress::store(&path, LogIndex(12)).expect("store");

    let mut bytes = std::fs::read(&path).expect("read");
    let last = bytes.len() - 2;
    bytes[last] ^= 0xff;
    std::fs::write(&path, &bytes).expect("write");

    assert_eq!(Progress::load(&path).expect("load"), LogIndex::ZERO);
  }
}
