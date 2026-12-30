use std::{
  collections::{HashMap, VecDeque},
  path::PathBuf,
  sync::{Arc, Mutex as SyncMutex},
  time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use axum::{
  Json, Router,
  extract::{Path, Request, State},
  http::{HeaderMap, Method, StatusCode, header},
  middleware::{self, Next},
  response::{Html, IntoResponse, Response},
  routing::{get, post},
};
use clusterfuck::http::routes::StatusResponse;
use serde::{Deserialize, Serialize};
use tokio::{sync::Mutex, task::JoinSet};

use crate::{
  layout::{self, DASHBOARD_PORT, NODES},
  network::{self, Network, Rule},
  process::{NodeProcess, ProcessState, WipeScope},
  view::{self, ClusterView, Observed},
};

const POLL_INTERVAL: Duration = Duration::from_millis(500);
const STATUS_TIMEOUT: Duration = Duration::from_millis(400);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_EVENTS: usize = 200;
const MAX_BURST: usize = 2000;
const BURST_CONCURRENCY: usize = 8;

type Shared = Arc<Dashboard>;

struct Observation {
  status: StatusResponse,
  at: Instant,
  fresh: bool,
}

#[derive(Clone, Serialize)]
struct Event {
  at_ms: u64,
  text: String,
}

pub struct Dashboard {
  nodes: HashMap<u32, Mutex<NodeProcess>>,
  observations: SyncMutex<HashMap<u32, Observation>>,
  events: SyncMutex<VecDeque<Event>>,
  network: Arc<Network>,
  client: reqwest::Client,
}

impl Dashboard {
  pub fn new(
    root: PathBuf,
    binary: PathBuf,
    client: reqwest::Client,
    network: Arc<Network>,
  ) -> Self {
    let nodes = NODES
      .into_iter()
      .map(|id| {
        let process = NodeProcess::new(id, root.clone(), binary.clone());
        (id, Mutex::new(process))
      })
      .collect();
    Self {
      nodes,
      observations: SyncMutex::default(),
      events: SyncMutex::default(),
      client,
      network,
    }
  }

  fn record(&self, text: String) {
    let at_ms = SystemTime::now()
      .duration_since(UNIX_EPOCH)
      .map_or(0, |elapsed| elapsed.as_millis() as u64);
    let mut events = self.events.lock().expect("events mutex poisoned");
    events.push_front(Event { at_ms, text });
    events.truncate(MAX_EVENTS);
  }

  /// Keeps the last known status on show until the node answers again.
  fn mark_stale(&self, id: u32) {
    let mut observations = self
      .observations
      .lock()
      .expect("observations mutex poisoned");
    if let Some(old) = observations.get_mut(&id) {
      old.fresh = false;
    }
  }

  /// A new process or an empty directory: the old status describes neither.
  fn forget(&self, id: u32) {
    self
      .observations
      .lock()
      .expect("observations mutex poisoned")
      .remove(&id);
  }

  pub async fn start_all(&self) {
    for id in NODES {
      let mut node = self.nodes[&id].lock().await;
      if node.state() == ProcessState::Stopped {
        self.forget(id);
        match node.start() {
          Ok(()) => self.record(format!("node {id} started")),
          Err(e) => self.record(format!("node {id} did not start: {e}")),
        }
      }
    }
  }

  pub async fn kill_all(&self) {
    for id in NODES {
      let mut node = self.nodes[&id].lock().await;
      if node.state() != ProcessState::Stopped {
        match node.kill().await {
          Ok(()) => self.record(format!("node {id} killed")),
          Err(e) => self.record(format!("node {id} was not killed: {e}")),
        }
      }
    }
  }

  async fn poll(&self) {
    for id in NODES {
      let exit = self.nodes[&id].lock().await.poll_exit();
      if let Some(reason) = exit {
        self.record(format!("node {id} exited by itself: {reason}"));
      }
    }
    let mut polls = JoinSet::new();
    for id in NODES {
      let request = self
        .client
        .get(format!("{}/status", layout::node_url(id)))
        .timeout(STATUS_TIMEOUT);
      polls.spawn(async move {
        let status = match request.send().await {
          Ok(response) => response.json::<StatusResponse>().await.ok(),
          Err(_) => None,
        };
        (id, status)
      });
    }
    while let Some(Ok((id, status))) = polls.join_next().await {
      self.observe(id, status);
    }
  }

  fn observe(&self, id: u32, status: Option<StatusResponse>) {
    let mut observations = self
      .observations
      .lock()
      .expect("observations mutex poisoned");
    let Some(status) = status else {
      if let Some(old) = observations.get_mut(&id) {
        old.fresh = false;
      }
      return;
    };
    let before = observations.get(&id).map(|old| &old.status);
    for event in view::changes(id, before, &status) {
      self.record(event);
    }
    let observation = Observation {
      status,
      at: Instant::now(),
      fresh: true,
    };
    observations.insert(id, observation);
  }

  async fn view(&self) -> ClusterView {
    let mut nodes = Vec::new();
    for id in NODES {
      let node = self.nodes[&id].lock().await;
      let observations = self
        .observations
        .lock()
        .expect("observations mutex poisoned");
      let seen = observations.get(&id);
      nodes.push(Observed {
        id,
        process: node.state(),
        exit: node.exit.clone(),
        disk: node.disk_usage(),
        status: seen.map(|seen| seen.status.clone()),
        fresh: node.state() == ProcessState::Running
          && seen.is_some_and(|seen| seen.fresh),
        seen_ms_ago: seen.map(|seen| seen.at.elapsed().as_millis() as u64),
      });
    }
    view::cluster_view(&nodes)
  }
}

pub async fn poll_forever(dashboard: Shared) {
  let mut ticker = tokio::time::interval(POLL_INTERVAL);
  loop {
    ticker.tick().await;
    dashboard.poll().await;
  }
}

pub fn router(dashboard: Shared) -> Router {
  Router::new()
    .route("/", get(|| async { Html(include_str!("index.html")) }))
    .route("/api/cluster", get(cluster))
    .route("/api/nodes/{id}/log", get(node_log))
    .route("/api/nodes/{id}/{action}", post(node_action))
    .route("/api/all/{action}", post(all_action))
    .route("/api/network", get(network).post(change_network))
    .route("/api/request", post(client_request))
    .route("/api/burst", post(burst))
    .with_state(dashboard)
    .layer(middleware::from_fn(only_our_page))
}

/// Keeps other web pages from killing processes or wiping data.
async fn only_our_page(request: Request, next: Next) -> Response {
  if is_ours(request.method(), request.headers()) {
    next.run(request).await
  } else {
    (StatusCode::FORBIDDEN, "not from the dashboard page").into_response()
  }
}

fn is_ours(method: &Method, headers: &HeaderMap) -> bool {
  let text = |name| headers.get(name).and_then(|value| value.to_str().ok());
  let hosts =
    ["127.0.0.1", "localhost"].map(|h| format!("{h}:{DASHBOARD_PORT}"));
  let Some(host) = text(header::HOST) else {
    return false;
  };
  hosts.iter().any(|ours| ours == host)
    && (method == Method::GET
      || text(header::ORIGIN) == Some(&format!("http://{host}")))
}

type ApiResult = Result<StatusCode, (StatusCode, String)>;

fn refused(reason: impl Into<String>) -> (StatusCode, String) {
  (StatusCode::CONFLICT, reason.into())
}

fn not_found() -> (StatusCode, String) {
  (StatusCode::NOT_FOUND, "no such node or action".to_string())
}

#[derive(Serialize)]
struct ClusterResponse {
  #[serde(flatten)]
  cluster: ClusterView,
  events: Vec<Event>,
}

async fn cluster(State(dashboard): State<Shared>) -> Json<ClusterResponse> {
  let cluster = dashboard.view().await;
  let events = dashboard.events.lock().expect("events mutex poisoned");
  Json(ClusterResponse {
    cluster,
    events: events.iter().cloned().collect(),
  })
}

async fn node_log(
  State(dashboard): State<Shared>,
  Path(id): Path<u32>,
) -> Result<Json<Vec<String>>, (StatusCode, String)> {
  let node = dashboard.nodes.get(&id).ok_or_else(not_found)?;
  Ok(Json(node.lock().await.tail()))
}

async fn node_action(
  State(dashboard): State<Shared>,
  Path((id, action)): Path<(u32, String)>,
) -> ApiResult {
  let node = dashboard.nodes.get(&id).ok_or_else(not_found)?;
  let mut node = node.lock().await;
  let (result, done) = match action.as_str() {
    "start" => (node.start(), "started"),
    "kill" => (node.kill().await, "killed"),
    "pause" => (node.pause(), "paused"),
    "resume" => (node.resume(), "resumed"),
    "wipe-log" => (node.wipe(WipeScope::Log), "had its log wiped"),
    "wipe-everything" => (node.wipe(WipeScope::Everything), "was wiped"),
    _ => return Err(not_found()),
  };
  result.map_err(refused)?;
  match action.as_str() {
    "kill" | "pause" => dashboard.mark_stale(id),
    "resume" => {}
    _ => dashboard.forget(id),
  }
  dashboard.record(format!("node {id} {done}"));
  Ok(StatusCode::NO_CONTENT)
}

async fn all_action(
  State(dashboard): State<Shared>,
  Path(action): Path<String>,
) -> ApiResult {
  match action.as_str() {
    "start" => dashboard.start_all().await,
    "kill" => dashboard.kill_all().await,
    _ => return Err(not_found()),
  }
  Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize, Deserialize)]
struct LinkRule {
  from: u32,
  to: u32,
  rule: Rule,
}

#[derive(Serialize)]
struct NetworkResponse {
  links: Vec<LinkRule>,
  messages: Vec<network::Observed>,
}

async fn network(State(dashboard): State<Shared>) -> Json<NetworkResponse> {
  let rules = dashboard.network.rules().into_iter();
  Json(NetworkResponse {
    links: rules
      .map(|((from, to), rule)| LinkRule { from, to, rule })
      .collect(),
    messages: dashboard.network.messages(),
  })
}

async fn change_network(
  State(dashboard): State<Shared>,
  Json(changes): Json<Vec<LinkRule>>,
) -> ApiResult {
  for change in &changes {
    if !network::is_link((change.from, change.to)) {
      return Err(not_found());
    }
    let valid = change.rule.validate();
    valid.map_err(|reason| (StatusCode::BAD_REQUEST, reason))?;
  }
  let before = dashboard.network.rules();
  let changes = changes.iter().map(|c| ((c.from, c.to), c.rule));
  dashboard.network.set(changes);
  for event in network_events(&before, &dashboard.network.rules()) {
    dashboard.record(event);
  }
  Ok(StatusCode::NO_CONTENT)
}

/// One line per kind of change, however many links it touched.
fn network_events(
  before: &[(network::Link, Rule)],
  after: &[(network::Link, Rule)],
) -> Vec<String> {
  let mut events: Vec<(String, Vec<String>)> = Vec::new();
  for ((link, rule), (_, old)) in after.iter().zip(before) {
    if rule == old {
      continue;
    }
    let (rule, link) = (rule.to_string(), format!("{} → {}", link.0, link.1));
    match events.iter_mut().find(|(seen, _)| *seen == rule) {
      Some((_, links)) => links.push(link),
      None => events.push((rule, vec![link])),
    }
  }
  let events = events.into_iter();
  events
    .map(|(rule, links)| {
      if links.len() == after.len() {
        format!("all links: {rule}")
      } else {
        format!("link {}: {rule}", links.join(", "))
      }
    })
    .collect()
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Operation {
  Get,
  Put,
  Delete,
}

#[derive(Deserialize)]
struct ClientRequest {
  node: u32,
  operation: Operation,
  key: String,
  #[serde(default)]
  value: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Verdict {
  Ok,
  Redirect,
  Failed,
  Unreachable,
  /// A write that may or may not take effect.
  Unknown,
}

#[derive(Serialize)]
struct ClientResponse {
  verdict: Verdict,
  status: Option<u16>,
  body: String,
  redirect_to: Option<u32>,
  elapsed_ms: u64,
}

fn store_url(node: u32, key: &str) -> Result<reqwest::Url, String> {
  if matches!(key, "" | "." | "..") {
    return Err(format!("{key:?} cannot be used as a key"));
  }
  let mut url = reqwest::Url::parse(&layout::node_url(node))
    .map_err(|error| error.to_string())?;
  url
    .path_segments_mut()
    .map_err(|()| "not a base url".to_string())?
    .extend(["store", key]);
  Ok(url)
}

async fn send(
  client: &reqwest::Client,
  request: &ClientRequest,
) -> Result<ClientResponse, String> {
  let url = store_url(request.node, &request.key)?;
  let builder = match request.operation {
    Operation::Get => client.get(url),
    Operation::Put => client.post(url).json(&request.value),
    Operation::Delete => client.delete(url),
  };
  let started = Instant::now();
  let sent = builder.timeout(REQUEST_TIMEOUT).send().await;
  let mut answer = ClientResponse {
    verdict: Verdict::Unknown,
    status: None,
    body: String::new(),
    redirect_to: None,
    elapsed_ms: 0,
  };
  match sent {
    Ok(response) => {
      let status = response.status();
      answer.status = Some(status.as_u16());
      answer.redirect_to = response
        .headers()
        .get(header::LOCATION)
        .and_then(|location| location.to_str().ok())
        .and_then(layout::node_for_location);
      answer.body = response.text().await.unwrap_or_default();
      answer.verdict = if status.is_success() {
        Verdict::Ok
      } else if status.is_redirection() {
        Verdict::Redirect
      } else if answer.body.contains("may still take effect") {
        Verdict::Unknown
      } else {
        Verdict::Failed
      };
    }
    Err(error) => {
      let harmless = error.is_connect() || request.operation == Operation::Get;
      if harmless {
        answer.verdict = Verdict::Unreachable;
      }
      answer.body = if error.is_timeout() {
        format!("no answer within {} s", REQUEST_TIMEOUT.as_secs())
      } else {
        error.to_string()
      };
    }
  }
  answer.elapsed_ms = started.elapsed().as_millis() as u64;
  Ok(answer)
}

fn check_node(id: u32) -> Result<(), (StatusCode, String)> {
  if NODES.contains(&id) {
    Ok(())
  } else {
    Err(not_found())
  }
}

async fn client_request(
  State(dashboard): State<Shared>,
  Json(request): Json<ClientRequest>,
) -> Result<Json<ClientResponse>, (StatusCode, String)> {
  check_node(request.node)?;
  send(&dashboard.client, &request)
    .await
    .map(Json)
    .map_err(|reason| (StatusCode::BAD_REQUEST, reason))
}

#[derive(Deserialize)]
struct Burst {
  node: u32,
  count: usize,
  value_bytes: usize,
}

#[derive(Default, Serialize)]
struct BurstResult {
  ok: usize,
  failed: usize,
  unknown: usize,
  elapsed_ms: u64,
}

/// Writes `burst-0`, `burst-1`... Follows one redirect per write.
async fn burst(
  State(dashboard): State<Shared>,
  Json(request): Json<Burst>,
) -> Result<Json<BurstResult>, (StatusCode, String)> {
  check_node(request.node)?;
  if request.count > MAX_BURST || request.value_bytes > 1024 * 1024 {
    let limit = format!("at most {MAX_BURST} writes of 1 MiB");
    return Err((StatusCode::BAD_REQUEST, limit));
  }
  let started = Instant::now();
  let mut result = BurstResult::default();
  let mut writes = JoinSet::new();
  let mut next = 0;
  loop {
    while next < request.count && writes.len() < BURST_CONCURRENCY {
      let client = dashboard.client.clone();
      let mut write = ClientRequest {
        node: request.node,
        operation: Operation::Put,
        key: format!("burst-{next}"),
        value: "x".repeat(request.value_bytes),
      };
      next += 1;
      writes.spawn(async move {
        let answer = send(&client, &write).await?;
        match answer.redirect_to {
          Some(leader) => {
            write.node = leader;
            send(&client, &write).await
          }
          None => Ok(answer),
        }
      });
    }
    match writes.join_next().await {
      None => break,
      Some(Ok(Ok(answer))) => match answer.verdict {
        Verdict::Ok => result.ok += 1,
        Verdict::Unknown => result.unknown += 1,
        _ => result.failed += 1,
      },
      Some(_) => result.failed += 1,
    }
  }
  result.elapsed_ms = started.elapsed().as_millis() as u64;
  dashboard.record(format!(
    "wrote {} of {} entries through node {}",
    result.ok, request.count, request.node
  ));
  Ok(Json(result))
}

#[cfg(test)]
mod tests {
  use super::*;

  fn headers(host: &str, origin: Option<&str>) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(header::HOST, host.parse().unwrap());
    if let Some(origin) = origin {
      headers.insert(header::ORIGIN, origin.parse().unwrap());
    }
    headers
  }

  #[test]
  fn only_our_own_page_may_change_things() {
    let ours = "127.0.0.1:8090";
    let post = Method::POST;
    assert!(is_ours(
      &post,
      &headers(ours, Some("http://127.0.0.1:8090"))
    ));
    assert!(!is_ours(&post, &headers(ours, Some("http://evil.example"))));
    assert!(!is_ours(&post, &headers(ours, None)));
    assert!(is_ours(&Method::GET, &headers(ours, None)));
    assert!(!is_ours(&Method::GET, &headers("evil.example:8090", None)));
  }

  #[test]
  fn links_that_changed_alike_share_an_event() {
    let network = Network::new();
    let before = network.rules();
    let cut = Rule {
      cut: true,
      ..Rule::default()
    };
    network.set([((1, 2), cut), ((2, 1), cut), ((3, 1), Rule::default())]);
    let events = network_events(&before, &network.rules());
    assert_eq!(events, ["link 1 → 2, 2 → 1: cut"]);

    let before = network.rules();
    let slow = Rule {
      delay_ms: 5,
      ..Rule::default()
    };
    network.set(before.iter().map(|(link, _)| (*link, slow)));
    let events = network_events(&before, &network.rules());
    assert_eq!(events, ["all links: delay 5±0 ms"]);
  }

  #[test]
  fn keys_reach_the_node_as_one_path_segment() {
    let url = store_url(2, "a b/c?d").unwrap();
    assert_eq!(url.as_str(), "http://localhost:8081/store/a%20b%2Fc%3Fd");
    for key in ["", ".", ".."] {
      assert!(store_url(1, key).is_err());
    }
  }
}
