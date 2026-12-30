use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::{
  storage::{
    StorageError,
    fs_atomic::{self, Checked},
    segment::FORMAT_VERSION,
  },
  types::{LogIndex, NodeId, Term},
};

/// Lists the segments that make up the log. Other segment files are garbage.
///
/// The snapshot fields are unused until compaction exists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
  pub version: u32,
  pub node_id: NodeId,
  pub segments: Vec<u64>,
  pub snapshot_last_index: LogIndex,
  pub snapshot_last_term: Term,
}

impl Manifest {
  pub fn new(node_id: NodeId, segments: Vec<u64>) -> Self {
    Self {
      version: FORMAT_VERSION,
      node_id,
      segments,
      snapshot_last_index: LogIndex::ZERO,
      snapshot_last_term: Term::zero(),
    }
  }

  pub fn load(path: &Path) -> Result<Option<Self>, StorageError> {
    let payload = match fs_atomic::read_checksummed(path)? {
      Checked::Missing => return Ok(None),
      Checked::Corrupt(reason) => {
        return Err(StorageError::CorruptManifest { reason });
      }
      Checked::Payload(payload) => payload,
    };

    let manifest: Manifest = serde_json::from_slice(&payload)
      .map_err(|_| StorageError::CorruptManifest { reason: "not json" })?;

    if manifest.version != FORMAT_VERSION {
      return Err(StorageError::UnsupportedVersion {
        found: manifest.version,
        expected: FORMAT_VERSION,
      });
    }

    Ok(Some(manifest))
  }

  pub fn store(&self, path: &Path) -> Result<(), StorageError> {
    let payload = serde_json::to_vec(self)
      .map_err(|e| StorageError::codec("manifest", e))?;
    fs_atomic::write_checksummed(path, &payload)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn round_trips() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("manifest");
    let manifest = Manifest::new(NodeId(3), vec![1, 512]);
    manifest.store(&path).expect("store");

    assert_eq!(Manifest::load(&path).expect("load"), Some(manifest));
  }

  #[test]
  fn absent_is_not_an_error() {
    let dir = tempfile::tempdir().expect("temp dir");
    assert_eq!(
      Manifest::load(&dir.path().join("manifest")).expect("load"),
      None
    );
  }

  #[test]
  fn damage_is_an_error_rather_than_a_reset() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("manifest");
    Manifest::new(NodeId(1), vec![1])
      .store(&path)
      .expect("store");

    let mut bytes = std::fs::read(&path).expect("read");
    let last = bytes.len() - 2;
    bytes[last] ^= 0xff;
    std::fs::write(&path, &bytes).expect("write");

    assert!(matches!(
      Manifest::load(&path),
      Err(StorageError::CorruptManifest { .. })
    ));
  }
}
