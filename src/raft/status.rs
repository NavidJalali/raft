use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::{
  raft::{node_state::NodeState, role::NodeRole},
  storage::RaftStorage,
  types::{LogIndex, NodeId, Term},
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeStatus {
  pub node_id: NodeId,
  pub role: NodeRole,
  pub term: Term,
  pub voted_for: Option<NodeId>,
  pub leader: Option<NodeId>,
  pub first_log_index: LogIndex,
  pub last_log_index: LogIndex,
  pub last_log_term: Term,
  pub commit_index: LogIndex,
  pub halted: bool,
  /// Empty unless we are leader.
  pub peers: Vec<PeerProgress>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerProgress {
  pub node_id: NodeId,
  pub match_index: Option<LogIndex>,
  pub sent_index: Option<LogIndex>,
}

impl NodeStatus {
  pub fn capture<A: Clone + Eq, S: RaftStorage<A>>(
    state: &NodeState,
    storage: &S,
    halted: bool,
  ) -> Self {
    let mut peers = Vec::new();
    if state.is_leader() {
      let known: BTreeSet<u32> = state
        .sent_index
        .keys()
        .chain(state.match_index.keys())
        .filter(|id| **id != state.node_id)
        .map(|id| id.0)
        .collect();
      peers.extend(known.into_iter().map(NodeId).map(|id| PeerProgress {
        node_id: id,
        match_index: state.match_index.get(&id).copied(),
        sent_index: state.sent_index.get(&id).copied(),
      }));
    }
    Self {
      node_id: state.node_id,
      role: state.current_role,
      term: state.current_term,
      voted_for: state.voted_for,
      leader: state.current_leader,
      first_log_index: storage.first_index(),
      last_log_index: storage.last_index(),
      last_log_term: storage.last_term(),
      commit_index: state.commit_index,
      halted,
      peers,
    }
  }
}
