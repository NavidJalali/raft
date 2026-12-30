use std::{
  fs::{File, OpenOptions},
  io::{self, Read, Seek, SeekFrom},
  path::{Path, PathBuf},
  process::Stdio,
};

use serde::{Deserialize, Serialize};
use tokio::process::{Child, Command};

use crate::layout;

const TAIL_BYTES: u64 = 256 * 1024;
const TAIL_LINES: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessState {
  Running,
  Paused,
  Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WipeScope {
  /// Keeps `state`, so the node cannot vote twice in a term.
  Log,
  Everything,
}

pub struct NodeProcess {
  id: u32,
  root: PathBuf,
  binary: PathBuf,
  child: Option<Child>,
  paused: bool,
  /// Set when the node exits without being told to.
  pub exit: Option<String>,
}

impl NodeProcess {
  pub fn new(id: u32, root: PathBuf, binary: PathBuf) -> Self {
    Self {
      id,
      root,
      binary,
      child: None,
      paused: false,
      exit: None,
    }
  }

  pub fn state(&self) -> ProcessState {
    match (&self.child, self.paused) {
      (None, _) => ProcessState::Stopped,
      (Some(_), true) => ProcessState::Paused,
      (Some(_), false) => ProcessState::Running,
    }
  }

  pub fn start(&mut self) -> Result<(), String> {
    if self.child.is_some() {
      return Err("already running".to_string());
    }
    let output = OpenOptions::new()
      .create(true)
      .append(true)
      .open(layout::log_file(&self.root, self.id))
      .map_err(|e| format!("cannot open the log file: {e}"))?;
    let errors = output.try_clone().map_err(|e| e.to_string())?;
    let child = Command::new(&self.binary)
      .arg(self.id.to_string())
      .arg(layout::node_dir(&self.root, self.id))
      .env("RAFT_PEERS", layout::peers_for(self.id))
      .env("RAFT_SEGMENT_BYTES", layout::SEGMENT_BYTES.to_string())
      .env("NO_COLOR", "1")
      .stdin(Stdio::null())
      .stdout(output)
      .stderr(errors)
      .kill_on_drop(true)
      .spawn()
      .map_err(|e| format!("cannot run {}: {e}", self.binary.display()))?;
    self.child = Some(child);
    self.paused = false;
    self.exit = None;
    Ok(())
  }

  /// SIGKILL, which also works on a paused process.
  pub async fn kill(&mut self) -> Result<(), String> {
    let child = self.child.as_mut().ok_or("not running")?;
    child.kill().await.map_err(|e| e.to_string())?;
    self.child = None;
    self.paused = false;
    Ok(())
  }

  pub fn pause(&mut self) -> Result<(), String> {
    self.signal(libc::SIGSTOP)?;
    self.paused = true;
    Ok(())
  }

  pub fn resume(&mut self) -> Result<(), String> {
    self.signal(libc::SIGCONT)?;
    self.paused = false;
    Ok(())
  }

  fn signal(&self, signal: libc::c_int) -> Result<(), String> {
    let pid = self
      .child
      .as_ref()
      .and_then(|child| child.id())
      .ok_or("not running")?;
    // SAFETY: plain syscall. The child is not reaped yet, so the pid is ours.
    if unsafe { libc::kill(pid as libc::pid_t, signal) } != 0 {
      return Err(io::Error::last_os_error().to_string());
    }
    Ok(())
  }

  /// Returns the reason if the process has exited by itself since last time.
  pub fn poll_exit(&mut self) -> Option<String> {
    let status = self.child.as_mut()?.try_wait().ok()??;
    self.child = None;
    self.paused = false;
    let last_error = self
      .tail()
      .into_iter()
      .rev()
      .find(|line| line.contains("ERROR") || line.contains("panicked"))
      .unwrap_or_default();
    let reason = format!("{status} {last_error}").trim().to_string();
    self.exit = Some(reason.clone());
    Some(reason)
  }

  pub fn wipe(&mut self, scope: WipeScope) -> Result<(), String> {
    if self.child.is_some() {
      return Err("stop the node first".to_string());
    }
    let dir = layout::node_dir(&self.root, self.id);
    let result = match scope {
      WipeScope::Log => remove_dir(&dir.join("log")).and_then(|()| {
        ignore_missing(std::fs::remove_file(dir.join("manifest")))
      }),
      WipeScope::Everything => remove_dir(&dir),
    };
    result.map_err(|e| e.to_string())?;
    self.exit = None;
    Ok(())
  }

  pub fn tail(&self) -> Vec<String> {
    read_tail(&layout::log_file(&self.root, self.id)).unwrap_or_default()
  }

  pub fn disk_usage(&self) -> DiskUsage {
    let dir = layout::node_dir(&self.root, self.id);
    let mut usage = DiskUsage::default();
    for dir in [dir.join("log"), dir] {
      let Ok(entries) = std::fs::read_dir(dir) else {
        continue;
      };
      for entry in entries.flatten() {
        let Ok(metadata) = entry.metadata() else {
          continue;
        };
        if metadata.is_file() {
          usage.bytes += metadata.len();
          let is_segment = entry.path().extension().is_some_and(|e| e == "seg");
          usage.segments += usize::from(is_segment);
        }
      }
    }
    usage
  }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct DiskUsage {
  pub segments: usize,
  pub bytes: u64,
}

fn ignore_missing(result: io::Result<()>) -> io::Result<()> {
  match result {
    Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
    other => other,
  }
}

fn remove_dir(path: &Path) -> io::Result<()> {
  ignore_missing(std::fs::remove_dir_all(path))
}

fn read_tail(path: &Path) -> io::Result<Vec<String>> {
  let mut file = File::open(path)?;
  let len = file.metadata()?.len();
  let start = len.saturating_sub(TAIL_BYTES);
  file.seek(SeekFrom::Start(start))?;
  let mut bytes = Vec::new();
  file.read_to_end(&mut bytes)?;
  let text = String::from_utf8_lossy(&bytes);
  // Starting mid-file cuts the first line in half.
  let cut = usize::from(start > 0);
  let lines: Vec<_> = text.lines().skip(cut).map(str::to_string).collect();
  Ok(lines[lines.len().saturating_sub(TAIL_LINES)..].to_vec())
}

#[cfg(test)]
mod tests {
  use super::*;

  fn stopped_node(root: &Path) -> NodeProcess {
    let dir = root.join("1");
    std::fs::create_dir_all(dir.join("log")).unwrap();
    std::fs::write(dir.join("log/00000000000000000001.seg"), [0; 40]).unwrap();
    for name in ["manifest", "state", "progress"] {
      std::fs::write(dir.join(name), [0; 10]).unwrap();
    }
    NodeProcess::new(1, root.to_path_buf(), PathBuf::from("/nonexistent"))
  }

  #[test]
  fn wiping_the_log_keeps_the_vote() {
    let root = tempfile::tempdir().unwrap();
    let mut node = stopped_node(root.path());
    node.wipe(WipeScope::Log).unwrap();
    assert!(!root.path().join("1/log").exists());
    assert!(!root.path().join("1/manifest").exists());
    assert!(root.path().join("1/state").exists());
    node.wipe(WipeScope::Log).expect("wiping twice is fine");
  }

  #[test]
  fn wiping_everything_removes_only_that_node() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("2")).unwrap();
    let mut node = stopped_node(root.path());
    node.wipe(WipeScope::Everything).unwrap();
    assert!(!root.path().join("1").exists());
    assert!(root.path().join("2").exists());
  }

  #[test]
  fn the_tail_starts_on_a_whole_line() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("1.log");
    let line = "x".repeat(1000);
    std::fs::write(&path, format!("{line}\n").repeat(400)).unwrap();
    let tail = read_tail(&path).unwrap();
    assert!(tail.len() > 200);
    assert!(tail.iter().all(|read| *read == line));
  }

  #[test]
  fn disk_usage_counts_segments_and_all_files() {
    let root = tempfile::tempdir().unwrap();
    let usage = stopped_node(root.path()).disk_usage();
    assert_eq!(
      usage,
      DiskUsage {
        segments: 1,
        bytes: 70
      }
    );
  }

  #[tokio::test]
  async fn a_running_node_cannot_be_wiped_and_its_exit_is_explained() {
    let root = tempfile::tempdir().unwrap();
    let mut node = stopped_node(root.path());
    node.binary = PathBuf::from("/bin/sleep");
    // `sleep 1 <dir>` rejects its second argument and exits by itself.
    node.start().unwrap();
    assert_eq!(
      node.wipe(WipeScope::Log).unwrap_err(),
      "stop the node first"
    );
    let mut reason = None;
    for _ in 0..200 {
      reason = node.poll_exit();
      if reason.is_some() {
        break;
      }
      tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(reason.unwrap().contains("exit status"));
    assert_eq!(node.state(), ProcessState::Stopped);
  }
}
