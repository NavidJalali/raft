use std::{
  fs::File,
  io::Write,
  path::{Path, PathBuf},
};

use crate::storage::StorageError;

pub enum Checked {
  Missing,
  Corrupt(&'static str),
  Payload(Vec<u8>),
}

/// Plain `fsync` on macOS can leave data in the drive cache.
pub fn sync_file(file: &File, path: &Path) -> Result<(), StorageError> {
  #[cfg(target_os = "macos")]
  {
    use std::os::unix::io::AsRawFd;
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_FULLFSYNC) } == -1 {
      return Err(StorageError::io(path, std::io::Error::last_os_error()));
    }
    Ok(())
  }
  #[cfg(not(target_os = "macos"))]
  {
    file.sync_data().map_err(|e| StorageError::io(path, e))
  }
}

/// Needed to make creates, renames and unlinks durable.
pub fn sync_dir(path: &Path) -> Result<(), StorageError> {
  #[cfg(unix)]
  {
    let dir = File::open(path).map_err(|e| StorageError::io(path, e))?;
    dir.sync_all().map_err(|e| StorageError::io(path, e))
  }
  #[cfg(not(unix))]
  {
    let _ = path;
    Ok(())
  }
}

pub fn tmp_path(path: &Path) -> PathBuf {
  let mut name = path.as_os_str().to_os_string();
  name.push(".tmp");
  PathBuf::from(name)
}

pub fn remove_if_exists(path: &Path) -> Result<(), StorageError> {
  match std::fs::remove_file(path) {
    Ok(()) => Ok(()),
    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
    Err(e) => Err(StorageError::io(path, e)),
  }
}

pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), StorageError> {
  let tmp = tmp_path(path);
  {
    let mut file = File::create(&tmp).map_err(|e| StorageError::io(&tmp, e))?;
    file
      .write_all(bytes)
      .map_err(|e| StorageError::io(&tmp, e))?;
    sync_file(&file, &tmp)?;
  }
  std::fs::rename(&tmp, path).map_err(|e| StorageError::io(path, e))?;
  sync_dir(parent_of(path))
}

/// Stored as `crc32 || payload`.
pub fn write_checksummed(
  path: &Path,
  payload: &[u8],
) -> Result<(), StorageError> {
  let mut bytes = Vec::with_capacity(4 + payload.len());
  bytes.extend_from_slice(&crc32fast::hash(payload).to_le_bytes());
  bytes.extend_from_slice(payload);
  atomic_write(path, &bytes)
}

pub fn read_checksummed(path: &Path) -> Result<Checked, StorageError> {
  let bytes = match std::fs::read(path) {
    Ok(bytes) => bytes,
    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
      return Ok(Checked::Missing);
    }
    Err(e) => return Err(StorageError::io(path, e)),
  };

  if bytes.len() < 4 {
    return Ok(Checked::Corrupt("shorter than its checksum"));
  }

  let (checksum, payload) = bytes.split_at(4);
  let expected = u32::from_le_bytes(
    checksum.try_into().expect("split_at guarantees four bytes"),
  );
  if crc32fast::hash(payload) != expected {
    return Ok(Checked::Corrupt("checksum mismatch"));
  }

  Ok(Checked::Payload(payload.to_vec()))
}

pub fn free_space_bytes(path: &Path) -> Option<u64> {
  #[cfg(unix)]
  {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut stats) } != 0 {
      return None;
    }
    Some(stats.f_bavail as u64 * stats.f_frsize as u64)
  }
  #[cfg(not(unix))]
  {
    let _ = path;
    None
  }
}

pub fn parent_of(path: &Path) -> &Path {
  path.parent().unwrap_or(Path::new("."))
}
