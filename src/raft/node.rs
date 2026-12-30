use std::{
  collections::{HashMap, HashSet},
  time::Instant,
};

use tokio::{
  sync::{
    mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
    oneshot, watch,
  },
  task::JoinHandle,
};
use tracing::{error, info, warn};

use crate::{
  app::state_machine::{Apply, StateMachine},
  raft::{
    config::Config,
    local_node_ref::LocalNodeRef,
    message::{
      AppendResult, LocalClientToNodeMessage, Message, NodeToNodeBody,
      NodeToNodeMessage, NodeToSelfMessage, Outcome, ProposeError,
    },
    node_state::NodeState,
    role::NodeRole,
    status::NodeStatus,
  },
  storage::{RaftStorage, StorageError},
  transport::Transport,
  types::{EntryData, LogEntry, LogIndex, NodeId, Term},
};

const PROGRESS_FLUSH_INTERVAL: std::time::Duration =
  std::time::Duration::from_millis(500);

const MAX_ENTRIES_PER_APPEND: usize = 256;
const MAX_BYTES_PER_APPEND: u64 = 1024 * 1024;

enum Appended {
  Covered(LogIndex),
  /// The leader tried to overwrite committed entries.
  RefusedBelowCommit(LogIndex),
}

pub struct RaftNode<
  A: Clone + Eq + Send + Sync,
  C: Transport<A>,
  Storage: RaftStorage<A>,
> {
  transport: C,
  // `None` only while a sync is running.
  storage: Option<Storage>,
  config: Config,
  state: NodeState,
  mailbox: UnboundedReceiver<Message<A>>,
  // Sender to own mailbox.
  self_ref: UnboundedSender<Message<A>>,
  // Join Handle to the election/heartbeat timer.
  timer: tokio::task::JoinHandle<()>,
  // Separate from `timer`, which followers keep resetting.
  progress_timer: tokio::task::JoinHandle<()>,
  // Empty unless we are leader.
  on_commit_promises: HashMap<LogIndex, oneshot::Sender<Outcome>>,
  message_delivery_sender: UnboundedSender<Apply<A>>,
  status: watch::Sender<NodeStatus>,
}

impl<
  A: std::fmt::Debug + Clone + Eq + Send + Sync + 'static,
  C: Transport<A> + Send + Sync + 'static,
  Storage: RaftStorage<A>,
> RaftNode<A, C, Storage>
{
  pub async fn make<M: StateMachine>(
    node_id: NodeId,
    config: Config,
    transport: C,
    storage: Storage,
    state_machine: &M,
    message_delivery_queue: UnboundedSender<Apply<A>>,
  ) -> Result<LocalNodeRef<A>, StorageError> {
    if storage.node_id() != node_id {
      return Err(StorageError::NodeIdMismatch {
        stored: storage.node_id(),
        configured: node_id,
      });
    }

    let mut state = NodeState::recover(node_id, storage.hard_state());
    info!(
      "Recovered {:?} in {:?}, log {}..={}",
      node_id,
      state.current_term,
      storage.first_index(),
      storage.last_index()
    );

    // May be behind what was really committed, never ahead.
    let replay_to = storage.commit_floor();
    let replay_from = state_machine.applied_index().next();
    for index in LogIndex::range_inclusive(replay_from, replay_to) {
      if let Some(entry) = storage.entry_at(index)? {
        info!("Replaying {:?} at {}", entry, index);
        let apply = Apply {
          index,
          data: entry.data,
        };
        if message_delivery_queue.send(apply).is_err() {
          warn!("State machine is gone; nothing will be applied");
          break;
        }
      }
    }
    state.commit_index = replay_to;

    let (sender, receiver) = unbounded_channel();
    let election_fiber = Self::election_timer(&config, sender.clone());
    let progress_fiber = Self::progress_timer(sender.clone());

    let (status_sender, status_receiver) =
      watch::channel(NodeStatus::capture(&state, &storage, false));

    let node = Self {
      config,
      state,
      transport,
      storage: Some(storage),
      mailbox: receiver,
      self_ref: sender.clone(),
      timer: election_fiber,
      progress_timer: progress_fiber,
      on_commit_promises: HashMap::new(),
      message_delivery_sender: message_delivery_queue,
      status: status_sender,
    };

    tokio::spawn(node.start());

    Ok(LocalNodeRef::new(node_id, sender, status_receiver))
  }

  fn store(&self) -> &Storage {
    self
      .storage
      .as_ref()
      .expect("storage is only absent inside sync_durable")
  }

  fn store_mut(&mut self) -> &mut Storage {
    self
      .storage
      .as_mut()
      .expect("storage is only absent inside sync_durable")
  }

  fn stage_hard_state(&mut self) {
    let hard_state = self.state.hard_state();
    self.store_mut().stage_hard_state(hard_state);
  }

  async fn sync_durable(&mut self) -> Result<(), StorageError> {
    if !self.store().is_dirty() {
      return Ok(());
    }
    let mut storage = self
      .storage
      .take()
      .expect("storage is only absent inside sync_durable");
    let (storage, result) = tokio::task::spawn_blocking(move || {
      let result = storage.sync();
      (storage, result)
    })
    .await
    .expect("a panic while writing durable state is a bug, not a condition");
    self.storage = Some(storage);
    result
  }

  async fn flush_commit_hint(&mut self) -> Result<(), StorageError> {
    let mut storage = self
      .storage
      .take()
      .expect("storage is only absent inside sync_durable");
    let (storage, result) = tokio::task::spawn_blocking(move || {
      let result = storage.flush_commit_hint();
      (storage, result)
    })
    .await
    .expect("a panic while writing the commit hint is a bug");
    self.storage = Some(storage);
    result
  }

  async fn send(
    &mut self,
    to: NodeId,
    body: NodeToNodeBody<A>,
  ) -> Result<(), StorageError> {
    self.sync_durable().await?;
    debug_assert!(!self.store().is_dirty(), "sending with unsynced state");
    let message = NodeToNodeMessage {
      from: self.state.node_id,
      term: self.state.current_term,
      body,
    };
    self.transport.send_message(to, message).await;
    Ok(())
  }

  /// The endpoint is unauthenticated, so check every sender.
  async fn is_member(transport: &C, node_id: NodeId) -> bool {
    transport.nodes().await.contains(&node_id)
  }

  fn reset_on_commit_promises(&mut self) {
    // Cancel all the promises.
    for (_, promise) in self.on_commit_promises.drain() {
      let _ = promise.send(Outcome::Failure(ProposeError::LeadershipLost));
    }

    // resize to 0
    self.on_commit_promises.clear();
  }

  fn step_down_to_follower(&mut self, new_term: Term) {
    self.state.current_term = new_term;
    self.state.current_role = NodeRole::Follower;
    self.state.current_leader = None;
    self.state.voted_for = None;
    self.reset_on_commit_promises();
    self.reset_election_timer();
    self.stage_hard_state();
  }

  /// Leave office within the same term. The vote has to survive, or we could
  /// vote twice in this term.
  fn give_up_leadership(&mut self) {
    self.state.current_role = NodeRole::Follower;
    self.state.current_leader = None;
    self.reset_on_commit_promises();
    self.reset_election_timer();
  }

  /// Whether a majority, counting us, has answered within an election timeout.
  fn hears_a_majority(&self, nodes: &HashSet<NodeId>, majority: usize) -> bool {
    let window = self.config.election_time_window.max();
    let heard = nodes
      .iter()
      .filter(|node| {
        let contact = self.state.follower_contact.get(node);
        **node == self.state.node_id
          || contact.is_some_and(|at| at.elapsed() <= window)
      })
      .count();
    heard >= majority
  }

  fn hears_a_leader(&self) -> bool {
    let window = self.config.election_time_window.min();
    self.state.is_leader()
      || self
        .state
        .leader_contact
        .is_some_and(|at| at.elapsed() < window)
  }

  fn is_log_current(&self, last_index: LogIndex, last_term: Term) -> bool {
    (last_term, last_index)
      >= (self.store().last_term(), self.store().last_index())
  }

  /// Otherwise a node that cannot hear a healthy leader would keep raising the
  /// term and deposing it.
  async fn start_pre_vote(&mut self) -> Result<(), StorageError> {
    self.state.current_role = NodeRole::PreCandidate;
    self.state.current_leader = None;
    self.state.votes_received.clear();
    self.state.votes_received.insert(self.state.node_id);
    self.reset_election_timer();

    let last_log_index = self.store().last_index();
    let last_log_term = self.store().last_term();
    let proposed_term = self.state.current_term.increment();
    for node in self.transport.nodes().await {
      if node != self.state.node_id {
        let request = NodeToNodeBody::PreVoteRequest {
          proposed_term,
          last_log_index,
          last_log_term,
        };
        self.send(node, request).await?;
      }
    }
    Ok(())
  }

  async fn start_election(&mut self) -> Result<(), StorageError> {
    self.state.current_term = self.state.current_term.increment();
    self.state.current_role = NodeRole::Candidate;
    self.state.voted_for = Some(self.state.node_id);
    self.state.votes_received.clear();
    self.state.votes_received.insert(self.state.node_id);
    self.reset_on_commit_promises();
    let last_term = self.store().last_term();
    let last_index = self.store().last_index();

    // Our own vote must be durable before we ask for others, or a crash lets us
    // vote twice.
    self.stage_hard_state();

    for node in self.transport.nodes().await {
      if node != self.state.node_id {
        self
          .send(
            node,
            NodeToNodeBody::VoteRequest {
              last_log_index: last_index,
              last_log_term: last_term,
            },
          )
          .await?;
      }
    }

    self.reset_election_timer();
    Ok(())
  }

  fn accept_leader(&mut self, leader: NodeId, term: Term) {
    if term > self.state.current_term {
      self.state.current_term = term;
      self.state.voted_for = None;
    }
    if self.state.current_term == term {
      self.state.current_role = NodeRole::Follower;
      self.state.current_leader = Some(leader);
      self.state.leader_contact = Some(Instant::now());
      self.reset_on_commit_promises();
      self.reset_election_timer();
      self.stage_hard_state();
    }
  }

  fn election_timer(
    config: &Config,
    self_sender: UnboundedSender<Message<A>>,
  ) -> JoinHandle<()> {
    let delay = config.election_time_window.choose();
    tokio::spawn(async move {
      tokio::time::sleep(delay).await;
      let _ =
        self_sender.send(Message::NodeToSelf(NodeToSelfMessage::StartElection));
    })
  }

  fn log_replication_timer(
    config: &Config,
    self_sender: UnboundedSender<Message<A>>,
  ) -> JoinHandle<()> {
    let delay = config.heartbeat_time_window.choose();
    tokio::spawn(async move {
      tokio::time::sleep(delay).await;
      let _ =
        self_sender.send(Message::NodeToSelf(NodeToSelfMessage::Heartbeat));
    })
  }

  fn progress_timer(
    self_sender: UnboundedSender<Message<A>>,
  ) -> JoinHandle<()> {
    tokio::spawn(async move {
      let mut ticker = tokio::time::interval(PROGRESS_FLUSH_INTERVAL);
      loop {
        ticker.tick().await;
        let tick = Message::NodeToSelf(NodeToSelfMessage::FlushProgress);
        if self_sender.send(tick).is_err() {
          return;
        }
      }
    })
  }

  fn reset_election_timer(&mut self) {
    self.timer.abort();
    let self_ref = self.self_ref.clone();
    let fiber = Self::election_timer(&self.config, self_ref);
    self.timer = fiber;
  }

  fn reset_heartbeat_timer(&mut self) {
    self.timer.abort();
    let self_ref = self.self_ref.clone();
    let fiber = Self::log_replication_timer(&self.config, self_ref);
    self.timer = fiber;
  }

  async fn start(mut self) {
    while let Some(message) = self.mailbox.recv().await {
      if let Err(error) = self.process_message(message).await {
        error!(
          "Node {:?} is halting: durable state could not be written: {}",
          self.state.node_id, error
        );
        self.halt();
        return;
      }
      self.publish_status(false);
    }

    self.progress_timer.abort();
    if let Err(error) = self.flush_commit_hint().await {
      warn!("Could not write the commit hint on shutdown: {}", error);
    }
  }

  fn publish_status(&self, halted: bool) {
    let status = NodeStatus::capture(&self.state, self.store(), halted);
    self.status.send_replace(status);
  }

  /// Stop on a storage failure. Do not retry: after a failed fsync, Linux can
  /// report success on the next one even though the data is lost.
  fn halt(&mut self) {
    self.timer.abort();
    self.progress_timer.abort();
    self.publish_status(true);
    self.mailbox.close();
    for (_, promise) in self.on_commit_promises.drain() {
      let _ = promise.send(Outcome::Failure(ProposeError::StorageFailed));
    }
  }

  async fn replicate_log(
    &mut self,
    follower: NodeId,
  ) -> Result<(), StorageError> {
    // `sent_index` comes from the follower, so clamp it.
    let prev_log_index = self
      .state
      .sent_index
      .get(&follower)
      .copied()
      .unwrap_or(LogIndex::ZERO)
      .min(self.store().last_index());

    let entries = self.store().entries_from(
      prev_log_index.next(),
      MAX_ENTRIES_PER_APPEND,
      MAX_BYTES_PER_APPEND,
    )?;

    let prev_log_term =
      self.store().term_at(prev_log_index).unwrap_or(Term::zero());

    self
      .send(
        follower,
        NodeToNodeBody::AppendEntriesRequest {
          prev_log_index,
          prev_log_term,
          leader_commit_index: self.state.commit_index,
          entries,
        },
      )
      .await
  }

  async fn append_entries(
    &mut self,
    prev_log_index: LogIndex,
    leader_commit_index: LogIndex,
    entries: Vec<LogEntry<A>>,
  ) -> Result<Appended, StorageError> {
    let mut conflict = None;
    let mut covered = prev_log_index;
    for (entry, index) in entries
      .iter()
      .zip(LogIndex::range_from(prev_log_index.next()))
    {
      covered = index;
      if conflict.is_none()
        && self
          .store()
          .term_at(index)
          .is_some_and(|term| term != entry.term)
      {
        conflict = Some(index);
      }
    }

    if let Some(from) = conflict {
      if from <= self.state.commit_index {
        return Ok(Appended::RefusedBelowCommit(from));
      }
      self.store_mut().stage_truncate_suffix(from)?;
    }

    let last_index = self.store().last_index();
    let appendable: Vec<LogEntry<A>> = entries
      .into_iter()
      .zip(LogIndex::range_from(prev_log_index.next()))
      .filter(|(_, index)| *index > last_index)
      .map(|(entry, _)| entry)
      .collect();
    self.store_mut().stage_append(&appendable)?;

    // We may not have everything the leader has committed yet.
    let commitable = leader_commit_index.min(self.store().last_index());
    for index in
      LogIndex::range_inclusive(self.state.commit_index.next(), commitable)
    {
      self.deliver(index)?;
      self.state.commit_index = index;
    }
    let commit_index = self.state.commit_index;
    self.store_mut().note_commit(commit_index);

    Ok(Appended::Covered(covered))
  }

  fn deliver(&mut self, index: LogIndex) -> Result<(), StorageError> {
    let Some(entry) = self.store().entry_at(index)? else {
      warn!("Refusing to deliver {}, which is not in the log", index);
      return Ok(());
    };
    info!("Node {:?} is delivering {:?}", self.state.node_id, entry);
    if let Some(promise) = self.on_commit_promises.remove(&index) {
      let _ = promise.send(Outcome::Success);
    }
    let apply = Apply {
      index,
      data: entry.data,
    };
    if self.message_delivery_sender.send(apply).is_err() {
      warn!("State machine is gone; {} will not be applied", index);
    }
    Ok(())
  }

  async fn commit_log_entries(&mut self) -> Result<(), StorageError> {
    let nodes = self.transport.nodes().await;
    let majority = self.transport.majority().await;

    let mut commitable = self.state.commit_index;
    for index in LogIndex::range_inclusive(
      self.state.commit_index.next(),
      self.store().last_index(),
    ) {
      if self.state.acks_for(index, &nodes) < majority {
        break;
      }

      // Entries from older terms can still be overwritten, even on a majority.
      // They commit together with a current-term entry.
      if self.store().term_at(index) == Some(self.state.current_term) {
        commitable = index;
      }
    }

    for index in
      LogIndex::range_inclusive(self.state.commit_index.next(), commitable)
    {
      self.deliver(index)?;
      self.state.commit_index = index;
    }

    let commit_index = self.state.commit_index;
    self.store_mut().note_commit(commit_index);
    Ok(())
  }

  async fn process_message(
    &mut self,
    message: Message<A>,
  ) -> Result<(), StorageError> {
    self.handle(message).await?;
    // Here so that early returns above cannot skip it.
    self.sync_durable().await
  }

  async fn handle_peer(
    &mut self,
    from: NodeId,
    term: Term,
    body: NodeToNodeBody<A>,
  ) -> Result<(), StorageError> {
    if from == self.state.node_id
      || !Self::is_member(&self.transport, from).await
    {
      warn!(
        "Ignoring message claiming to be from {:?}: {:?}",
        from, body
      );
      return Ok(());
    }

    match body {
      NodeToNodeBody::PreVoteRequest {
        proposed_term,
        last_log_index,
        last_log_term,
      } => {
        let vote_granted = proposed_term > self.state.current_term
          && !self.hears_a_leader()
          && self.is_log_current(last_log_index, last_log_term);
        let response = NodeToNodeBody::PreVoteResponse {
          proposed_term,
          vote_granted,
        };
        self.send(from, response).await?;
      }
      NodeToNodeBody::PreVoteResponse {
        proposed_term,
        vote_granted,
      } => {
        let is_current = self.state.current_role == NodeRole::PreCandidate
          && proposed_term == self.state.current_term.increment();
        if term > self.state.current_term {
          self.step_down_to_follower(term);
        } else if is_current && vote_granted {
          self.state.votes_received.insert(from);
          let majority = self.transport.majority().await;
          if self.state.votes_received.len() >= majority {
            self.start_election().await?;
          }
        }
      }
      NodeToNodeBody::VoteRequest {
        last_log_index,
        last_log_term,
      } => {
        if term > self.state.current_term {
          self.step_down_to_follower(term);
        }

        let log_ok = self.is_log_current(last_log_index, last_log_term);

        let voted_ok =
          self.state.voted_for.is_none() || self.state.voted_for == Some(from);

        let term_ok = term == self.state.current_term;

        let vote_granted = log_ok && voted_ok && term_ok;

        if vote_granted {
          self.state.voted_for = Some(from);
        }
        // Stepping down may have changed the term, even if we refuse the vote.
        self.stage_hard_state();

        self
          .send(from, NodeToNodeBody::VoteResponse { vote_granted })
          .await?;
      }
      NodeToNodeBody::VoteResponse { vote_granted } => {
        let is_candidate = self.state.current_role == NodeRole::Candidate;
        let term_ok = self.state.current_term == term;

        if is_candidate && term_ok && vote_granted {
          self.state.votes_received.insert(from);

          let quarum = self.transport.majority().await;

          if self.state.votes_received.len() >= quarum {
            self.state.current_role = NodeRole::Leader;
            self.state.current_leader = Some(self.state.node_id);

            let last_index = self.store().last_index();
            let noop = LogEntry {
              data: EntryData::Noop,
              term: self.state.current_term,
            };
            let noop_index = self.store_mut().stage_append(&[noop])?;
            self
              .state
              .match_index
              .insert(self.state.node_id, noop_index);
            self.state.sent_index.insert(self.state.node_id, noop_index);

            // Everyone gets a full election timeout to answer us.
            let now = Instant::now();
            let nodes = self.transport.nodes().await;
            self.state.follower_contact =
              nodes.into_iter().map(|node| (node, now)).collect();

            self.reset_heartbeat_timer();

            info!(
              "{:?} is the leader in {:?}",
              self.state.node_id, self.state.current_term
            );

            for follower in self.transport.nodes().await {
              if follower != self.state.node_id {
                self.state.sent_index.insert(follower, last_index);

                self.state.match_index.insert(follower, LogIndex::ZERO);
                self.replicate_log(follower).await?;
              }
            }
          }
        } else if term > self.state.current_term {
          self.step_down_to_follower(term);
        }
      }
      NodeToNodeBody::AppendEntriesRequest {
        prev_log_index,
        prev_log_term,
        leader_commit_index,
        entries,
      } => {
        self.accept_leader(from, term);

        // We should check if that we have the prefix the leader assumed we do.
        // I.e there are no gaps in the log.
        let log_ok = self.store().last_index() >= prev_log_index
          && (prev_log_index == LogIndex::ZERO
            || self.store().term_at(prev_log_index) == Some(prev_log_term));

        let mut accepted = None;
        if self.state.current_term == term && log_ok {
          match self
            .append_entries(prev_log_index, leader_commit_index, entries)
            .await?
          {
            Appended::Covered(match_index) => accepted = Some(match_index),
            Appended::RefusedBelowCommit(index) => warn!(
              "Node {:?} asked us to overwrite committed entries from {}",
              from, index
            ),
          }
        }

        let result = match accepted {
          Some(match_index) => AppendResult::Accepted { match_index },
          None => AppendResult::Rejected {
            last_log_index: self.store().last_index(),
          },
        };
        self
          .send(from, NodeToNodeBody::AppendEntriesResponse { result })
          .await?;
      }
      NodeToNodeBody::AppendEntriesResponse { result } => {
        if self.state.current_term == term && self.state.is_leader() {
          self.state.follower_contact.insert(from, Instant::now());
          match result {
            AppendResult::Accepted { match_index } => {
              // The follower can claim anything.
              let match_index = match_index.min(self.store().last_index());
              let acked_so_far = self
                .state
                .match_index
                .get(&from)
                .copied()
                .unwrap_or(LogIndex::ZERO);

              // Even below `acked_so_far`: a late rejection can rewind
              // `sent_index`, and we have to work forward from there again.
              let sent_before = self
                .state
                .sent_index
                .insert(from, match_index)
                .unwrap_or(LogIndex::ZERO);
              if match_index >= acked_so_far {
                self.state.match_index.insert(from, match_index);
                self.commit_log_entries().await?;
              }

              // Only on progress, or every duplicate ack would start another
              // stream of batches.
              if match_index > sent_before
                && match_index < self.store().last_index()
              {
                self.replicate_log(from).await?;
              }
            }
            AppendResult::Rejected { last_log_index } => {
              let sent_so_far = self
                .state
                .sent_index
                .get(&from)
                .copied()
                .unwrap_or(LogIndex::ZERO);

              // A short follower lets us skip straight to its end. If it has
              // the index but in another term, probe one entry at a time.
              self.state.sent_index.insert(
                from,
                sent_so_far.saturating_prev().min(last_log_index),
              );
            }
          }
        } else if term > self.state.current_term {
          self.step_down_to_follower(term);
        }
      }
    }
    Ok(())
  }

  async fn handle(&mut self, message: Message<A>) -> Result<(), StorageError> {
    match message {
      Message::NodeToNode(NodeToNodeMessage { from, term, body }) => {
        self.handle_peer(from, term, body).await?;
      }
      // Client
      Message::LocalClientToNode(LocalClientToNodeMessage::Propose {
        command,
        on_commit,
      }) => {
        if self.state.current_role == NodeRole::Leader {
          // Append to log
          let log_entry = LogEntry {
            data: EntryData::Command(command),
            term: self.state.current_term,
          };

          let index = self.store_mut().stage_append(&[log_entry])?;

          // Register the promise
          self.on_commit_promises.insert(index, on_commit);

          // self acknowledge the entry
          self.state.match_index.insert(self.state.node_id, index);

          self.state.sent_index.insert(self.state.node_id, index);

          // replicate to followers
          for follower in self.transport.nodes().await {
            if follower != self.state.node_id {
              self.replicate_log(follower).await?;
            }
          }
        } else {
          match self.state.current_leader {
            Some(leader) => {
              let current_term = self.state.current_term;
              info!(
                "Not the leader. Current leader is {:?} in term {:?}",
                leader, current_term
              );
              let _ = on_commit.send(Outcome::Redirect(leader));
            }
            None => {
              let _ = on_commit.send(Outcome::Failure(ProposeError::NoLeader));
            }
          }
        }
      }
      // Internal
      Message::NodeToSelf(NodeToSelfMessage::StartElection) => {
        if !self.state.is_leader() {
          self.start_pre_vote().await?;
        }
      }
      Message::NodeToSelf(NodeToSelfMessage::Heartbeat) => {
        if !self.state.is_leader() {
          return Ok(());
        }
        let nodes = self.transport.nodes().await;
        let majority = self.transport.majority().await;
        if !self.hears_a_majority(&nodes, majority) {
          warn!(
            "{:?} has not heard from a majority, giving up leadership",
            self.state.node_id
          );
          self.give_up_leadership();
          return Ok(());
        }

        for follower in nodes {
          if follower != self.state.node_id {
            self.replicate_log(follower).await?;
          }
        }
        self.reset_heartbeat_timer();
      }
      Message::NodeToSelf(NodeToSelfMessage::FlushProgress) => {
        self.flush_commit_hint().await?;
      }
    }
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::{
    app::state_machine::StateMachine,
    raft::local_node_ref::NodeUnavailable,
    storage::{HardState, MemStorage},
    testing::{Event, Trace, TraceStorage, TraceTransport},
    transport::{recording::RecordingTransport, stub::StubTransport},
    util::time_window::TimeWindow,
  };
  use std::time::Duration;

  fn entry(term: u64, data: &str) -> LogEntry<String> {
    LogEntry {
      data: EntryData::Command(data.to_string()),
      term: Term(term),
    }
  }

  fn command(apply: Apply<String>) -> String {
    match apply.data {
      EntryData::Command(command) => command,
      EntryData::Noop => panic!("unexpected no-op at {}", apply.index),
    }
  }

  fn from_peer(
    from: NodeId,
    term: Term,
    body: NodeToNodeBody<String>,
  ) -> Message<String> {
    Message::NodeToNode(NodeToNodeMessage { from, term, body })
  }

  fn status_sender() -> watch::Sender<NodeStatus> {
    let storage: MemStorage<String> = MemStorage::seeded(
      NodeId(1),
      HardState::default(),
      vec![],
      LogIndex::ZERO,
    );
    let state = NodeState::initialize(NodeId(1));
    watch::channel(NodeStatus::capture(&state, &storage, false)).0
  }

  struct AppliedNothing;

  impl StateMachine for AppliedNothing {
    fn applied_index(&self) -> LogIndex {
      LogIndex::ZERO
    }
  }

  struct AppliedUpTo(LogIndex);

  impl StateMachine for AppliedUpTo {
    fn applied_index(&self) -> LogIndex {
      self.0
    }
  }

  fn long_timers_config() -> Config {
    Config {
      election_time_window: TimeWindow::new(
        Duration::from_secs(60),
        Duration::from_secs(60),
      ),
      heartbeat_time_window: TimeWindow::new(
        Duration::from_secs(60),
        Duration::from_secs(60),
      ),
    }
  }

  fn leader_node(
    log: Vec<LogEntry<String>>,
    current_term: Term,
    acked: Vec<(NodeId, LogIndex)>,
    delivery_tx: UnboundedSender<Apply<String>>,
  ) -> RaftNode<String, RecordingTransport<String>, MemStorage<String>> {
    let (self_ref, mailbox) = unbounded_channel();
    let transport =
      RecordingTransport::new([NodeId(1), NodeId(2), NodeId(3)], 2);
    let hard_state = HardState {
      current_term,
      voted_for: None,
    };
    let mut state = NodeState::recover(NodeId(1), hard_state);
    state.current_role = NodeRole::Leader;
    state.match_index = acked.into_iter().collect();

    RaftNode {
      config: long_timers_config(),
      state,
      transport,
      storage: Some(MemStorage::seeded(
        NodeId(1),
        hard_state,
        log,
        LogIndex::ZERO,
      )),
      mailbox,
      self_ref,
      timer: tokio::spawn(async {}),
      progress_timer: tokio::spawn(async {}),
      on_commit_promises: HashMap::new(),
      message_delivery_sender: delivery_tx,
      status: status_sender(),
    }
  }

  #[allow(clippy::type_complexity)]
  fn traced_node(
    log: Vec<LogEntry<String>>,
    current_term: Term,
    role: NodeRole,
  ) -> (
    RaftNode<String, TraceTransport<String>, TraceStorage<MemStorage<String>>>,
    Trace,
    UnboundedReceiver<Apply<String>>,
  ) {
    let trace = Trace::new();
    let (self_ref, mailbox) = unbounded_channel();
    let (delivery_tx, delivery_rx) = unbounded_channel();
    let hard_state = HardState {
      current_term,
      voted_for: None,
    };
    let mut state = NodeState::recover(NodeId(1), hard_state);
    state.current_role = role;

    let node = RaftNode {
      config: long_timers_config(),
      state,
      transport: TraceTransport::new(
        [NodeId(1), NodeId(2), NodeId(3)],
        2,
        trace.clone(),
      ),
      storage: Some(TraceStorage::new(
        MemStorage::seeded(NodeId(1), hard_state, log, LogIndex::ZERO),
        trace.clone(),
      )),
      mailbox,
      self_ref,
      timer: tokio::spawn(async {}),
      progress_timer: tokio::spawn(async {}),
      on_commit_promises: HashMap::new(),
      message_delivery_sender: delivery_tx,
      status: status_sender(),
    };
    (node, trace, delivery_rx)
  }

  fn all_entries(
    node: &RaftNode<String, RecordingTransport<String>, MemStorage<String>>,
  ) -> Vec<LogEntry<String>> {
    node
      .store()
      .entries_from(LogIndex::FIRST, usize::MAX, u64::MAX)
      .expect("in-memory storage is readable")
  }

  #[tokio::test]
  async fn does_not_commit_previous_term_entry_on_majority_alone() {
    // Figure 8 of the Raft paper.
    let (delivery_tx, _delivery_rx) = unbounded_channel::<Apply<String>>();
    let mut node = leader_node(
      vec![entry(1, "a")],
      Term(2),
      vec![
        (NodeId(1), LogIndex(1)),
        (NodeId(2), LogIndex(1)),
        (NodeId(3), LogIndex(0)),
      ],
      delivery_tx,
    );

    node
      .commit_log_entries()
      .await
      .expect("storage does not fail in these tests");

    assert_eq!(node.state.commit_index, LogIndex(0));
  }

  #[tokio::test]
  async fn commits_previous_term_entry_transitively() {
    let (delivery_tx, mut delivery_rx) = unbounded_channel::<Apply<String>>();
    let mut node = leader_node(
      vec![entry(1, "a"), entry(2, "b")],
      Term(2),
      vec![
        (NodeId(1), LogIndex(2)),
        (NodeId(2), LogIndex(2)),
        (NodeId(3), LogIndex(0)),
      ],
      delivery_tx,
    );

    node
      .commit_log_entries()
      .await
      .expect("storage does not fail in these tests");

    assert_eq!(node.state.commit_index, LogIndex(2));

    let mut delivered = Vec::new();
    while let Ok(apply) = delivery_rx.try_recv() {
      delivered.push((apply.index, command(apply)));
    }
    assert_eq!(
      delivered,
      vec![
        (LogIndex(1), "a".to_string()),
        (LogIndex(2), "b".to_string())
      ]
    );
  }

  #[tokio::test]
  async fn newly_elected_leader_does_not_panic_on_first_ack() {
    let (delivery_tx, _delivery_rx) = unbounded_channel::<Apply<String>>();
    let mut node =
      leader_node(vec![entry(1, "a")], Term(1), vec![], delivery_tx);
    node.state.current_role = NodeRole::Candidate;
    node.state.votes_received = std::iter::once(NodeId(1)).collect();
    node.state.match_index.clear();
    node.state.sent_index.clear();

    node
      .process_message(from_peer(
        NodeId(2),
        Term(1),
        NodeToNodeBody::VoteResponse { vote_granted: true },
      ))
      .await
      .expect("storage does not fail in these tests");
    assert_eq!(node.state.current_role, NodeRole::Leader);

    node
      .process_message(from_peer(
        NodeId(2),
        Term(1),
        NodeToNodeBody::AppendEntriesResponse {
          result: AppendResult::Accepted {
            match_index: LogIndex(2),
          },
        },
      ))
      .await
      .expect("storage does not fail in these tests");

    assert_eq!(node.state.commit_index, LogIndex(2));
  }

  #[tokio::test]
  async fn does_not_commit_entry_acked_by_only_one_node() {
    let (delivery_tx, _delivery_rx) = unbounded_channel::<Apply<String>>();
    let mut node = leader_node(
      vec![entry(2, "a"), entry(2, "b")],
      Term(2),
      vec![
        (NodeId(1), LogIndex(2)),
        (NodeId(2), LogIndex(1)),
        (NodeId(3), LogIndex(1)),
      ],
      delivery_tx,
    );

    node
      .commit_log_entries()
      .await
      .expect("storage does not fail in these tests");

    assert_eq!(node.state.commit_index, LogIndex(1));
  }

  #[tokio::test]
  async fn append_entries_does_not_duplicate_overlapping_suffix() {
    let (delivery_tx, _delivery_rx) = unbounded_channel::<Apply<String>>();
    let mut node = leader_node(
      vec![entry(1, "a"), entry(1, "b")],
      Term(1),
      vec![],
      delivery_tx,
    );

    node
      .append_entries(
        LogIndex::ZERO,
        LogIndex::ZERO,
        vec![entry(1, "a"), entry(1, "b"), entry(1, "c")],
      )
      .await
      .expect("storage does not fail in these tests");

    assert_eq!(
      all_entries(&node),
      vec![entry(1, "a"), entry(1, "b"), entry(1, "c")]
    );
  }

  #[tokio::test]
  async fn append_entries_request_with_prefix_past_log_does_not_panic() {
    let (delivery_tx, _delivery_rx) = unbounded_channel::<Apply<String>>();
    let mut node =
      leader_node(vec![entry(1, "a")], Term(1), vec![], delivery_tx);
    node.state.current_role = NodeRole::Follower;

    node
      .process_message(from_peer(
        NodeId(2),
        Term(1),
        NodeToNodeBody::AppendEntriesRequest {
          prev_log_index: LogIndex(5),
          prev_log_term: Term(1),
          leader_commit_index: LogIndex::ZERO,
          entries: vec![entry(1, "b")],
        },
      ))
      .await
      .expect("storage does not fail in these tests");

    assert_eq!(all_entries(&node), vec![entry(1, "a")]);
  }

  #[tokio::test]
  async fn does_not_vote_for_candidate_with_shorter_log() {
    let (delivery_tx, _delivery_rx) = unbounded_channel::<Apply<String>>();
    let mut node = leader_node(
      vec![entry(1, "a"), entry(1, "b")],
      Term(5),
      vec![],
      delivery_tx,
    );
    node.state.current_role = NodeRole::Follower;

    node
      .process_message(from_peer(
        NodeId(2),
        Term(5),
        NodeToNodeBody::VoteRequest {
          last_log_index: LogIndex(1),
          last_log_term: Term(1),
        },
      ))
      .await
      .expect("storage does not fail in these tests");

    assert_eq!(node.state.voted_for, None);
  }

  #[tokio::test]
  async fn append_entries_response_from_unknown_node_is_ignored() {
    let (delivery_tx, _delivery_rx) = unbounded_channel::<Apply<String>>();
    let mut node = leader_node(
      vec![entry(1, "a")],
      Term(1),
      vec![(NodeId(1), LogIndex(1))],
      delivery_tx,
    );

    node
      .process_message(from_peer(
        NodeId(999),
        Term(1),
        NodeToNodeBody::AppendEntriesResponse {
          result: AppendResult::Accepted {
            match_index: LogIndex(1),
          },
        },
      ))
      .await
      .expect("storage does not fail in these tests");

    assert!(!node.state.match_index.contains_key(&NodeId(999)));
    assert!(!node.state.sent_index.contains_key(&NodeId(999)));
    assert_eq!(node.state.commit_index, LogIndex(0));
  }

  #[tokio::test]
  async fn leader_commit_length_past_our_log_is_clamped() {
    let (delivery_tx, _delivery_rx) = unbounded_channel::<Apply<String>>();
    let mut node = leader_node(vec![], Term(1), vec![], delivery_tx);
    node.state.current_role = NodeRole::Follower;

    node
      .process_message(from_peer(
        NodeId(2),
        Term(1),
        NodeToNodeBody::AppendEntriesRequest {
          prev_log_index: LogIndex::ZERO,
          prev_log_term: Term::zero(),
          leader_commit_index: LogIndex(3),
          entries: vec![],
        },
      ))
      .await
      .expect("storage does not fail in these tests");

    assert_eq!(node.state.commit_index, LogIndex(0));
  }

  #[tokio::test]
  async fn forged_vote_responses_do_not_elect_a_leader() {
    let (delivery_tx, _delivery_rx) = unbounded_channel::<Apply<String>>();
    let mut node =
      leader_node(vec![entry(1, "a")], Term(1), vec![], delivery_tx);
    node.state.current_role = NodeRole::Candidate;
    node.state.votes_received = std::iter::once(NodeId(1)).collect();

    for forged in [NodeId(998), NodeId(999)] {
      node
        .process_message(from_peer(
          forged,
          Term(1),
          NodeToNodeBody::VoteResponse { vote_granted: true },
        ))
        .await
        .expect("storage does not fail in these tests");
    }

    assert_eq!(node.state.current_role, NodeRole::Candidate);
    assert_eq!(node.state.votes_received.len(), 1);
  }

  #[tokio::test]
  async fn recovery_only_replays_committed_log_entries() {
    let storage = MemStorage::seeded(
      NodeId(1),
      HardState {
        current_term: Term(2),
        voted_for: None,
      },
      vec![entry(1, "a"), entry(1, "b"), entry(2, "c"), entry(2, "d")],
      LogIndex(2),
    );

    let config = Config {
      election_time_window: TimeWindow::new(
        Duration::from_secs(60),
        Duration::from_secs(60),
      ),
      heartbeat_time_window: TimeWindow::new(
        Duration::from_secs(60),
        Duration::from_secs(60),
      ),
    };

    let (delivery_tx, mut delivery_rx) = unbounded_channel::<Apply<String>>();

    let _node_ref = RaftNode::make(
      NodeId(1),
      config,
      StubTransport,
      storage,
      &AppliedNothing,
      delivery_tx,
    )
    .await
    .expect("in-memory storage cannot fail to load");

    let mut delivered = Vec::new();
    loop {
      match tokio::time::timeout(Duration::from_millis(50), delivery_rx.recv())
        .await
      {
        Ok(Some(apply)) => delivered.push(command(apply)),
        Ok(None) => break,
        Err(_) => break,
      }
    }

    assert_eq!(delivered, vec!["a".to_string(), "b".to_string()]);
  }

  #[tokio::test]
  async fn recovery_starts_where_the_state_machine_left_off() {
    let storage = MemStorage::seeded(
      NodeId(1),
      HardState {
        current_term: Term(2),
        voted_for: None,
      },
      vec![entry(1, "a"), entry(1, "b"), entry(2, "c")],
      LogIndex(2),
    );

    let (delivery_tx, mut delivery_rx) = unbounded_channel::<Apply<String>>();

    let _node_ref = RaftNode::make(
      NodeId(1),
      long_timers_config(),
      StubTransport,
      storage,
      &AppliedUpTo(LogIndex(1)),
      delivery_tx,
    )
    .await
    .expect("in-memory storage cannot fail to load");

    let mut delivered = Vec::new();
    while let Ok(Some(apply)) =
      tokio::time::timeout(Duration::from_millis(50), delivery_rx.recv()).await
    {
      delivered.push((apply.index, command(apply)));
    }

    assert_eq!(delivered, vec![(LogIndex(2), "b".to_string())]);
  }

  #[tokio::test]
  async fn append_entries_below_commit_index_is_rejected() {
    let (delivery_tx, _delivery_rx) = unbounded_channel::<Apply<String>>();
    let mut node = leader_node(
      vec![entry(1, "a"), entry(1, "b")],
      Term(2),
      vec![],
      delivery_tx,
    );
    node.state.current_role = NodeRole::Follower;
    node.state.commit_index = LogIndex(2);
    node.store_mut().note_commit(LogIndex(2));
    let _ = node.transport.take_sent();

    node
      .process_message(from_peer(
        NodeId(2),
        Term(2),
        NodeToNodeBody::AppendEntriesRequest {
          prev_log_index: LogIndex::ZERO,
          prev_log_term: Term::zero(),
          leader_commit_index: LogIndex::ZERO,
          entries: vec![entry(2, "z")],
        },
      ))
      .await
      .expect("a refused request must not halt the node");

    assert_eq!(all_entries(&node), vec![entry(1, "a"), entry(1, "b")]);
    assert_eq!(node.state.commit_index, LogIndex(2));

    let sent = node.transport.take_sent();
    assert_eq!(sent.len(), 1);
    match &sent[0] {
      (
        NodeId(2),
        NodeToNodeMessage {
          body: NodeToNodeBody::AppendEntriesResponse { result },
          ..
        },
      ) => assert_eq!(
        *result,
        AppendResult::Rejected {
          last_log_index: LogIndex(2)
        }
      ),
      other => panic!("unexpected message: {:?}", other),
    }
  }

  #[tokio::test]
  async fn propose_promise_resolves_on_commit() {
    let (delivery_tx, _delivery_rx) = unbounded_channel::<Apply<String>>();
    let mut node = leader_node(vec![], Term(1), vec![], delivery_tx);

    let (on_commit, resolved) = oneshot::channel();
    node
      .process_message(Message::LocalClientToNode(
        LocalClientToNodeMessage::Propose {
          command: "x".to_string(),
          on_commit,
        },
      ))
      .await
      .expect("storage does not fail in these tests");

    node
      .process_message(from_peer(
        NodeId(2),
        Term(1),
        NodeToNodeBody::AppendEntriesResponse {
          result: AppendResult::Accepted {
            match_index: LogIndex(1),
          },
        },
      ))
      .await
      .expect("storage does not fail in these tests");

    assert!(matches!(resolved.await, Ok(Outcome::Success)));
  }

  #[tokio::test]
  async fn replicate_log_sends_only_the_missing_suffix() {
    let (delivery_tx, _delivery_rx) = unbounded_channel::<Apply<String>>();
    let mut node = leader_node(
      vec![entry(1, "a"), entry(1, "b"), entry(2, "c")],
      Term(2),
      vec![],
      delivery_tx,
    );
    node.state.sent_index.insert(NodeId(2), LogIndex(1));

    node
      .replicate_log(NodeId(2))
      .await
      .expect("storage does not fail in these tests");

    let sent = node.transport.take_sent();
    assert_eq!(sent.len(), 1);
    match &sent[0] {
      (
        NodeId(2),
        NodeToNodeMessage {
          body:
            NodeToNodeBody::AppendEntriesRequest {
              prev_log_index,
              prev_log_term,
              entries,
              ..
            },
          ..
        },
      ) => {
        assert_eq!(*prev_log_index, LogIndex(1));
        assert_eq!(*prev_log_term, Term(1));
        assert_eq!(entries, &vec![entry(1, "b"), entry(2, "c")]);
      }
      other => panic!("unexpected message: {:?}", other),
    }
  }

  #[tokio::test]
  async fn replicate_log_clamps_peer_supplied_sent_length() {
    let (delivery_tx, _delivery_rx) = unbounded_channel::<Apply<String>>();
    let mut node = leader_node(
      vec![entry(1, "a")],
      Term(1),
      vec![(NodeId(1), LogIndex(1))],
      delivery_tx,
    );

    node
      .process_message(from_peer(
        NodeId(2),
        Term(1),
        NodeToNodeBody::AppendEntriesResponse {
          result: AppendResult::Accepted {
            match_index: LogIndex(u64::MAX),
          },
        },
      ))
      .await
      .expect("storage does not fail in these tests");

    let _ = node.transport.take_sent();
    node
      .replicate_log(NodeId(2))
      .await
      .expect("storage does not fail in these tests");

    let sent = node.transport.take_sent();
    assert_eq!(sent.len(), 1);
    match &sent[0] {
      (
        NodeId(2),
        NodeToNodeMessage {
          body:
            NodeToNodeBody::AppendEntriesRequest {
              prev_log_index,
              entries,
              ..
            },
          ..
        },
      ) => {
        assert_eq!(*prev_log_index, LogIndex(1));
        assert!(entries.is_empty());
      }
      other => panic!("unexpected message: {:?}", other),
    }
  }

  #[tokio::test]
  async fn granting_a_vote_is_durable_before_the_response() {
    let (mut node, trace, _delivery) =
      traced_node(vec![entry(1, "a")], Term(1), NodeRole::Follower);

    node
      .process_message(from_peer(
        NodeId(2),
        Term(2),
        NodeToNodeBody::VoteRequest {
          last_log_index: LogIndex(1),
          last_log_term: Term(1),
        },
      ))
      .await
      .expect("storage does not fail here");

    assert_eq!(
      trace.take(),
      vec![
        Event::StageHardState,
        Event::StageHardState,
        Event::Sync,
        Event::Send(NodeId(2), "VoteResponse"),
      ]
    );
  }

  #[tokio::test]
  async fn refusing_a_vote_in_the_same_term_writes_nothing() {
    let (mut node, trace, _delivery) = traced_node(
      vec![entry(1, "a"), entry(1, "b")],
      Term(5),
      NodeRole::Follower,
    );

    node
      .process_message(from_peer(
        NodeId(2),
        Term(5),
        NodeToNodeBody::VoteRequest {
          last_log_index: LogIndex(1),
          last_log_term: Term(1),
        },
      ))
      .await
      .expect("storage does not fail here");

    assert_eq!(trace.take(), vec![Event::Send(NodeId(2), "VoteResponse")]);
  }

  #[tokio::test]
  async fn a_heartbeat_on_an_unchanged_term_touches_no_disk() {
    let (mut node, trace, _delivery) =
      traced_node(vec![entry(1, "a")], Term(1), NodeRole::Follower);
    node.state.current_leader = Some(NodeId(2));

    node
      .process_message(from_peer(
        NodeId(2),
        Term(1),
        NodeToNodeBody::AppendEntriesRequest {
          prev_log_index: LogIndex(1),
          prev_log_term: Term(1),
          leader_commit_index: LogIndex::ZERO,
          entries: vec![],
        },
      ))
      .await
      .expect("storage does not fail here");

    assert_eq!(
      trace.take(),
      vec![Event::Send(NodeId(2), "AppendEntriesResponse")]
    );
  }

  #[tokio::test]
  async fn an_accepted_append_syncs_once_before_acknowledging() {
    let (mut node, trace, _delivery) = traced_node(
      vec![entry(1, "a"), entry(1, "b")],
      Term(2),
      NodeRole::Follower,
    );

    node
      .process_message(from_peer(
        NodeId(2),
        Term(2),
        NodeToNodeBody::AppendEntriesRequest {
          prev_log_index: LogIndex(1),
          prev_log_term: Term(1),
          leader_commit_index: LogIndex::ZERO,
          entries: vec![entry(2, "x"), entry(2, "y")],
        },
      ))
      .await
      .expect("storage does not fail here");

    assert_eq!(
      trace.take(),
      vec![
        Event::StageTruncate(LogIndex(2)),
        Event::StageAppend(2),
        Event::Sync,
        Event::Send(NodeId(2), "AppendEntriesResponse"),
      ]
    );
  }

  async fn deliver_to<C, S>(
    node: &mut RaftNode<String, C, S>,
    message: Message<String>,
  ) where
    C: Transport<String> + Send + Sync + 'static,
    S: RaftStorage<String>,
  {
    let handled = node.process_message(message).await;
    handled.expect("storage does not fail here");
  }

  async fn time_out<C, S>(node: &mut RaftNode<String, C, S>)
  where
    C: Transport<String> + Send + Sync + 'static,
    S: RaftStorage<String>,
  {
    let timeout = Message::NodeToSelf(NodeToSelfMessage::StartElection);
    deliver_to(node, timeout).await;
  }

  /// Node 2 answers our pre-vote.
  async fn pre_vote<C, S>(
    node: &mut RaftNode<String, C, S>,
    proposed_term: Term,
    vote_granted: bool,
    term: Term,
  ) where
    C: Transport<String> + Send + Sync + 'static,
    S: RaftStorage<String>,
  {
    let body = NodeToNodeBody::PreVoteResponse {
      proposed_term,
      vote_granted,
    };
    deliver_to(node, from_peer(NodeId(2), term, body)).await;
  }

  fn long_ago() -> Instant {
    let past = Instant::now().checked_sub(Duration::from_secs(61));
    past.expect("up for over a minute")
  }

  #[tokio::test]
  async fn a_timeout_asks_around_without_touching_the_term() {
    let (mut node, trace, _delivery) =
      traced_node(vec![entry(1, "a")], Term(1), NodeRole::Follower);

    for _ in 0..3 {
      time_out(&mut node).await;
    }

    assert_eq!(node.state.current_term, Term(1));
    assert_eq!(node.state.voted_for, None);
    let events = trace.take();
    assert_eq!(events.len(), 6, "{:?}", events);
    assert!(
      events
        .iter()
        .all(|event| matches!(event, Event::Send(_, "PreVoteRequest")))
    );
  }

  #[tokio::test]
  async fn only_a_current_grant_starts_an_election() {
    let (mut node, _trace, _delivery) =
      traced_node(vec![entry(1, "a")], Term(3), NodeRole::Follower);
    pre_vote(&mut node, Term(4), true, Term(3)).await;
    assert_eq!(node.state.current_role, NodeRole::Follower);

    time_out(&mut node).await;
    pre_vote(&mut node, Term(4), false, Term(3)).await;
    pre_vote(&mut node, Term(3), true, Term(2)).await;
    assert_eq!(node.state.current_role, NodeRole::PreCandidate);

    pre_vote(&mut node, Term(4), true, Term(3)).await;
    assert_eq!(node.state.current_role, NodeRole::Candidate);
    assert_eq!(node.state.current_term, Term(4));
    assert_eq!(node.state.voted_for, Some(NodeId(1)));
  }

  #[tokio::test]
  async fn a_refusal_teaches_a_node_the_newer_term() {
    let (mut node, _trace, _delivery) =
      traced_node(vec![entry(1, "a")], Term(3), NodeRole::Follower);
    time_out(&mut node).await;
    pre_vote(&mut node, Term(4), false, Term(7)).await;
    assert_eq!(node.state.current_term, Term(7));
    assert_eq!(node.state.current_role, NodeRole::Follower);
  }

  #[tokio::test]
  async fn a_pre_vote_is_granted_only_when_an_election_could_help() {
    let recent = Some(Instant::now());
    let follower = NodeRole::Follower;
    let cases = [
      ("no leader yet", follower, None, 3, 1, true),
      (
        "the leader went quiet",
        follower,
        Some(long_ago()),
        3,
        1,
        true,
      ),
      ("the leader is alive", follower, recent, 3, 1, false),
      ("we are the leader", NodeRole::Leader, None, 3, 1, false),
      ("the term is not newer", follower, None, 2, 1, false),
      ("the log is behind", follower, None, 3, 0, false),
    ];
    for (case, role, contact, proposed_term, last_index, expected) in cases {
      let (delivery_tx, _delivery_rx) = unbounded_channel::<Apply<String>>();
      let mut node =
        leader_node(vec![entry(1, "a")], Term(2), vec![], delivery_tx);
      node.state.current_role = role;
      node.state.leader_contact = contact;
      let request = NodeToNodeBody::PreVoteRequest {
        proposed_term: Term(proposed_term),
        last_log_index: LogIndex(last_index),
        last_log_term: Term(last_index),
      };
      deliver_to(&mut node, from_peer(NodeId(2), Term(1), request)).await;

      let sent = node.transport.take_sent();
      let [(NodeId(2), message)] = &sent[..] else {
        panic!("{case}: {sent:?}");
      };
      let NodeToNodeBody::PreVoteResponse { vote_granted, .. } = message.body
      else {
        panic!("{case}: {message:?}");
      };
      assert_eq!(vote_granted, expected, "{case}");
      assert_eq!(node.state.current_term, Term(2), "{case}");
      assert_eq!(node.state.voted_for, None, "{case}");
      assert_eq!(node.state.current_role, role, "{case}");
    }
  }

  #[tokio::test]
  async fn a_leader_nobody_answers_steps_down_but_keeps_its_vote() {
    let (mut node, trace, _delivery) =
      traced_node(vec![entry(1, "a")], Term(2), NodeRole::Candidate);
    node.state.voted_for = Some(NodeId(1));
    win_election(&mut node).await;
    let (on_commit, resolved) = oneshot::channel();
    node.on_commit_promises.insert(LogIndex(3), on_commit);
    trace.take();
    let heartbeat = || Message::NodeToSelf(NodeToSelfMessage::Heartbeat);

    deliver_to(&mut node, heartbeat()).await;
    assert!(
      node.state.is_leader(),
      "a new leader gets time to be answered"
    );
    assert_eq!(trace.take().len(), 2);

    for contact in node.state.follower_contact.values_mut() {
      *contact = long_ago();
    }
    let result = AppendResult::Rejected {
      last_log_index: LogIndex(1),
    };
    let answer = NodeToNodeBody::AppendEntriesResponse { result };
    deliver_to(&mut node, from_peer(NodeId(3), Term(2), answer)).await;
    deliver_to(&mut node, heartbeat()).await;
    assert!(node.state.is_leader(), "one of two followers is a majority");

    node.state.follower_contact.insert(NodeId(3), long_ago());
    trace.take();
    deliver_to(&mut node, heartbeat()).await;
    assert_eq!(node.state.current_role, NodeRole::Follower);
    assert_eq!(node.state.current_leader, None);
    assert_eq!(node.state.current_term, Term(2));
    assert_eq!(node.state.voted_for, Some(NodeId(1)));
    assert_eq!(trace.take(), vec![], "it falls silent");
    assert!(matches!(
      resolved.await,
      Ok(Outcome::Failure(ProposeError::LeadershipLost))
    ));
  }

  #[tokio::test]
  async fn an_election_is_durable_before_the_first_request() {
    let (mut node, trace, _delivery) =
      traced_node(vec![entry(1, "a")], Term(1), NodeRole::Follower);

    time_out(&mut node).await;
    trace.take();
    pre_vote(&mut node, Term(2), true, Term(1)).await;

    let events = trace.take();
    assert_eq!(events[0], Event::StageHardState);
    assert_eq!(events[1], Event::Sync);
    assert_eq!(events.len(), 4, "one sync and two requests: {:?}", events);
    assert!(
      events[2..]
        .iter()
        .all(|event| matches!(event, Event::Send(_, "VoteRequest")))
    );
  }

  #[tokio::test]
  async fn a_client_write_is_durable_before_it_is_replicated() {
    let (mut node, trace, _delivery) =
      traced_node(vec![], Term(1), NodeRole::Leader);
    let (on_commit, _resolved) = oneshot::channel();

    node
      .process_message(Message::LocalClientToNode(
        LocalClientToNodeMessage::Propose {
          command: "x".to_string(),
          on_commit,
        },
      ))
      .await
      .expect("storage does not fail here");

    let events = trace.take();
    assert_eq!(events[0], Event::StageAppend(1));
    assert_eq!(events[1], Event::Sync);
    assert_eq!(events.len(), 4, "one sync and two followers: {:?}", events);
    assert!(
      events[2..]
        .iter()
        .all(|event| matches!(event, Event::Send(_, "AppendEntriesRequest")))
    );
  }

  async fn win_election<C, S>(node: &mut RaftNode<String, C, S>)
  where
    C: Transport<String> + Send + Sync + 'static,
    S: RaftStorage<String>,
  {
    node.state.current_role = NodeRole::Candidate;
    node.state.votes_received = std::iter::once(node.state.node_id).collect();
    let term = node.state.current_term;
    let vote = NodeToNodeBody::VoteResponse { vote_granted: true };
    node
      .process_message(from_peer(NodeId(2), term, vote))
      .await
      .expect("storage does not fail here");
    assert_eq!(node.state.current_role, NodeRole::Leader);
  }

  #[tokio::test]
  async fn a_new_leader_syncs_its_noop_before_sending_it() {
    let (mut node, trace, _delivery) =
      traced_node(vec![entry(1, "a")], Term(2), NodeRole::Candidate);

    win_election(&mut node).await;

    let events = trace.take();
    assert_eq!(events.len(), 4, "{:?}", events);
    assert_eq!(events[1], Event::Sync);
    assert_eq!(events.iter().filter(|e| **e == Event::Sync).count(), 1);
    assert!(
      events[2..]
        .iter()
        .all(|event| matches!(event, Event::Send(_, "AppendEntriesRequest")))
    );
    let noop = LogEntry {
      data: EntryData::Noop,
      term: Term(2),
    };
    assert_eq!(node.store().entry_at(LogIndex(2)).unwrap(), Some(noop));
  }

  #[tokio::test]
  async fn a_new_leader_commits_older_entries_without_a_client_write() {
    let (delivery_tx, mut delivery_rx) = unbounded_channel::<Apply<String>>();
    let mut node =
      leader_node(vec![entry(1, "a")], Term(2), vec![], delivery_tx);

    win_election(&mut node).await;
    let result = AppendResult::Accepted {
      match_index: node.store().last_index(),
    };
    node
      .process_message(from_peer(
        NodeId(2),
        Term(2),
        NodeToNodeBody::AppendEntriesResponse { result },
      ))
      .await
      .expect("storage does not fail in these tests");

    let mut delivered = Vec::new();
    while let Ok(apply) = delivery_rx.try_recv() {
      delivered.push((apply.index, apply.data));
    }
    assert_eq!(
      delivered,
      vec![
        (LogIndex(1), EntryData::Command("a".to_string())),
        (LogIndex(2), EntryData::Noop),
      ]
    );
  }

  #[tokio::test]
  async fn a_handler_that_stages_and_never_sends_is_still_synced() {
    let (mut node, trace, _delivery) =
      traced_node(vec![entry(1, "a")], Term(1), NodeRole::Follower);

    node.state.current_term = Term(4);
    node.stage_hard_state();
    node
      .process_message(Message::NodeToSelf(NodeToSelfMessage::Heartbeat))
      .await
      .expect("storage does not fail here");

    assert_eq!(trace.take(), vec![Event::StageHardState, Event::Sync]);
  }

  #[tokio::test]
  async fn no_message_is_ever_sent_while_storage_is_dirty() {
    let (mut node, trace, _delivery) =
      traced_node(vec![entry(1, "a")], Term(1), NodeRole::Follower);

    for message in [
      from_peer(
        NodeId(2),
        Term(3),
        NodeToNodeBody::VoteRequest {
          last_log_index: LogIndex(1),
          last_log_term: Term(1),
        },
      ),
      from_peer(
        NodeId(3),
        Term(4),
        NodeToNodeBody::AppendEntriesRequest {
          prev_log_index: LogIndex::ZERO,
          prev_log_term: Term::zero(),
          leader_commit_index: LogIndex::ZERO,
          entries: vec![entry(4, "z")],
        },
      ),
      Message::NodeToSelf(NodeToSelfMessage::StartElection),
      from_peer(
        NodeId(2),
        Term(4),
        NodeToNodeBody::PreVoteResponse {
          proposed_term: Term(5),
          vote_granted: true,
        },
      ),
    ] {
      node
        .process_message(message)
        .await
        .expect("storage does not fail here");
    }

    let events = trace.take();
    let mut dirty = false;
    for event in &events {
      match event {
        Event::StageHardState
        | Event::StageAppend(_)
        | Event::StageTruncate(_) => dirty = true,
        Event::Sync => dirty = false,
        Event::Send(to, kind) => assert!(
          !dirty,
          "sent {} to {:?} with unsynced state: {:?}",
          kind, to, events
        ),
        Event::FlushHint => {}
      }
    }
  }

  #[tokio::test]
  async fn halting_fails_every_pending_client_write() {
    let (mut node, _trace, _delivery) =
      traced_node(vec![], Term(1), NodeRole::Leader);
    let (on_commit, resolved) = oneshot::channel();
    node.on_commit_promises.insert(LogIndex(1), on_commit);

    node.halt();

    assert!(matches!(
      resolved.await,
      Ok(Outcome::Failure(ProposeError::StorageFailed))
    ));
  }

  #[tokio::test]
  async fn a_failed_write_stops_the_node_accepting_messages() {
    let trace = Trace::new();
    let (delivery_tx, _delivery_rx) = unbounded_channel::<Apply<String>>();
    let storage = TraceStorage::failing_write(
      MemStorage::seeded(
        NodeId(1),
        HardState::default(),
        vec![entry(1, "a")],
        LogIndex::ZERO,
      ),
      trace.clone(),
      0,
    );

    let node_ref = RaftNode::make(
      NodeId(1),
      long_timers_config(),
      TraceTransport::new([NodeId(1), NodeId(2), NodeId(3)], 2, trace.clone()),
      storage,
      &AppliedNothing,
      delivery_tx,
    )
    .await
    .expect("opening does not write");

    node_ref
      .offer(from_peer(
        NodeId(2),
        Term(5),
        NodeToNodeBody::VoteRequest {
          last_log_index: LogIndex(1),
          last_log_term: Term(1),
        },
      ))
      .expect("the node is still running here");

    for _ in 0..100 {
      if !node_ref.is_available() {
        break;
      }
      tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert!(
      !node_ref.is_available(),
      "a node that cannot write must stop, not carry on acknowledging"
    );
    let status = node_ref.status();
    assert!(status.halted);
    assert_eq!(status.last_log_index, LogIndex(1));
    assert_eq!(
      node_ref.offer(Message::NodeToSelf(NodeToSelfMessage::Heartbeat)),
      Err(NodeUnavailable)
    );

    let events = trace.take();
    assert!(events.contains(&Event::Sync), "{:?}", events);
    assert!(
      !events
        .iter()
        .any(|event| matches!(event, Event::Send(_, _))),
      "nothing should have been sent: {:?}",
      events
    );
  }

  fn long_log_leader(
    sent: LogIndex,
    acked: LogIndex,
  ) -> RaftNode<String, RecordingTransport<String>, MemStorage<String>> {
    let (delivery_tx, _delivery_rx) = unbounded_channel::<Apply<String>>();
    let log = (0..600).map(|_| entry(1, "a")).collect();
    let mut node =
      leader_node(log, Term(1), vec![(NodeId(2), acked)], delivery_tx);
    node.state.sent_index.insert(NodeId(2), sent);
    node
  }

  #[tokio::test]
  async fn large_entries_catch_up_without_waiting_for_heartbeats() {
    let (delivery_tx, _delivery_rx) = unbounded_channel::<Apply<String>>();
    let log = (0..10).map(|_| entry(1, &"v".repeat(500_000))).collect();
    let mut node = leader_node(log, Term(1), vec![], delivery_tx);
    node.state.sent_index.insert(NodeId(2), LogIndex::ZERO);

    node
      .replicate_log(NodeId(2))
      .await
      .expect("storage does not fail in these tests");

    let mut batches = Vec::new();
    while let Some((_, message)) = node.transport.take_sent().pop() {
      let NodeToNodeBody::AppendEntriesRequest {
        prev_log_index,
        entries,
        ..
      } = message.body
      else {
        panic!("expected an append request");
      };
      batches.push((prev_log_index.0, entries.len()));
      let match_index = LogIndex(prev_log_index.0 + entries.len() as u64);
      respond(&mut node, AppendResult::Accepted { match_index }).await;
    }
    assert_eq!(batches, [(0, 2), (2, 2), (4, 2), (6, 2), (8, 2)]);
  }

  #[tokio::test]
  async fn a_repeated_ack_does_not_start_a_second_catch_up_stream() {
    let mut node = long_log_leader(LogIndex::ZERO, LogIndex::ZERO);
    let match_index = LogIndex(256);
    respond(&mut node, AppendResult::Accepted { match_index }).await;
    assert_eq!(node.transport.take_sent().len(), 1);

    respond(&mut node, AppendResult::Accepted { match_index }).await;
    assert_eq!(node.transport.take_sent().len(), 0);
  }

  async fn respond(
    node: &mut RaftNode<String, RecordingTransport<String>, MemStorage<String>>,
    result: AppendResult,
  ) {
    node
      .process_message(from_peer(
        NodeId(2),
        Term(1),
        NodeToNodeBody::AppendEntriesResponse { result },
      ))
      .await
      .expect("storage does not fail in these tests");
  }

  #[tokio::test]
  async fn a_rejection_from_a_short_follower_skips_to_its_end() {
    let mut node = long_log_leader(LogIndex(600), LogIndex::ZERO);
    let last_log_index = LogIndex(3);
    respond(&mut node, AppendResult::Rejected { last_log_index }).await;
    assert_eq!(node.state.sent_index[&NodeId(2)], LogIndex(3));
  }

  #[tokio::test]
  async fn a_rejection_from_a_conflicting_follower_steps_back_one() {
    let mut node = long_log_leader(LogIndex(600), LogIndex::ZERO);
    let last_log_index = LogIndex(u64::MAX);
    respond(&mut node, AppendResult::Rejected { last_log_index }).await;
    assert_eq!(node.state.sent_index[&NodeId(2)], LogIndex(599));
  }

  #[tokio::test]
  async fn replication_recovers_after_a_late_rejection() {
    let mut node = long_log_leader(LogIndex(512), LogIndex(512));
    let last_log_index = LogIndex::ZERO;
    respond(&mut node, AppendResult::Rejected { last_log_index }).await;
    assert_eq!(node.state.sent_index[&NodeId(2)], LogIndex::ZERO);

    let match_index = LogIndex(256);
    respond(&mut node, AppendResult::Accepted { match_index }).await;
    assert_eq!(node.state.sent_index[&NodeId(2)], LogIndex(256));
    assert_eq!(node.state.match_index[&NodeId(2)], LogIndex(512));
  }

  #[tokio::test]
  async fn a_follower_that_lost_its_log_is_refilled_without_waiting() {
    let mut node = long_log_leader(LogIndex(600), LogIndex(600));
    let last_log_index = LogIndex::ZERO;
    respond(&mut node, AppendResult::Rejected { last_log_index }).await;
    node.transport.take_sent();

    let match_index = LogIndex(256);
    respond(&mut node, AppendResult::Accepted { match_index }).await;
    assert_eq!(node.transport.take_sent().len(), 1, "the next batch");

    respond(&mut node, AppendResult::Accepted { match_index }).await;
    assert_eq!(node.transport.take_sent().len(), 0, "a duplicate");
  }

  #[tokio::test]
  async fn losing_leadership_fails_pending_client_writes() {
    let (mut node, _trace, _delivery) =
      traced_node(vec![], Term(1), NodeRole::Leader);
    let (on_commit, resolved) = oneshot::channel();
    node.on_commit_promises.insert(LogIndex(1), on_commit);

    node.step_down_to_follower(Term(2));

    assert!(matches!(
      resolved.await,
      Ok(Outcome::Failure(ProposeError::LeadershipLost))
    ));
  }

  #[tokio::test]
  async fn a_message_forged_from_our_own_id_is_ignored() {
    let (mut node, trace, _delivery) =
      traced_node(vec![], Term(1), NodeRole::Leader);

    node
      .process_message(from_peer(
        NodeId(1),
        Term(9),
        NodeToNodeBody::VoteResponse { vote_granted: true },
      ))
      .await
      .expect("storage does not fail here");

    assert_eq!(node.state.current_term, Term(1));
    assert!(node.state.is_leader());
    assert_eq!(trace.take(), vec![]);
  }
}
