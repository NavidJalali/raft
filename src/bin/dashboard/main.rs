//! Local cluster dashboard. See `docs/dashboard.md`.

mod api;
mod layout;
mod network;
mod process;
mod proxy;
mod view;

use std::{path::PathBuf, sync::Arc};

use tokio::net::TcpListener;

use crate::{api::Dashboard, network::Network};

#[tokio::main]
async fn main() {
  if let Err(reason) = run().await {
    eprintln!("dashboard: {reason}");
    std::process::exit(1);
  }
}

async fn run() -> Result<(), String> {
  let binary = std::env::current_exe()
    .map_err(|e| e.to_string())?
    .with_file_name("clusterfuck");
  if !binary.exists() {
    return Err(format!(
      "{} is missing, run `cargo build` first",
      binary.display()
    ));
  }

  // The nodes bind these themselves; this only checks that they will be able to.
  for id in layout::NODES {
    for host in ["127.0.0.1", "[::1]"] {
      bind(&format!("{host}:{}", layout::node_port(id))).await?;
    }
  }
  let page = bind(&format!("127.0.0.1:{}", layout::DASHBOARD_PORT)).await?;

  let root = PathBuf::from("data/dashboard");
  std::fs::create_dir_all(&root)
    .map_err(|e| format!("cannot create {}: {e}", root.display()))?;
  for id in layout::NODES {
    std::fs::write(layout::log_file(&root, id), "")
      .map_err(|e| format!("cannot reset the log of node {id}: {e}"))?;
  }

  let client = reqwest::Client::builder()
    .redirect(reqwest::redirect::Policy::none())
    .no_proxy()
    .build()
    .map_err(|e| e.to_string())?;

  let network = Arc::new(Network::new());
  for id in layout::NODES {
    let listener =
      bind(&format!("127.0.0.1:{}", layout::link_port(id))).await?;
    let link = proxy::link_router(
      client.clone(),
      network.clone(),
      id,
      layout::node_url(id),
    );
    tokio::spawn(async move { axum::serve(listener, link).await });
  }

  let dashboard = Arc::new(Dashboard::new(root, binary, client, network));
  dashboard.start_all().await;
  tokio::spawn(api::poll_forever(dashboard.clone()));

  println!("http://127.0.0.1:{}", layout::DASHBOARD_PORT);
  let router = api::router(dashboard.clone());
  let result = tokio::select! {
    served = axum::serve(page, router) => served.map_err(|e| e.to_string()),
    () = shutdown_signal() => Ok(()),
  };
  dashboard.kill_all().await;
  result
}

async fn bind(address: &str) -> Result<TcpListener, String> {
  TcpListener::bind(address)
    .await
    .map_err(|e| format!("cannot use {address}: {e}"))
}

async fn shutdown_signal() {
  use tokio::signal::unix::{SignalKind, signal};
  let mut terminate =
    signal(SignalKind::terminate()).expect("signal handlers are available");
  tokio::select! {
    _ = tokio::signal::ctrl_c() => {}
    _ = terminate.recv() => {}
  }
}
