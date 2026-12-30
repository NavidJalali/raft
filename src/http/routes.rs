use crate::{
  app::{command::KeyValueCommand, kv::Store, state_machine::StateMachine},
  http::app_state::AppState,
  raft::{
    message::{LocalClientToNodeMessage, Message, NodeToNodeMessage, Outcome},
    status::NodeStatus,
  },
  storage::record::MAX_RECORD_BYTES,
  transport::Transport,
  types::LogIndex,
};
use axum::{
  Json, Router,
  extract::{DefaultBodyLimit, Path, State},
  http::{HeaderMap, HeaderValue, StatusCode},
  routing::{delete, get, post},
};
use serde::{Deserialize, Serialize};
use tower_http::trace::TraceLayer;
use tracing::info;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusResponse {
  #[serde(flatten)]
  pub node: NodeStatus,
  pub applied_index: LogIndex,
}

/// Must fit the largest single log entry plus the message around it.
const MAX_RAFT_BODY_BYTES: usize = MAX_RECORD_BYTES as usize + 64 * 1024;

pub fn make_router<S: AppState<KeyValueCommand>>(state: S) -> Router {
  Router::new()
    .route("/health", get(health_handler::<S>))
    .route("/status", get(status_handler::<S>))
    .route(
      "/raft",
      post(raft_handler::<S>).layer(DefaultBodyLimit::max(MAX_RAFT_BODY_BYTES)),
    )
    .route("/store/{key}", get(get_handler::<S>))
    .route("/store/{key}", post(post_handler::<S>))
    .route("/store/{key}", delete(delete_handler::<S>))
    .with_state(state)
    .layer(TraceLayer::new_for_http())
}

async fn health_handler<S: AppState<KeyValueCommand>>(
  state: State<S>,
) -> (StatusCode, String) {
  if state.local_node().is_available() {
    (StatusCode::OK, "OK".to_string())
  } else {
    (StatusCode::SERVICE_UNAVAILABLE, "Node halted".to_string())
  }
}

async fn status_handler<S: AppState<KeyValueCommand>>(
  state: State<S>,
) -> Json<StatusResponse> {
  Json(StatusResponse {
    node: state.local_node().status(),
    applied_index: state.app().applied_index(),
  })
}

async fn raft_handler<S: AppState<KeyValueCommand>>(
  state: State<S>,
  Json(body): Json<NodeToNodeMessage<KeyValueCommand>>,
) -> (StatusCode, String) {
  let local_node_ref = state.local_node();
  info!("Received message: {:?}", body);
  match local_node_ref.offer(Message::NodeToNode(body)) {
    Ok(()) => (StatusCode::OK, "OK".to_string()),
    Err(unavailable) => {
      (StatusCode::SERVICE_UNAVAILABLE, unavailable.to_string())
    }
  }
}

async fn get_handler<S: AppState<KeyValueCommand>>(
  state: State<S>,
  Path(key): Path<String>,
) -> (StatusCode, String) {
  let app = state.app();
  match app.get(key).await {
    Some(value) => (StatusCode::OK, value),
    None => (StatusCode::NOT_FOUND, "Key not found".to_string()),
  }
}

async fn post_handler<S: AppState<KeyValueCommand>>(
  state: State<S>,
  Path(key): Path<String>,
  Json(value): Json<String>,
) -> (StatusCode, HeaderMap, String) {
  let node_ref = state.local_node();
  // make oneshot
  let (tx, rx) = tokio::sync::oneshot::channel();
  let offered = node_ref.offer(Message::LocalClientToNode(
    LocalClientToNodeMessage::Propose {
      command: KeyValueCommand::Put(key.clone(), value),
      on_commit: tx,
    },
  ));
  if let Err(unavailable) = offered {
    return (
      StatusCode::SERVICE_UNAVAILABLE,
      HeaderMap::new(),
      unavailable.to_string(),
    );
  }

  // wait for response
  match rx.await {
    Ok(Outcome::Success) => {
      (StatusCode::OK, HeaderMap::new(), "OK".to_string())
    }
    Ok(Outcome::Failure(reason)) => (
      StatusCode::INTERNAL_SERVER_ERROR,
      HeaderMap::new(),
      reason.to_string(),
    ),
    Ok(Outcome::Redirect(leader_id)) => {
      match state.transport().node_ref(leader_id).await {
        None => (
          StatusCode::INTERNAL_SERVER_ERROR,
          HeaderMap::new(),
          "Leader not found".to_string(),
        ),
        Some(leader_ref) => {
          let url = format!("{}/store/{}", leader_ref.base_url(), key);
          match HeaderValue::from_str(&url) {
            Ok(location) => {
              let mut headers = HeaderMap::new();
              headers.append("Location", location);
              (
                StatusCode::TEMPORARY_REDIRECT,
                headers,
                "Redirecting".to_string(),
              )
            }
            Err(_) => (
              StatusCode::INTERNAL_SERVER_ERROR,
              HeaderMap::new(),
              "Leader address is not a valid header".to_string(),
            ),
          }
        }
      }
    }
    Err(_) => (
      StatusCode::INTERNAL_SERVER_ERROR,
      HeaderMap::new(),
      "Failed to send message".to_string(),
    ),
  }
}

async fn delete_handler<S: AppState<KeyValueCommand>>(
  state: State<S>,
  Path(key): Path<String>,
) -> (StatusCode, HeaderMap, String) {
  let node_ref = state.local_node();
  // make oneshot
  let (tx, rx) = tokio::sync::oneshot::channel();
  let offered = node_ref.offer(Message::LocalClientToNode(
    LocalClientToNodeMessage::Propose {
      command: KeyValueCommand::Delete(key.clone()),
      on_commit: tx,
    },
  ));
  if let Err(unavailable) = offered {
    return (
      StatusCode::SERVICE_UNAVAILABLE,
      HeaderMap::new(),
      unavailable.to_string(),
    );
  }

  // wait for response
  match rx.await {
    Ok(Outcome::Success) => {
      (StatusCode::OK, HeaderMap::new(), "OK".to_string())
    }
    Ok(Outcome::Failure(reason)) => (
      StatusCode::INTERNAL_SERVER_ERROR,
      HeaderMap::new(),
      reason.to_string(),
    ),
    Ok(Outcome::Redirect(leader_id)) => {
      match state.transport().node_ref(leader_id).await {
        None => (
          StatusCode::INTERNAL_SERVER_ERROR,
          HeaderMap::new(),
          "Leader not found".to_string(),
        ),
        Some(leader_ref) => {
          let url = format!("{}/store/{}", leader_ref.base_url(), key);
          match HeaderValue::from_str(&url) {
            Ok(location) => {
              let mut headers = HeaderMap::new();
              headers.append("Location", location);
              (
                StatusCode::TEMPORARY_REDIRECT,
                headers,
                "Redirecting".to_string(),
              )
            }
            Err(_) => (
              StatusCode::INTERNAL_SERVER_ERROR,
              HeaderMap::new(),
              "Leader address is not a valid header".to_string(),
            ),
          }
        }
      }
    }
    Err(_) => (
      StatusCode::INTERNAL_SERVER_ERROR,
      HeaderMap::new(),
      "Failed to send message".to_string(),
    ),
  }
}
