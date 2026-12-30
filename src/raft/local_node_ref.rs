use tokio::sync::{mpsc::UnboundedSender, watch};

use crate::{
  raft::{message::Message, status::NodeStatus},
  types::NodeId,
};

/// The node has shut down or halted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeUnavailable;

impl std::fmt::Display for NodeUnavailable {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(f, "node is not accepting messages")
  }
}

impl std::error::Error for NodeUnavailable {}

#[derive(Clone, Debug)]
pub struct LocalNodeRef<A: Clone + Eq> {
  #[allow(unused)]
  pub id: NodeId,
  mailbox: UnboundedSender<Message<A>>,
  status: watch::Receiver<NodeStatus>,
}

impl<A: Clone + Eq> LocalNodeRef<A> {
  pub fn new(
    id: NodeId,
    mailbox: UnboundedSender<Message<A>>,
    status: watch::Receiver<NodeStatus>,
  ) -> Self {
    Self {
      id,
      mailbox,
      status,
    }
  }

  /// As of the last processed message. Still readable after a halt.
  pub fn status(&self) -> NodeStatus {
    self.status.borrow().clone()
  }

  pub fn offer(&self, message: Message<A>) -> Result<(), NodeUnavailable> {
    self.mailbox.send(message).map_err(|_| NodeUnavailable)
  }

  pub fn is_available(&self) -> bool {
    !self.mailbox.is_closed()
  }
}
