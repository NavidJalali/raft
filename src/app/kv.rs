use std::{
  collections::HashMap,
  sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
  },
};
use tokio::sync::RwLock;
use tracing::warn;

use crate::{
  app::{
    command::KeyValueCommand,
    state_machine::{Apply, StateMachine},
  },
  types::{EntryData, LogIndex},
};
use async_trait::async_trait;

#[async_trait]
pub trait Store {
  async fn get(&self, key: String) -> Option<String>;
}

#[derive(Clone)]
pub struct KVApp {
  store: Arc<RwLock<HashMap<String, String>>>,
  applied: Arc<AtomicU64>,
  pub sender: tokio::sync::mpsc::UnboundedSender<Apply<KeyValueCommand>>,
}

impl KVApp {
  pub async fn new() -> Self {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let store = Arc::new(RwLock::new(HashMap::new()));
    let applied = Arc::new(AtomicU64::new(0));
    let inner_store = store.clone();
    let inner_applied = applied.clone();
    tokio::spawn(async move {
      while let Some(Apply { index, data }) = rx.recv().await {
        // Already applied.
        if index.0 <= inner_applied.load(Ordering::Acquire) {
          warn!("Ignoring {} which has already been applied", index);
          continue;
        }
        match data {
          EntryData::Noop | EntryData::Command(KeyValueCommand::Get(_)) => {}
          EntryData::Command(KeyValueCommand::Put(k, v)) => {
            let mut store = inner_store.write().await;
            store.insert(k, v);
          }
          EntryData::Command(KeyValueCommand::Delete(k)) => {
            let mut store = inner_store.write().await;
            store.remove(&k);
          }
        }
        inner_applied.store(index.0, Ordering::Release);
      }
    });
    Self {
      store,
      applied,
      sender: tx,
    }
  }
}

impl StateMachine for KVApp {
  /// May lag by one.
  fn applied_index(&self) -> LogIndex {
    LogIndex(self.applied.load(Ordering::Acquire))
  }
}

#[async_trait]
impl Store for KVApp {
  async fn get(&self, key: String) -> Option<String> {
    let store = self.store.read().await;
    store.get(&key).cloned()
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[tokio::test]
  async fn a_noop_is_applied_without_changing_the_store() {
    let app = KVApp::new().await;
    let put = KeyValueCommand::Put("k".to_string(), "v".to_string());
    for (index, data) in [(1, EntryData::Command(put)), (2, EntryData::Noop)] {
      let index = LogIndex(index);
      app.sender.send(Apply { index, data }).expect("running");
    }
    for _ in 0..100 {
      if app.applied_index() == LogIndex(2) {
        break;
      }
      tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(app.applied_index(), LogIndex(2));
    assert_eq!(app.get("k".to_string()).await.as_deref(), Some("v"));
  }
}
