use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use crate::types::{LogEntry, LogIndex, NodeId, Term};

#[derive(Debug, Serialize, Deserialize)]
pub struct NodeToNodeMessage<Data: Clone + Eq> {
  pub from: NodeId,
  pub term: Term,
  pub body: NodeToNodeBody<Data>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum NodeToNodeBody<Data: Clone + Eq> {
  /// Would you vote for me in `proposed_term`? Changes nothing on either side.
  PreVoteRequest {
    proposed_term: Term,
    last_log_index: LogIndex,
    last_log_term: Term,
  },
  PreVoteResponse {
    proposed_term: Term,
    vote_granted: bool,
  },
  VoteRequest {
    last_log_index: LogIndex,
    last_log_term: Term,
  },
  VoteResponse {
    vote_granted: bool,
  },
  AppendEntriesRequest {
    /// The entry just before `entries`. `ZERO` if there is none.
    prev_log_index: LogIndex,
    prev_log_term: Term,
    leader_commit_index: LogIndex,
    entries: Vec<LogEntry<Data>>,
  },
  AppendEntriesResponse {
    result: AppendResult,
  },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AppendResult {
  Accepted { match_index: LogIndex },
  Rejected { last_log_index: LogIndex },
}

#[derive(Debug)]
pub enum NodeToSelfMessage {
  StartElection,
  Heartbeat,
  FlushProgress,
}

#[derive(Debug)]
pub enum Outcome {
  Success,
  Redirect(NodeId),
  Failure(ProposeError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProposeError {
  NoLeader,
  /// The write may still commit under the new leader.
  LeadershipLost,
  /// The write may still commit if it reached disk or another node.
  StorageFailed,
}

impl std::fmt::Display for ProposeError {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str(match self {
      ProposeError::NoLeader => "no leader is known",
      ProposeError::LeadershipLost => {
        "leadership was lost before the write committed; it may still take effect"
      }
      ProposeError::StorageFailed => {
        "node halted: durable state could not be written; the write may still take effect"
      }
    })
  }
}

impl std::error::Error for ProposeError {}

#[derive(Debug)]
pub enum LocalClientToNodeMessage<Data: Clone + Eq> {
  Propose {
    command: Data,
    on_commit: oneshot::Sender<Outcome>,
  },
}

#[derive(Debug)]
pub enum Message<Data: Clone + Eq> {
  NodeToNode(NodeToNodeMessage<Data>),
  NodeToSelf(NodeToSelfMessage),
  LocalClientToNode(LocalClientToNodeMessage<Data>),
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::types::EntryData;
  use serde_json::json;

  fn assert_wire_format(
    message: NodeToNodeMessage<String>,
    expected: serde_json::Value,
  ) {
    let encoded = serde_json::to_value(&message).expect("serializable");
    assert_eq!(encoded, expected);
    let decoded: NodeToNodeMessage<String> =
      serde_json::from_value(encoded).expect("deserializable");
    assert_eq!(serde_json::to_value(&decoded).unwrap(), expected);
  }

  #[test]
  fn append_entries_wire_format() {
    assert_wire_format(
      NodeToNodeMessage {
        from: NodeId(1),
        term: Term(2),
        body: NodeToNodeBody::AppendEntriesRequest {
          prev_log_index: LogIndex(3),
          prev_log_term: Term(1),
          leader_commit_index: LogIndex(3),
          entries: vec![
            LogEntry {
              data: EntryData::Command("x".to_string()),
              term: Term(2),
            },
            LogEntry {
              data: EntryData::Noop,
              term: Term(2),
            },
          ],
        },
      },
      json!({
        "from": 1,
        "term": 2,
        "body": {
          "type": "AppendEntriesRequest",
          "prev_log_index": 3,
          "prev_log_term": 1,
          "leader_commit_index": 3,
          "entries": [
            { "data": { "Command": "x" }, "term": 2 },
            { "data": "Noop", "term": 2 },
          ],
        },
      }),
    );
  }

  #[test]
  fn append_result_wire_format() {
    assert_wire_format(
      NodeToNodeMessage {
        from: NodeId(2),
        term: Term(2),
        body: NodeToNodeBody::AppendEntriesResponse {
          result: AppendResult::Rejected {
            last_log_index: LogIndex(3),
          },
        },
      },
      json!({
        "from": 2,
        "term": 2,
        "body": {
          "type": "AppendEntriesResponse",
          "result": { "Rejected": { "last_log_index": 3 } },
        },
      }),
    );
  }
}
