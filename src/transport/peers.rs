use std::collections::HashMap;

use crate::{transport::remote_node_ref::RemoteNodeRef, types::NodeId};

/// Parses `1=localhost:8080,2=localhost:8081`.
pub fn parse_peers(
  input: &str,
) -> Result<HashMap<NodeId, RemoteNodeRef>, String> {
  let mut peers = HashMap::new();
  for item in input.split(',').map(str::trim) {
    let malformed = || format!("{item:?} is not <id>=<host>:<port>");
    let (id, address) = item.split_once('=').ok_or_else(malformed)?;
    let (host, port) = address.rsplit_once(':').ok_or_else(malformed)?;
    let id = NodeId(id.parse().map_err(|_| malformed())?);
    let port = port.parse().map_err(|_| malformed())?;
    if host.is_empty() {
      return Err(malformed());
    }
    let node_ref = RemoteNodeRef::new(id, host.to_string(), port);
    if peers.insert(id, node_ref).is_some() {
      return Err(format!("node {} is listed twice", id.0));
    }
  }
  Ok(peers)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn parses_every_member() {
    let peers = parse_peers("1=localhost:8080, 2=10.0.0.2:9081").unwrap();
    assert_eq!(peers.len(), 2);
    assert_eq!(peers[&NodeId(2)].base_url(), "http://10.0.0.2:9081");
  }

  #[test]
  fn malformed_lists_are_refused() {
    for input in ["", "1", "1=host", "x=host:1", "1=host:x", "1=:80", "1=h:1,"]
    {
      assert!(parse_peers(input).is_err(), "{input:?} was accepted");
    }
  }

  #[test]
  fn a_repeated_id_is_refused() {
    assert!(parse_peers("1=a:1,1=b:2").is_err());
  }
}
