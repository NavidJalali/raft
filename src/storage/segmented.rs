use std::path::{Path, PathBuf};

use serde::{Serialize, de::DeserializeOwned};
use tracing::info;

use crate::{
  storage::{
    HardState, RaftStorage, StorageError, check_truncate, fs_atomic,
    log::{DEFAULT_SEGMENT_TARGET_BYTES, SegmentedLog},
    manifest::Manifest,
    progress::Progress,
    record::EntryKind,
    segment::{SEGMENT_HEADER_BYTES, Segment},
  },
  types::{EntryData, LogEntry, LogIndex, NodeId, Term},
};

pub struct SegmentedStorage {
  node_id: NodeId,
  data_dir: PathBuf,
  log: SegmentedLog,
  durable_hard_state: HardState,
  pending_hard_state: HardState,
  commit_floor: LogIndex,
  commit_hint_dirty: bool,
}

impl SegmentedStorage {
  pub fn open(
    data_dir: impl Into<PathBuf>,
    node_id: NodeId,
  ) -> Result<Self, StorageError> {
    Self::open_with_segment_target(
      data_dir,
      node_id,
      DEFAULT_SEGMENT_TARGET_BYTES,
    )
  }

  pub fn open_with_segment_target(
    data_dir: impl Into<PathBuf>,
    node_id: NodeId,
    segment_target_bytes: u64,
  ) -> Result<Self, StorageError> {
    let data_dir: PathBuf = data_dir.into();
    let log_dir = data_dir.join("log");
    std::fs::create_dir_all(&log_dir)
      .map_err(|e| StorageError::io(&log_dir, e))?;

    // Left by a crash before the rename.
    for name in ["manifest", "state", "progress"] {
      fs_atomic::remove_if_exists(&fs_atomic::tmp_path(&data_dir.join(name)))?;
    }

    let manifest_path = data_dir.join("manifest");
    let manifest = match Manifest::load(&manifest_path)? {
      Some(manifest) => {
        if manifest.node_id != node_id {
          return Err(StorageError::NodeIdMismatch {
            stored: manifest.node_id,
            configured: node_id,
          });
        }
        manifest
      }
      None => {
        // Records without a manifest: we cannot tell which segments are valid.
        if any_segment_has_records(&log_dir)? {
          return Err(StorageError::MissingManifest { path: data_dir });
        }
        for path in segment_paths(&log_dir)? {
          fs_atomic::remove_if_exists(&path)?;
        }
        info!("Initializing a fresh data directory at {:?}", data_dir);
        SegmentedLog::initialize(
          &log_dir,
          &manifest_path,
          Manifest::new(node_id, Vec::new()),
        )?;
        Manifest::load(&manifest_path)?.ok_or(
          StorageError::CorruptManifest {
            reason: "vanished immediately after being written",
          },
        )?
      }
    };

    for path in segment_paths(&log_dir)? {
      let named = path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(Segment::parse_file_name);
      let named = match named {
        Some(named) => named,
        None => continue,
      };
      if !manifest.segments.contains(&named.0) {
        info!(
          "Removing segment {:?}, which the manifest does not name",
          path
        );
        fs_atomic::remove_if_exists(&path)?;
      }
    }
    fs_atomic::sync_dir(&log_dir)?;

    let progress_path = data_dir.join("progress");
    let hint = Progress::load(&progress_path)?;

    let log = SegmentedLog::open(
      log_dir,
      manifest_path,
      manifest,
      hint,
      segment_target_bytes,
    )?;
    let hard_state = HardState::load(&data_dir.join("state"))?;

    // The hint can be ahead of the log we actually have.
    let commit_floor = hint.min(log.last_index());

    if let Some(free) = fs_atomic::free_space_bytes(&data_dir) {
      info!(
        "{} has {} MiB free; the log does not shrink until compaction exists",
        data_dir.display(),
        free / (1024 * 1024)
      );
    }

    Ok(Self {
      node_id,
      data_dir,
      log,
      durable_hard_state: hard_state,
      pending_hard_state: hard_state,
      commit_floor,
      commit_hint_dirty: false,
    })
  }

  pub fn segment_count(&self) -> usize {
    self.log.segment_count()
  }

  fn state_path(&self) -> PathBuf {
    self.data_dir.join("state")
  }

  fn progress_path(&self) -> PathBuf {
    self.data_dir.join("progress")
  }
}

impl<A> RaftStorage<A> for SegmentedStorage
where
  A: Clone + Eq + Serialize + DeserializeOwned + Send + 'static,
{
  fn node_id(&self) -> NodeId {
    self.node_id
  }

  fn hard_state(&self) -> HardState {
    self.pending_hard_state
  }

  fn first_index(&self) -> LogIndex {
    self.log.first_index()
  }

  fn last_index(&self) -> LogIndex {
    self.log.last_index()
  }

  fn last_term(&self) -> Term {
    self.log.last_term()
  }

  fn term_at(&self, index: LogIndex) -> Option<Term> {
    self.log.term_at(index)
  }

  fn entry_at(
    &self,
    index: LogIndex,
  ) -> Result<Option<LogEntry<A>>, StorageError> {
    let Some(record) = self.log.record_at(index)? else {
      return Ok(None);
    };
    let data = match record.kind {
      EntryKind::Noop => EntryData::Noop,
      EntryKind::Data => {
        let command = serde_json::from_slice(&record.payload).map_err(|e| {
          StorageError::codec(format!("record at index {}", index), e)
        })?;
        EntryData::Command(command)
      }
    };
    let term = record.term;
    Ok(Some(LogEntry { data, term }))
  }

  fn entries_from(
    &self,
    from: LogIndex,
    max_entries: usize,
    max_bytes: u64,
  ) -> Result<Vec<LogEntry<A>>, StorageError> {
    if from < self.log.first_index() {
      return Err(StorageError::IndexCompacted {
        index: from,
        first_index: self.log.first_index(),
      });
    }

    let mut entries = Vec::new();
    let mut bytes = 0;
    for index in LogIndex::range_inclusive(from, self.log.last_index()) {
      if entries.len() == max_entries {
        break;
      }
      bytes += self.log.payload_len(index).unwrap_or(0);
      if bytes > max_bytes && !entries.is_empty() {
        break;
      }
      match RaftStorage::<A>::entry_at(self, index)? {
        Some(entry) => entries.push(entry),
        None => break,
      }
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
    let mut encoded = Vec::with_capacity(entries.len());
    for entry in entries {
      let kind = match entry.data {
        EntryData::Command(_) => EntryKind::Data,
        EntryData::Noop => EntryKind::Noop,
      };
      let payload = entry
        .data
        .payload()
        .map_err(|e| StorageError::codec("log entry", e))?;
      encoded.push((entry.term, kind, payload));
    }
    self.log.append(encoded)
  }

  fn stage_truncate_suffix(
    &mut self,
    from: LogIndex,
  ) -> Result<(), StorageError> {
    check_truncate(from, self.log.first_index(), self.commit_floor)?;
    self.log.truncate_from(from)
  }

  fn is_dirty(&self) -> bool {
    self.log.is_dirty() || self.pending_hard_state != self.durable_hard_state
  }

  fn sync(&mut self) -> Result<(), StorageError> {
    // Hard state goes first, so we never hold entries from a term we forgot.
    if self.pending_hard_state != self.durable_hard_state {
      self.pending_hard_state.store(&self.state_path())?;
      self.durable_hard_state = self.pending_hard_state;
    }
    self.log.sync()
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
    if !self.commit_hint_dirty {
      return Ok(());
    }
    Progress::store(&self.progress_path(), self.commit_floor)?;
    self.commit_hint_dirty = false;
    Ok(())
  }
}

fn segment_paths(log_dir: &Path) -> Result<Vec<PathBuf>, StorageError> {
  let mut paths = Vec::new();
  for entry in
    std::fs::read_dir(log_dir).map_err(|e| StorageError::io(log_dir, e))?
  {
    let entry = entry.map_err(|e| StorageError::io(log_dir, e))?;
    let path = entry.path();
    let is_segment = path
      .file_name()
      .and_then(|name| name.to_str())
      .and_then(Segment::parse_file_name)
      .is_some();
    if is_segment {
      paths.push(path);
    }
  }
  paths.sort();
  Ok(paths)
}

fn any_segment_has_records(log_dir: &Path) -> Result<bool, StorageError> {
  for path in segment_paths(log_dir)? {
    let len = std::fs::metadata(&path)
      .map_err(|e| StorageError::io(&path, e))?
      .len();
    if len > SEGMENT_HEADER_BYTES {
      return Ok(true);
    }
  }
  Ok(false)
}
