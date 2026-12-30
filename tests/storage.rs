use clusterfuck::{
  storage::{
    HardState, MemStorage, RaftStorage, SegmentedStorage, StorageError,
    hard_state, manifest::Manifest, progress::Progress,
    segment::SEGMENT_HEADER_BYTES,
  },
  types::{EntryData, LogEntry, LogIndex, NodeId, Term},
};
use std::path::{Path, PathBuf};

const SEGMENT_TARGET: u64 = 512;

fn entry(term: u64, data: &str) -> LogEntry<String> {
  LogEntry {
    data: EntryData::Command(data.to_string()),
    term: Term(term),
  }
}

fn open(dir: &Path) -> Result<SegmentedStorage, StorageError> {
  SegmentedStorage::open_with_segment_target(dir, NodeId(1), SEGMENT_TARGET)
}

fn store(dir: &Path) -> SegmentedStorage {
  open(dir).expect("open should succeed")
}

fn all(storage: &SegmentedStorage) -> Vec<LogEntry<String>> {
  RaftStorage::<String>::entries_from(
    storage,
    LogIndex::FIRST,
    usize::MAX,
    u64::MAX,
  )
  .expect("entries should be readable")
}

fn append(storage: &mut SegmentedStorage, entries: &[LogEntry<String>]) {
  RaftStorage::<String>::stage_append(storage, entries).expect("append");
}

fn sync(storage: &mut SegmentedStorage) {
  RaftStorage::<String>::sync(storage).expect("sync");
}

fn seeded(dir: &Path, count: u64) -> Vec<LogEntry<String>> {
  let mut storage = store(dir);
  let mut written = Vec::new();
  for i in 1..=count {
    let payload = "x".repeat((i % 37) as usize + 1);
    let entry = entry(i / 10 + 1, &payload);
    append(&mut storage, std::slice::from_ref(&entry));
    sync(&mut storage);
    written.push(entry);
  }
  assert!(
    storage.segment_count() >= 3,
    "expected several segments, got {}",
    storage.segment_count()
  );
  written
}

fn segment_files(dir: &Path) -> Vec<PathBuf> {
  let mut paths: Vec<PathBuf> = std::fs::read_dir(dir.join("log"))
    .expect("log dir")
    .map(|e| e.expect("entry").path())
    .collect();
  paths.sort();
  paths
}

fn copy_dir(from: &Path, to: &Path) {
  std::fs::create_dir_all(to.join("log")).expect("mkdir");
  for entry in std::fs::read_dir(from).expect("read_dir") {
    let entry = entry.expect("entry");
    if entry.path().is_dir() {
      continue;
    }
    std::fs::copy(entry.path(), to.join(entry.file_name())).expect("copy");
  }
  for path in segment_files(from) {
    std::fs::copy(&path, to.join("log").join(path.file_name().expect("name")))
      .expect("copy");
  }
}

#[test]
fn a_fresh_directory_initializes_and_round_trips() {
  let dir = tempfile::tempdir().expect("temp dir");
  {
    let mut storage = store(dir.path());
    assert_eq!(RaftStorage::<String>::last_index(&storage), LogIndex::ZERO);
    assert_eq!(
      RaftStorage::<String>::first_index(&storage),
      LogIndex::FIRST
    );
    assert_eq!(RaftStorage::<String>::last_term(&storage), Term::zero());

    append(&mut storage, &[entry(1, "a"), entry(1, "b")]);
    assert_eq!(RaftStorage::<String>::last_index(&storage), LogIndex(2));
    sync(&mut storage);
  }

  let storage = store(dir.path());
  assert_eq!(all(&storage), vec![entry(1, "a"), entry(1, "b")]);
  assert_eq!(RaftStorage::<String>::last_term(&storage), Term(1));
  assert_eq!(
    RaftStorage::<String>::term_at(&storage, LogIndex(2)),
    Some(Term(1))
  );
  assert_eq!(RaftStorage::<String>::term_at(&storage, LogIndex(3)), None);
}

#[test]
fn a_crash_partway_through_initializing_is_not_fatal() {
  let dir = tempfile::tempdir().expect("temp dir");
  store(dir.path());
  std::fs::remove_file(dir.path().join("manifest")).expect("rm manifest");

  let storage = store(dir.path());
  assert_eq!(RaftStorage::<String>::last_index(&storage), LogIndex::ZERO);
}

#[test]
fn segments_with_records_but_no_manifest_are_refused() {
  let dir = tempfile::tempdir().expect("temp dir");
  {
    let mut storage = store(dir.path());
    append(&mut storage, &[entry(1, "a")]);
    sync(&mut storage);
  }
  std::fs::remove_file(dir.path().join("manifest")).expect("rm manifest");

  assert!(matches!(
    open(dir.path()),
    Err(StorageError::MissingManifest { .. })
  ));
}

#[test]
fn another_nodes_data_directory_is_refused() {
  let dir = tempfile::tempdir().expect("temp dir");
  store(dir.path());

  assert!(matches!(
    SegmentedStorage::open(dir.path(), NodeId(2)),
    Err(StorageError::NodeIdMismatch {
      stored: NodeId(1),
      configured: NodeId(2)
    })
  ));
}

#[test]
fn hard_state_survives_and_is_synced_before_the_log() {
  let dir = tempfile::tempdir().expect("temp dir");
  {
    let mut storage = store(dir.path());
    RaftStorage::<String>::stage_hard_state(
      &mut storage,
      HardState {
        current_term: Term(4),
        voted_for: Some(NodeId(3)),
      },
    );
    assert!(RaftStorage::<String>::is_dirty(&storage));
    sync(&mut storage);
    assert!(!RaftStorage::<String>::is_dirty(&storage));
  }

  let storage = store(dir.path());
  assert_eq!(
    RaftStorage::<String>::hard_state(&storage),
    HardState {
      current_term: Term(4),
      voted_for: Some(NodeId(3))
    }
  );
}

#[test]
fn staging_the_durable_value_leaves_nothing_dirty() {
  let dir = tempfile::tempdir().expect("temp dir");
  let mut storage = store(dir.path());
  let state = HardState {
    current_term: Term(4),
    voted_for: None,
  };
  RaftStorage::<String>::stage_hard_state(&mut storage, state);
  sync(&mut storage);

  RaftStorage::<String>::stage_hard_state(&mut storage, state);
  assert!(!RaftStorage::<String>::is_dirty(&storage));

  RaftStorage::<String>::stage_hard_state(
    &mut storage,
    HardState {
      current_term: Term(5),
      voted_for: None,
    },
  );
  assert!(RaftStorage::<String>::is_dirty(&storage));
  RaftStorage::<String>::stage_hard_state(&mut storage, state);
  assert!(!RaftStorage::<String>::is_dirty(&storage));
}

#[test]
fn a_stray_temporary_is_removed_and_the_renamed_value_wins() {
  let dir = tempfile::tempdir().expect("temp dir");
  {
    let mut storage = store(dir.path());
    RaftStorage::<String>::stage_hard_state(
      &mut storage,
      HardState {
        current_term: Term(1),
        voted_for: None,
      },
    );
    sync(&mut storage);
  }

  let tmp = dir.path().join("state.tmp");
  hard_state::HardState {
    current_term: Term(9),
    voted_for: None,
  }
  .store(&tmp)
  .expect("store");

  let storage = store(dir.path());
  assert_eq!(
    RaftStorage::<String>::hard_state(&storage).current_term,
    Term(1)
  );
  assert!(!tmp.exists());
}

#[test]
fn a_corrupt_hard_state_is_refused_rather_than_reset() {
  let dir = tempfile::tempdir().expect("temp dir");
  {
    let mut storage = store(dir.path());
    RaftStorage::<String>::stage_hard_state(
      &mut storage,
      HardState {
        current_term: Term(7),
        voted_for: Some(NodeId(2)),
      },
    );
    sync(&mut storage);
  }

  let path = dir.path().join("state");
  let mut bytes = std::fs::read(&path).expect("read");
  let last = bytes.len() - 2;
  bytes[last] ^= 0xff;
  std::fs::write(&path, &bytes).expect("write");

  assert!(matches!(
    open(dir.path()),
    Err(StorageError::CorruptHardState { .. })
  ));
}

#[test]
fn truncation_refuses_to_cross_the_commit_floor() {
  let dir = tempfile::tempdir().expect("temp dir");
  let mut storage = store(dir.path());
  append(&mut storage, &[entry(1, "a"), entry(1, "b"), entry(1, "c")]);
  sync(&mut storage);
  RaftStorage::<String>::note_commit(&mut storage, LogIndex(2));

  assert!(matches!(
    RaftStorage::<String>::stage_truncate_suffix(&mut storage, LogIndex(2)),
    Err(StorageError::TruncateBelowCommitted {
      from: LogIndex(2),
      floor: LogIndex(2)
    })
  ));
  assert!(matches!(
    RaftStorage::<String>::stage_truncate_suffix(&mut storage, LogIndex(1)),
    Err(StorageError::TruncateBelowCommitted { .. })
  ));
  assert!(matches!(
    RaftStorage::<String>::stage_truncate_suffix(&mut storage, LogIndex::ZERO),
    Err(StorageError::TruncateBelowFloor { .. })
  ));

  RaftStorage::<String>::stage_truncate_suffix(&mut storage, LogIndex(3))
    .expect("truncate above the floor");
  assert_eq!(all(&storage), vec![entry(1, "a"), entry(1, "b")]);
}

#[test]
fn truncation_boundaries() {
  let dir = tempfile::tempdir().expect("temp dir");
  let written = seeded(dir.path(), 60);
  let mut storage = store(dir.path());

  RaftStorage::<String>::stage_truncate_suffix(&mut storage, LogIndex(61))
    .expect("no-op");
  assert_eq!(all(&storage).len(), 60);

  RaftStorage::<String>::stage_truncate_suffix(&mut storage, LogIndex(12))
    .expect("truncate");
  sync(&mut storage);
  assert_eq!(all(&storage), written[..11].to_vec());

  append(&mut storage, &[entry(9, "after")]);
  sync(&mut storage);
  assert_eq!(RaftStorage::<String>::last_index(&storage), LogIndex(12));
  drop(storage);

  let storage = store(dir.path());
  let mut expected = written[..11].to_vec();
  expected.push(entry(9, "after"));
  assert_eq!(all(&storage), expected);
}

#[test]
fn reads_outside_the_log_are_distinguishable_from_reads_inside_it() {
  let dir = tempfile::tempdir().expect("temp dir");
  let mut storage = store(dir.path());
  append(&mut storage, &[entry(1, "a")]);
  sync(&mut storage);

  assert_eq!(
    RaftStorage::<String>::entries_from(
      &storage,
      LogIndex(2),
      usize::MAX,
      u64::MAX
    )
    .expect("past the end is empty, not an error"),
    vec![]
  );
  assert!(matches!(
    RaftStorage::<String>::entries_from(
      &storage,
      LogIndex::ZERO,
      usize::MAX,
      u64::MAX
    ),
    Err(StorageError::IndexCompacted { .. })
  ));
  assert_eq!(
    RaftStorage::<String>::entry_at(&storage, LogIndex(2)).expect("readable"),
    None
  );
}

fn batch_lengths<S: RaftStorage<String>>(
  storage: &S,
  from: u64,
  max_bytes: u64,
) -> Vec<usize> {
  storage
    .entries_from(LogIndex(from), usize::MAX, max_bytes)
    .expect("entries should be readable")
    .iter()
    .map(|entry| match &entry.data {
      EntryData::Command(command) => command.len(),
      EntryData::Noop => 0,
    })
    .collect()
}

fn assert_honours_the_byte_cap<S: RaftStorage<String>>(mut storage: S) {
  // Encoded as JSON strings, so two bytes longer: 10, 10, 100, 10.
  for len in [8, 8, 98, 8] {
    storage
      .stage_append(&[entry(1, &"x".repeat(len))])
      .expect("append");
  }
  assert_eq!(batch_lengths(&storage, 1, 19), [8]);
  assert_eq!(batch_lengths(&storage, 1, 20), [8, 8]);
  assert_eq!(batch_lengths(&storage, 1, 119), [8, 8]);
  assert_eq!(batch_lengths(&storage, 1, 120), [8, 8, 98]);
  assert_eq!(batch_lengths(&storage, 3, 50), [98]);
  assert_eq!(batch_lengths(&storage, 5, 50), [0; 0]);
}

#[test]
fn entries_from_honours_the_byte_cap() {
  let dir = tempfile::tempdir().expect("temp dir");
  assert_honours_the_byte_cap(store(dir.path()));
  assert_honours_the_byte_cap(MemStorage::new(NodeId(1)));
}

#[test]
fn entries_from_honours_the_batch_cap() {
  let dir = tempfile::tempdir().expect("temp dir");
  seeded(dir.path(), 40);
  let storage = store(dir.path());

  let batch =
    RaftStorage::<String>::entries_from(&storage, LogIndex(5), 7, u64::MAX)
      .expect("read");
  assert_eq!(batch.len(), 7);
  assert_eq!(
    batch,
    RaftStorage::<String>::entries_from(
      &storage,
      LogIndex(5),
      usize::MAX,
      u64::MAX
    )
    .expect("read")[..7]
      .to_vec()
  );
}

#[test]
fn a_commit_hint_above_the_log_is_clamped() {
  let dir = tempfile::tempdir().expect("temp dir");
  {
    let mut storage = store(dir.path());
    append(&mut storage, &[entry(1, "a"), entry(1, "b")]);
    sync(&mut storage);
    RaftStorage::<String>::note_commit(&mut storage, LogIndex(2));
    RaftStorage::<String>::flush_commit_hint(&mut storage).expect("flush");
  }

  for path in segment_files(dir.path()) {
    std::fs::remove_file(path).expect("rm segment");
  }
  std::fs::remove_file(dir.path().join("manifest")).expect("rm manifest");

  let storage = store(dir.path());
  assert_eq!(RaftStorage::<String>::last_index(&storage), LogIndex::ZERO);
  assert_eq!(
    RaftStorage::<String>::commit_floor(&storage),
    LogIndex::ZERO,
    "a hint above the log would refuse every future truncation"
  );
}

#[test]
fn an_unnamed_segment_from_an_interrupted_rotation_is_discarded() {
  let dir = tempfile::tempdir().expect("temp dir");
  seeded(dir.path(), 30);

  // As left by a crash during rotation.
  let orphan = dir.path().join("log").join(format!("{:0>20}.seg", 99999));
  std::fs::copy(&segment_files(dir.path())[0], &orphan).expect("copy");
  assert!(orphan.exists());

  let storage = store(dir.path());
  assert_eq!(all(&storage).len(), 30);
  assert!(!orphan.exists(), "the unnamed segment should be gone");
}

#[test]
fn an_interrupted_truncation_leaves_no_trace() {
  let dir = tempfile::tempdir().expect("temp dir");
  seeded(dir.path(), 60);

  // As left by a crash during truncation.
  let path = dir.path().join("manifest");
  let manifest = Manifest::load(&path).expect("load").expect("present");
  let mut dropped = manifest.clone();
  let removed = dropped.segments.pop().expect("more than one segment");
  dropped.store(&path).expect("store");

  let storage = store(dir.path());
  assert_eq!(
    RaftStorage::<String>::last_index(&storage),
    LogIndex(removed - 1)
  );
  assert!(
    !dir
      .path()
      .join("log")
      .join(format!("{:0>20}.seg", removed))
      .exists()
  );
}

#[test]
fn a_manifest_gap_is_refused() {
  let dir = tempfile::tempdir().expect("temp dir");
  seeded(dir.path(), 60);

  let path = dir.path().join("manifest");
  let mut manifest = Manifest::load(&path).expect("load").expect("present");
  assert!(manifest.segments.len() >= 3);
  manifest.segments.remove(1);
  manifest.store(&path).expect("store");

  assert!(matches!(open(dir.path()), Err(StorageError::LogGap { .. })));
}

#[test]
fn truncating_the_active_segment_at_every_offset_recovers_the_last_record() {
  let source = tempfile::tempdir().expect("temp dir");
  let written = seeded(source.path(), 120);
  let active = segment_files(source.path())
    .last()
    .expect("at least one segment")
    .clone();
  let active_name = active.file_name().expect("name").to_owned();
  let full = std::fs::metadata(&active).expect("metadata").len();

  for cut in 0..=full {
    let target = tempfile::tempdir().expect("temp dir");
    copy_dir(source.path(), target.path());
    let copied = target.path().join("log").join(&active_name);
    let file = std::fs::OpenOptions::new()
      .write(true)
      .open(&copied)
      .expect("open");
    file.set_len(cut).expect("truncate");
    drop(file);

    let storage = match open(target.path()) {
      Ok(storage) => storage,
      Err(error) => {
        panic!("cut at {} of {} failed to open: {}", cut, full, error)
      }
    };

    let recovered = all(&storage);
    assert_eq!(
      recovered,
      written[..recovered.len()].to_vec(),
      "cut at {} recovered something other than a prefix",
      cut
    );
    assert_eq!(
      RaftStorage::<String>::last_index(&storage),
      LogIndex(recovered.len() as u64)
    );

    let after = std::fs::metadata(&copied).expect("metadata").len();
    assert!(after <= cut.max(SEGMENT_HEADER_BYTES));

    let mut storage = storage;
    append(&mut storage, &[entry(99, "next")]);
    sync(&mut storage);
    let expected = LogIndex(recovered.len() as u64 + 1);
    assert_eq!(RaftStorage::<String>::last_index(&storage), expected);
    drop(storage);
    assert_eq!(
      RaftStorage::<String>::last_index(&store(target.path())),
      expected
    );
  }
}

#[test]
fn flipping_a_bit_in_the_active_segment_never_yields_a_wrong_entry() {
  let source = tempfile::tempdir().expect("temp dir");
  let written = seeded(source.path(), 60);
  let active = segment_files(source.path())
    .last()
    .expect("a segment")
    .clone();
  let active_name = active.file_name().expect("name").to_owned();
  let full = std::fs::metadata(&active).expect("metadata").len();

  for byte in 0..full {
    let target = tempfile::tempdir().expect("temp dir");
    copy_dir(source.path(), target.path());
    let copied = target.path().join("log").join(&active_name);
    let mut bytes = std::fs::read(&copied).expect("read");
    bytes[byte as usize] ^= 0x80;
    std::fs::write(&copied, &bytes).expect("write");

    match open(target.path()) {
      Err(_) => {}
      Ok(storage) => {
        let recovered = all(&storage);
        assert_eq!(
          recovered,
          written[..recovered.len()].to_vec(),
          "flipping byte {} produced an entry that was never written",
          byte
        );
      }
    }
  }
}

#[test]
fn damage_with_valid_records_after_it_is_not_treated_as_a_torn_tail() {
  let source = tempfile::tempdir().expect("temp dir");
  seeded(source.path(), 60);
  let active = segment_files(source.path())
    .last()
    .expect("a segment")
    .clone();
  let active_name = active.file_name().expect("name").to_owned();

  let target = tempfile::tempdir().expect("temp dir");
  copy_dir(source.path(), target.path());
  let copied = target.path().join("log").join(&active_name);
  let mut bytes = std::fs::read(&copied).expect("read");

  let payload_start = SEGMENT_HEADER_BYTES as usize + 28;
  bytes[payload_start] ^= 0xff;
  std::fs::write(&copied, &bytes).expect("write");

  assert!(matches!(
    open(target.path()),
    Err(StorageError::CorruptRecord {
      reason: "valid records follow the damage, so this is not a torn tail",
      ..
    })
  ));
}

#[test]
fn damage_in_a_sealed_segment_is_never_truncated_away() {
  let source = tempfile::tempdir().expect("temp dir");
  seeded(source.path(), 120);
  let files = segment_files(source.path());
  let sealed = files[0].clone();
  let sealed_name = sealed.file_name().expect("name").to_owned();
  let full = std::fs::metadata(&sealed).expect("metadata").len();

  for cut in (SEGMENT_HEADER_BYTES..full).step_by(7) {
    let target = tempfile::tempdir().expect("temp dir");
    copy_dir(source.path(), target.path());
    let copied = target.path().join("log").join(&sealed_name);
    let file = std::fs::OpenOptions::new()
      .write(true)
      .open(&copied)
      .expect("open");
    file.set_len(cut).expect("truncate");
    drop(file);

    match open(target.path()) {
      Err(StorageError::CorruptRecord { .. })
      | Err(StorageError::LogGap { .. }) => {}
      Err(other) => {
        panic!("cut at {} gave an unexpected error: {}", cut, other)
      }
      Ok(storage) => panic!(
        "cut at {} was silently accepted with {} entries",
        cut,
        all(&storage).len()
      ),
    }
  }
}

#[test]
fn a_tear_that_would_discard_committed_entries_is_refused() {
  let dir = tempfile::tempdir().expect("temp dir");
  let written = seeded(dir.path(), 60);
  {
    let mut storage = store(dir.path());
    RaftStorage::<String>::note_commit(&mut storage, LogIndex(60));
    RaftStorage::<String>::flush_commit_hint(&mut storage).expect("flush");
  }
  assert_eq!(written.len(), 60);

  let active = segment_files(dir.path()).last().expect("a segment").clone();
  let full = std::fs::metadata(&active).expect("metadata").len();
  let file = std::fs::OpenOptions::new()
    .write(true)
    .open(&active)
    .expect("open");
  file.set_len(SEGMENT_HEADER_BYTES + 3).expect("truncate");
  drop(file);
  assert!(full > SEGMENT_HEADER_BYTES + 3);

  assert!(matches!(
    open(dir.path()),
    Err(StorageError::CommittedEntryLost { .. })
  ));
}

#[test]
fn what_was_synced_survives_and_an_unsynced_tail_is_recoverable() {
  let dir = tempfile::tempdir().expect("temp dir");
  let synced_len;
  let active;
  {
    let mut storage = store(dir.path());
    append(&mut storage, &[entry(1, "a"), entry(1, "b")]);
    sync(&mut storage);
    active = segment_files(dir.path()).last().expect("a segment").clone();
    synced_len = std::fs::metadata(&active).expect("metadata").len();

    append(&mut storage, &[entry(2, "c")]);
  }

  assert_eq!(all(&store(dir.path())).len(), 3);

  let file = std::fs::OpenOptions::new()
    .write(true)
    .open(&active)
    .expect("open");
  file.set_len(synced_len).expect("truncate");
  drop(file);

  assert_eq!(all(&store(dir.path())), vec![entry(1, "a"), entry(1, "b")]);
}

#[test]
fn a_random_script_agrees_with_a_vec_and_survives_reopening() {
  use rand::{RngExt, SeedableRng, rngs::StdRng};

  for seed in 0..40u64 {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut rng = StdRng::seed_from_u64(seed);
    let mut storage = store(dir.path());
    let mut model: Vec<LogEntry<String>> = Vec::new();
    let mut floor = LogIndex::ZERO;
    let mut term = 1u64;

    for step in 0..60 {
      match rng.random_range(0..10) {
        0..=5 => {
          let count = rng.random_range(1..4);
          let batch: Vec<LogEntry<String>> = (0..count)
            .map(|n| {
              entry(term, &format!("s{}-{}-{}", seed, step, n).repeat(3))
            })
            .collect();
          append(&mut storage, &batch);
          model.extend(batch);
        }
        6 => {
          term += 1;
          RaftStorage::<String>::stage_hard_state(
            &mut storage,
            HardState {
              current_term: Term(term),
              voted_for: None,
            },
          );
        }
        7 => {
          let last = LogIndex(model.len() as u64);
          if last > floor {
            let from = LogIndex(rng.random_range(floor.0 + 1..=last.0));
            RaftStorage::<String>::stage_truncate_suffix(&mut storage, from)
              .expect("above the floor");
            model.truncate(from.0 as usize - 1);
          }
        }
        8 => {
          let last = LogIndex(model.len() as u64);
          if last > floor {
            floor = LogIndex(rng.random_range(floor.0..=last.0));
            RaftStorage::<String>::note_commit(&mut storage, floor);
          }
        }
        _ => {
          sync(&mut storage);
          RaftStorage::<String>::flush_commit_hint(&mut storage)
            .expect("flush");
        }
      }

      assert_eq!(all(&storage), model, "seed {} step {}", seed, step);
      assert_eq!(
        RaftStorage::<String>::last_index(&storage),
        LogIndex(model.len() as u64),
        "seed {} step {}",
        seed,
        step
      );
      for (offset, entry) in model.iter().enumerate() {
        let index = LogIndex(offset as u64 + 1);
        assert_eq!(
          RaftStorage::<String>::term_at(&storage, index),
          Some(entry.term),
          "seed {} step {} index {}",
          seed,
          step,
          index
        );
      }
      assert_eq!(
        RaftStorage::<String>::term_at(
          &storage,
          LogIndex(model.len() as u64 + 1)
        ),
        None
      );
    }

    drop(storage);

    assert_eq!(all(&store(dir.path())), model, "seed {} after reopen", seed);
  }
}

#[test]
fn the_in_memory_double_agrees_with_the_real_thing() {
  use clusterfuck::storage::MemStorage;
  use rand::{RngExt, SeedableRng, rngs::StdRng};

  for seed in 100..120u64 {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut rng = StdRng::seed_from_u64(seed);
    let mut real = store(dir.path());
    let mut mem: MemStorage<String> = MemStorage::new(NodeId(1));

    for step in 0..40 {
      match rng.random_range(0..8) {
        0..=4 => {
          let batch = vec![entry(1, &format!("{}-{}", seed, step))];
          let a = RaftStorage::<String>::stage_append(&mut real, &batch);
          let b = RaftStorage::<String>::stage_append(&mut mem, &batch);
          assert_eq!(a.expect("real"), b.expect("mem"));
        }
        5 => {
          let from = LogIndex(rng.random_range(0..6));
          let a = RaftStorage::<String>::stage_truncate_suffix(&mut real, from);
          let b = RaftStorage::<String>::stage_truncate_suffix(&mut mem, from);
          assert_eq!(
            error_kind(&a),
            error_kind(&b),
            "seed {} step {} truncating from {}",
            seed,
            step,
            from
          );
        }
        6 => {
          let index = LogIndex(rng.random_range(0..6));
          RaftStorage::<String>::note_commit(&mut real, index);
          RaftStorage::<String>::note_commit(&mut mem, index);
        }
        _ => {
          sync(&mut real);
          RaftStorage::<String>::sync(&mut mem).expect("mem sync");
        }
      }

      assert_eq!(
        all(&real),
        RaftStorage::<String>::entries_from(
          &mem,
          LogIndex::FIRST,
          usize::MAX,
          u64::MAX
        )
        .expect("mem read"),
        "seed {} step {}",
        seed,
        step
      );
      assert_eq!(
        RaftStorage::<String>::last_index(&real),
        RaftStorage::<String>::last_index(&mem)
      );
      assert_eq!(
        RaftStorage::<String>::commit_floor(&real),
        RaftStorage::<String>::commit_floor(&mem)
      );
      assert_eq!(
        RaftStorage::<String>::is_dirty(&real),
        RaftStorage::<String>::is_dirty(&mem)
      );
    }
  }
}

fn error_kind<T>(result: &Result<T, StorageError>) -> &'static str {
  match result {
    Ok(_) => "ok",
    Err(StorageError::TruncateBelowCommitted { .. }) => "below committed",
    Err(StorageError::TruncateBelowFloor { .. }) => "below floor",
    Err(_) => "other",
  }
}

#[test]
fn a_corrupt_commit_hint_is_ignored_because_it_is_only_a_hint() {
  let dir = tempfile::tempdir().expect("temp dir");
  {
    let mut storage = store(dir.path());
    append(&mut storage, &[entry(1, "a")]);
    sync(&mut storage);
    RaftStorage::<String>::note_commit(&mut storage, LogIndex(1));
    RaftStorage::<String>::flush_commit_hint(&mut storage).expect("flush");
  }

  let path = dir.path().join("progress");
  let mut bytes = std::fs::read(&path).expect("read");
  let last = bytes.len() - 2;
  bytes[last] ^= 0xff;
  std::fs::write(&path, &bytes).expect("write");

  let storage = store(dir.path());
  assert_eq!(
    RaftStorage::<String>::commit_floor(&storage),
    LogIndex::ZERO
  );
  assert_eq!(all(&storage), vec![entry(1, "a")]);
}

#[test]
fn the_hint_is_never_written_by_note_commit_alone() {
  let dir = tempfile::tempdir().expect("temp dir");
  let mut storage = store(dir.path());
  append(&mut storage, &[entry(1, "a")]);
  sync(&mut storage);
  RaftStorage::<String>::note_commit(&mut storage, LogIndex(1));

  assert!(
    !dir.path().join("progress").exists(),
    "note_commit must not touch the disk; it is called on the reply path"
  );
  assert!(
    !RaftStorage::<String>::is_dirty(&storage),
    "the commit hint is not a durability dependency of any message"
  );

  RaftStorage::<String>::flush_commit_hint(&mut storage).expect("flush");
  assert_eq!(
    Progress::load(&dir.path().join("progress")).expect("load"),
    LogIndex(1)
  );
}

#[test]
fn a_noop_survives_reopening_between_commands() {
  let dir = tempfile::tempdir().expect("temp dir");
  let noop = LogEntry {
    data: EntryData::Noop,
    term: Term(2),
  };
  let entries = vec![entry(1, "a"), noop.clone(), entry(2, "b"), noop];
  let mut storage = store(dir.path());
  append(&mut storage, &entries);
  sync(&mut storage);
  drop(storage);

  let storage = store(dir.path());
  assert_eq!(all(&storage), entries);
  assert_eq!(RaftStorage::<String>::last_term(&storage), Term(2));
}
