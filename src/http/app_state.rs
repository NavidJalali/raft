use crate::{
  app::{
    kv::{KVApp, Store},
    state_machine::StateMachine,
  },
  raft::local_node_ref::LocalNodeRef,
  transport::{Transport, http::HttpTransport},
};

pub trait AppState<A: Clone + Eq>: Clone + Send + Sync + 'static {
  type TransportType: Transport<A> + Send + Sync;
  type App: Store + StateMachine + Clone + Send + Sync + 'static;

  fn transport(&self) -> Self::TransportType;
  fn local_node(&self) -> LocalNodeRef<A>;
  fn app(&self) -> Self::App;
}

#[derive(Clone)]
pub struct LiveState<A: Clone + Eq> {
  pub transport: HttpTransport<A>,
  pub local_node: LocalNodeRef<A>,
  pub app: KVApp,
}

impl<A: Clone + Eq + Send + Sync + 'static + std::fmt::Debug> AppState<A>
  for LiveState<A>
{
  type TransportType = HttpTransport<A>;
  type App = KVApp;

  fn transport(&self) -> HttpTransport<A> {
    self.transport.clone()
  }

  fn local_node(&self) -> LocalNodeRef<A> {
    self.local_node.clone()
  }

  fn app(&self) -> KVApp {
    self.app.clone()
  }
}
