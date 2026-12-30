use std::{
  collections::{HashMap, HashSet},
  time::Instant,
};

use crate::{
  raft::role::NodeRole,
  storage::HardState,
  types::{LogIndex, NodeId, Term},
};

#[derive(Debug)]
pub struct NodeState {
  // Stable
  pub node_id: NodeId,
  pub current_term: Term,
  pub voted_for: Option<NodeId>,

  // Transient
  pub commit_index: LogIndex,
  pub current_role: NodeRole,
  pub current_leader: Option<NodeId>,
  pub votes_received: HashSet<NodeId>,
  pub sent_index: HashMap<NodeId, LogIndex>,
  pub match_index: HashMap<NodeId, LogIndex>,
  /// When the current leader last reached us.
  pub leader_contact: Option<Instant>,
  /// As leader, when each follower last answered us.
  pub follower_contact: HashMap<NodeId, Instant>,
}

impl NodeState {
  /// Recover after a crash or restart.
  pub fn recover(node_id: NodeId, hard_state: HardState) -> Self {
    Self {
      node_id,
      current_term: hard_state.current_term,
      voted_for: hard_state.voted_for,
      commit_index: LogIndex::ZERO,
      current_role: NodeRole::Follower,
      current_leader: None,
      votes_received: HashSet::new(),
      sent_index: HashMap::new(),
      match_index: HashMap::new(),
      leader_contact: None,
      follower_contact: HashMap::new(),
    }
  }

  /// On the very first boot of the node.
  pub fn initialize(node_id: NodeId) -> Self {
    Self::recover(node_id, HardState::default())
  }

  pub fn hard_state(&self) -> HardState {
    HardState {
      current_term: self.current_term,
      voted_for: self.voted_for,
    }
  }

  pub fn is_leader(&self) -> bool {
    self.current_role == NodeRole::Leader
  }

  pub fn acks_for(&self, index: LogIndex, nodes: &HashSet<NodeId>) -> usize {
    nodes
      .iter()
      .filter(|node| {
        self
          .match_index
          .get(node)
          .copied()
          .unwrap_or(LogIndex::ZERO)
          >= index
      })
      .count()
  }
}
