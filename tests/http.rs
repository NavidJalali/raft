use std::collections::HashMap;

use clusterfuck::{
  app::{command::KeyValueCommand, kv::KVApp},
  http::{app_state::LiveState, routes::make_router},
  raft::{
    local_node_ref::LocalNodeRef,
    message::{Message, NodeToNodeBody, NodeToNodeMessage},
    role::NodeRole,
    status::NodeStatus,
  },
  transport::http::HttpTransport,
  types::{EntryData, LogEntry, LogIndex, NodeId, Term},
};
use reqwest::StatusCode;
use tokio::sync::{
  mpsc::{UnboundedReceiver, unbounded_channel},
  watch,
};

const STORE_BODY_LIMIT: usize = 2 * 1024 * 1024;

fn status() -> NodeStatus {
  NodeStatus {
    node_id: NodeId(1),
    role: NodeRole::Follower,
    term: Term(4),
    voted_for: Some(NodeId(2)),
    leader: Some(NodeId(2)),
    first_log_index: LogIndex(1),
    last_log_index: LogIndex(9),
    last_log_term: Term(3),
    commit_index: LogIndex(8),
    halted: false,
    peers: Default::default(),
  }
}

async fn serve() -> (String, UnboundedReceiver<Message<KeyValueCommand>>) {
  let (mailbox_tx, mailbox_rx) = unbounded_channel();
  let router = make_router(LiveState {
    transport: HttpTransport::new(HashMap::new()),
    local_node: LocalNodeRef::new(
      NodeId(1),
      mailbox_tx,
      watch::channel(status()).1,
    ),
    app: KVApp::new().await,
  });
  let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
    .await
    .expect("bind");
  let url = format!("http://{}", listener.local_addr().expect("address"));
  tokio::spawn(async move { axum::serve(listener, router).await });
  (url, mailbox_rx)
}

fn append_request(value_len: usize) -> NodeToNodeMessage<KeyValueCommand> {
  NodeToNodeMessage {
    from: NodeId(2),
    term: Term(1),
    body: NodeToNodeBody::AppendEntriesRequest {
      prev_log_index: LogIndex::ZERO,
      prev_log_term: Term(0),
      leader_commit_index: LogIndex::ZERO,
      entries: vec![LogEntry {
        data: EntryData::Command(KeyValueCommand::Put(
          "k".repeat(1024),
          "v".repeat(value_len),
        )),
        term: Term(1),
      }],
    },
  }
}

async fn post_status<T: serde::Serialize>(url: String, body: &T) -> StatusCode {
  reqwest::Client::new()
    .post(url)
    .json(body)
    .send()
    .await
    .expect("response")
    .status()
}

#[tokio::test]
async fn raft_accepts_the_largest_value_a_client_can_store() {
  let (url, mut mailbox) = serve().await;
  let request = append_request(STORE_BODY_LIMIT - 2);
  let status = post_status(format!("{url}/raft"), &request).await;
  assert_eq!(status, StatusCode::OK);
  assert!(matches!(mailbox.try_recv(), Ok(Message::NodeToNode(_))));
}

#[tokio::test]
async fn store_still_rejects_values_over_its_own_limit() {
  let (url, mut mailbox) = serve().await;
  let value = "v".repeat(STORE_BODY_LIMIT - 1);
  let status = post_status(format!("{url}/store/k"), &value).await;
  assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
  assert!(mailbox.try_recv().is_err());
}

#[tokio::test]
async fn status_reports_the_node_and_the_state_machine() {
  let (url, _mailbox) = serve().await;
  let body: serde_json::Value = reqwest::get(format!("{url}/status"))
    .await
    .expect("response")
    .json()
    .await
    .expect("json");
  assert_eq!(body["role"], "Follower");
  assert_eq!(body["term"], 4);
  assert_eq!(body["leader"], 2);
  assert_eq!(body["last_log_index"], 9);
  assert_eq!(body["applied_index"], 0);
}

#[tokio::test]
async fn a_silent_peer_costs_one_timeout_and_no_backlog() {
  use clusterfuck::transport::{Transport, remote_node_ref::RemoteNodeRef};
  use std::time::Duration;

  let (term_tx, mut terms) = unbounded_channel();
  let peer = axum::Router::new().route(
    "/raft",
    axum::routing::post(
      move |axum::Json(message): axum::Json<
        NodeToNodeMessage<KeyValueCommand>,
      >| async move {
        term_tx.send(message.term.0).expect("test is running");
        if message.term == Term(1) {
          std::future::pending::<()>().await;
        }
      },
    ),
  );
  let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
    .await
    .expect("bind");
  let port = listener.local_addr().expect("address").port();
  tokio::spawn(async move { axum::serve(listener, peer).await });

  let peer_ref = RemoteNodeRef::new(NodeId(2), "127.0.0.1".to_string(), port);
  let transport = HttpTransport::with_timeout(
    HashMap::from([(NodeId(2), peer_ref)]),
    Duration::from_millis(300),
  );
  let send = async |term| {
    let mut message = append_request(1);
    message.term = Term(term);
    transport.send_message(NodeId(2), message).await;
  };

  send(1).await;
  assert_eq!(terms.recv().await, Some(1));
  for term in 2..50 {
    send(term).await;
  }
  tokio::time::sleep(Duration::from_millis(600)).await;
  send(50).await;

  let next = tokio::time::timeout(Duration::from_secs(2), terms.recv()).await;
  assert_eq!(next.expect("the peer is reachable again"), Some(50));
}
