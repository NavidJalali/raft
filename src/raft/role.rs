use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeRole {
  Follower,
  /// Asking whether an election could succeed, without touching the term.
  PreCandidate,
  Candidate,
  Leader,
}
