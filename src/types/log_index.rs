use serde::{Deserialize, Serialize};

/// 1-based position in the log. No `Add`/`Sub`, so indices and counts do not
/// get mixed up.
#[derive(
  Debug,
  Hash,
  PartialEq,
  Eq,
  PartialOrd,
  Ord,
  Copy,
  Clone,
  Serialize,
  Deserialize,
)]
#[serde(transparent)]
pub struct LogIndex(pub u64);

impl LogIndex {
  pub const ZERO: LogIndex = LogIndex(0);
  pub const FIRST: LogIndex = LogIndex(1);

  pub fn next(self) -> LogIndex {
    LogIndex(self.0 + 1)
  }

  pub fn prev(self) -> Option<LogIndex> {
    self.0.checked_sub(1).map(LogIndex)
  }

  pub fn saturating_prev(self) -> LogIndex {
    LogIndex(self.0.saturating_sub(1))
  }

  /// Zero if `other` is ahead.
  pub fn distance_from(self, other: LogIndex) -> u64 {
    self.0.saturating_sub(other.0)
  }

  pub fn range_inclusive(
    from: LogIndex,
    to: LogIndex,
  ) -> impl Iterator<Item = LogIndex> {
    (from.0..=to.0).map(LogIndex)
  }

  pub fn range_from(from: LogIndex) -> impl Iterator<Item = LogIndex> {
    (from.0..).map(LogIndex)
  }
}

impl std::fmt::Display for LogIndex {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(f, "{}", self.0)
  }
}
