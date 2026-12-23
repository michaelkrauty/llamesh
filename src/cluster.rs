use crate::api::TimedJson;
use crate::circuit_breaker::CircuitBreaker;
use crate::node_state::NodeState;
use crate::node_state::PeerState;
use crate::security::PeerIdentity;
use axum::{
    extract::{ConnectInfo, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    Json,
};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::Semaphore;
use tracing::{debug, info};

/// Per-request timeout for a single gossip exchange with a peer, applied on
/// both the Noise and plaintext transports. Bounds each request so an
/// unresponsive peer that accepts the connection but never replies cannot hold
/// a gossip task (and its concurrency permit) open indefinitely.
const GOSSIP_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Maximum time to establish an outbound peer connection, on both cluster
/// transports: TCP connect plus the Noise handshake and peer verification, or
/// TCP connect plus TLS. Mirrors the inbound handshake deadline, so a peer that
/// accepts connections but never completes a handshake cannot hold a request
/// before it is sent. Nothing has been sent when it expires, so the failure is a
/// transport error the forwarder can safely retry elsewhere.
pub const PEER_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// TCP keepalive for outbound peer connections, on both cluster transports. A
/// peer host that disappears without closing its connections (power loss, a
/// network partition) otherwise leaves a request waiting on the connection
/// indefinitely, because no data is outstanding for TCP to retransmit. Probing
/// after 15 seconds of silence, every 15 seconds, and giving up after 3
/// unanswered probes surfaces the loss within about a minute as a transport
/// error. A live peer's kernel answers the probes even while a long generation
/// sends no response bytes, so slow requests are unaffected.
pub const PEER_TCP_KEEPALIVE_TIME: std::time::Duration = std::time::Duration::from_secs(15);
pub const PEER_TCP_KEEPALIVE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15);
pub const PEER_TCP_KEEPALIVE_RETRIES: u32 = 3;

/// Give a reqwest client TCP keepalive that fails a silent connection after
/// `retries` unanswered probes. reqwest also sets `TCP_USER_TIMEOUT`, by
/// default to 30 seconds, and with it set the kernel fails a silent
/// connection once that long has passed with a probe outstanding, whatever
/// the probe count. So the user timeout is set to when the last probe goes
/// unanswered. It also bounds unacknowledged data to the same time.
pub fn with_tcp_keepalive(
    builder: reqwest::ClientBuilder,
    time: std::time::Duration,
    interval: std::time::Duration,
    retries: u32,
) -> reqwest::ClientBuilder {
    let builder = builder
        .tcp_keepalive(time)
        .tcp_keepalive_interval(interval)
        .tcp_keepalive_retries(retries);
    // reqwest sets the option only where the kernel has it.
    #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
    let builder = builder.tcp_user_timeout(time + interval * retries);
    builder
}

/// Apply [`PEER_TCP_KEEPALIVE_TIME`] and its companions to a connected socket.
pub fn set_peer_tcp_keepalive(stream: &tokio::net::TcpStream) -> std::io::Result<()> {
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(PEER_TCP_KEEPALIVE_TIME)
        .with_interval(PEER_TCP_KEEPALIVE_INTERVAL)
        .with_retries(PEER_TCP_KEEPALIVE_RETRIES);
    socket2::SockRef::from(stream).set_tcp_keepalive(&keepalive)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerInfo {
    pub node_id: String,
    pub address: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GossipMessage {
    pub origin: PeerState,
    pub known_peers: Vec<PeerInfo>,
}

/// Split gossip's URL-keyed circuits into those this round uses and those
/// to drop. A target uses its URL as the circuit key only while no stored
/// peer has that address; once one does, gossip keys it by that peer's node
/// id instead. Returns `(current, stale)`: the targets keyed by URL this
/// round, and the previously tracked URL keys that no longer are and are not
/// a known node id.
fn gossip_url_circuit_keys(
    tracked: &HashSet<String>,
    targets: &HashSet<String>,
    url_to_node_id: &HashMap<String, String>,
    known_node_ids: &HashSet<String>,
    own_address: &str,
) -> (HashSet<String>, HashSet<String>) {
    let current: HashSet<String> = targets
        .iter()
        .filter(|url| url.as_str() != own_address && !url_to_node_id.contains_key(*url))
        .cloned()
        .collect();
    let stale = tracked
        .difference(&current)
        .filter(|key| !known_node_ids.contains(*key))
        .cloned()
        .collect();
    (current, stale)
}

/// Remove the circuits of URL keys gossip no longer uses (see
/// [`gossip_url_circuit_keys`]) and add this round's URL keys to `tracked`.
async fn reconcile_gossip_url_circuits(
    circuit_breaker: &CircuitBreaker,
    tracked: &mut HashSet<String>,
    targets: &HashSet<String>,
    url_to_node_id: &HashMap<String, String>,
    known_node_ids: &HashSet<String>,
    own_address: &str,
) {
    let (current, stale) = gossip_url_circuit_keys(
        tracked,
        targets,
        url_to_node_id,
        known_node_ids,
        own_address,
    );
    circuit_breaker.forget(&stale).await;
    tracked.extend(current);
}

struct GossipRound {
    own_address: String,
    targets: HashSet<String>,
    url_to_node_id: HashMap<String, String>,
    known_peers_info: Vec<PeerInfo>,
}

/// Prune peers that have been silent past the expiry window and clean up their
/// per-peer bookkeeping. Returns the pruned node IDs.
async fn prune_dead_peers(state: &NodeState, now: u64) -> Vec<String> {
    let prune_timeout = state.peer_prune_secs();
    {
        let peers = state.peers.read().await;
        if !peers
            .values()
            .any(|peer| now.saturating_sub(peer.last_seen) > prune_timeout)
        {
            return Vec::new();
        }
    }

    let pruned = {
        let mut peers = state.peers.write().await;
        let pruned: Vec<String> = peers
            .iter()
            .filter(|(_, peer)| now.saturating_sub(peer.last_seen) > prune_timeout)
            .map(|(node_id, _)| node_id.clone())
            .collect();
        if pruned.is_empty() {
            return pruned;
        }

        for node_id in &pruned {
            peers.remove(node_id);
            info!(peer_node_id = %node_id, "Pruning dead peer after expiry window");
        }
        {
            let mut logged = state.logged_peer_versions.lock().unwrap();
            for node_id in &pruned {
                logged.remove(node_id);
            }
        }
        // Forget pruned circuits while still holding the peers lock so a
        // rejoining peer cannot recreate its circuit before cleanup runs.
        state.circuit_breaker.forget(&pruned).await;
        pruned
    };

    {
        let mut pending = state.peer_pending_forwards.write().await;
        for node_id in &pruned {
            if pending
                .get(node_id)
                .is_some_and(|count| count.load(std::sync::atomic::Ordering::Relaxed) == 0)
            {
                pending.remove(node_id);
            }
        }
    }

    pruned
}

async fn prepare_gossip_round(
    state: &NodeState,
    own_address: &str,
    now: u64,
    url_circuit_keys: &mut HashSet<String>,
) -> GossipRound {
    prune_dead_peers(state, now).await;

    let default_https = cluster_default_https(&state.config);
    let own_address = canonicalize_peer_url(own_address, default_https);
    let stale_timeout = state.peer_timeout_secs();

    // Collect all targets: seeds + mDNS-discovered + known peers
    let mut targets = HashSet::new();
    for seed in &state.config.cluster.peers {
        let url = canonicalize_peer_url(seed, default_https);
        if !url.is_empty() {
            targets.insert(url);
        }
    }

    // Add mDNS-discovered peers
    if let Some(ref discovery) = state.discovery {
        for addr in discovery.get_peer_addrs() {
            let url = canonicalize_peer_url(&addr, default_https);
            if !url.is_empty() {
                targets.insert(url);
            }
        }
    }

    let mut known_peers_info = Vec::new();
    // Map canonical URL -> node_id so circuit breaker keys match routing (which uses node_id)
    let mut url_to_node_id: HashMap<String, String> = HashMap::new();
    let mut known_node_ids = HashSet::new();

    {
        let peers = state.peers.read().await;
        for peer in peers.values() {
            if peer.node_id == state.config.node_id {
                continue;
            }
            let peer_url = canonicalize_peer_url(&peer.address, default_https);
            if !peer_url.is_empty() {
                targets.insert(peer_url.clone());
                // If a node was renamed at the same endpoint while the old entry
                // has not yet been pruned, prefer the fresher peer for URL lookup.
                let prefer = url_to_node_id
                    .get(&peer_url)
                    .and_then(|existing_id| peers.get(existing_id))
                    .is_none_or(|existing| peer.last_seen >= existing.last_seen);
                if prefer {
                    url_to_node_id.insert(peer_url.clone(), peer.node_id.clone());
                }
            }
            known_node_ids.insert(peer.node_id.clone());

            // Omit stale peers from transitive advertisements so dead peers are
            // not resurrected on restarted nodes.
            if !peer_url.is_empty() && now.saturating_sub(peer.last_seen) <= stale_timeout {
                known_peers_info.push(PeerInfo {
                    node_id: peer.node_id.clone(),
                    address: peer_url,
                });
            }
        }

        // Still holding the peers lock, so no peer, and so no node-id
        // circuit, can appear between reading the known node ids and
        // removing URL circuits; a node id is an arbitrary string and
        // could equal a URL gossip once used as a key.
        reconcile_gossip_url_circuits(
            &state.circuit_breaker,
            url_circuit_keys,
            &targets,
            &url_to_node_id,
            &known_node_ids,
            &own_address,
        )
        .await;
    }

    GossipRound {
        own_address,
        targets,
        url_to_node_id,
        known_peers_info,
    }
}

pub async fn start_gossip_loop(state: Arc<NodeState>) {
    if !state.config.cluster.enabled {
        return;
    }

    info!("Starting cluster gossip loop");
    let period = std::time::Duration::from_secs(state.config.cluster.gossip_interval_seconds);

    let client = state.cluster_client.clone();

    // Semaphore to limit concurrent gossip tasks
    let semaphore = Arc::new(Semaphore::new(state.config.cluster.max_concurrent_gossip));

    // Circuit breaker is now used for peer health tracking (via state.circuit_breaker)

    // Use tokio::time::interval so the first tick fires immediately (no initial sleep),
    // then subsequent ticks wait `gossip_interval_seconds`.
    let mut interval = tokio::time::interval(period);
    let gossip_trigger = state.gossip_trigger.clone();

    // URLs gossip has used as circuit-breaker keys. Gossip keys a target by
    // its URL until a stored peer has that address (a seed peer not heard
    // from yet), then by the peer's node id, so the URL's circuit stops
    // receiving results; it is dropped then, or once the address is no longer
    // a target, rather than exported with its last state for the life of the
    // process. Keys stay in the set after they are dropped, because a send
    // from an earlier round can complete later and recreate the circuit; the
    // next round removes it again. The set grows only with distinct URLs.
    let mut url_circuit_keys = HashSet::new();

    loop {
        // Wait for either the periodic interval or an instant gossip trigger
        // (fired when significant state changes occur: instance ready/stopped, drain, etc.)
        tokio::select! {
            _ = interval.tick() => {}
            _ = gossip_trigger.notified() => {}
        }
        // Read before the state snapshot: draining never reverts, so a round
        // that sees it also advertises the node as not ready.
        let announces_drain = state.draining.load(std::sync::atomic::Ordering::Relaxed);
        let my_state = state.get_gossip_peer_state().await;
        let mut sends = Vec::new();

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let round =
            prepare_gossip_round(&state, &my_state.address, now, &mut url_circuit_keys).await;

        // Gossip to all targets
        for peer_url in round.targets {
            // Don't gossip to self
            if peer_url == round.own_address {
                continue;
            }

            debug!("Gossiping to peer {}", peer_url);
            let url = format!("{}/cluster/gossip", peer_url.trim_end_matches('/'));
            let client = client.clone();
            let noise_context = state.noise_context.clone();

            let message = GossipMessage {
                origin: my_state.clone(),
                known_peers: round.known_peers_info.clone(),
            };

            // Acquire semaphore permit to limit concurrent tasks (with timeout).
            // The round that announces the drain takes none: it is sent once,
            // and waiting for permits held by earlier rounds could delay it
            // past the shutdown wait.
            let permit = if announces_drain {
                None
            } else {
                match tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    semaphore.clone().acquire_owned(),
                )
                .await
                {
                    Ok(Ok(permit)) => Some(permit),
                    Ok(Err(_)) => continue, // Semaphore closed (shouldn't happen)
                    Err(_) => {
                        debug!("Gossip to {} skipped: semaphore timeout", peer_url);
                        continue; // Skip this peer this round
                    }
                }
            };
            // Use node_id as circuit breaker key to match routing code,
            // falling back to URL for seed peers we haven't heard from yet
            let cb_key = round
                .url_to_node_id
                .get(&peer_url)
                .cloned()
                .unwrap_or_else(|| peer_url.clone());
            let expected_node_id = round.url_to_node_id.get(&peer_url).cloned();
            let circuit_breaker = state.circuit_breaker.clone();
            let capacity_notify = state.capacity_notify.clone();
            // Gossip always sends regardless of circuit state — it is the
            // cluster's standing health probe. Claim the recovery probe slot
            // when one is available so a gossip success while the circuit is
            // open is attributed as a recovery probe result; without traffic,
            // this is what closes the circuit after a peer comes back. When
            // the claim is denied (a routed request's probe is in flight),
            // this round's result carries no epoch and cannot drive
            // recovery, but closed-circuit failure counting still works.
            let gossip_probe_epoch = match circuit_breaker.try_claim_dispatch_sync(&cb_key) {
                crate::circuit_breaker::DispatchDecision::Admit { probe_epoch } => probe_epoch,
                crate::circuit_breaker::DispatchDecision::Deny => None,
            };

            // Spawn each gossip request to avoid head-of-line blocking in the loop
            let send = tokio::spawn(async move {
                let _permit = permit; // Hold permit until task completes
                if let Some(noise_context) = noise_context {
                    let mut headers = HeaderMap::new();
                    headers.insert(
                        axum::http::header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    );
                    match serde_json::to_vec(&message) {
                        Ok(body) => {
                            match crate::noise::transport::request(
                                &noise_context,
                                crate::noise::transport::OutboundNoiseRequest {
                                    peer_base_url: &peer_url,
                                    expected_peer_node_id: expected_node_id.as_deref(),
                                    method: "POST",
                                    path: "/cluster/gossip",
                                    headers: &headers,
                                    body: &body,
                                    timeout_duration: Some(GOSSIP_REQUEST_TIMEOUT),
                                },
                            )
                            .await
                            {
                                Ok(resp) => {
                                    let status = resp.head.status;
                                    // Bound the body drain by the same gossip timeout so a
                                    // peer that stalls mid-body cannot hang the gossip loop.
                                    let mut body =
                                        resp.into_body_stream(Some(GOSSIP_REQUEST_TIMEOUT));
                                    let mut drained = true;
                                    while let Some(chunk) = body.next().await {
                                        if let Err(e) = chunk {
                                            debug!(
                                                "Failed to drain Noise gossip response from {}: {}",
                                                peer_url, e
                                            );
                                            drained = false;
                                            break;
                                        }
                                    }
                                    // A 2xx head whose body could not be drained (e.g. the peer
                                    // stalled and tripped the read timeout) is a failed exchange,
                                    // not a healthy one — record it as such instead of success.
                                    if (200..300).contains(&status) && drained {
                                        if circuit_breaker
                                            .record_success(&cb_key, gossip_probe_epoch)
                                            .await
                                        {
                                            capacity_notify.notify_waiters();
                                        }
                                    } else {
                                        circuit_breaker
                                            .record_failure(&cb_key, gossip_probe_epoch)
                                            .await;
                                        debug!(
                                            "Failed to gossip to {} over Noise: HTTP {} (body drained: {})",
                                            peer_url, status, drained
                                        );
                                    }
                                }
                                Err(e) => {
                                    circuit_breaker
                                        .record_failure(&cb_key, gossip_probe_epoch)
                                        .await;
                                    debug!(
                                        "Failed to gossip to {} over Noise: {}",
                                        peer_url,
                                        crate::util::error_chain(&e)
                                    );
                                }
                            }
                        }
                        Err(e) => {
                            circuit_breaker
                                .record_failure(&cb_key, gossip_probe_epoch)
                                .await;
                            debug!("Failed to serialize gossip for {}: {}", peer_url, e);
                        }
                    }
                } else {
                    match client
                        .post(&url)
                        .json(&message)
                        .timeout(GOSSIP_REQUEST_TIMEOUT)
                        .send()
                        .await
                    {
                        Ok(resp) if resp.status().is_success() => {
                            // Record success - resets failure count, and on a
                            // recovery transition wakes parked routing waiters.
                            if circuit_breaker
                                .record_success(&cb_key, gossip_probe_epoch)
                                .await
                            {
                                capacity_notify.notify_waiters();
                            }
                        }
                        Ok(resp) => {
                            circuit_breaker
                                .record_failure(&cb_key, gossip_probe_epoch)
                                .await;
                            debug!("Failed to gossip to {}: HTTP {}", url, resp.status());
                        }
                        Err(e) => {
                            // Record failure - circuit breaker handles escalation and logging
                            circuit_breaker
                                .record_failure(&cb_key, gossip_probe_epoch)
                                .await;
                            debug!(
                                "Failed to gossip to {}: {}",
                                url,
                                crate::util::error_chain(&e)
                            );
                        }
                    }
                }
            });
            if announces_drain {
                sends.push(send);
            }
        }

        if announces_drain {
            // Shutdown waits for this before the process exits; otherwise an
            // idle node could exit before the round that tells peers it is
            // no longer ready has been sent.
            futures::future::join_all(sends).await;
            state.drain_gossip_sent.notify_one();
        }
    }
}

pub async fn handle_gossip(
    State(state): State<Arc<NodeState>>,
    maybe_identity: Option<ConnectInfo<PeerIdentity>>,
    maybe_socket: Option<ConnectInfo<std::net::SocketAddr>>,
    TimedJson(msg): TimedJson<GossipMessage>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    if !state.config.cluster.enabled {
        return Err((StatusCode::FORBIDDEN, "Cluster mode is disabled".into()));
    }

    let cluster_tls_enabled = state
        .config
        .cluster_tls
        .as_ref()
        .map(|c| c.enabled)
        .unwrap_or(false);
    if state.config.cluster.noise.enabled && !cluster_tls_enabled {
        return Err((
            StatusCode::UNAUTHORIZED,
            "Noise transport required for gossip".into(),
        ));
    }

    if state
        .config
        .cluster_tls
        .as_ref()
        .map(|c| c.enabled)
        .unwrap_or(false)
    {
        match maybe_identity {
            Some(ConnectInfo(identity)) => {
                if !identity.authenticated {
                    return Err((
                        StatusCode::UNAUTHORIZED,
                        "Client certificate required".into(),
                    ));
                }
                if let Some(cn) = identity.node_id {
                    if cn != msg.origin.node_id {
                        return Err((
                            StatusCode::FORBIDDEN,
                            format!(
                                "Certificate CN '{}' does not match Node ID '{}'",
                                cn, msg.origin.node_id
                            ),
                        ));
                    }
                } else {
                    return Err((
                        StatusCode::UNAUTHORIZED,
                        "Client certificate missing CN".into(),
                    ));
                }
            }
            None => {
                // Missing ConnectInfo implies connection didn't go through our TLS wrapper
                return Err((
                    StatusCode::UNAUTHORIZED,
                    "Mutual TLS required for gossip".into(),
                ));
            }
        }
    }

    // Extract the source address from the socket if available
    let source_addr = maybe_socket.map(|ConnectInfo(addr)| addr);
    process_gossip_message(&state, msg, source_addr).await;
    Ok(Json(serde_json::json!({"status": "ok"})))
}

/// Extract the host portion from a URL (e.g., "http://node-b:8080" -> "node-b")
fn extract_host_from_url(url: &str) -> &str {
    let after_scheme = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .unwrap_or(url);

    // Handle IPv6 addresses in brackets
    if after_scheme.starts_with('[') {
        after_scheme
            .find(']')
            .map(|idx| &after_scheme[1..idx])
            .unwrap_or(after_scheme)
    } else {
        // Regular host:port format - get everything before the colon
        after_scheme.split(':').next().unwrap_or(after_scheme)
    }
}

/// Check if an address URL contains a loopback address (127.x.x.x or localhost)
fn is_loopback_address(url: &str) -> bool {
    // Extract the host portion from URLs like "http://127.0.0.1:8080" or "http://localhost:8080"
    let after_scheme = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .unwrap_or(url);

    // Handle IPv6 addresses in brackets like [::1]:8080
    let host = if after_scheme.starts_with('[') {
        // Find the closing bracket
        after_scheme
            .find(']')
            .map(|idx| &after_scheme[..=idx])
            .unwrap_or(after_scheme)
    } else {
        // Regular host:port format
        after_scheme.split(':').next().unwrap_or("")
    };

    host == "localhost"
        || host == "127.0.0.1"
        || host.starts_with("127.")
        || host == "::1"
        || host == "[::1]"
}

fn cluster_default_https(config: &crate::config::NodeConfig) -> bool {
    config.cluster_tls.as_ref().is_some_and(|c| c.enabled)
        || config.server_tls.as_ref().is_some_and(|t| t.enabled)
}

fn parse_peer_url_with_default_scheme(address: &str, default_https: bool) -> Option<reqwest::Url> {
    let trimmed = address.trim();
    let url = reqwest::Url::parse(&if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        let scheme = if default_https { "https" } else { "http" };
        format!("{scheme}://{trimmed}")
    })
    .ok()?;
    matches!(url.scheme(), "http" | "https").then_some(url)
}

/// Compare configured URLs without guessing DNS aliases or dropping meaningful
/// scheme, port, or path differences. Bare peer addresses default to `https://`
/// when `default_https` is set and `http://` otherwise.
fn same_peer_url(left: &str, right: &str, default_https: bool) -> bool {
    matches!(
        (
            parse_peer_url_with_default_scheme(left, default_https),
            parse_peer_url_with_default_scheme(right, default_https),
        ),
        (Some(left), Some(right)) if left == right
    )
}

fn parse_peer_url(address: &str) -> Option<reqwest::Url> {
    parse_peer_url_with_default_scheme(address, false)
}

/// Canonicalize a peer base URL for consistent target deduplication,
/// self-skip comparison, circuit-breaker/node-ID lookup, and HTTP/Noise sends.
fn canonicalize_peer_url(address: &str, default_https: bool) -> String {
    let trimmed = address.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Some(url) = parse_peer_url_with_default_scheme(trimmed, default_https) {
        let serialized = url.as_str();
        return if url.query().is_none() && url.fragment().is_none() {
            serialized.trim_end_matches('/').to_string()
        } else {
            serialized.to_string()
        };
    }
    if trimmed.contains("://") {
        trimmed.trim_end_matches('/').to_string()
    } else {
        let scheme = if default_https { "https" } else { "http" };
        format!("{scheme}://{}", trimmed.trim_end_matches('/'))
    }
}

/// Whether `peer_version` must be rejected under the configured
/// `cluster.version_mismatch_action` policy.
pub fn is_peer_version_rejected(action: &str, peer_version: &str) -> bool {
    let local_version = env!("CARGO_PKG_VERSION");
    if peer_version == local_version {
        return false;
    }
    match action {
        "reject_any" => true,
        "reject_major" => {
            let local_major = local_version.split('.').next().unwrap_or("0");
            let peer_major = peer_version.split('.').next().unwrap_or("0");
            local_major != peer_major
        }
        _ => false,
    }
}

fn source_peer_url(advertised: &str, source: std::net::SocketAddr) -> Option<String> {
    // Dual-stack sockets can report IPv4 sources as mapped IPv6 addresses.
    let ip = source.ip().to_canonical();
    if ip.is_unspecified() || ip.is_multicast() {
        return None;
    }
    if matches!(ip, std::net::IpAddr::V4(ip) if ip.is_broadcast()) {
        return None;
    }
    // URL transports cannot retain a link-local IPv6 interface scope.
    if matches!(ip, std::net::IpAddr::V6(ip) if ip.is_unicast_link_local()) {
        return None;
    }
    let advertised = parse_peer_url(advertised)?;
    let port = advertised
        .port_or_known_default()
        .filter(|port| *port != 0)?;
    let endpoint = std::net::SocketAddr::new(ip, port);
    Some(format!("{}://{endpoint}", advertised.scheme()))
}

/// Decide whether a peer version mismatch should be logged now, recording the
/// version when it should. Returns `true` only when the peer's mismatched
/// version is newly seen or has changed since the last time we logged about that
/// peer — edge-triggering the log so a persistent skew is reported once per
/// distinct version rather than on every gossip round.
fn note_version_mismatch_for_logging(
    logged: &mut std::collections::HashMap<String, String>,
    node_id: &str,
    peer_version: &str,
) -> bool {
    if logged.get(node_id).map(String::as_str) == Some(peer_version) {
        false
    } else {
        logged.insert(node_id.to_string(), peer_version.to_string());
        true
    }
}

pub async fn process_gossip_message(
    state: &NodeState,
    msg: GossipMessage,
    source_addr: Option<std::net::SocketAddr>,
) {
    if msg.origin.node_id == state.config.node_id {
        debug!(
            node_id = %msg.origin.node_id,
            "Ignoring self-origin gossip message"
        );
        return;
    }

    let mut peers = state.peers.write().await;
    let mut peer_state = msg.origin;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Some(existing) = peers.get(&peer_state.node_id) {
        let timeout = state.peer_timeout_secs();
        let ordered = |peer: &PeerState| peer.gossip_epoch != 0 && peer.gossip_seq != 0;
        let newer = !ordered(existing)
            || (ordered(&peer_state)
                && if peer_state.gossip_epoch == existing.gossip_epoch {
                    peer_state.gossip_seq > existing.gossip_seq
                } else {
                    // A delayed previous process started in the same second can
                    // win once; the current process replaces it next round.
                    peer_state.started_at_unix >= existing.started_at_unix
                });
        if now.saturating_sub(existing.last_seen) <= timeout && !newer {
            debug!(peer_node_id = %peer_state.node_id, "Ignoring stale or duplicate gossip state");
            return;
        }
    }
    // Provenance belongs to this receiver, never to the incoming advertisement.
    peer_state.address_from_source = false;

    let local_version = env!("CARGO_PKG_VERSION");
    if peer_state.version != local_version {
        let action = &state.config.cluster.version_mismatch_action;
        let should_reject = is_peer_version_rejected(action, &peer_state.version);

        // Edge-trigger the mismatch log. This handler runs on every inbound
        // gossip (once per `gossip_interval_seconds` per peer), so logging on
        // each round floods the log for the entire duration of a version skew
        // (e.g. a rolling upgrade). Only log when this peer's version is first
        // seen or changes.
        //
        // LOCK_ORDER: `logged_peer_versions` is a synchronous leaf mutex held
        // only for this map access and never across `.await`, so it is outside
        // the async lock ordering documented on `NodeState`.
        let should_log = {
            let mut logged = state.logged_peer_versions.lock().unwrap();
            note_version_mismatch_for_logging(&mut logged, &peer_state.node_id, &peer_state.version)
        };

        if should_log {
            if should_reject {
                tracing::warn!(
                    event = "peer_rejected_version_mismatch",
                    peer_node_id = %peer_state.node_id,
                    peer_version = %peer_state.version,
                    local_version = %local_version,
                    action = %action,
                    "Rejecting peer due to version mismatch"
                );
            } else {
                tracing::warn!(
                    "Version mismatch detected: Peer {} is on version {}, but local node is on version {}",
                    peer_state.node_id,
                    peer_state.version,
                    local_version
                );
            }
        }

        if should_reject {
            let removed = peers.remove(&peer_state.node_id).is_some();
            if removed {
                drop(peers);
                state.capacity_notify.notify_waiters();
            }
            return; // Don't process this gossip message
        }
    } else {
        // Versions match: forget any remembered skew so that if this peer later
        // diverges again it is logged afresh, and the map does not retain stale
        // entries for peers that have caught up.
        state
            .logged_peer_versions
            .lock()
            .unwrap()
            .remove(&peer_state.node_id);
    }

    // Update the origin peer with local timestamp
    peer_state.last_seen = now;

    let default_https = cluster_default_https(&state.config);
    if !is_loopback_address(&peer_state.address) && !peer_state.address.contains("://") {
        let canonical = canonicalize_peer_url(&peer_state.address, default_https);
        if !canonical.is_empty() {
            peer_state.address = canonical;
        }
    }

    // Handle loopback address resolution
    // This handles the case where a peer has public_url unset and gossips 127.0.0.1
    if is_loopback_address(&peer_state.address) {
        let mut resolved = false;

        // Preserve authoritative/configured routes, but allow a locally inferred
        // endpoint to follow subsequent direct gossip after an address change.
        if let Some(existing) = peers.get(&peer_state.node_id) {
            if !is_loopback_address(&existing.address)
                && (!existing.address_from_source
                    || state
                        .config
                        .cluster
                        .peers
                        .iter()
                        .any(|seed| same_peer_url(seed, &existing.address, default_https)))
            {
                debug!(
                    "Preserving existing address {} for peer {} (gossiped address {} is loopback)",
                    existing.address, peer_state.node_id, peer_state.address
                );
                peer_state.address = existing.address.clone();
                resolved = true;
            }
        }

        // 2. Check if this peer matches one of our configured seed peers
        if !resolved {
            for seed_url in &state.config.cluster.peers {
                let canonical_seed = canonicalize_peer_url(seed_url, default_https);
                if canonical_seed.is_empty() {
                    continue;
                }
                let seed_host = extract_host_from_url(&canonical_seed);
                if seed_host == peer_state.node_id && !is_loopback_address(&canonical_seed) {
                    debug!(
                        "Using seed peer address {} for peer {} (gossiped address {} is loopback)",
                        canonical_seed, peer_state.node_id, peer_state.address
                    );
                    peer_state.address = canonical_seed;
                    resolved = true;
                    break;
                }
            }
        }

        // Refresh only inferred endpoints. The peer advertises its listener
        // port; the TCP source port is ephemeral and must never be routed to.
        if !resolved {
            let existing = peers.get(&peer_state.node_id);
            // Same-host peers may follow a loopback source, but local ingress
            // (for example a reverse proxy) must not replace a non-loopback route.
            let source = source_addr.filter(|source| {
                !source.ip().to_canonical().is_loopback()
                    || existing.is_none_or(|peer| is_loopback_address(&peer.address))
            });
            if let Some(derived_address) =
                source.and_then(|source| source_peer_url(&peer_state.address, source))
            {
                if existing.map(|peer| &peer.address) != Some(&derived_address) {
                    info!(
                        "Using derived address {} for peer {} from source socket (gossiped address {} is loopback)",
                        derived_address, peer_state.node_id, peer_state.address
                    );
                }
                peer_state.address = derived_address;
                peer_state.address_from_source = true;
            } else if let Some(existing) = existing {
                // Missing/unusable source information must not erase a working
                // fallback or make it authoritative for the next update.
                peer_state.address = existing.address.clone();
                peer_state.address_from_source = existing.address_from_source;
            }
        }
    }

    peers.insert(peer_state.node_id.clone(), peer_state);

    // Process transitive peers
    let my_id = &state.config.node_id;

    for info in msg.known_peers {
        if info.node_id == *my_id {
            continue;
        }

        // If we don't know this peer, insert a placeholder so we start gossiping to it
        if !peers.contains_key(&info.node_id) {
            let address = canonicalize_peer_url(&info.address, default_https);
            if address.is_empty() {
                continue;
            }
            info!(
                "Discovered new peer {} at {} via gossip",
                info.node_id, address
            );
            // Use current timestamp to prevent immediate timeout of placeholder peers.
            // Before this fix, last_seen: 0 would cause `now - 0 > timeout` to always be true.
            let now_secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            peers.insert(
                info.node_id.clone(),
                PeerState {
                    node_id: info.node_id,
                    address,
                    address_from_source: false,
                    version: "unknown".to_string(),
                    // Not yet heard from directly; filled in on first gossip.
                    llama_cpp_version: "unknown".to_string(),
                    last_seen: now_secs,
                    // 0 until the peer gossips its own start time directly.
                    started_at_unix: 0,
                    gossip_epoch: 0,
                    gossip_seq: 0,
                    supported_models: vec![],
                    active_instances: 0,
                    max_instances: 0,
                    current_requests: 0,
                    available_vram: 0,
                    available_sysmem: 0,
                    llamesh_vram_mb: 0,
                    llamesh_sysmem_mb: 0,
                    external_vram_mb: 0,
                    device_vram_used_mb: 0,
                    device_vram_total_mb: 0,
                    gpu_telemetry_available: false,
                    max_vram: 0,
                    max_sysmem: 0,
                    total_queue_length: 0,
                    model_stats: std::collections::HashMap::new(),
                    ready: false, // Unknown until we hear directly from this peer
                    loaded_models: vec![],
                },
            );
        }
    }

    // Release lock before notifying to avoid holding it during wakeup
    drop(peers);

    // Wake cluster-aware waiters - peer state may have changed
    // This allows route_or_wait() to re-check if any node now has capacity
    state.capacity_notify.notify_waiters();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build_manager::BuildManager;
    use crate::circuit_breaker::{CircuitBreaker, CircuitBreakerConfig, CircuitState};
    use crate::config::{
        ClusterConfig, Cookbook, HttpConfig, LlamaCppConfig, ModelDefaults, NodeConfig,
    };

    #[test]
    fn test_gossip_url_circuit_keys() {
        let tracked = ["mapped", "removed", "unmapped", "node-id", "own"]
            .map(String::from)
            .into_iter()
            .collect();
        let targets = ["mapped", "unmapped", "own", "new"]
            .map(String::from)
            .into_iter()
            .collect();
        let mapping = HashMap::from([("mapped".to_string(), "node-id".to_string())]);
        let node_ids = HashSet::from(["node-id".to_string()]);

        let (current, stale) =
            gossip_url_circuit_keys(&tracked, &targets, &mapping, &node_ids, "own");

        assert_eq!(
            current,
            HashSet::from(["unmapped".to_string(), "new".to_string()])
        );
        assert_eq!(
            stale,
            HashSet::from([
                "mapped".to_string(),
                "removed".to_string(),
                "own".to_string(),
            ])
        );
    }

    #[tokio::test]
    async fn test_reconcile_gossip_url_circuits_removes_late_results() {
        let cb = CircuitBreaker::new(CircuitBreakerConfig {
            failure_threshold: 1,
            ..Default::default()
        });
        let peer_url = "https://peer.example";
        let node_id = "peer-node";
        let own_address = "https://self.example";
        let targets = HashSet::from([peer_url.to_string()]);
        let mut tracked = HashSet::new();
        let mut mapping = HashMap::new();
        let node_ids = HashSet::from([node_id.to_string()]);
        cb.record_failure(peer_url, None).await;
        cb.record_failure(node_id, None).await;
        let node_state = cb.get_state(node_id).await;
        assert_eq!(node_state, CircuitState::Open);

        reconcile_gossip_url_circuits(
            &cb,
            &mut tracked,
            &targets,
            &mapping,
            &node_ids,
            own_address,
        )
        .await;
        assert!(tracked.contains(peer_url));
        assert_eq!(cb.get_state(peer_url).await, CircuitState::Open);

        mapping.insert(peer_url.to_string(), node_id.to_string());
        reconcile_gossip_url_circuits(
            &cb,
            &mut tracked,
            &targets,
            &mapping,
            &node_ids,
            own_address,
        )
        .await;
        let expected = HashMap::from([(node_id.to_string(), node_state)]);
        assert_eq!(cb.get_all_states().await, expected);
        assert!(tracked.contains(peer_url));

        cb.record_failure(peer_url, None).await;
        assert_eq!(cb.get_state(peer_url).await, CircuitState::Open);
        reconcile_gossip_url_circuits(
            &cb,
            &mut tracked,
            &targets,
            &mapping,
            &node_ids,
            own_address,
        )
        .await;
        assert_eq!(cb.get_all_states().await, expected);
    }

    fn minimal_node_config() -> NodeConfig {
        NodeConfig {
            node_id: "node-local".to_string(),
            listen_addr: "0.0.0.0:8080".to_string(),
            public_url: None,
            max_vram_mb: 1024,
            max_sysmem_mb: 1024,
            max_instances_per_node: 10,
            metrics_path: "./metrics.json".to_string(),
            default_model: "test".to_string(),
            model_defaults: ModelDefaults {
                max_concurrent_requests_per_instance: 1,
                max_queue_size_per_model: 1,
                max_instances_per_model: 1,
                max_wait_in_queue_ms: 500,
                max_request_duration_ms: 300_000,
                min_eviction_tenure_secs: 15,
            },
            llama_cpp_ports: None,
            llama_cpp: LlamaCppConfig {
                repo_url: "https://github.com/ggml-org/llama.cpp.git".into(),
                repo_path: "./llama.cpp".into(),
                build_path: "./llama.cpp/build".into(),
                binary_path: "./llama.cpp/bin/llama-server".into(),
                branch: "master".into(),
                build_args: vec![],
                build_command_args: vec![],
                auto_update_interval_seconds: 0,
                enabled: false,
                keep_builds: 3,
            },
            cluster: ClusterConfig {
                enabled: true,
                peers: vec![],
                gossip_interval_seconds: 5,
                max_concurrent_gossip: 16,
                discovery: crate::config::DiscoveryConfig {
                    mdns: false,
                    ..Default::default()
                },
                noise: Default::default(),
                circuit_breaker: Default::default(),
                version_mismatch_action: "warn".to_string(),
            },
            http: HttpConfig {
                request_body_limit_bytes: 1024,
                idle_timeout_seconds: 60,
                body_read_timeout_ms: 30_000,
                protocol_detect_timeout_ms: 10_000,
            },
            auth: None,
            server_tls: None,
            cluster_tls: None,
            shutdown_grace_period_seconds: 30,
            max_hops: 10,
            logging: None,
            max_total_queue_entries: 0,
            upstream_read_timeout_ms: 600_000,
            wedge_detector: crate::config::WedgeDetectorConfig::default(),
        }
    }

    /// Build a `PeerState` for a peer at a given version with otherwise
    /// unremarkable fields, for exercising version-skew handling.
    fn peer_state_with_version(node_id: &str, version: &str) -> PeerState {
        PeerState {
            node_id: node_id.to_string(),
            address: format!("http://{node_id}"),
            address_from_source: false,
            version: version.to_string(),
            llama_cpp_version: "unknown".to_string(),
            last_seen: 1000,
            started_at_unix: 0,
            gossip_epoch: 0,
            gossip_seq: 0,
            supported_models: vec![],
            active_instances: 0,
            max_instances: 8,
            current_requests: 0,
            available_vram: 1,
            available_sysmem: 1,
            llamesh_vram_mb: 0,
            llamesh_sysmem_mb: 0,
            external_vram_mb: 0,
            device_vram_used_mb: 0,
            device_vram_total_mb: 0,
            gpu_telemetry_available: false,
            max_vram: 16000,
            max_sysmem: 64000,
            total_queue_length: 0,
            model_stats: std::collections::HashMap::new(),
            ready: true,
            loaded_models: vec![],
        }
    }

    fn ordered_gossip(epoch: u64, seq: u64, started_at: u64, ready: bool) -> GossipMessage {
        let mut wire = serde_json::to_value(peer_state_with_version(
            "peer-ordered",
            env!("CARGO_PKG_VERSION"),
        ))
        .unwrap();
        wire["gossip_epoch"] = epoch.into();
        wire["gossip_seq"] = seq.into();
        wire["started_at_unix"] = started_at.into();
        wire["ready"] = ready.into();
        wire["current_requests"] = seq.into();
        GossipMessage {
            origin: serde_json::from_value(wire).unwrap(),
            known_peers: vec![],
        }
    }

    async fn receive_ordered_gossip(
        state: &NodeState,
        epoch: u64,
        seq: u64,
        started_at: u64,
        ready: bool,
    ) {
        process_gossip_message(state, ordered_gossip(epoch, seq, started_at, ready), None).await;
    }

    #[tokio::test]
    async fn gossip_ignores_older_and_duplicate_snapshots() {
        let state = address_test_state(&[]).await;
        receive_ordered_gossip(&state, 8, 2, 100, true).await;
        receive_ordered_gossip(&state, 8, 1, 100, false).await;
        assert_eq!(state.peers.read().await["peer-ordered"].current_requests, 2);
        receive_ordered_gossip(&state, 8, 2, 100, false).await;
        assert!(state.peers.read().await["peer-ordered"].ready);
        receive_ordered_gossip(&state, 8, 3, 100, false).await;
        let peers = state.peers.read().await;
        assert!(!peers["peer-ordered"].ready);
        assert_eq!(peers["peer-ordered"].current_requests, 3);
    }

    #[tokio::test]
    async fn gossip_delayed_ready_snapshot_cannot_undo_drain() {
        let state = address_test_state(&[]).await;
        receive_ordered_gossip(&state, 8, 2, 100, false).await;
        receive_ordered_gossip(&state, 8, 1, 100, true).await;
        assert!(!state.peers.read().await["peer-ordered"].ready);
    }

    #[tokio::test]
    async fn gossip_restart_accepts_later_or_equal_start_time() {
        for new_start in [101, 100] {
            let state = address_test_state(&[]).await;
            receive_ordered_gossip(&state, 8, 100, 100, true).await;
            // Epochs are random identities, so their numeric order is irrelevant.
            receive_ordered_gossip(&state, 2, 1, new_start, false).await;
            assert!(!state.peers.read().await["peer-ordered"].ready);
            if new_start > 100 {
                receive_ordered_gossip(&state, 8, 101, 100, true).await;
                assert!(!state.peers.read().await["peer-ordered"].ready);
            }
        }
    }

    #[tokio::test]
    async fn gossip_same_second_delayed_epoch_is_replaced_next_round() {
        let state = address_test_state(&[]).await;
        receive_ordered_gossip(&state, 8, 100, 100, true).await;
        receive_ordered_gossip(&state, 2, 1, 100, false).await;
        receive_ordered_gossip(&state, 8, 101, 100, true).await;
        assert!(state.peers.read().await["peer-ordered"].ready);
        receive_ordered_gossip(&state, 2, 2, 100, false).await;
        assert!(!state.peers.read().await["peer-ordered"].ready);
    }

    #[tokio::test]
    async fn gossip_unordered_cannot_replace_fresh_ordered_state() {
        for (epoch, seq) in [(0, 0), (0, 3), (8, 0)] {
            let state = address_test_state(&[]).await;
            receive_ordered_gossip(&state, 8, 2, 100, false).await;
            receive_ordered_gossip(&state, epoch, seq, 101, true).await;
            assert!(!state.peers.read().await["peer-ordered"].ready);
        }
    }

    #[tokio::test]
    async fn gossip_unordered_state_accepts_legacy_and_ordered_updates() {
        let state = address_test_state(&[]).await;
        receive_ordered_gossip(&state, 0, 0, 200, true).await;
        receive_ordered_gossip(&state, 0, 0, 199, false).await;
        assert!(!state.peers.read().await["peer-ordered"].ready);
        receive_ordered_gossip(&state, 8, 1, 100, true).await;
        assert!(state.peers.read().await["peer-ordered"].ready);
    }

    #[tokio::test]
    async fn gossip_rejections_leave_peer_and_discovery_unchanged() {
        let state = address_test_state(&[]).await;
        receive_ordered_gossip(&state, 8, 2, 100, false).await;
        let before = {
            let mut peers = state.peers.write().await;
            let stored = peers.get_mut("peer-ordered").unwrap();
            stored.last_seen -= 5;
            serde_json::to_value(stored).unwrap()
        };
        for (epoch, seq, start) in [(8, 1, 100), (8, 2, 100), (9, 3, 99), (0, 0, 101)] {
            let mut message = ordered_gossip(epoch, seq, start, true);
            message.origin.address = "http://changed:9999".into();
            message.origin.version = "different".into();
            message.known_peers.push(PeerInfo {
                node_id: "must-not-be-discovered".into(),
                address: "http://unknown:8080".into(),
            });
            process_gossip_message(&state, message, None).await;
            let peers = state.peers.read().await;
            assert_eq!(
                serde_json::to_value(&peers["peer-ordered"]).unwrap(),
                before
            );
            assert_eq!(peers.len(), 1);
            assert!(state.logged_peer_versions.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn gossip_stale_state_cannot_block_any_sender() {
        for interval in [1, 20] {
            for (epoch, seq, start) in [(8, 1, 100), (8, 2, 100), (9, 3, 99), (0, 0, 101)] {
                let mut config = minimal_node_config();
                config.cluster.gossip_interval_seconds = interval;
                let state = NodeState::new(
                    config.clone(),
                    Cookbook { models: vec![] },
                    BuildManager::new(config.llama_cpp.clone()),
                )
                .await
                .unwrap();
                receive_ordered_gossip(&state, 8, 2, 100, false).await;
                // 15 s minimum for a 1 s interval; 60 s for a 20 s interval.
                let timeout = if interval == 1 { 15 } else { 60 };
                let last_seen = state.peers.read().await["peer-ordered"].last_seen;
                state
                    .peers
                    .write()
                    .await
                    .get_mut("peer-ordered")
                    .unwrap()
                    .last_seen = last_seen - (timeout - 5);
                receive_ordered_gossip(&state, epoch, seq, start, true).await;
                assert!(!state.peers.read().await["peer-ordered"].ready);
                state
                    .peers
                    .write()
                    .await
                    .get_mut("peer-ordered")
                    .unwrap()
                    .last_seen = last_seen - (timeout + 5);
                receive_ordered_gossip(&state, epoch, seq, start, true).await;
                let peers = state.peers.read().await;
                assert!(peers["peer-ordered"].ready);
                assert_eq!(peers["peer-ordered"].current_requests, seq);
                assert!(peers["peer-ordered"].last_seen >= last_seen);
            }
        }
    }

    #[tokio::test]
    async fn gossip_sender_stamps_snapshots_without_persistent_state() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let mut config = minimal_node_config();
        // A nonexistent metrics parent must not prevent startup for gossip.
        config.metrics_path = dir
            .path()
            .join("missing/metrics.json")
            .to_str()
            .unwrap()
            .into();
        let make_state = || {
            NodeState::new(
                config.clone(),
                Cookbook { models: vec![] },
                BuildManager::new(config.llama_cpp.clone()),
            )
        };
        let state = make_state().await.unwrap();
        let first = serde_json::to_value(state.get_gossip_peer_state().await).unwrap();
        state
            .draining
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let second = serde_json::to_value(state.clone().get_gossip_peer_state().await).unwrap();
        assert!(first["gossip_epoch"].as_u64().unwrap() > 0);
        assert_eq!(first["gossip_epoch"], second["gossip_epoch"]);
        assert_eq!(first["gossip_seq"], 1);
        assert_eq!(second["gossip_seq"], 2);
        assert_eq!(second["ready"], false);
        let restarted =
            serde_json::to_value(make_state().await.unwrap().get_gossip_peer_state().await)
                .unwrap();
        assert!(restarted["gossip_epoch"].as_u64().unwrap() > 0);
        assert_eq!(restarted["gossip_seq"], 1);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);

        #[derive(Deserialize)]
        struct LegacyPeerState {
            node_id: String,
            ready: bool,
        }
        let legacy: LegacyPeerState = serde_json::from_value(second.clone()).unwrap();
        assert_eq!(legacy.node_id, second["node_id"]);
        assert!(!legacy.ready);

        let mut legacy_wire = second;
        legacy_wire.as_object_mut().unwrap().remove("gossip_epoch");
        legacy_wire.as_object_mut().unwrap().remove("gossip_seq");
        let parsed: PeerState = serde_json::from_value(legacy_wire).unwrap();
        let parsed_wire = serde_json::to_value(&parsed).unwrap();
        assert_eq!(parsed_wire["gossip_epoch"], 0);
        assert_eq!(parsed_wire["gossip_seq"], 0);
        let mut receiver_config = minimal_node_config();
        receiver_config.node_id = "node-receiver".into();
        receiver_config.cluster.noise.enabled = false;
        let receiver = NodeState::new(
            receiver_config.clone(),
            Cookbook { models: vec![] },
            BuildManager::new(receiver_config.llama_cpp),
        )
        .await
        .unwrap();
        process_gossip_message(
            &receiver,
            GossipMessage {
                origin: parsed,
                known_peers: vec![],
            },
            None,
        )
        .await;
        assert!(!receiver.peers.read().await[&legacy.node_id].ready);
    }

    #[test]
    fn test_note_version_mismatch_logs_once_per_distinct_version() {
        let mut logged = std::collections::HashMap::new();

        // First sight of a skewed version logs.
        assert!(note_version_mismatch_for_logging(
            &mut logged,
            "peer-a",
            "1.5.0"
        ));
        // The same version on subsequent gossip rounds does not log again.
        assert!(!note_version_mismatch_for_logging(
            &mut logged,
            "peer-a",
            "1.5.0"
        ));
        assert!(!note_version_mismatch_for_logging(
            &mut logged,
            "peer-a",
            "1.5.0"
        ));
        // A changed (still-skewed) version logs once for the new value.
        assert!(note_version_mismatch_for_logging(
            &mut logged,
            "peer-a",
            "1.5.1"
        ));
        assert!(!note_version_mismatch_for_logging(
            &mut logged,
            "peer-a",
            "1.5.1"
        ));
        // Other peers are tracked independently.
        assert!(note_version_mismatch_for_logging(
            &mut logged,
            "peer-b",
            "1.5.1"
        ));
        assert!(!note_version_mismatch_for_logging(
            &mut logged,
            "peer-b",
            "1.5.1"
        ));
    }

    #[tokio::test]
    async fn test_gossip_records_then_clears_version_mismatch() {
        let config = minimal_node_config();
        let cookbook = Cookbook { models: vec![] };
        let build_manager = BuildManager::new(config.llama_cpp.clone());
        let state = NodeState::new(config, cookbook, build_manager)
            .await
            .unwrap();

        let local = env!("CARGO_PKG_VERSION");

        // A peer on a different version is recorded so the skew is logged only
        // once instead of on every gossip round.
        let skewed = peer_state_with_version("peer-skew", "0.0.1");
        process_gossip_message(
            &state,
            GossipMessage {
                origin: skewed,
                known_peers: vec![],
            },
            None,
        )
        .await;
        assert_eq!(
            state
                .logged_peer_versions
                .lock()
                .unwrap()
                .get("peer-skew")
                .map(String::as_str),
            Some("0.0.1")
        );

        // When that peer reports the local version, the dedup record is cleared
        // so a later divergence is logged afresh.
        let matched = peer_state_with_version("peer-skew", local);
        process_gossip_message(
            &state,
            GossipMessage {
                origin: matched,
                known_peers: vec![],
            },
            None,
        )
        .await;
        assert!(state
            .logged_peer_versions
            .lock()
            .unwrap()
            .get("peer-skew")
            .is_none());
    }

    #[tokio::test]
    async fn test_gossip_discovers_new_peers() {
        let config = minimal_node_config();
        let cookbook = Cookbook { models: vec![] };
        let build_manager = BuildManager::new(config.llama_cpp.clone());
        let state = NodeState::new(config, cookbook, build_manager)
            .await
            .unwrap();

        let origin_peer = PeerState {
            node_id: "node-origin".into(),
            address: "http://node-origin".into(),
            address_from_source: false,
            version: "0.1.0".into(),
            llama_cpp_version: "origincpp1".into(),
            last_seen: 1000,
            started_at_unix: 0,
            gossip_epoch: 0,
            gossip_seq: 0,
            supported_models: vec![],
            active_instances: 0,
            max_instances: 8,
            current_requests: 0,
            available_vram: 1,
            available_sysmem: 1,
            llamesh_vram_mb: 0,
            llamesh_sysmem_mb: 0,
            external_vram_mb: 0,
            device_vram_used_mb: 0,
            device_vram_total_mb: 0,
            gpu_telemetry_available: false,
            max_vram: 16000,
            max_sysmem: 64000,
            total_queue_length: 0,
            model_stats: std::collections::HashMap::new(),
            ready: true,
            loaded_models: vec![],
        };

        let new_peer_info = PeerInfo {
            node_id: "node-new".into(),
            address: "http://node-new".into(),
        };

        let msg = GossipMessage {
            origin: origin_peer.clone(),
            known_peers: vec![new_peer_info.clone()],
        };

        process_gossip_message(&state, msg, None).await;

        let peers = state.peers.read().await;

        // Should have origin peer, including the llama.cpp version it gossiped
        // (so /cluster/nodes can surface per-node llama.cpp version skew).
        assert!(peers.contains_key("node-origin"));
        let origin = peers.get("node-origin").unwrap();
        assert_eq!(origin.llama_cpp_version, "origincpp1");

        // Should have discovered peer. Transitively-discovered peers have no
        // direct gossip yet, so their llama.cpp version is "unknown" until heard.
        assert!(peers.contains_key("node-new"));
        let new_peer = peers.get("node-new").unwrap();
        assert_eq!(new_peer.address, "http://node-new");
        assert_eq!(new_peer.version, "unknown");
        assert_eq!(new_peer.llama_cpp_version, "unknown");
    }

    #[test]
    fn test_is_loopback_address() {
        // Loopback addresses
        assert!(is_loopback_address("http://127.0.0.1:8080"));
        assert!(is_loopback_address("http://127.0.0.1"));
        assert!(is_loopback_address("https://127.0.0.1:443"));
        assert!(is_loopback_address("http://localhost:8080"));
        assert!(is_loopback_address("http://localhost"));
        assert!(is_loopback_address("http://127.0.1.1:8080"));
        assert!(is_loopback_address("http://[::1]:8080"));
        assert!(is_loopback_address("http://[::1]"));

        // Non-loopback addresses
        assert!(!is_loopback_address("http://192.168.1.1:8080"));
        assert!(!is_loopback_address("http://node-a.example.com:8080"));
        assert!(!is_loopback_address("http://node-b:8080"));
        assert!(!is_loopback_address("https://10.0.0.1:443"));
    }

    #[tokio::test]
    async fn test_gossip_source_address_fallback_supports_both_ip_families() {
        let mut config = minimal_node_config();
        config.cluster.noise.enabled = false;
        let build_manager = BuildManager::new(config.llama_cpp.clone());
        let state = NodeState::new(config, Cookbook { models: vec![] }, build_manager)
            .await
            .unwrap();

        for (index, (advertised, source, expected)) in [
            (
                "http://127.0.0.1:8080",
                "192.0.2.1:50000",
                "http://192.0.2.1:8080",
            ),
            (
                "http://[::1]:9000",
                "[2001:db8::1]:50000",
                "http://[2001:db8::1]:9000",
            ),
            (
                "https://127.0.0.1:8443",
                "[2001:db8::2]:50000",
                "https://[2001:db8::2]:8443",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let node_id = format!("peer-{index}");
            let mut origin = peer_state_with_version(&node_id, env!("CARGO_PKG_VERSION"));
            origin.address = advertised.into();
            process_gossip_message(
                &state,
                GossipMessage {
                    origin,
                    known_peers: vec![],
                },
                Some(source.parse().unwrap()),
            )
            .await;

            let peers = state.peers.read().await;
            let address = &peers.get(&node_id).unwrap().address;
            assert_eq!(address, expected);
            assert!(reqwest::Url::parse(address).is_ok());
        }
    }

    #[tokio::test]
    async fn test_gossip_preserves_non_loopback_address() {
        let config = minimal_node_config();
        let cookbook = Cookbook { models: vec![] };
        let build_manager = BuildManager::new(config.llama_cpp.clone());
        let state = NodeState::new(config, cookbook, build_manager)
            .await
            .unwrap();

        // First, add a peer with a real address
        {
            let mut peers = state.peers.write().await;
            peers.insert(
                "remote-peer".into(),
                PeerState {
                    node_id: "remote-peer".into(),
                    address: "http://node-b:8080".into(), // Real hostname
                    address_from_source: false,
                    version: "0.1.0".into(),
                    llama_cpp_version: "unknown".into(),
                    last_seen: 1000,
                    started_at_unix: 0,
                    gossip_epoch: 0,
                    gossip_seq: 0,
                    supported_models: vec!["model:default".into()],
                    active_instances: 0,
                    max_instances: 8,
                    current_requests: 0,
                    available_vram: 1000,
                    available_sysmem: 1000,
                    llamesh_vram_mb: 0,
                    llamesh_sysmem_mb: 0,
                    external_vram_mb: 0,
                    device_vram_used_mb: 0,
                    device_vram_total_mb: 0,
                    gpu_telemetry_available: false,
                    max_vram: 16000,
                    max_sysmem: 64000,
                    total_queue_length: 0,
                    model_stats: std::collections::HashMap::new(),
                    ready: true,
                    loaded_models: vec![],
                },
            );
        }

        // Now simulate gossip from that peer with loopback address
        let gossip_peer = PeerState {
            node_id: "remote-peer".into(),
            address: "http://127.0.0.1:8080".into(), // Loopback - should be ignored
            address_from_source: false,
            version: "0.1.0".into(),
            llama_cpp_version: "unknown".into(),
            last_seen: 2000,
            started_at_unix: 0,
            gossip_epoch: 0,
            gossip_seq: 0,
            supported_models: vec!["model:default".into(), "new-model:default".into()],
            active_instances: 1,
            max_instances: 8,
            current_requests: 5,
            available_vram: 500,
            available_sysmem: 500,
            llamesh_vram_mb: 0,
            llamesh_sysmem_mb: 0,
            external_vram_mb: 0,
            device_vram_used_mb: 0,
            device_vram_total_mb: 0,
            gpu_telemetry_available: false,
            max_vram: 16000,
            max_sysmem: 64000,
            total_queue_length: 2,
            model_stats: std::collections::HashMap::new(),
            ready: true,
            loaded_models: vec![],
        };

        let msg = GossipMessage {
            origin: gossip_peer,
            known_peers: vec![],
        };

        process_gossip_message(&state, msg, None).await;

        let peers = state.peers.read().await;
        let peer = peers.get("remote-peer").unwrap();

        // Address should be preserved (not overwritten with loopback)
        assert_eq!(peer.address, "http://node-b:8080");

        // But other fields should be updated
        assert_eq!(peer.supported_models.len(), 2);
        assert_eq!(peer.active_instances, 1);
        assert_eq!(peer.current_requests, 5);
    }

    #[test]
    fn test_extract_host_from_url_ipv4() {
        assert_eq!(
            extract_host_from_url("http://192.168.1.1:8080"),
            "192.168.1.1"
        );
        assert_eq!(extract_host_from_url("https://10.0.0.1:443"), "10.0.0.1");
        assert_eq!(extract_host_from_url("http://127.0.0.1"), "127.0.0.1");
    }

    #[test]
    fn test_extract_host_from_url_ipv6() {
        assert_eq!(extract_host_from_url("http://[::1]:8080"), "::1");
        assert_eq!(
            extract_host_from_url("http://[2001:db8::1]:8080"),
            "2001:db8::1"
        );
        assert_eq!(extract_host_from_url("http://[fe80::1]"), "fe80::1");
    }

    #[test]
    fn test_extract_host_from_url_hostname() {
        assert_eq!(extract_host_from_url("http://localhost:8080"), "localhost");
        assert_eq!(
            extract_host_from_url("https://node-a.example.com:443"),
            "node-a.example.com"
        );
        assert_eq!(extract_host_from_url("http://node-b:8080"), "node-b");
    }

    #[test]
    fn test_extract_host_from_url_no_scheme() {
        assert_eq!(extract_host_from_url("192.168.1.1:8080"), "192.168.1.1");
        assert_eq!(extract_host_from_url("localhost:8080"), "localhost");
    }

    async fn address_test_state(seeds: &[&str]) -> NodeState {
        let mut config = minimal_node_config();
        config.cluster.noise.enabled = false;
        config.cluster.peers = seeds.iter().map(|seed| seed.to_string()).collect();
        let build_manager = BuildManager::new(config.llama_cpp.clone());
        NodeState::new(config, Cookbook { models: vec![] }, build_manager)
            .await
            .unwrap()
    }

    async fn receive_address(
        state: &NodeState,
        advertised: &str,
        source: Option<&str>,
    ) -> PeerState {
        let mut origin = peer_state_with_version("peer", env!("CARGO_PKG_VERSION"));
        origin.address = advertised.into();
        origin.current_requests = 7;
        process_gossip_message(
            state,
            GossipMessage {
                origin,
                known_peers: vec![],
            },
            source.map(|source| source.parse().unwrap()),
        )
        .await;
        let peer = state.peers.read().await.get("peer").unwrap().clone();
        assert_eq!(peer.current_requests, 7);
        assert!(peer.last_seen > 1000);
        peer
    }

    #[tokio::test]
    async fn inferred_addresses_follow_direct_gossip_ip_port_and_scheme_changes() {
        let state = address_test_state(&[]).await;
        for (advertised, source, expected) in [
            (
                "http://127.0.0.1:8080",
                "192.0.2.1:50000",
                "http://192.0.2.1:8080",
            ),
            (
                "http://127.0.0.1:8080",
                "192.0.2.2:50001",
                "http://192.0.2.2:8080",
            ),
            (
                "http://127.0.0.1:9000",
                "192.0.2.2:50002",
                "http://192.0.2.2:9000",
            ),
            (
                "http://[::1]:9000",
                "[2001:db8::1]:50003",
                "http://[2001:db8::1]:9000",
            ),
            (
                "http://[::1]:9000",
                "[2001:db8::2]:50004",
                "http://[2001:db8::2]:9000",
            ),
            (
                "https://[::1]:8443",
                "[2001:db8::2]:50005",
                "https://[2001:db8::2]:8443",
            ),
        ] {
            let peer = receive_address(&state, advertised, Some(source)).await;
            assert_eq!(peer.address, expected);
            assert!(peer.address_from_source);
        }
    }

    #[tokio::test]
    async fn same_host_peers_follow_loopback_listener_changes() {
        for (advertised, source, expected) in [
            ("127.0.0.1", "127.0.0.1:50000", "127.0.0.1"),
            ("[::1]", "[::1]:50000", "[::1]"),
            ("127.0.0.1", "[::ffff:127.0.0.1]:50000", "127.0.0.1"),
        ] {
            let state = address_test_state(&[]).await;
            for port in [8080, 9000] {
                let peer =
                    receive_address(&state, &format!("http://{advertised}:{port}"), Some(source))
                        .await;
                assert_eq!(peer.address, format!("http://{expected}:{port}"));
            }
        }
    }

    #[tokio::test]
    async fn missing_or_unusable_source_preserves_refreshable_address() {
        let state = address_test_state(&[]).await;
        receive_address(&state, "http://127.0.0.1:8080", Some("192.0.2.1:50000")).await;
        for source in [
            None,
            Some("127.0.0.1:50001"),
            Some("[::1]:50001"),
            Some("[::ffff:127.0.0.1]:50001"),
            Some("0.0.0.0:50001"),
            Some("[::]:50001"),
            Some("[::ffff:0.0.0.0]:50001"),
            Some("224.0.0.1:50001"),
            Some("255.255.255.255:50001"),
            Some("[::ffff:224.0.0.1]:50001"),
            Some("[::ffff:255.255.255.255]:50001"),
            Some("[ff02::1]:50001"),
            Some("[fe80::1%2]:50001"),
        ] {
            let peer = receive_address(&state, "http://127.0.0.1:9000", source).await;
            assert_eq!(peer.address, "http://192.0.2.1:8080");
            assert!(peer.address_from_source);
        }
        for advertised in ["http://127.0.0.1:invalid", "http://127.0.0.1:0"] {
            let peer = receive_address(&state, advertised, Some("192.0.2.2:50002")).await;
            assert_eq!(peer.address, "http://192.0.2.1:8080");
            assert!(peer.address_from_source);
        }
        let peer = receive_address(&state, "http://127.0.0.1:9000", Some("192.0.2.2:50003")).await;
        assert_eq!(peer.address, "http://192.0.2.2:9000");
        assert!(peer.address_from_source);
    }

    #[tokio::test]
    async fn advertised_hostname_and_public_ip_urls_take_and_keep_precedence() {
        for advertised in [
            "https://gateway.example:9443/mesh",
            "https://192.0.2.1:9443",
        ] {
            let state = address_test_state(&["http://peer:8888"]).await;
            // A direct public advertisement also overrides a selected seed.
            receive_address(&state, "http://127.0.0.1:8080", Some("192.0.2.1:50000")).await;
            let peer = receive_address(&state, advertised, Some("192.0.2.2:50001")).await;
            assert_eq!(peer.address, advertised);
            assert!(!peer.address_from_source);
            let peer =
                receive_address(&state, "http://127.0.0.1:9000", Some("192.0.2.3:50002")).await;
            assert_eq!(peer.address, advertised);
            assert!(!peer.address_from_source);
        }
    }

    #[tokio::test]
    async fn current_public_advertisement_promotes_an_inferred_address() {
        let state = address_test_state(&[]).await;
        receive_address(&state, "http://127.0.0.1:8080", Some("192.0.2.1:50000")).await;
        let peer = receive_address(&state, "http://192.0.2.1:8080", Some("192.0.2.2:50001")).await;
        assert!(!peer.address_from_source);
        let peer = receive_address(&state, "http://127.0.0.1:9000", Some("192.0.2.3:50002")).await;
        assert_eq!(peer.address, "http://192.0.2.1:8080");
        assert!(!peer.address_from_source);
    }

    #[tokio::test]
    async fn configured_seeds_protect_hostname_and_matching_inferred_routes() {
        let state = address_test_state(&["https://peer:9443"]).await;
        for source in ["192.0.2.1:50000", "192.0.2.2:50001"] {
            let peer = receive_address(&state, "http://127.0.0.1:8080", Some(source)).await;
            assert_eq!(peer.address, "https://peer:9443");
            assert!(!peer.address_from_source);
        }
        // This seed's host is not the node ID. Once the derived URL matches it,
        // preserve the explicitly configured route rather than following ingress.
        let state = address_test_state(&["192.0.2.1:80/"]).await;
        receive_address(&state, "http://127.0.0.1:80", Some("192.0.2.1:50000")).await;
        let peer = receive_address(&state, "http://127.0.0.1:9000", Some("192.0.2.2:50001")).await;
        assert_eq!(peer.address, "http://192.0.2.1:80");
        assert!(!peer.address_from_source);
    }

    #[tokio::test]
    async fn transitive_public_routes_are_not_mistaken_for_local_inference() {
        for address in ["https://gateway.example:9443", "https://192.0.2.1:9443"] {
            let state = address_test_state(&[]).await;
            process_gossip_message(
                &state,
                GossipMessage {
                    origin: peer_state_with_version("relay", env!("CARGO_PKG_VERSION")),
                    known_peers: vec![PeerInfo {
                        node_id: "peer".into(),
                        address: address.into(),
                    }],
                },
                Some("192.0.2.10:50000".parse().unwrap()),
            )
            .await;
            let peer =
                receive_address(&state, "http://127.0.0.1:8080", Some("192.0.2.2:50001")).await;
            assert_eq!(peer.address, address);
            assert!(!peer.address_from_source);
        }
    }

    #[test]
    fn seed_url_comparison_only_normalizes_equivalent_urls() {
        for (left, right) in [
            ("peer:80", "http://peer/"),
            ("HTTPS://PEER:443/mesh", "https://peer/mesh"),
            ("[2001:db8::1]:8080", "http://[2001:db8::1]:8080/"),
        ] {
            assert!(same_peer_url(left, right, false));
        }
        assert!(same_peer_url("peer:8443", "https://peer:8443/", true));
        for right in [
            "https://peer:80/mesh",
            "http://peer:8080/mesh",
            "http://peer/other",
            "http://peer/mesh?token=value",
            "http://other/mesh",
        ] {
            assert!(!same_peer_url("http://peer/mesh", right, false));
        }
        assert!(!same_peer_url("http://[", "http://[", false));
    }

    #[test]
    fn source_urls_use_listener_ports_and_standard_scheme_defaults() {
        for (advertised, expected) in [
            ("127.0.0.1:8080", "http://192.0.2.1:8080"),
            ("http://localhost", "http://192.0.2.1:80"),
            ("https://[::1]", "https://192.0.2.1:443"),
        ] {
            assert_eq!(
                source_peer_url(advertised, "192.0.2.1:50000".parse().unwrap()).as_deref(),
                Some(expected)
            );
        }
        assert_eq!(
            source_peer_url(
                "http://[::1]:8080",
                "[::ffff:192.0.2.1]:50000".parse().unwrap()
            )
            .as_deref(),
            Some("http://192.0.2.1:8080")
        );
    }

    #[tokio::test]
    async fn handle_gossip_rejects_when_cluster_disabled() {
        let mut config = minimal_node_config();
        config.cluster.enabled = false;
        config.cluster.noise.enabled = false;
        let build_manager = BuildManager::new(config.llama_cpp.clone());
        let state = Arc::new(
            NodeState::new(config, Cookbook { models: vec![] }, build_manager)
                .await
                .unwrap(),
        );

        let msg = GossipMessage {
            origin: peer_state_with_version("peer-a", env!("CARGO_PKG_VERSION")),
            known_peers: vec![],
        };
        let err = handle_gossip(State(state.clone()), None, None, TimedJson(msg))
            .await
            .unwrap_err();
        assert_eq!(err.0, StatusCode::FORBIDDEN);
        assert!(state.peers.read().await.is_empty());
    }

    #[tokio::test]
    async fn process_gossip_ignores_self_origin() {
        let state = address_test_state(&[]).await;
        let mut origin = peer_state_with_version(&state.config.node_id, env!("CARGO_PKG_VERSION"));
        origin.address = "http://192.0.2.10:8080".into();
        process_gossip_message(
            &state,
            GossipMessage {
                origin,
                known_peers: vec![PeerInfo {
                    node_id: "transitive-peer".into(),
                    address: "http://192.0.2.11:8080".into(),
                }],
            },
            Some("192.0.2.10:50000".parse().unwrap()),
        )
        .await;
        assert!(state.peers.read().await.is_empty());
    }

    #[test]
    fn canonicalize_peer_url_normalizes_bare_seeds_and_defaults() {
        assert_eq!(
            canonicalize_peer_url("other-node.example.com:8080", false),
            "http://other-node.example.com:8080"
        );
        assert_eq!(
            canonicalize_peer_url("  other-node.example.com:8080/  ", false),
            "http://other-node.example.com:8080"
        );
        assert_eq!(
            canonicalize_peer_url("HTTP://Other-Node.Example.Com:8080/", false),
            "http://other-node.example.com:8080"
        );
        assert_eq!(
            canonicalize_peer_url("other-node.example.com:8443", true),
            "https://other-node.example.com:8443"
        );
        assert_eq!(
            canonicalize_peer_url("http://explicit.example:8080/", true),
            "http://explicit.example:8080"
        );
        assert_eq!(
            canonicalize_peer_url("[2001:db8::1]:8080/", false),
            "http://[2001:db8::1]:8080"
        );
        assert_eq!(
            canonicalize_peer_url("https://gateway.example:9443/mesh/", false),
            "https://gateway.example:9443/mesh"
        );
        assert_eq!(canonicalize_peer_url("peer:80", false), "http://peer");
        assert_eq!(canonicalize_peer_url("   ", false), "");
    }

    #[tokio::test]
    async fn prepare_gossip_round_canonicalizes_bare_seeds_and_skips_self() {
        let state = address_test_state(&[
            "192.0.2.1:8080",
            "http://192.0.2.1:8080/",
            "127.0.0.1:8080",
            "peer:8080",
        ])
        .await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        // Direct gossip from 192.0.2.1 stores the canonical scheme URL.
        let mut known = peer_state_with_version("node-b", env!("CARGO_PKG_VERSION"));
        known.address = "http://192.0.2.1:8080".into();
        process_gossip_message(
            &state,
            GossipMessage {
                origin: known,
                known_peers: vec![],
            },
            None,
        )
        .await;

        // Loopback gossip matching bare seed "peer:8080" gets a scheme-qualified address.
        let peer = receive_address(&state, "http://127.0.0.1:8080", None).await;
        assert_eq!(peer.address, "http://peer:8080");

        // Pre-seed a URL circuit for the bare seed's canonical form; it should be dropped
        // once mapped to node-b's node_id.
        state
            .circuit_breaker
            .record_failure("http://192.0.2.1:8080", None)
            .await;
        let mut tracked = HashSet::from(["http://192.0.2.1:8080".to_string()]);

        let round = prepare_gossip_round(&state, "http://127.0.0.1:8080/", now, &mut tracked).await;
        assert_eq!(round.own_address, "http://127.0.0.1:8080");
        assert_eq!(
            round.targets,
            HashSet::from([
                "http://192.0.2.1:8080".to_string(),
                "http://127.0.0.1:8080".to_string(),
                "http://peer:8080".to_string(),
            ])
        );
        assert_eq!(
            round
                .url_to_node_id
                .get("http://192.0.2.1:8080")
                .map(String::as_str),
            Some("node-b")
        );
        assert_eq!(
            round
                .url_to_node_id
                .get("http://peer:8080")
                .map(String::as_str),
            Some("peer")
        );
        assert!(state.circuit_breaker.get_all_states().await.is_empty());
    }

    #[tokio::test]
    async fn version_rejected_peer_is_evicted_from_peers() {
        for (action, bad_version) in [("reject_any", "9.9.9"), ("reject_major", "99.0.0")] {
            let mut config = minimal_node_config();
            config.cluster.noise.enabled = false;
            config.cluster.version_mismatch_action = action.into();
            let state = NodeState::new(
                config.clone(),
                Cookbook { models: vec![] },
                BuildManager::new(config.llama_cpp),
            )
            .await
            .unwrap();

            let mut good = peer_state_with_version("peer-upgrade", env!("CARGO_PKG_VERSION"));
            good.supported_models = vec!["remote-model:default".into()];
            good.gossip_epoch = 1;
            good.gossip_seq = 1;
            good.started_at_unix = 100;
            process_gossip_message(
                &state,
                GossipMessage {
                    origin: good,
                    known_peers: vec![],
                },
                None,
            )
            .await;
            assert!(state.peers.read().await.contains_key("peer-upgrade"));

            // Peer restarts on an incompatible version: newer epoch replaces and evicts it.
            let mut bad = peer_state_with_version("peer-upgrade", bad_version);
            bad.supported_models = vec!["remote-model:default".into()];
            bad.gossip_epoch = 2;
            bad.gossip_seq = 1;
            bad.started_at_unix = 200;
            process_gossip_message(
                &state,
                GossipMessage {
                    origin: bad,
                    known_peers: vec![],
                },
                None,
            )
            .await;
            assert!(
                !state.peers.read().await.contains_key("peer-upgrade"),
                "{action}: rejected peer should be evicted"
            );
            assert_eq!(
                state
                    .logged_peer_versions
                    .lock()
                    .unwrap()
                    .get("peer-upgrade")
                    .map(String::as_str),
                Some(bad_version)
            );
        }
    }

    #[tokio::test]
    async fn prepare_gossip_round_excludes_stale_from_known_peers_and_prunes_dead_peers() {
        let mut config = minimal_node_config();
        config.cluster.noise.enabled = false;
        config.cluster.circuit_breaker.failure_threshold = 1;
        let state = NodeState::new(
            config.clone(),
            Cookbook { models: vec![] },
            BuildManager::new(config.llama_cpp),
        )
        .await
        .unwrap();

        let now = 10_000u64;
        let stale_timeout = state.peer_timeout_secs();
        let prune_timeout = state.peer_prune_secs();

        let mut fresh = peer_state_with_version("peer-fresh", env!("CARGO_PKG_VERSION"));
        fresh.address = "http://192.0.2.1:8080".into();
        fresh.last_seen = now - 1;

        let mut stale = peer_state_with_version("peer-stale", env!("CARGO_PKG_VERSION"));
        stale.address = "http://192.0.2.2:8080".into();
        stale.last_seen = now - stale_timeout - 5;

        let mut dead = peer_state_with_version("peer-dead", env!("CARGO_PKG_VERSION"));
        dead.address = "http://192.0.2.3:8080".into();
        dead.last_seen = now - prune_timeout - 5;

        // Renamed peer sharing an endpoint with an older stale entry.
        let mut old_name = peer_state_with_version("peer-old-name", env!("CARGO_PKG_VERSION"));
        old_name.address = "http://192.0.2.4:8080".into();
        old_name.last_seen = now - stale_timeout - 10;
        let mut new_name = peer_state_with_version("peer-new-name", env!("CARGO_PKG_VERSION"));
        new_name.address = "http://192.0.2.4:8080".into();
        new_name.last_seen = now - 1;

        {
            let mut peers = state.peers.write().await;
            for peer in [fresh, stale, dead, old_name, new_name] {
                peers.insert(peer.node_id.clone(), peer);
            }
        }
        state
            .logged_peer_versions
            .lock()
            .unwrap()
            .insert("peer-dead".into(), "0.0.1".into());
        state
            .circuit_breaker
            .record_failure("peer-dead", None)
            .await;
        state
            .circuit_breaker
            .record_failure("peer-stale", None)
            .await;
        // Drop guard immediately so pending count is 0 (idle).
        let _ = state.track_peer_forward("peer-dead").await;

        let mut tracked = HashSet::new();
        let round = prepare_gossip_round(&state, "http://127.0.0.1:8080", now, &mut tracked).await;

        // Dead peer is pruned from peers, logged versions, circuit breaker, pending map, and targets.
        {
            let peers = state.peers.read().await;
            assert!(peers.contains_key("peer-fresh"));
            assert!(peers.contains_key("peer-stale"));
            assert!(!peers.contains_key("peer-dead"));
        }
        assert!(!state
            .logged_peer_versions
            .lock()
            .unwrap()
            .contains_key("peer-dead"));
        assert!(!state
            .peer_pending_forwards
            .read()
            .await
            .contains_key("peer-dead"));
        let circuits = state.circuit_breaker.get_all_states().await;
        assert!(!circuits.contains_key("peer-dead"));
        assert!(circuits.contains_key("peer-stale"));

        // Stale peer still receives gossip probes (so recovery works), but is not re-advertised.
        assert!(round.targets.contains("http://192.0.2.1:8080"));
        assert!(round.targets.contains("http://192.0.2.2:8080"));
        assert!(!round.targets.contains("http://192.0.2.3:8080"));

        let advertised: HashSet<&str> = round
            .known_peers_info
            .iter()
            .map(|p| p.node_id.as_str())
            .collect();
        assert!(advertised.contains("peer-fresh"));
        assert!(advertised.contains("peer-new-name"));
        assert!(!advertised.contains("peer-stale"));
        assert!(!advertised.contains("peer-dead"));
        assert!(!advertised.contains("peer-old-name"));

        // Renamed peer wins URL lookup over the stale entry at the same address.
        assert_eq!(
            round
                .url_to_node_id
                .get("http://192.0.2.4:8080")
                .map(String::as_str),
            Some("peer-new-name")
        );

        // A pruned peer can rejoin cleanly on fresh gossip.
        let mut rejoined = peer_state_with_version("peer-dead", env!("CARGO_PKG_VERSION"));
        rejoined.address = "http://192.0.2.3:8080".into();
        process_gossip_message(
            &state,
            GossipMessage {
                origin: rejoined,
                known_peers: vec![],
            },
            None,
        )
        .await;
        assert!(state.peers.read().await.contains_key("peer-dead"));
    }
}
