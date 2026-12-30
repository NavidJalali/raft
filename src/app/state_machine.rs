use crate::types::{EntryData, LogIndex};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Apply<A> {
  pub index: LogIndex,
  pub data: EntryData<A>,
}

pub trait StateMachine {
  /// Highest index reflected in the state. `ZERO` if nothing survives a restart.
  ///
  /// The same entry can be delivered more than once, so skip indices you have
  /// already applied.
  fn applied_index(&self) -> LogIndex;
}
