use std::{collections::HashMap, sync::Arc, time::Duration};

use axum::{
  Router,
  body::Bytes,
  extract::{DefaultBodyLimit, State},
  http::{HeaderMap, Method, StatusCode, Uri, header},
  response::{IntoResponse, Response},
  routing::post,
};
use clusterfuck::{
  app::command::KeyValueCommand, raft::message::NodeToNodeMessage,
};
use tokio::{
  sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
  time::Instant,
};

use crate::{
  layout::NODES,
  network::{Fate, Link, Network, is_link},
};

/// Everything addressed to one node.
struct Proxy {
  client: reqwest::Client,
  network: Arc<Network>,
  to: u32,
  target: String,
  /// One per sender, so that a fixed delay keeps messages in order.
  queues: HashMap<u32, UnboundedSender<Delayed>>,
}

struct Delayed {
  id: u64,
  due: Instant,
  body: Bytes,
}

/// Applies the network's rules to `/raft` and forwards the rest untouched.
pub fn link_router(
  client: reqwest::Client,
  network: Arc<Network>,
  to: u32,
  target: String,
) -> Router {
  let mut queues = HashMap::new();
  let mut receivers = Vec::new();
  for from in NODES.into_iter().filter(|from| *from != to) {
    let (sender, receiver) = unbounded_channel();
    queues.insert(from, sender);
    receivers.push((from, receiver));
  }
  let proxy = Arc::new(Proxy {
    client,
    network,
    to,
    target,
    queues,
  });
  for (from, receiver) in receivers {
    // Weak, so that the queues close when the router goes away.
    tokio::spawn(deliver_in_order(Arc::downgrade(&proxy), from, receiver));
  }
  Router::new()
    .route("/raft", post(raft))
    .fallback(forward)
    // The node enforces its own limit.
    .layer(DefaultBodyLimit::disable())
    .with_state(proxy)
}

async fn deliver_in_order(
  proxy: std::sync::Weak<Proxy>,
  from: u32,
  mut queue: UnboundedReceiver<Delayed>,
) {
  while let Some(delayed) = queue.recv().await {
    tokio::time::sleep_until(delayed.due).await;
    let Some(proxy) = proxy.upgrade() else {
      return;
    };
    proxy.deliver_late(from, delayed.id, delayed.body).await;
  }
}

impl Proxy {
  /// For a message its sender already believes was delivered.
  async fn deliver_late(&self, from: u32, id: u64, body: Bytes) {
    let rule = self.network.rule((from, self.to));
    if rule.cut || rule.hang {
      self.network.settle(id, Fate::Cut);
      return;
    }
    let sent = self
      .client
      .post(format!("{}/raft", self.target))
      .header(header::CONTENT_TYPE, "application/json")
      .body(body)
      .send()
      .await;
    let fate = match sent {
      Ok(response) if response.status().is_success() => Fate::Delivered,
      _ => Fate::Failed,
    };
    self.network.settle(id, fate);
  }
}

struct AbandonOnDrop {
  network: Arc<Network>,
  id: u64,
}

impl Drop for AbandonOnDrop {
  fn drop(&mut self) {
    self.network.abandon(self.id);
  }
}

async fn raft(
  State(proxy): State<Arc<Proxy>>,
  method: Method,
  uri: Uri,
  headers: HeaderMap,
  body: Bytes,
) -> Response {
  let parsed =
    serde_json::from_slice::<NodeToNodeMessage<KeyValueCommand>>(&body);
  let link: Link = match &parsed {
    Ok(message) => (message.from.0, proxy.to),
    Err(_) => (0, proxy.to),
  };
  let message = match parsed {
    Ok(message) if is_link(link) => message,
    // Not ours to judge. The node will refuse it.
    _ => return forward(State(proxy), method, uri, headers, body).await,
  };
  let network = proxy.network.clone();
  let id = network.observe(link, &message);
  drop(message);

  // Our future is dropped when the sender hangs up.
  let _abandoned = AbandonOnDrop {
    network: network.clone(),
    id,
  };

  let rule = network.rule(link);
  if rule.hang {
    network.settle(id, Fate::Held);
    network.released(link).await;
    network.settle(id, Fate::Failed);
    return (StatusCode::SERVICE_UNAVAILABLE, "the link hung").into_response();
  }
  if rule.cut {
    network.settle(id, Fate::Cut);
    return StatusCode::OK.into_response();
  }
  let copies = rule.copies(&mut rand::rng());
  network.update(id, |message| message.copies = copies.len());
  if copies.is_empty() {
    network.settle(id, Fate::Dropped);
    return StatusCode::OK.into_response();
  }

  if !rule.is_delayed() {
    let mut last = StatusCode::OK.into_response();
    for _ in copies {
      let again = (method.clone(), uri.clone(), headers.clone(), body.clone());
      let state = State(proxy.clone());
      last = forward(state, again.0, again.1, again.2, again.3).await;
    }
    let delivered = last.status().is_success();
    let fate = if delivered {
      Fate::Delivered
    } else {
      Fate::Failed
    };
    network.settle(id, fate);
    return last;
  }

  // The node sends to each peer one at a time, so waiting here would limit its
  // throughput instead of adding latency.
  network.update(id, |message| {
    message.fate = Fate::Waiting;
    let longest = copies.iter().max().copied().unwrap_or(Duration::ZERO);
    message.delay_ms = longest.as_millis() as u64;
  });
  for wait in copies {
    let body = body.clone();
    if rule.jitter_ms == 0 {
      let due = Instant::now() + wait;
      let _ = proxy.queues[&link.0].send(Delayed { id, due, body });
    } else {
      let proxy = proxy.clone();
      tokio::spawn(async move {
        tokio::time::sleep(wait).await;
        proxy.deliver_late(link.0, id, body).await;
      });
    }
  }
  StatusCode::OK.into_response()
}

async fn forward(
  State(proxy): State<Arc<Proxy>>,
  method: Method,
  uri: Uri,
  mut headers: HeaderMap,
  body: Bytes,
) -> Response {
  headers.remove(header::HOST);
  let path = uri.path_and_query().map_or("/", |path| path.as_str());
  let request = proxy
    .client
    .request(method, format!("{}{path}", proxy.target))
    .headers(headers)
    .body(body);
  match request.send().await {
    Ok(response) => {
      let status = response.status();
      let mut headers = response.headers().clone();
      headers.remove(header::TRANSFER_ENCODING);
      headers.remove(header::CONNECTION);
      match response.bytes().await {
        Ok(body) => (status, headers, body).into_response(),
        Err(e) => (StatusCode::BAD_GATEWAY, e.to_string()).into_response(),
      }
    }
    Err(e) => (StatusCode::BAD_GATEWAY, e.to_string()).into_response(),
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::network::Rule;
  use axum::routing::post;
  use clusterfuck::{
    raft::message::NodeToNodeBody,
    types::{NodeId, Term},
  };
  use std::sync::Mutex;

  async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await });
    url
  }

  fn client() -> reqwest::Client {
    reqwest::Client::builder()
      .redirect(reqwest::redirect::Policy::none())
      .build()
      .unwrap()
  }

  /// Node 2, which remembers the terms it was sent, behind a link.
  struct Peer {
    url: String,
    network: Arc<Network>,
    received: Arc<Mutex<Vec<u64>>>,
  }

  impl Peer {
    async fn new() -> Self {
      let received = Arc::new(Mutex::new(Vec::new()));
      let seen = received.clone();
      let node = Router::new()
        .route(
          "/raft",
          post(|body: Bytes| async move {
            let message: NodeToNodeMessage<KeyValueCommand> =
              serde_json::from_slice(&body).unwrap();
            seen.lock().unwrap().push(message.term.0);
          }),
        )
        .route("/store/k", post(|| async { "stored" }));
      let network = Arc::new(Network::new());
      let target = serve(node).await;
      let router = link_router(client(), network.clone(), 2, target);
      Self {
        url: serve(router).await,
        network,
        received,
      }
    }

    fn rule(&self, rule: Rule) {
      self.network.set([((1, 2), rule)]);
    }

    async fn send(&self, from: u32, term: u64) -> StatusCode {
      let message: NodeToNodeMessage<KeyValueCommand> = NodeToNodeMessage {
        from: NodeId(from),
        term: Term(term),
        body: NodeToNodeBody::VoteResponse { vote_granted: true },
      };
      let request = client().post(format!("{}/raft", self.url)).json(&message);
      request.send().await.unwrap().status()
    }

    fn received(&self) -> Vec<u64> {
      self.received.lock().unwrap().clone()
    }

    async fn settles_at(&self, count: usize) -> Vec<u64> {
      for _ in 0..200 {
        if self.received().len() >= count {
          break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
      }
      self.received()
    }
  }

  #[tokio::test]
  async fn bodies_statuses_and_redirects_pass_through() {
    let node = Router::new().route(
      "/store/{key}",
      post(|uri: Uri, body: String| async move {
        (
          StatusCode::TEMPORARY_REDIRECT,
          [("location", "http://localhost:9081/x")],
          format!("{} {}", uri.path(), body.len()),
        )
      })
      .layer(DefaultBodyLimit::disable()),
    );
    let network = Arc::new(Network::new());
    let target = serve(node).await;
    let url = serve(link_router(client(), network, 2, target)).await;
    let response = client()
      .post(format!("{url}/store/a%2Fb"))
      .body("v".repeat(3 * 1024 * 1024))
      .send()
      .await
      .unwrap();
    assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(response.headers()["location"], "http://localhost:9081/x");
    assert_eq!(response.text().await.unwrap(), "/store/a%2Fb 3145728");
  }

  #[tokio::test]
  async fn a_dead_node_is_an_error_to_the_sender() {
    let dead = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = format!("http://{}", dead.local_addr().unwrap());
    drop(dead);
    let network = Arc::new(Network::new());
    let url = serve(link_router(client(), network, 2, target)).await;
    let response = client().post(url).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
  }

  #[tokio::test]
  async fn a_cut_is_silent_one_way_and_spares_clients() {
    let peer = Peer::new().await;
    peer.rule(Rule {
      cut: true,
      ..Rule::default()
    });
    assert_eq!(peer.send(1, 10).await, StatusCode::OK);
    assert_eq!(peer.send(3, 30).await, StatusCode::OK);
    assert_eq!(peer.received(), [30]);
    let store = client().post(format!("{}/store/k", peer.url));
    assert_eq!(store.send().await.unwrap().text().await.unwrap(), "stored");
  }

  #[tokio::test]
  async fn a_fixed_delay_does_not_block_the_sender_and_keeps_order() {
    let peer = Peer::new().await;
    peer.rule(Rule {
      delay_ms: 300,
      ..Rule::default()
    });
    let terms: Vec<u64> = (1..=20).collect();
    let started = Instant::now();
    for term in &terms {
      assert_eq!(peer.send(1, *term).await, StatusCode::OK);
    }
    assert!(
      started.elapsed() < Duration::from_secs(3),
      "sender was blocked"
    );
    assert_eq!(peer.settles_at(20).await, terms);
    assert!(started.elapsed() >= Duration::from_millis(300));
  }

  #[tokio::test]
  async fn cutting_a_link_discards_what_is_still_waiting() {
    let peer = Peer::new().await;
    peer.rule(Rule {
      delay_ms: 200,
      ..Rule::default()
    });
    peer.send(1, 10).await;
    peer.rule(Rule {
      cut: true,
      ..Rule::default()
    });
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(peer.received().is_empty());
    assert_eq!(peer.network.messages()[0].fate, Fate::Cut);
  }

  #[tokio::test]
  async fn duplicates_arrive_twice() {
    let peer = Peer::new().await;
    for delay_ms in [0, 20] {
      peer.rule(Rule {
        duplicate_percent: 100,
        delay_ms,
        ..Rule::default()
      });
      peer.send(1, delay_ms).await;
    }
    assert_eq!(peer.settles_at(4).await, [0, 0, 20, 20]);
  }

  #[tokio::test]
  async fn a_hung_link_answers_only_when_released() {
    let peer = Peer::new().await;
    peer.rule(Rule {
      hang: true,
      ..Rule::default()
    });
    let sending = peer.send(1, 10);
    tokio::pin!(sending);
    let early =
      tokio::time::timeout(Duration::from_millis(200), &mut sending).await;
    assert!(early.is_err(), "answered while hung");
    peer.rule(Rule::default());
    assert_eq!(sending.await, StatusCode::SERVICE_UNAVAILABLE);
    assert!(peer.received().is_empty());
  }

  #[tokio::test]
  async fn a_sender_that_gives_up_on_a_hung_link_is_recorded() {
    let peer = Peer::new().await;
    peer.rule(Rule {
      hang: true,
      ..Rule::default()
    });
    let wait = Duration::from_millis(100);
    assert!(tokio::time::timeout(wait, peer.send(1, 10)).await.is_err());
    for _ in 0..100 {
      if peer.network.messages()[0].fate == Fate::Failed {
        break;
      }
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(peer.network.messages()[0].fate, Fate::Failed);
  }
}
