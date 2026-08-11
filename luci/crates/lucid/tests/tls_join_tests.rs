//! Two-node join over TLS — the flow a user actually performs.
//!
//! Host runs `/create`, guest runs `/join <invite>@<host>:<port>`.
//! Both sides must then list each other, with the guest's resources visible.

use luci_common::*;
use lucid::daemon::{Daemon, NetworkManager};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// Redirect Config::save/load to a temp file. join/create persist the config
/// globally; without this, a test would overwrite the real user config.json.
fn isolate_config() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let dir = std::env::temp_dir().join(format!("luci-test-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).ok();
        std::env::set_var("LUCI_CONFIG_PATH", dir.join("config.json"));
    });
}

fn make_config(name: &str, data_dir: &PathBuf, node_port: u16, daemon_port: u16) -> Config {
    isolate_config();
    Config {
        node_id: NodeId::new(),
        node_name: name.to_string(),
        network_id: None,
        network_name: None,
        daemon_port,
        node_port,
        discovery_port: node_port + 1000,
        log_level: "debug".to_string(),
        data_dir: data_dir.clone(),
        contribute_ram_percent: 60,
        contribute_gpu: false,
        max_jobs: 4,
        auth_token: uuid::Uuid::new_v4().to_string(),
        tls_enabled: true,
        node_public_key: None,
    }
}

async fn start_tls_daemon(name: &str, data_dir: &PathBuf, node_port: u16, daemon_port: u16) -> Arc<Daemon> {
    let config = make_config(name, data_dir, node_port, daemon_port);
    config.ensure_dirs().unwrap();

    let daemon = Arc::new(Daemon::new(config).await.unwrap());

    let d = daemon.clone();
    let listener = d.network.start_listener().await.unwrap();
    let state = d.state.clone();
    let peers = d.network.peers.clone();
    let config = d.config.clone();
    let tls_acceptor = d.network.tls_acceptor();
    let network = d.network.clone();

    tokio::spawn(async move {
        let node_id = config.node_id.clone();
        loop {
            match listener.accept().await {
                Ok((stream, addr)) => {
                    let nid = node_id.clone();
                    let peers = peers.clone();
                    let state_clone = state.clone();
                    let acceptor = tls_acceptor.clone();
                    let network = network.clone();
                    tokio::spawn(async move {
                        NetworkManager::handle_connection(
                            stream,
                            addr,
                            nid.to_string(),
                            peers,
                            state_clone,
                            acceptor,
                            network,
                        )
                        .await;
                    });
                }
                Err(_) => break,
            }
        }
    });

    // Resource collector + heartbeat loops, as the real daemon runs them.
    let resource_state = daemon.state.clone();
    let resource_config = daemon.config.clone();
    let collector = daemon.resource_collector.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        loop {
            interval.tick().await;
            let snapshot = collector.collect().await;
            let mut state = resource_state.write().await;
            let node_id = resource_config.node_id.clone();
            if let Some(node_state) = state.nodes.get_mut(&node_id) {
                node_state.resources = Some(snapshot);
                node_state.last_heartbeat = chrono::Utc::now();
            }
        }
    });

    let heartbeat_state = daemon.state.clone();
    let heartbeat_config = daemon.config.clone();
    let heartbeat_peers = daemon.network.peers.clone();
    let heartbeat_network = daemon.network.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        loop {
            interval.tick().await;
            let state = heartbeat_state.read().await;
            let local = state
                .nodes
                .get(&heartbeat_config.node_id)
                .and_then(|n| n.resources.clone());
            drop(state);
            if let Some(resources) = local {
                // Collect first — never await while holding a DashMap guard.
                let addrs: Vec<String> = heartbeat_peers
                    .iter()
                    .map(|p| format!("{}:{}", p.addr.ip(), p.addr.port()))
                    .collect();
                for addr in addrs {
                    let _ = heartbeat_network
                        .send_heartbeat(&addr, &heartbeat_config.node_id.to_string(), resources.clone(), "online")
                        .await;
                }
            }
        }
    });

    daemon
}

fn resource_of(daemon: &Daemon, node_id: &NodeId) -> Option<ResourceSnapshot> {
    daemon.state.try_read().ok()?.nodes.get(node_id)?.resources.clone()
}

#[tokio::test]
async fn tls_join_is_bidirectional() {
    let temp = tempfile::tempdir().unwrap();

    let host = start_tls_daemon("host", &temp.path().join("host"), 19500, 19600).await;
    let guest = start_tls_daemon("guest", &temp.path().join("guest"), 19501, 19601).await;

    let (network_id, invite) = host.create_network("office").await;
    assert!(!network_id.is_empty());

    // The invite must carry the host address, otherwise the guest joins locally only.
    let invite_str = invite.to_string();
    assert!(
        invite.addr().is_some(),
        "invite must carry the host address, got '{}'",
        invite_str
    );

    let fp = invite.fingerprint().expect("invite must carry fingerprint");
    guest
        .join_network(&format!("{}@127.0.0.1:{}#{}", invite.code_part(), host.config.node_port, fp), false)
        .await
        .expect("guest must join the host");

    tokio::time::sleep(Duration::from_millis(500)).await;

    let host_devices = host.get_devices().await;
    let guest_devices = guest.get_devices().await;
    assert!(
        host_devices.len() >= 2,
        "host must see the guest, sees {:?}",
        host_devices.iter().map(|d| d.info.name.clone()).collect::<Vec<_>>()
    );
    assert!(
        guest_devices.len() >= 2,
        "guest must see the host, sees {:?}",
        guest_devices.iter().map(|d| d.info.name.clone()).collect::<Vec<_>>()
    );

    // Resources arrive with the first heartbeat, which fires up to one tick
    // after the join — poll instead of asserting at a fixed moment. Look up by
    // node id: the guest records the host under its id, not its friendly name.
    let host_id = host.config.node_id.clone();
    let guest_id = guest.config.node_id.clone();
    let host_key = host_id.to_string();
    let guest_key = guest_id.to_string();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    loop {
        let host_ok = host
            .get_device(&guest_key)
            .await
            .as_ref()
            .and_then(|d| d.resources.as_ref())
            .is_some();
        let guest_ok = guest
            .get_device(&host_key)
            .await
            .as_ref()
            .and_then(|d| d.resources.as_ref())
            .is_some();
        if host_ok && guest_ok {
            break;
        }
        if tokio::time::Instant::now() > deadline {
            panic!(
                "resources must flow both ways (host sees guest resources: {}, guest sees host resources: {})",
                host_ok, guest_ok
            );
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // Silence unused warnings if the helpers above change shape.
    let _ = (resource_of(&host, &host_id), resource_of(&guest, &guest_id));
}
