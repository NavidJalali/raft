use clusterfuck::{
  http::routes::StatusResponse, raft::role::NodeRole, types::LogIndex,
};
use serde::Serialize;

use crate::process::{DiskUsage, ProcessState};

#[derive(Clone)]
pub struct Observed {
  pub id: u32,
  pub process: ProcessState,
  pub exit: Option<String>,
  pub disk: DiskUsage,
  /// Kept after the node stops answering.
  pub status: Option<StatusResponse>,
  /// Whether `status` came from the latest poll.
  pub fresh: bool,
  pub seen_ms_ago: Option<u64>,
}

#[derive(Serialize)]
pub struct ClusterView {
  pub term: Option<u64>,
  pub leader: Option<u32>,
  pub commit_index: Option<u64>,
  pub nodes: Vec<NodeView>,
}

#[derive(Serialize)]
pub struct NodeView {
  pub id: u32,
  pub process: ProcessState,
  pub exit: Option<String>,
  pub disk: DiskUsage,
  pub status: Option<StatusResponse>,
  pub fresh: bool,
  pub seen_ms_ago: Option<u64>,
  pub lag: Option<u64>,
  pub stale_leader: bool,
}

fn claims_leadership(node: &Observed) -> bool {
  node.fresh
    && node.status.as_ref().is_some_and(|status| {
      status.node.role == NodeRole::Leader && !status.node.halted
    })
}

/// After a partition two nodes can both claim to lead. The higher term wins.
pub fn leader(nodes: &[Observed]) -> Option<&Observed> {
  nodes
    .iter()
    .filter(|node| claims_leadership(node))
    .max_by_key(|node| node.status.as_ref().map(|status| status.node.term))
}

fn lag(leader: &Observed, node: &Observed) -> Option<u64> {
  let leading = &leader.status.as_ref()?.node;
  if leader.id == node.id {
    return Some(0);
  }
  let acknowledged = leading
    .peers
    .iter()
    .find(|peer| peer.node_id.0 == node.id)?
    .match_index?;
  let own = node.status.as_ref().filter(|_| node.fresh);
  let own = own.map(|status| status.node.last_log_index);
  // A new leader starts everyone at zero, which only an empty log confirms.
  if acknowledged == LogIndex::ZERO && own != Some(LogIndex::ZERO) {
    return None;
  }
  // The leader never lowers `match_index`, so it misses a wiped log.
  let reached = own.map_or(acknowledged, |own| own.min(acknowledged));
  Some(leading.last_log_index.distance_from(reached))
}

pub fn cluster_view(nodes: &[Observed]) -> ClusterView {
  let leader = leader(nodes);
  let leading = leader.and_then(|node| node.status.as_ref());
  ClusterView {
    term: leading.map(|status| status.node.term.0),
    leader: leader.map(|node| node.id),
    commit_index: leading.map(|status| status.node.commit_index.0),
    nodes: nodes
      .iter()
      .map(|node| NodeView {
        id: node.id,
        process: node.process,
        exit: node.exit.clone(),
        disk: node.disk,
        status: node.status.clone(),
        fresh: node.fresh,
        seen_ms_ago: node.seen_ms_ago,
        lag: leader.and_then(|leader| lag(leader, node)),
        stale_leader: claims_leadership(node)
          && leader.is_some_and(|leader| leader.id != node.id),
      })
      .collect(),
  }
}

/// What changed for one node between two polls.
pub fn changes(
  id: u32,
  before: Option<&StatusResponse>,
  after: &StatusResponse,
) -> Vec<String> {
  let after = &after.node;
  let before = before.map(|status| &status.node);
  let mut events = Vec::new();
  let role_or_term_changed =
    before.is_none_or(|b| b.role != after.role || b.term != after.term);
  if role_or_term_changed {
    let term = after.term.0;
    match after.role {
      NodeRole::Leader => {
        events.push(format!("node {id} became leader (term {term})"));
      }
      NodeRole::PreCandidate => {
        events.push(format!("node {id} lost its leader (term {term})"));
      }
      NodeRole::Candidate => {
        events
          .push(format!("node {id} is standing for election (term {term})"));
      }
      NodeRole::Follower => {
        if before.is_some_and(|b| b.role == NodeRole::Leader) {
          events.push(format!("node {id} stepped down (term {term})"));
        }
      }
    }
  }
  if after.halted && !before.is_some_and(|b| b.halted) {
    events.push(format!("node {id} halted on a storage failure"));
  }
  events
}

#[cfg(test)]
mod tests {
  use super::*;
  use clusterfuck::{
    raft::status::{NodeStatus, PeerProgress},
    types::{NodeId, Term},
  };

  fn node(id: u32, role: NodeRole, term: u64, last: u64) -> Observed {
    Observed {
      id,
      process: ProcessState::Running,
      exit: None,
      disk: DiskUsage::default(),
      status: Some(StatusResponse {
        node: NodeStatus {
          node_id: NodeId(id),
          role,
          term: Term(term),
          voted_for: None,
          leader: None,
          first_log_index: LogIndex(1),
          last_log_index: LogIndex(last),
          last_log_term: Term(term),
          commit_index: LogIndex(last),
          halted: false,
          peers: Default::default(),
        },
        applied_index: LogIndex(last),
      }),
      fresh: true,
      seen_ms_ago: Some(0),
    }
  }

  fn acknowledge(leader: &mut Observed, id: u32, index: u64) {
    let progress = PeerProgress {
      node_id: NodeId(id),
      match_index: Some(LogIndex(index)),
      sent_index: None,
    };
    let status = leader.status.as_mut().unwrap();
    status.node.peers.push(progress);
  }

  #[test]
  fn the_higher_term_is_the_leader_and_the_other_is_stale() {
    let view = cluster_view(&[
      node(1, NodeRole::Leader, 3, 5),
      node(2, NodeRole::Leader, 4, 5),
    ]);
    assert_eq!((view.leader, view.term), (Some(2), Some(4)));
    assert!(view.nodes[0].stale_leader);
    assert!(!view.nodes[1].stale_leader);
  }

  #[test]
  fn a_leader_that_stopped_answering_does_not_count() {
    let mut old = node(1, NodeRole::Leader, 3, 5);
    old.fresh = false;
    assert_eq!(cluster_view(&[old]).leader, None);
  }

  #[test]
  fn a_dead_follower_keeps_falling_behind() {
    let mut leader = node(1, NodeRole::Leader, 3, 10);
    acknowledge(&mut leader, 2, 4);
    let mut follower = node(2, NodeRole::Follower, 3, 4);
    follower.fresh = false;
    assert_eq!(cluster_view(&[leader, follower]).nodes[1].lag, Some(6));
  }

  #[test]
  fn a_wiped_follower_does_not_look_caught_up() {
    let mut leader = node(1, NodeRole::Leader, 3, 10);
    acknowledge(&mut leader, 2, 10);
    let follower = node(2, NodeRole::Follower, 3, 0);
    assert_eq!(cluster_view(&[leader, follower]).nodes[1].lag, Some(10));
  }

  #[test]
  fn lag_is_unknown_before_the_first_acknowledgement() {
    let mut leader = node(1, NodeRole::Leader, 3, 10);
    let follower = node(2, NodeRole::Follower, 3, 9);
    let nodes = [leader.clone(), follower.clone()];
    assert_eq!(cluster_view(&nodes).nodes[1].lag, None);
    acknowledge(&mut leader, 2, 0);
    assert_eq!(cluster_view(&[leader, follower]).nodes[1].lag, None);
  }

  #[test]
  fn a_leaders_status_survives_the_wire() {
    let mut leader = node(1, NodeRole::Leader, 3, 10);
    acknowledge(&mut leader, 2, 4);
    let sent = leader.status.unwrap();
    let json = serde_json::to_string(&sent).unwrap();
    let received: StatusResponse = serde_json::from_str(&json).unwrap();
    assert_eq!(received.node, sent.node);
  }

  #[test]
  fn only_transitions_are_events() {
    let follower = node(1, NodeRole::Follower, 3, 1).status.unwrap();
    let leader = node(1, NodeRole::Leader, 4, 1).status.unwrap();
    assert_eq!(
      changes(1, Some(&follower), &leader),
      ["node 1 became leader (term 4)"]
    );
    assert!(changes(1, Some(&leader), &leader).is_empty());
    assert_eq!(
      changes(1, Some(&leader), &follower),
      ["node 1 stepped down (term 3)"]
    );
  }
}
