//! What happens to Raft messages between nodes.

use std::{
  collections::{HashMap, VecDeque},
  sync::Mutex,
  time::{Duration, SystemTime, UNIX_EPOCH},
};

use clusterfuck::{
  app::command::KeyValueCommand,
  raft::message::{AppendResult, NodeToNodeBody, NodeToNodeMessage},
  types::LogIndex,
};
use rand::RngExt;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::layout::NODES;

const MAX_MESSAGES: usize = 400;
const MAX_DELAY_MS: u64 = 60_000;

/// From, to.
pub type Link = (u32, u32);

#[derive(
  Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(default, deny_unknown_fields)]
pub struct Rule {
  pub cut: bool,
  /// Never answer the sender. Takes precedence over everything else.
  pub hang: bool,
  pub drop_percent: u8,
  pub duplicate_percent: u8,
  pub delay_ms: u64,
  pub jitter_ms: u64,
}

impl Rule {
  pub fn validate(&self) -> Result<(), String> {
    if self.drop_percent > 100 || self.duplicate_percent > 100 {
      return Err("percentages go up to 100".to_string());
    }
    if self.delay_ms > MAX_DELAY_MS || self.jitter_ms > MAX_DELAY_MS {
      return Err(format!("delays go up to {MAX_DELAY_MS} ms"));
    }
    Ok(())
  }

  pub fn is_delayed(&self) -> bool {
    self.delay_ms > 0 || self.jitter_ms > 0
  }

  /// How long to wait before delivering each copy. Empty if it is dropped.
  pub fn copies(&self, rng: &mut impl rand::Rng) -> Vec<Duration> {
    let mut chance = |percent| rng.random_range(0..100) < percent;
    let count = match (chance(self.drop_percent), self.duplicate_percent) {
      (true, _) => 0,
      (false, percent) if chance(percent) => 2,
      (false, _) => 1,
    };
    (0..count)
      .map(|_| {
        let earliest = self.delay_ms.saturating_sub(self.jitter_ms);
        let latest = self.delay_ms + self.jitter_ms;
        Duration::from_millis(rng.random_range(earliest..=latest))
      })
      .collect()
  }
}

impl std::fmt::Display for Rule {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    if self.hang {
      return f.write_str("hangs");
    }
    if self.cut {
      return f.write_str("cut");
    }
    let mut parts = Vec::new();
    if self.is_delayed() {
      parts.push(format!("delay {}±{} ms", self.delay_ms, self.jitter_ms));
    }
    if self.drop_percent > 0 {
      parts.push(format!("drop {}%", self.drop_percent));
    }
    if self.duplicate_percent > 0 {
      parts.push(format!("duplicate {}%", self.duplicate_percent));
    }
    if parts.is_empty() {
      parts.push("healthy".to_string());
    }
    f.write_str(&parts.join(", "))
  }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Fate {
  Sending,
  Waiting,
  Held,
  Delivered,
  Failed,
  Dropped,
  Cut,
}

#[derive(Debug, Clone, Serialize)]
pub struct Observed {
  #[serde(skip)]
  id: u64,
  at_ms: u64,
  from: u32,
  to: u32,
  kind: &'static str,
  term: u64,
  detail: String,
  /// Carries no entries and reports no progress.
  heartbeat: bool,
  pub fate: Fate,
  pub delay_ms: u64,
  pub copies: usize,
}

#[derive(Default)]
struct Traffic {
  next_id: u64,
  messages: VecDeque<Observed>,
  /// The last position each follower reported.
  reported: HashMap<Link, LogIndex>,
}

pub struct Network {
  rules: watch::Sender<HashMap<Link, Rule>>,
  traffic: Mutex<Traffic>,
}

pub fn is_link((from, to): Link) -> bool {
  from != to && NODES.contains(&from) && NODES.contains(&to)
}

impl Network {
  pub fn new() -> Self {
    Self {
      rules: watch::channel(HashMap::new()).0,
      traffic: Mutex::default(),
    }
  }

  pub fn rule(&self, link: Link) -> Rule {
    self.rules.borrow().get(&link).copied().unwrap_or_default()
  }

  pub fn rules(&self) -> Vec<(Link, Rule)> {
    let links = NODES
      .into_iter()
      .flat_map(|from| NODES.into_iter().map(move |to| (from, to)))
      .filter(|link| is_link(*link));
    links.map(|link| (link, self.rule(link))).collect()
  }

  pub fn set(&self, rules: impl IntoIterator<Item = (Link, Rule)>) {
    self.rules.send_modify(|current| current.extend(rules));
  }

  /// Returns once the link no longer hangs.
  pub async fn released(&self, link: Link) {
    let mut rules = self.rules.subscribe();
    let released = rules
      .wait_for(|rules| !rules.get(&link).is_some_and(|rule| rule.hang))
      .await;
    drop(released);
  }

  pub fn observe(
    &self,
    link: Link,
    message: &NodeToNodeMessage<KeyValueCommand>,
  ) -> u64 {
    let mut traffic = self.traffic.lock().expect("traffic mutex poisoned");
    let mut heartbeat = false;
    let (kind, detail) = match &message.body {
      NodeToNodeBody::PreVoteRequest {
        proposed_term,
        last_log_index,
        last_log_term,
      } => (
        "PreVoteRequest",
        format!(
          "for term {}, log ends at {last_log_index}, term {}",
          proposed_term.0, last_log_term.0
        ),
      ),
      NodeToNodeBody::PreVoteResponse {
        proposed_term,
        vote_granted,
      } => {
        let answer = if *vote_granted { "granted" } else { "refused" };
        (
          "PreVoteResponse",
          format!("{answer} for term {}", proposed_term.0),
        )
      }
      NodeToNodeBody::VoteRequest {
        last_log_index,
        last_log_term,
      } => (
        "VoteRequest",
        format!("log ends at {last_log_index}, term {}", last_log_term.0),
      ),
      NodeToNodeBody::VoteResponse { vote_granted } => (
        "VoteResponse",
        if *vote_granted { "granted" } else { "refused" }.to_string(),
      ),
      NodeToNodeBody::AppendEntriesRequest {
        prev_log_index,
        leader_commit_index,
        entries,
        ..
      } => {
        heartbeat = entries.is_empty();
        let count = entries.len();
        let detail = format!(
          "{count} after {prev_log_index}, committed {leader_commit_index}"
        );
        ("AppendEntries", detail)
      }
      NodeToNodeBody::AppendEntriesResponse { result } => {
        let detail = match result {
          AppendResult::Accepted { match_index } => {
            let before = traffic.reported.insert(link, *match_index);
            heartbeat = before == Some(*match_index);
            format!("accepted up to {match_index}")
          }
          AppendResult::Rejected { last_log_index } => {
            format!("rejected, log ends at {last_log_index}")
          }
        };
        ("AppendResponse", detail)
      }
    };
    let id = traffic.next_id;
    traffic.next_id += 1;
    traffic.messages.push_front(Observed {
      id,
      at_ms: SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64),
      from: link.0,
      to: link.1,
      kind,
      term: message.term.0,
      detail,
      heartbeat,
      fate: Fate::Sending,
      delay_ms: 0,
      copies: 1,
    });
    traffic.messages.truncate(MAX_MESSAGES);
    id
  }

  pub fn update(&self, id: u64, change: impl FnOnce(&mut Observed)) {
    let mut traffic = self.traffic.lock().expect("traffic mutex poisoned");
    let found = traffic.messages.iter_mut().find(|m| m.id == id);
    if let Some(message) = found {
      change(message);
    }
  }

  pub fn settle(&self, id: u64, fate: Fate) {
    self.update(id, |message| message.fate = fate);
  }

  /// For when the sender stopped waiting for an answer.
  pub fn abandon(&self, id: u64) {
    self.update(id, |message| {
      if matches!(message.fate, Fate::Sending | Fate::Held) {
        message.fate = Fate::Failed;
      }
    });
  }

  pub fn messages(&self) -> Vec<Observed> {
    let traffic = self.traffic.lock().expect("traffic mutex poisoned");
    traffic.messages.iter().cloned().collect()
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use rand::{SeedableRng, rngs::StdRng};

  fn average_copies(rule: Rule) -> f64 {
    let mut rng = StdRng::seed_from_u64(7);
    let total: usize = (0..10_000).map(|_| rule.copies(&mut rng).len()).sum();
    total as f64 / 10_000.0
  }

  #[test]
  fn percentages_are_respected() {
    let drop = |drop_percent| Rule {
      drop_percent,
      ..Rule::default()
    };
    assert_eq!(average_copies(drop(0)), 1.0);
    assert_eq!(average_copies(drop(100)), 0.0);
    assert!((average_copies(drop(20)) - 0.8).abs() < 0.03);
    let duplicate = Rule {
      duplicate_percent: 30,
      ..Rule::default()
    };
    assert!((average_copies(duplicate) - 1.3).abs() < 0.03);
  }

  #[test]
  fn jitter_stays_around_the_delay_and_never_goes_negative() {
    let mut rng = StdRng::seed_from_u64(7);
    let rule = Rule {
      delay_ms: 50,
      jitter_ms: 80,
      ..Rule::default()
    };
    let waits: Vec<_> = (0..1000)
      .flat_map(|_| rule.copies(&mut rng))
      .map(|wait| wait.as_millis())
      .collect();
    assert!(waits.iter().all(|wait| *wait <= 130));
    assert!(waits.iter().any(|wait| *wait < 20));
    assert!(waits.iter().any(|wait| *wait > 110));
  }

  #[test]
  fn impossible_rules_are_refused() {
    let drop = Rule {
      drop_percent: 101,
      ..Rule::default()
    };
    let delay = Rule {
      delay_ms: MAX_DELAY_MS + 1,
      ..Rule::default()
    };
    assert!(drop.validate().is_err());
    assert!(delay.validate().is_err());
    assert!(Rule::default().validate().is_ok());
  }

  #[test]
  fn a_repeated_acknowledgement_is_a_heartbeat() {
    let network = Network::new();
    for index in [4, 4, 5] {
      let result = AppendResult::Accepted {
        match_index: LogIndex(index),
      };
      let message = NodeToNodeMessage {
        from: clusterfuck::types::NodeId(2),
        term: clusterfuck::types::Term(1),
        body: NodeToNodeBody::AppendEntriesResponse { result },
      };
      network.observe((2, 1), &message);
    }
    let seen: Vec<_> = network.messages().iter().map(|m| m.heartbeat).collect();
    assert_eq!(seen, [false, true, false], "newest first");
  }
}
