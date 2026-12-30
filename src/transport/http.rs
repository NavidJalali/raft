use std::{
  collections::{HashMap, HashSet},
  time::Duration,
};

use async_trait::async_trait;
use serde::Serialize;
use tokio::sync::mpsc::UnboundedSender;
use tracing::error;

use crate::{
  raft::message::NodeToNodeMessage,
  transport::{Transport, remote_node_ref::RemoteNodeRef},
  types::NodeId,
};

/// Peers only queue what they receive, so an answer is quick. Has to stay well
/// below the election timeout.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone)]
pub struct HttpTransport<A: Clone + Eq> {
  pub nodes:
    HashMap<NodeId, (RemoteNodeRef, UnboundedSender<NodeToNodeMessage<A>>)>,
}

impl<A: Clone + Eq + Serialize + Send + Sync + 'static> HttpTransport<A> {
  pub fn new(refs: HashMap<NodeId, RemoteNodeRef>) -> Self {
    Self::with_timeout(refs, REQUEST_TIMEOUT)
  }

  pub fn with_timeout(
    refs: HashMap<NodeId, RemoteNodeRef>,
    timeout: Duration,
  ) -> Self {
    let http_client = reqwest::Client::builder()
      .timeout(timeout)
      .build()
      .expect("the TLS backend initializes");
    let nodes = refs
      .into_iter()
      .map(|(node_id, remote_ref)| {
        let client = http_client.clone();
        let url = remote_ref.url();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
          while let Some(message) = rx.recv().await {
            let response = client.post(&url).json(&message).send().await;
            match response {
              Ok(response) => {
                if !response.status().is_success() {
                  error!(
                    "Error sending message to {}: {}",
                    url,
                    response.status()
                  )
                }
              }
              Err(e) => {
                error!("Error sending message to {}: {}", url, e);
                // The rest was queued while we waited. Raft sends again
                // whatever still matters, so do not make the peer wait for it.
                if e.is_timeout() {
                  while rx.try_recv().is_ok() {}
                }
              }
            }
          }
        });
        (node_id, (remote_ref.clone(), tx))
      })
      .collect();
    Self { nodes }
  }
}

#[async_trait]
impl<A: Clone + Eq + Send + Sync> Transport<A> for HttpTransport<A> {
  async fn send_message(&self, node_id: NodeId, message: NodeToNodeMessage<A>) {
    match self.nodes.get(&node_id) {
      Some((_, tx)) => {
        if tx.send(message).is_err() {
          error!("Delivery task for {:?} is gone", node_id);
        }
      }
      None => {
        error!("Node {:?} not found", node_id);
      }
    }
  }

  async fn nodes(&self) -> HashSet<NodeId> {
    self.nodes.keys().cloned().collect()
  }

  async fn majority(&self) -> usize {
    self.nodes.len() / 2 + 1
  }

  async fn node_ref(&self, node_id: NodeId) -> Option<RemoteNodeRef> {
    self
      .nodes
      .get(&node_id)
      .map(|(node_ref, _)| node_ref.clone())
  }
}
