use clusterfuck::{
  app::kv::KVApp,
  http::{app_state::LiveState, routes},
  raft::{config::Config, node::RaftNode},
  storage::{SegmentedStorage, log::DEFAULT_SEGMENT_TARGET_BYTES},
  transport::{http::HttpTransport, peers::parse_peers},
  types::NodeId,
  util::time_window::TimeWindow,
};
use tokio::net::TcpListener;

const DEFAULT_PEERS: &str =
  "1=localhost:8080,2=localhost:8081,3=localhost:8082";

/// Includes the causes, which `Display` leaves out.
fn error_chain(error: &dyn std::error::Error) -> String {
  let mut chain = error.to_string();
  let mut source = error.source();
  while let Some(cause) = source {
    chain.push_str(": ");
    chain.push_str(&cause.to_string());
    source = cause.source();
  }
  chain
}

#[tokio::main]
async fn main() {
  let subscriber = tracing_subscriber::fmt::Subscriber::builder()
    .with_max_level(tracing::Level::INFO)
    .finish();

  tracing::subscriber::set_global_default(subscriber)
    .expect("Failed to set tracing subscriber");

  let config = Config {
    election_time_window: TimeWindow::new(
      std::time::Duration::from_secs(5),
      std::time::Duration::from_secs(10),
    ),
    heartbeat_time_window: TimeWindow::new(
      std::time::Duration::from_secs(1),
      std::time::Duration::from_secs(2),
    ),
  };

  let peers =
    std::env::var("RAFT_PEERS").unwrap_or_else(|_| DEFAULT_PEERS.to_string());
  let peers = match parse_peers(&peers) {
    Ok(peers) => peers,
    Err(reason) => {
      tracing::error!("Invalid RAFT_PEERS: {}", reason);
      std::process::exit(2);
    }
  };
  let transport = HttpTransport::new(peers);

  let node_id = match std::env::args().nth(1).map(|arg| arg.parse::<u32>()) {
    Some(Ok(id)) => NodeId(id),
    _ => {
      tracing::error!("usage: clusterfuck <node id> [data dir]");
      std::process::exit(2);
    }
  };

  let kv_app = KVApp::new().await;

  let kv_app_sender = kv_app.sender.clone();

  let data_dir = std::env::args()
    .nth(2)
    .or_else(|| std::env::var("RAFT_DATA_DIR").ok())
    .unwrap_or_else(|| format!("data/{}", node_id.0));

  let segment_bytes = match std::env::var("RAFT_SEGMENT_BYTES") {
    Err(_) => DEFAULT_SEGMENT_TARGET_BYTES,
    Ok(value) => match value.parse::<u64>() {
      Ok(bytes) if bytes > 0 => bytes,
      _ => {
        tracing::error!("Invalid RAFT_SEGMENT_BYTES: {:?}", value);
        std::process::exit(2);
      }
    },
  };

  let storage = match SegmentedStorage::open_with_segment_target(
    &data_dir,
    node_id,
    segment_bytes,
  ) {
    Ok(storage) => storage,
    Err(error) => {
      tracing::error!("Cannot use {}: {}", data_dir, error_chain(&error));
      std::process::exit(1);
    }
  };

  let local_node_ref = match RaftNode::make(
    node_id,
    config,
    transport.clone(),
    storage,
    &kv_app,
    kv_app_sender,
  )
  .await
  {
    Ok(node) => node,
    Err(error) => {
      tracing::error!("Failed to start node: {}", error_chain(&error));
      std::process::exit(1);
    }
  };

  let state = LiveState {
    transport,
    local_node: local_node_ref,
    app: kv_app,
  };

  let router = routes::make_router(state.clone());

  let self_remote_ref = match state.transport.nodes.get(&node_id) {
    Some((node_ref, _)) => node_ref.clone(),
    None => {
      tracing::error!(
        "{:?} is not a member of the configured cluster",
        node_id
      );
      std::process::exit(2);
    }
  };
  let url = format!("{}:{}", self_remote_ref.host, self_remote_ref.port);

  let listener = match TcpListener::bind(&url).await {
    Ok(listener) => listener,
    Err(error) => {
      tracing::error!("Cannot listen on {}: {}", url, error_chain(&error));
      std::process::exit(1);
    }
  };
  if let Err(error) = axum::serve(listener, router.into_make_service()).await {
    tracing::error!("Server stopped: {}", error_chain(&error));
    std::process::exit(1);
  }
}
