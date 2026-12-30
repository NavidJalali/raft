//! Test doubles. Storage and transport share one trace, so tests can check what
//! was synced before anything was sent.

use std::{
  collections::HashSet,
  sync::{Arc, Mutex},
};

use async_trait::async_trait;

use crate::{
  raft::message::{NodeToNodeBody, NodeToNodeMessage},
  storage::{HardState, RaftStorage, StorageError},
  transport::{Transport, remote_node_ref::RemoteNodeRef},
  types::{LogEntry, LogIndex, NodeId, Term},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
  StageHardState,
  StageAppend(usize),
  StageTruncate(LogIndex),
  Sync,
  FlushHint,
  Send(NodeId, &'static str),
}

#[derive(Clone, Default)]
pub struct Trace(Arc<Mutex<Vec<Event>>>);

impl Trace {
  pub fn new() -> Self {
    Self::default()
  }

  pub fn record(&self, event: Event) {
    self.0.lock().expect("trace mutex poisoned").push(event);
  }

  pub fn take(&self) -> Vec<Event> {
    std::mem::take(&mut *self.0.lock().expect("trace mutex poisoned"))
  }
}

pub fn message_kind<A: Clone + Eq>(
  message: &NodeToNodeMessage<A>,
) -> &'static str {
  match message.body {
    NodeToNodeBody::PreVoteRequest { .. } => "PreVoteRequest",
    NodeToNodeBody::PreVoteResponse { .. } => "PreVoteResponse",
    NodeToNodeBody::VoteRequest { .. } => "VoteRequest",
    NodeToNodeBody::VoteResponse { .. } => "VoteResponse",
    NodeToNodeBody::AppendEntriesRequest { .. } => "AppendEntriesRequest",
    NodeToNodeBody::AppendEntriesResponse { .. } => "AppendEntriesResponse",
  }
}

pub struct TraceTransport<A: Clone + Eq> {
  nodes: HashSet<NodeId>,
  majority: usize,
  trace: Trace,
  message: std::marker::PhantomData<A>,
}

impl<A: Clone + Eq> TraceTransport<A> {
  pub fn new(
    nodes: impl IntoIterator<Item = NodeId>,
    majority: usize,
    trace: Trace,
  ) -> Self {
    Self {
      nodes: nodes.into_iter().collect(),
      majority,
      trace,
      message: std::marker::PhantomData,
    }
  }
}

#[async_trait]
impl<A: Clone + Eq + Send + Sync + 'static> Transport<A> for TraceTransport<A> {
  async fn send_message(&self, node_id: NodeId, message: NodeToNodeMessage<A>) {
    self
      .trace
      .record(Event::Send(node_id, message_kind(&message)));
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

pub struct TraceStorage<S> {
  inner: S,
  trace: Trace,
  fail_write: Option<usize>,
  writes: usize,
}

impl<S> TraceStorage<S> {
  pub fn new(inner: S, trace: Trace) -> Self {
    Self {
      inner,
      trace,
      fail_write: None,
      writes: 0,
    }
  }

  pub fn failing_write(inner: S, trace: Trace, ordinal: usize) -> Self {
    Self {
      inner,
      trace,
      fail_write: Some(ordinal),
      writes: 0,
    }
  }

  fn allow_write(&mut self) -> Result<(), StorageError> {
    let ordinal = self.writes;
    self.writes += 1;
    if self.fail_write == Some(ordinal) {
      return Err(StorageError::io(
        "injected",
        std::io::Error::other("injected write failure"),
      ));
    }
    Ok(())
  }
}

impl<A: Clone + Eq, S: RaftStorage<A>> RaftStorage<A> for TraceStorage<S> {
  fn node_id(&self) -> NodeId {
    self.inner.node_id()
  }

  fn hard_state(&self) -> HardState {
    self.inner.hard_state()
  }

  fn first_index(&self) -> LogIndex {
    self.inner.first_index()
  }

  fn last_index(&self) -> LogIndex {
    self.inner.last_index()
  }

  fn last_term(&self) -> Term {
    self.inner.last_term()
  }

  fn term_at(&self, index: LogIndex) -> Option<Term> {
    self.inner.term_at(index)
  }

  fn entry_at(
    &self,
    index: LogIndex,
  ) -> Result<Option<LogEntry<A>>, StorageError> {
    self.inner.entry_at(index)
  }

  fn entries_from(
    &self,
    from: LogIndex,
    max_entries: usize,
    max_bytes: u64,
  ) -> Result<Vec<LogEntry<A>>, StorageError> {
    self.inner.entries_from(from, max_entries, max_bytes)
  }

  fn stage_hard_state(&mut self, hard_state: HardState) {
    if hard_state != self.inner.hard_state() {
      self.trace.record(Event::StageHardState);
    }
    self.inner.stage_hard_state(hard_state);
  }

  fn stage_append(
    &mut self,
    entries: &[LogEntry<A>],
  ) -> Result<LogIndex, StorageError> {
    if !entries.is_empty() {
      self.trace.record(Event::StageAppend(entries.len()));
      self.allow_write()?;
    }
    self.inner.stage_append(entries)
  }

  fn stage_truncate_suffix(
    &mut self,
    from: LogIndex,
  ) -> Result<(), StorageError> {
    self.trace.record(Event::StageTruncate(from));
    self.allow_write()?;
    self.inner.stage_truncate_suffix(from)
  }

  fn is_dirty(&self) -> bool {
    self.inner.is_dirty()
  }

  fn sync(&mut self) -> Result<(), StorageError> {
    self.trace.record(Event::Sync);
    self.allow_write()?;
    self.inner.sync()
  }

  fn commit_floor(&self) -> LogIndex {
    self.inner.commit_floor()
  }

  fn note_commit(&mut self, index: LogIndex) {
    self.inner.note_commit(index);
  }

  fn flush_commit_hint(&mut self) -> Result<(), StorageError> {
    self.trace.record(Event::FlushHint);
    self.inner.flush_commit_hint()
  }
}
