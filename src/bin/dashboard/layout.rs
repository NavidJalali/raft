use std::path::{Path, PathBuf};

pub const NODES: [u32; 3] = [1, 2, 3];
pub const DASHBOARD_PORT: u16 = 8090;
pub const SEGMENT_BYTES: u64 = 16 * 1024;

const FIRST_NODE_PORT: u16 = 8080;
const FIRST_LINK_PORT: u16 = 9080;

pub fn node_port(id: u32) -> u16 {
  FIRST_NODE_PORT + id as u16 - 1
}

/// Peers reach `id` through this port.
pub fn link_port(id: u32) -> u16 {
  FIRST_LINK_PORT + id as u16 - 1
}

pub fn node_url(id: u32) -> String {
  format!("http://localhost:{}", node_port(id))
}

/// `id` binds its own address and reaches everyone else through the links.
pub fn peers_for(id: u32) -> String {
  NODES
    .map(|peer| {
      let port = if peer == id {
        node_port(peer)
      } else {
        link_port(peer)
      };
      format!("{peer}=localhost:{port}")
    })
    .join(",")
}

/// Which node a redirect points to, whether directly or through a link.
pub fn node_for_location(location: &str) -> Option<u32> {
  let port = reqwest::Url::parse(location).ok()?.port()?;
  NODES
    .into_iter()
    .find(|id| port == node_port(*id) || port == link_port(*id))
}

pub fn node_dir(root: &Path, id: u32) -> PathBuf {
  root.join(id.to_string())
}

pub fn log_file(root: &Path, id: u32) -> PathBuf {
  root.join(format!("{id}.log"))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_node_gets_its_own_address_and_links_to_the_others() {
    assert_eq!(
      peers_for(2),
      "1=localhost:9080,2=localhost:8081,3=localhost:9082"
    );
  }

  #[test]
  fn redirects_through_a_link_resolve_to_the_node() {
    let location = node_for_location("http://localhost:9082/store/a b");
    assert_eq!(location, Some(3));
    assert_eq!(node_for_location("http://localhost:8080/store/k"), Some(1));
    assert_eq!(node_for_location("http://localhost:1234/store/k"), None);
    assert_eq!(node_for_location("nonsense"), None);
  }
}
