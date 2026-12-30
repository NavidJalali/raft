use std::collections::HashSet;

use async_trait::async_trait;

use crate::{
  raft::message::NodeToNodeMessage, transport::remote_node_ref::RemoteNodeRef,
  types::NodeId,
};

pub mod http;
pub mod peers;
pub mod remote_node_ref;

#[async_trait]
pub trait Transport<Data: Clone + Eq> {
  async fn send_message(
    &self,
    node_id: NodeId,
    message: NodeToNodeMessage<Data>,
  );
  async fn nodes(&self) -> HashSet<NodeId>;
  async fn majority(&self) -> usize;
  async fn node_ref(&self, node_id: NodeId) -> Option<RemoteNodeRef>;
}

#[cfg(test)]
pub(crate) mod stub {
  use super::*;

  /// Has no peers and drops all sends.
  pub struct StubTransport;

  #[async_trait]
  impl<A: Clone + Eq + Send + Sync + 'static> Transport<A> for StubTransport {
    async fn send_message(
      &self,
      _node_id: NodeId,
      _message: NodeToNodeMessage<A>,
    ) {
    }
    async fn nodes(&self) -> HashSet<NodeId> {
      HashSet::new()
    }
    async fn majority(&self) -> usize {
      1
    }
    async fn node_ref(&self, _node_id: NodeId) -> Option<RemoteNodeRef> {
      None
    }
  }
}

#[cfg(test)]
pub(crate) mod recording {
  use super::*;
  use std::sync::{Arc, Mutex};

  pub type Sent<A> = Vec<(NodeId, NodeToNodeMessage<A>)>;

  /// Records sends instead of delivering them.
  pub struct RecordingTransport<A: Clone + Eq> {
    nodes: HashSet<NodeId>,
    majority: usize,
    sent: Arc<Mutex<Sent<A>>>,
  }

  impl<A: Clone + Eq> RecordingTransport<A> {
    pub fn new(
      nodes: impl IntoIterator<Item = NodeId>,
      majority: usize,
    ) -> Self {
      Self {
        nodes: nodes.into_iter().collect(),
        majority,
        sent: Arc::new(Mutex::new(Vec::new())),
      }
    }

    pub fn take_sent(&self) -> Sent<A> {
      std::mem::take(
        &mut *self
          .sent
          .lock()
          .expect("recording transport mutex poisoned"),
      )
    }
  }

  #[async_trait]
  impl<A: Clone + Eq + Send + Sync + 'static> Transport<A>
    for RecordingTransport<A>
  {
    async fn send_message(
      &self,
      node_id: NodeId,
      message: NodeToNodeMessage<A>,
    ) {
      self
        .sent
        .lock()
        .expect("recording transport mutex poisoned")
        .push((node_id, message));
    }
    async fn nodes(&self) -> HashSet<NodeId> {
      self.nodes.clone()
    }
    async fn majority(&self) -> usize {
      self.majority
    }
    async fn node_ref(&self, _node_id: NodeId) -> Option<RemoteNodeRef> {
      None
    }
  }
}
