use anyhow::Context;
use axum::http::HeaderName;
use serde::de;
use serde::{Deserialize, Deserializer};
use std::fs;
use std::path::Path;

/// Custom deserializer for llama_server_args that parses a shell-style string.
/// Example: "-fa on --no-kv-offload" becomes vec!["-fa", "on", "--no-kv-offload"]
fn deserialize_llama_server_args<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let s = String::deserialize(deserializer)?;
    if s.trim().is_empty() {
        return Ok(vec![]);
    }
    shlex::split(&s).ok_or_else(|| {
        de::Error::custom(format!(
            "Invalid shell syntax in llama_server_args: '{s}'. Check for unmatched quotes."
        ))
    })
}

// No `deny_unknown_fields` here, unlike every other config struct: `load_config`
// turns each `LLAMESH_*` environment variable into a top-level key, including
// ones that are not settings (such as `LLAMESH_REMOTE_HOST`, read by the log
// scripts), and those must not stop the node from starting.
#[derive(Debug, Deserialize, Clone)]
pub struct NodeConfig {
    pub node_id: String,
    pub listen_addr: String,
    pub public_url: Option<String>,
    pub max_vram_mb: u64,
    pub max_sysmem_mb: u64,
    #[serde(default = "default_max_instances_per_node")]
    pub max_instances_per_node: usize,
    #[serde(default = "default_metrics_path")]
    pub metrics_path: String,
    pub default_model: String,
    pub model_defaults: ModelDefaults,
    pub llama_cpp_ports: Option<LlamaCppPorts>,
    pub llama_cpp: LlamaCppConfig,
    pub cluster: ClusterConfig,
    pub http: HttpConfig,
    pub auth: Option<AuthConfig>,
    pub server_tls: Option<ServerTlsConfig>,
    pub cluster_tls: Option<ClusterTlsConfig>,
    #[serde(default = "default_shutdown_grace_period_seconds")]
    pub shutdown_grace_period_seconds: u64,
    #[serde(default = "default_max_hops")]
    pub max_hops: usize,
    #[serde(default)]
    pub logging: Option<LoggingConfig>,
    /// Global limit on total queue entries across all models.
    /// Prevents unbounded memory growth under sustained overload.
    /// 0 = no global limit (only per-model limits apply).
    #[serde(default = "default_max_total_queue_entries")]
    pub max_total_queue_entries: usize,
    /// Inactivity (read) timeout in milliseconds for outbound requests to an
    /// upstream. Covers every request to a local `llama-server` instance, plus
    /// the response body of a *streaming* request forwarded to a cluster peer
    /// over the Noise transport (a non-streaming peer forward buffers and
    /// retries on read failure, so it is not bounded here). A stalled upstream
    /// (one that accepted the request then stops sending, e.g. a hung instance
    /// at 0% CPU or a frozen peer) otherwise holds its in-flight slot forever,
    /// which can hang a graceful drain. The timer is reset on every received
    /// chunk, so for a streaming response it bounds silence between tokens
    /// without affecting an actively-streaming generation.
    /// Disabled by default (`0`): the timer also covers the wait for the first
    /// body bytes — and for `stream: false` the body arrives only when generation
    /// finishes — so any non-zero value shorter than a request's full generation
    /// time would abort a legitimate long or non-streaming request. Enable it
    /// (a positive ms) when requests stream tokens regularly and stalled
    /// upstreams should be bounded.
    #[serde(default = "default_upstream_read_timeout_ms")]
    pub upstream_read_timeout_ms: u64,
    /// Activity-based watchdog for hung local `llama-server` instances. A
    /// request whose instance accepts it then goes silent — flat at ~0% CPU and
    /// ~0% GPU while still holding its slot — otherwise pins that slot forever,
    /// stalling graceful drain and idle eviction. When enabled, a background
    /// task samples per-process CPU and GPU utilization and, after an instance
    /// has shown no activity while holding a slot for `window_ms`, stops it so
    /// the stuck request errors out and the slot is released. Disabled by
    /// default; complements (does not replace) `upstream_read_timeout_ms`.
    #[serde(default)]
    pub wedge_detector: WedgeDetectorConfig,
}

/// Configuration for the wedged-instance watchdog (see `wedge_detector`).
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct WedgeDetectorConfig {
    /// Whether the watchdog runs. Off by default: it kills instances, and the
    /// per-process GPU-utilization signal it relies on is hardware-dependent, so
    /// it is opt-in per deployment.
    #[serde(default)]
    pub enabled: bool,
    /// How long (ms) an instance must continuously show no CPU and no GPU
    /// activity while holding a request slot before it is judged wedged and
    /// stopped. Kept generous so a legitimately long prefill or a slow-but-
    /// active generation is never mistaken for a hang.
    #[serde(default = "default_wedge_window_ms")]
    pub window_ms: u64,
    /// How often (ms) the watchdog samples instance activity.
    #[serde(default = "default_wedge_sample_interval_ms")]
    pub sample_interval_ms: u64,
    /// Assert that this node runs inference on CPU only (no GPU of any vendor).
    /// Only then is idle CPU, on a node with no NVIDIA/NVML GPU, treated as a
    /// wedge. Leave false on any node with a GPU — including non-NVIDIA GPUs
    /// (Metal/ROCm/Vulkan) whose activity NVML cannot see — so a healthy
    /// GPU-bound decode (which can sit near 0% CPU) is never wrongly flagged.
    #[serde(default)]
    pub cpu_only: bool,
}

impl Default for WedgeDetectorConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            window_ms: default_wedge_window_ms(),
            sample_interval_ms: default_wedge_sample_interval_ms(),
            cpu_only: false,
        }
    }
}

fn default_wedge_window_ms() -> u64 {
    600_000 // 10 minutes: longer than any plausible single-token gap or prefill.
}

fn default_wedge_sample_interval_ms() -> u64 {
    5_000
}

fn default_shutdown_grace_period_seconds() -> u64 {
    30
}

fn default_max_hops() -> usize {
    10
}

fn default_max_total_queue_entries() -> usize {
    0 // 0 = no global limit (only per-model limits apply)
}

fn default_upstream_read_timeout_ms() -> u64 {
    0 // disabled by default; a non-zero default would abort legitimate long /
      // non-streaming requests (see the field doc). Opt in per deployment.
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct SecretsConfig {
    pub auth: Option<AuthConfig>,
    pub server_tls: Option<ServerTlsConfig>,
    pub cluster_tls: Option<ClusterTlsConfig>,
}

impl NodeConfig {
    pub fn merge_secrets(&mut self, secrets: SecretsConfig) {
        if let Some(auth) = secrets.auth {
            self.auth = Some(auth);
        }
        if let Some(server_tls) = secrets.server_tls {
            self.server_tls = Some(server_tls);
        }
        if let Some(cluster_tls) = secrets.cluster_tls {
            self.cluster_tls = Some(cluster_tls);
        }
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        // Deprecation warning for cluster_tls when noise is enabled
        if let Some(cluster_tls) = &self.cluster_tls {
            if cluster_tls.enabled {
                if self.cluster.noise.enabled {
                    tracing::warn!(
                        "DEPRECATION: cluster_tls is deprecated when noise is enabled. \
                         Both are configured - noise will be preferred for new connections. \
                         Remove cluster_tls configuration to silence this warning."
                    );
                }
                if let Some(server_tls) = &self.server_tls {
                    if !server_tls.enabled {
                        return Err(anyhow::anyhow!("Cluster TLS is enabled but Server TLS is disabled. Server TLS is required for mTLS to work."));
                    }
                } else {
                    return Err(anyhow::anyhow!(
                        "Cluster TLS is enabled but Server TLS is not configured."
                    ));
                }
            }
        }

        // Validate llama_cpp_ports. A configured-but-unusable port set — an
        // inverted range, or no `ports` and no `ranges` — otherwise loads
        // cleanly but leaves the port pool empty, so every instance spawn fails
        // at runtime with "No available ports". Catch it at startup instead.
        if let Some(ports) = &self.llama_cpp_ports {
            if let Some(ranges) = &ports.ranges {
                for range in ranges {
                    if range.start > range.end {
                        return Err(anyhow::anyhow!(
                            "llama_cpp_ports range has start {} greater than end {}; \
                             ranges are inclusive and must have start <= end",
                            range.start,
                            range.end
                        ));
                    }
                }
            }
            let explicit_ports = ports.ports.as_ref().map_or(0, |p| p.len());
            let range_count = ports.ranges.as_ref().map_or(0, |r| r.len());
            if explicit_ports == 0 && range_count == 0 {
                return Err(anyhow::anyhow!(
                    "llama_cpp_ports is configured but provides no usable ports; \
                     specify a non-empty `ports` list or at least one `ranges` entry, \
                     or omit llama_cpp_ports to use OS-assigned ephemeral ports"
                ));
            }
        }

        // Validate cluster gossip settings. When cluster mode is enabled, the
        // gossip loop drives a `tokio::time::interval` from
        // `gossip_interval_seconds` and a `Semaphore` from
        // `max_concurrent_gossip`. A zero interval panics `tokio::time::interval`
        // ("interval period must be non-zero"), killing the gossip task so the
        // node silently never advertises itself or polls peers; a zero
        // `max_concurrent_gossip` leaves the semaphore with no permits, so every
        // outbound gossip attempt times out and is skipped. Both deserialize
        // cleanly otherwise, so catch them at startup. `gossip_interval_seconds`
        // is required and has no default, which makes a stray 0 easy to
        // introduce. Only checked when cluster mode is on, since the gossip loop
        // (and these fields) are otherwise unused.
        if self.cluster.enabled {
            if self.cluster.noise.enabled {
                if let Err(reason) = crate::noise::known_peers::validate_node_id(&self.node_id) {
                    return Err(anyhow::anyhow!(
                        "node_id {:?} is invalid when cluster Noise is enabled: {}; \
                         the known_peers file is whitespace-delimited with '#' comments.",
                        self.node_id,
                        reason
                    ));
                }
            }

            if self.cluster.gossip_interval_seconds == 0 {
                return Err(anyhow::anyhow!(
                    "cluster.gossip_interval_seconds is 0, but cluster mode is enabled; \
                     the gossip loop requires a non-zero interval (a zero interval panics \
                     the gossip task). Set gossip_interval_seconds to at least 1."
                ));
            }
            if self.cluster.max_concurrent_gossip == 0 {
                return Err(anyhow::anyhow!(
                    "cluster.max_concurrent_gossip is 0, but cluster mode is enabled; \
                     with no permits every outbound gossip attempt times out and is skipped, \
                     so the node never gossips. Set max_concurrent_gossip to at least 1, \
                     or disable cluster mode."
                ));
            }

            // Validate the per-peer circuit breaker tuning. These feed the
            // open/close thresholds and the exponential backoff
            // (`open_duration_base_ms * 2^n`, capped at `open_duration_max_ms`).
            // A zero value deserializes cleanly but degenerates the breaker: a
            // zero failure or success threshold opens or closes the circuit
            // without the intended number of failures / recovery probes, and a
            // zero base or max collapses the backoff to nothing, so a failing
            // peer is re-probed on every request with no spacing. A base larger
            // than the max is immediately capped, so the backoff never grows.
            // `half_open_probe_interval_ms` is intentionally exempt: 0 is a
            // documented value that disables probe gating. Only checked in
            // cluster mode with the breaker enabled, where these fields are used.
            let cb = &self.cluster.circuit_breaker;
            if cb.enabled {
                if cb.failure_threshold == 0 {
                    return Err(anyhow::anyhow!(
                        "cluster.circuit_breaker.failure_threshold is 0; the circuit would open \
                         without any failures, blocking all traffic to a peer. Set it to at \
                         least 1, or disable the circuit breaker."
                    ));
                }
                if cb.success_threshold == 0 {
                    return Err(anyhow::anyhow!(
                        "cluster.circuit_breaker.success_threshold is 0; a half-open circuit \
                         would close without a successful recovery probe. Set it to at least 1."
                    ));
                }
                if cb.open_duration_base_ms == 0 {
                    return Err(anyhow::anyhow!(
                        "cluster.circuit_breaker.open_duration_base_ms is 0; the open-state \
                         backoff would collapse to zero, so a failing peer is re-probed with no \
                         spacing. Set a positive base backoff."
                    ));
                }
                if cb.open_duration_max_ms == 0 {
                    return Err(anyhow::anyhow!(
                        "cluster.circuit_breaker.open_duration_max_ms is 0; a zero cap forces \
                         every backoff to zero, so a failing peer is re-probed with no spacing. \
                         Set a positive maximum backoff."
                    ));
                }
                if cb.open_duration_base_ms > cb.open_duration_max_ms {
                    return Err(anyhow::anyhow!(
                        "cluster.circuit_breaker.open_duration_base_ms ({}) is greater than \
                         open_duration_max_ms ({}); the base backoff is immediately capped to the \
                         maximum, so the exponential backoff never takes effect. Set base <= max.",
                        cb.open_duration_base_ms,
                        cb.open_duration_max_ms
                    ));
                }
            }

            // Validate the peer version-mismatch policy. The gossip handler in
            // `cluster.rs` matches exactly "reject_any" and "reject_major" and
            // treats every other string as the permissive default (accept all
            // peers), so a typo like "reject-major" or "strict" silently disables
            // the rejection an operator intended during a rolling upgrade. The
            // field has a default ("warn"), so only a non-default typo trips this.
            if !matches!(
                self.cluster.version_mismatch_action.as_str(),
                "warn" | "reject_major" | "reject_any"
            ) {
                return Err(anyhow::anyhow!(
                    "cluster.version_mismatch_action '{}' is invalid; expected one of: \
                     warn, reject_major, reject_any. An unknown value silently degrades to \
                     'warn' (accept all peers).",
                    self.cluster.version_mismatch_action
                ));
            }
        }

        // Validate the local instance cap. `max_instances_per_node` caps how many
        // llama-server instances this node will spawn locally. A zero cap means the
        // node can never spawn an instance, which is fatal regardless of cluster
        // mode: a standalone node can then serve nothing, and a clustered node still
        // routes a request for a model in its own cookbook to itself — local
        // selection in `select_best_node` is gated on `can_serve_locally`, not on
        // the cap, and the zero-capacity skip only applies to peers — where it
        // queues on the unsatisfiable cap and times out instead of forwarding to a
        // peer. The field deserializes cleanly (it has a default), so reject a zero
        // cap at startup. A forwarding-only node instead keeps an empty local
        // cookbook (so it never self-routes) and a non-zero cap that is never hit.
        if self.max_instances_per_node == 0 {
            return Err(anyhow::anyhow!(
                "max_instances_per_node is 0; the node can never spawn a local \
                 llama-server instance, so any model in its cookbook is unservable. \
                 In a cluster the node still routes locally-known models to itself \
                 and times out instead of forwarding. Set max_instances_per_node to \
                 at least 1."
            ));
        }

        // Validate HTTP server limits and timeouts. Each feeds a hyper or tokio
        // primitive directly, and a zero value deserializes cleanly but breaks
        // request handling at runtime, so catch it at startup. A zero millisecond
        // timeout elapses immediately (tokio treats it as already expired), not
        // "disabled". `request_body_limit_bytes` and `idle_timeout_seconds` are
        // required and have no default, which makes a stray 0 easy to introduce.
        if self.http.request_body_limit_bytes == 0 {
            return Err(anyhow::anyhow!(
                "http.request_body_limit_bytes is 0; every request carrying a body would be \
                 rejected as too large. Set a positive byte limit."
            ));
        }
        if self.http.idle_timeout_seconds == 0 {
            return Err(anyhow::anyhow!(
                "http.idle_timeout_seconds is 0; idle connections would be torn down the moment \
                 they go idle, defeating HTTP keep-alive. Set a positive timeout."
            ));
        }
        if self.http.body_read_timeout_ms == 0 {
            return Err(anyhow::anyhow!(
                "http.body_read_timeout_ms is 0; a zero timeout elapses immediately, so every \
                 request body read would time out. Set a positive timeout, or omit it for the \
                 default."
            ));
        }
        if self.http.protocol_detect_timeout_ms == 0 {
            return Err(anyhow::anyhow!(
                "http.protocol_detect_timeout_ms is 0; a zero timeout elapses immediately, so \
                 every connection's protocol detection would time out. Set a positive timeout, \
                 or omit it for the default."
            ));
        }

        // Validate the wedged-instance watchdog tuning, but only when it is
        // enabled: the fields have defaults, so a disabled watchdog with stray
        // zeros is harmless (the task never runs). A zero millisecond value
        // elapses immediately rather than meaning "disabled", and a sampling
        // interval coarser than the window can never accumulate enough no-
        // activity samples to confirm a wedge — both deserialize cleanly but
        // break the watchdog at runtime.
        if self.wedge_detector.enabled {
            if self.wedge_detector.window_ms == 0 {
                return Err(anyhow::anyhow!(
                    "wedge_detector.window_ms is 0; a zero window would flag an instance as \
                     wedged on its first no-activity sample, killing legitimately-idle-between-\
                     tokens instances. Set a positive window (e.g. 600000 for 10 minutes)."
                ));
            }
            if self.wedge_detector.sample_interval_ms == 0 {
                return Err(anyhow::anyhow!(
                    "wedge_detector.sample_interval_ms is 0; a zero interval elapses immediately \
                     and would spin the sampler. Set a positive interval (e.g. 5000)."
                ));
            }
            // A sample interval larger than the window is allowed: it does not
            // make confirmation impossible, it only raises detection latency
            // (the sustained-wedge check still accumulates across samples).
        }

        // Validate API key auth, but only when enabled. `check_api_key_auth`
        // rejects a request unless its key matches one of `allowed_keys`, so an
        // enabled auth block with an empty `allowed_keys` rejects *every* request
        // as Unauthorized — the proxy comes up healthy but serves nothing, with
        // no signal beyond 401s (easy to hit when the keys live in a secrets file
        // that was not merged). An empty key would admit a request whose key
        // header is empty, and a padded key can never match, because HTTP strips
        // the whitespace around a header value. An invalid `required_header`
        // likewise names a header no client can send. All deserialize cleanly, so
        // catch them at startup. Skipped when auth is absent or disabled.
        if let Some(auth) = &self.auth {
            if auth.enabled {
                if auth.allowed_keys.is_empty() {
                    return Err(anyhow::anyhow!(
                        "auth.enabled is true but auth.allowed_keys is empty; every request \
                         would be rejected as Unauthorized. Add at least one key, or set \
                         auth.enabled: false."
                    ));
                }
                // The message must not contain the key.
                if auth
                    .allowed_keys
                    .iter()
                    .any(|key| key.is_empty() || key.trim() != key)
                {
                    return Err(anyhow::anyhow!(
                        "auth.allowed_keys contains a key that is empty or has leading or \
                         trailing whitespace. Remove the empty key or the whitespace."
                    ));
                }
                if HeaderName::from_bytes(auth.required_header.as_bytes()).is_err() {
                    return Err(anyhow::anyhow!(
                        "auth.enabled is true but auth.required_header is not a valid HTTP \
                         header name; set the header name clients send the API key in \
                         (e.g. \"x-api-key\")."
                    ));
                }
            }
        }

        Ok(())
    }
}

fn default_max_instances_per_node() -> usize {
    100
}
fn default_metrics_path() -> String {
    "./node-metrics.json".to_string()
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct LoggingConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_log_directory")]
    pub directory: String,
    #[serde(default = "default_log_filename")]
    pub filename: String,
    #[serde(default = "default_max_keep_files")]
    pub max_keep_files: u64,
    #[serde(default = "default_compression")]
    pub compression: bool,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            directory: default_log_directory(),
            filename: default_log_filename(),
            max_keep_files: default_max_keep_files(),
            compression: default_compression(),
        }
    }
}

fn default_log_directory() -> String {
    "./logs".into()
}
fn default_log_filename() -> String {
    "proxy.log".into()
}
fn default_max_keep_files() -> u64 {
    7
}
fn default_compression() -> bool {
    true
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct ModelDefaults {
    pub max_concurrent_requests_per_instance: usize,
    /// Maximum queue size per model. 0 = no queue-length limit (the queue-wait
    /// timeout still applies).
    pub max_queue_size_per_model: usize,
    pub max_instances_per_model: usize,
    /// Maximum time (ms) to wait in queue. 0 = infinite wait (never timeout).
    #[serde(default = "default_max_wait_in_queue_ms")]
    pub max_wait_in_queue_ms: u64,
    /// Maximum request duration (ms). 0 = unlimited (no timeout).
    #[serde(default = "default_max_request_duration_ms")]
    pub max_request_duration_ms: u64,
    /// Minimum time (seconds) a busy instance is protected from being drained
    /// for a competing model: an instance with its own requests still queued is
    /// not drained for a competitor until it has served this long. An instance
    /// that goes idle with an empty queue yields to a waiting competitor
    /// immediately regardless of tenure (drain fires on
    /// `tenure_expired || own_queue_empty`). 0 = never protected.
    #[serde(default = "default_min_eviction_tenure_secs")]
    pub min_eviction_tenure_secs: u64,
}

fn default_max_wait_in_queue_ms() -> u64 {
    60_000
}

fn default_max_request_duration_ms() -> u64 {
    0
}

fn default_min_eviction_tenure_secs() -> u64 {
    15
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct LlamaCppPorts {
    pub ports: Option<Vec<u16>>,
    pub ranges: Option<Vec<PortRange>>,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct PortRange {
    pub start: u16,
    pub end: u16,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct LlamaCppConfig {
    pub repo_url: String,
    #[serde(default = "default_repo_path")]
    pub repo_path: String,
    #[serde(default = "default_build_path")]
    pub build_path: String,
    #[serde(default = "default_binary_path")]
    pub binary_path: String,
    pub branch: String,
    #[serde(default = "default_build_args")]
    pub build_args: Vec<String>,
    #[serde(default)]
    pub build_command_args: Vec<String>,
    pub auto_update_interval_seconds: u64,
    #[serde(default = "default_build_enabled")]
    pub enabled: bool,
    #[serde(default = "default_keep_builds")]
    pub keep_builds: usize,
}

fn default_keep_builds() -> usize {
    3
}

fn default_build_enabled() -> bool {
    true
}

fn default_repo_path() -> String {
    "./llama.cpp".to_string()
}
fn default_build_path() -> String {
    "./llama.cpp/build".to_string()
}
fn default_binary_path() -> String {
    "./llama.cpp/bin/llama-server".to_string()
}

fn default_build_args() -> Vec<String> {
    vec![
        "-DGGML_CUDA=ON".to_string(),
        "-DGGML_CUDA_FA_ALL_QUANTS=ON".to_string(),
    ]
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct ClusterConfig {
    pub enabled: bool,
    /// Explicit peer addresses for WAN/cross-subnet. Additive with mDNS discovery.
    #[serde(default)]
    pub peers: Vec<String>,
    pub gossip_interval_seconds: u64,
    #[serde(default = "default_max_concurrent_gossip")]
    pub max_concurrent_gossip: usize,
    /// Discovery configuration (mDNS, etc.)
    #[serde(default)]
    pub discovery: DiscoveryConfig,
    /// Noise Protocol configuration for inter-node encryption
    #[serde(default)]
    pub noise: ClusterNoiseConfig,
    /// Circuit breaker configuration for peer connections
    #[serde(default)]
    pub circuit_breaker: crate::circuit_breaker::CircuitBreakerConfig,
    /// How to handle version mismatches with peers.
    /// "warn" = log warning but accept (default)
    /// "reject_major" = reject peers with different major version
    /// "reject_any" = reject peers with any version difference
    #[serde(default = "default_version_mismatch_action")]
    pub version_mismatch_action: String,
}

fn default_version_mismatch_action() -> String {
    "warn".to_string()
}

fn default_max_concurrent_gossip() -> usize {
    16
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct DiscoveryConfig {
    /// Enable mDNS auto-discovery for LAN peers. Default: true
    #[serde(default = "default_true")]
    pub mdns: bool,
    /// mDNS service name. Default: "_llama-mesh._tcp.local"
    #[serde(default = "default_mdns_service_name")]
    pub service_name: String,
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        Self {
            mdns: true,
            service_name: default_mdns_service_name(),
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_mdns_service_name() -> String {
    "_llama-mesh._tcp.local".to_string()
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct ClusterNoiseConfig {
    /// Enable Noise Protocol encryption. Default: true
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Enable TOFU (Trust-On-First-Use). Default: true (hobbyist-friendly)
    #[serde(default = "default_true")]
    pub tofu: bool,
    /// Config directory for keys/tokens. Default: ~/.llama-mesh/
    #[serde(default)]
    pub config_dir: Option<String>,
    /// Path to private key file. Default: config_dir/node.key
    #[serde(default)]
    pub private_key_path: Option<String>,
    /// Reserved for key rotation; currently has no runtime effect. Default: none
    #[serde(default)]
    #[allow(dead_code)] // Key rotation not yet implemented
    pub previous_key_path: Option<String>,
    /// Path to known peers file. Default: config_dir/known_peers
    #[serde(default)]
    pub known_peers_path: Option<String>,
    /// Enterprise: list of allowed public keys. If non-empty, only these keys accepted.
    #[serde(default)]
    pub allowed_keys: Vec<String>,
    /// Reserved for Noise session caching; currently has no runtime effect. Default: 3600 (1 hour)
    #[serde(default = "default_session_ttl")]
    #[allow(dead_code)] // Reserved for Noise session caching
    pub session_ttl_seconds: u64,
}

impl Default for ClusterNoiseConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            tofu: true,
            config_dir: None,
            private_key_path: None,
            previous_key_path: None,
            known_peers_path: None,
            allowed_keys: vec![],
            session_ttl_seconds: default_session_ttl(),
        }
    }
}

fn default_session_ttl() -> u64 {
    3600
}

impl ClusterNoiseConfig {
    /// Get effective config directory path
    pub fn effective_config_dir(&self) -> std::path::PathBuf {
        self.config_dir
            .as_ref()
            .map(|s| {
                if s.starts_with("~/") {
                    dirs::home_dir()
                        .map(|h| h.join(&s[2..]))
                        .unwrap_or_else(|| {
                            tracing::warn!(
                                "Could not expand ~ in config path; using path as literal: {}",
                                s
                            );
                            std::path::PathBuf::from(s)
                        })
                } else {
                    std::path::PathBuf::from(s)
                }
            })
            .unwrap_or_else(crate::noise::default_config_dir)
    }

    /// Get effective private key path
    pub fn effective_private_key_path(&self, config_dir: &std::path::Path) -> std::path::PathBuf {
        self.private_key_path
            .as_ref()
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| config_dir.join("node.key"))
    }

    /// Get effective known peers path
    pub fn effective_known_peers_path(&self, config_dir: &std::path::Path) -> std::path::PathBuf {
        self.known_peers_path
            .as_ref()
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| config_dir.join("known_peers"))
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct HttpConfig {
    pub request_body_limit_bytes: usize,
    pub idle_timeout_seconds: u64,
    /// Timeout for reading request body in milliseconds (default: 30000 = 30s).
    /// Protects against slowloris-style DoS attacks.
    #[serde(default = "default_body_read_timeout_ms")]
    pub body_read_timeout_ms: u64,
    /// Timeout for protocol detection in milliseconds (default: 10000 = 10s).
    /// Protects against connection exhaustion attacks.
    #[serde(default = "default_protocol_detect_timeout_ms")]
    pub protocol_detect_timeout_ms: u64,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct AuthConfig {
    pub enabled: bool,
    pub required_header: String,
    pub allowed_keys: Vec<String>,
}

impl AuthConfig {
    /// Get header value with case-insensitive matching
    /// HTTP headers are case-insensitive per RFC 7230
    pub fn get_header_value<'a>(&self, headers: &'a axum::http::HeaderMap) -> Option<&'a str> {
        // Try exact match first (most common case)
        if let Some(v) = headers
            .get(&self.required_header)
            .and_then(|h| h.to_str().ok())
        {
            return Some(v);
        }
        // Fallback to case-insensitive search
        let required_lower = self.required_header.to_lowercase();
        for (name, value) in headers.iter() {
            if name.as_str().to_lowercase() == required_lower {
                return value.to_str().ok();
            }
        }
        None
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct ServerTlsConfig {
    pub enabled: bool,
    pub cert_path: String,
    pub key_path: String,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct ClusterTlsConfig {
    pub enabled: bool,
    pub ca_cert_path: String,
    pub client_cert_path: String,
    pub client_key_path: String,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Cookbook {
    pub models: Vec<Model>,
}

impl Cookbook {
    pub fn validate(&self) -> anyhow::Result<()> {
        // Tracks the first display name seen for each case-insensitive
        // "model:profile" key, mirroring how `build_model_index` keys the model
        // index. The index inserts into a HashMap, so a duplicate key would
        // silently overwrite (shadow) one definition; reject it here instead.
        // Only enabled pairs are indexed, so only those can actually collide.
        let mut seen: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        for model in &self.models {
            for profile in &model.profiles {
                profile.validate(&model.name)?;

                if model.enabled && profile.enabled {
                    let ignored = profile.source_fields_overridden_by_args();
                    if !ignored.is_empty() {
                        let quoted: Vec<String> =
                            ignored.iter().map(|field| format!("'{field}'")).collect();
                        let (fields, verb) = match quoted.as_slice() {
                            [only] => (only.clone(), "is"),
                            [first, second] => (format!("{first} and {second}"), "are"),
                            [rest @ .., last] => {
                                (format!("{}, and {last}", rest.join(", ")), "are")
                            }
                            [] => unreachable!("checked non-empty"),
                        };
                        tracing::warn!(
                            model = %model.name,
                            profile = %profile.id,
                            "Profile {}:{} sets its model source in llama_server_args, so its {fields} {verb} ignored",
                            model.name,
                            profile.id
                        );
                    }

                    // A ':' in a model or profile name collides with the reserved
                    // `model:profile` request separator: the index key is built as
                    // `model:profile` and resolution splits on the first ':', so an
                    // embedded colon makes the pair permanently unaddressable (a
                    // silent 404). Only enabled pairs are indexed (`build_model_index`
                    // skips disabled ones), so — like the duplicate-key check below
                    // — gate this on enabled so a disabled, inert colon-named entry
                    // does not turn a working cookbook into a startup/reload error.
                    if model.name.contains(':') {
                        return Err(anyhow::anyhow!(
                            "Model name '{}' contains ':', which is reserved as the model:profile \
                             request separator; an embedded colon makes the model unaddressable \
                             (resolution splits on the first ':'). Remove the colon from the name.",
                            model.name
                        ));
                    }
                    if profile.id.contains(':') {
                        return Err(anyhow::anyhow!(
                            "Profile id '{}' (model '{}') contains ':', which is reserved as the \
                             model:profile request separator; an embedded colon makes the profile \
                             unaddressable. Remove the colon from the id.",
                            profile.id,
                            model.name
                        ));
                    }

                    let key = format!(
                        "{}:{}",
                        model.name.to_lowercase(),
                        profile.id.to_lowercase()
                    );
                    let display = format!("{}:{}", model.name, profile.id);
                    if let Some(first) = seen.get(&key) {
                        return Err(anyhow::anyhow!(
                            "Duplicate model:profile identifier: '{first}' and '{display}' both \
                             resolve to '{key}'. Model and profile names are matched \
                             case-insensitively, so these would shadow each other in the model \
                             index; make each model:profile unique."
                        ));
                    }
                    seen.insert(key, display);
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Model {
    pub name: String,
    pub description: Option<String>,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    pub profiles: Vec<Profile>,
}

fn default_enabled() -> bool {
    true
}

fn default_idle_timeout_seconds() -> u64 {
    300 // 5 minutes
}

fn default_body_read_timeout_ms() -> u64 {
    30_000 // 30 seconds
}

fn default_protocol_detect_timeout_ms() -> u64 {
    10_000 // 10 seconds
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub id: String,
    pub description: Option<String>,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// Path to a local model file. Specify `model_path`, `hf_repo`, or a model-source flag
    /// (`-m`/`--model` or `-hf`/`-hfr`/`--hf-repo`) in `llama_server_args`.
    #[serde(default)]
    pub model_path: Option<String>,
    /// Hugging Face repository (e.g., "ggml-org/Qwen2.5-0.5B-Instruct-GGUF").
    /// Use this instead of `model_path` to download models from Hugging Face.
    #[serde(default)]
    pub hf_repo: Option<String>,
    /// Hugging Face model file within the repository (e.g., "qwen2.5-0.5b-instruct-q4_k_m.gguf").
    /// Optional when using `hf_repo`; if omitted, llama-server will use the default file.
    #[serde(default)]
    pub hf_file: Option<String>,
    /// Idle timeout before instance is stopped. Default: 300 (5 minutes)
    #[serde(default = "default_idle_timeout_seconds")]
    pub idle_timeout_seconds: u64,
    #[serde(default)]
    pub max_instances: Option<usize>,
    /// llama-server arguments as a shell-style string (e.g., "-fa on --no-kv-offload").
    /// Omitting it is the same as an empty string.
    #[serde(default, deserialize_with = "deserialize_llama_server_args")]
    pub llama_server_args: Vec<String>,
    /// Optional static VRAM estimate in MiB. Used only until runtime sampling
    /// learns memory for this profile's launch args.
    #[serde(default)]
    pub estimated_vram_mb: Option<u64>,
    /// Optional static system-memory estimate in MiB. Used only until runtime
    /// sampling learns memory for this profile's launch args.
    #[serde(default)]
    pub estimated_sysmem_mb: Option<u64>,
    #[serde(default)]
    pub max_wait_in_queue_ms: Option<u64>,
    #[serde(default)]
    pub max_request_duration_ms: Option<u64>,
    #[serde(default)]
    pub startup_timeout_seconds: Option<u64>,
    /// Timeout in seconds for downloading models from Hugging Face.
    /// Used when `hf_repo` or `-hf`/`-hfr`/`--hf-repo` in `llama_server_args` is specified.
    /// Default is 3600 (1 hour).
    /// This timeout covers both the download and the model loading time.
    #[serde(default)]
    pub download_timeout_seconds: Option<u64>,
    /// Override the global max_queue_size_per_model for this profile.
    #[serde(default)]
    pub max_queue_size: Option<usize>,
    /// Override the global min_eviction_tenure_secs for this profile.
    #[serde(default)]
    pub min_eviction_tenure_secs: Option<u64>,
    /// An OpenAI-compatible endpoint that serves this profile's requests in
    /// place of a local instance while it is healthy.
    #[serde(default)]
    pub upstream: Option<UpstreamConfig>,
}

/// An OpenAI-compatible endpoint that llamesh does not start: an inference
/// server on another machine, or a hosted API.
#[derive(Deserialize, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct UpstreamConfig {
    /// Base URL. The path and query of the client's request are appended.
    pub url: String,
    /// Model name sent to the upstream in place of the one the client sent.
    #[serde(default)]
    pub model: Option<String>,
    /// Sent to the upstream as `Authorization: Bearer <api_key>`.
    #[serde(default)]
    pub api_key: Option<String>,
    /// Requests the upstream is given at once; further requests wait their
    /// turn. Defaults to `model_defaults.max_concurrent_requests_per_instance`.
    /// 0 = unlimited.
    #[serde(default)]
    pub max_concurrent_requests: Option<usize>,
    /// How long a request waits for its turn before it is routed as if the
    /// profile had no upstream. 0 = no wait. Unset, a request waits for the
    /// upstream as long as it may wait in a queue.
    #[serde(default)]
    pub fallback_after_ms: Option<u64>,
    #[serde(default)]
    pub health_check: UpstreamHealthCheck,
}

impl std::fmt::Debug for UpstreamConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpstreamConfig")
            .field("url", &self.url)
            .field("model", &self.model)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("max_concurrent_requests", &self.max_concurrent_requests)
            .field("fallback_after_ms", &self.fallback_after_ms)
            .field("health_check", &self.health_check)
            .finish()
    }
}

/// How an upstream's health is checked: `GET <url><path>` every `interval_ms`.
/// A 2xx response within `timeout_ms` passes.
#[derive(Debug, Deserialize, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct UpstreamHealthCheck {
    #[serde(default = "default_upstream_health_path")]
    pub path: String,
    #[serde(default = "default_upstream_health_interval_ms")]
    pub interval_ms: u64,
    #[serde(default = "default_upstream_health_timeout_ms")]
    pub timeout_ms: u64,
    /// Consecutive failed checks after which the upstream is unhealthy. One
    /// passed check makes it healthy again.
    #[serde(default = "default_upstream_health_failure_threshold")]
    pub failure_threshold: u32,
}

impl Default for UpstreamHealthCheck {
    fn default() -> Self {
        Self {
            path: default_upstream_health_path(),
            interval_ms: default_upstream_health_interval_ms(),
            timeout_ms: default_upstream_health_timeout_ms(),
            failure_threshold: default_upstream_health_failure_threshold(),
        }
    }
}

fn default_upstream_health_path() -> String {
    "/v1/models".to_string()
}

fn default_upstream_health_interval_ms() -> u64 {
    10_000
}

fn default_upstream_health_timeout_ms() -> u64 {
    5_000
}

fn default_upstream_health_failure_threshold() -> u32 {
    3
}

impl UpstreamConfig {
    /// The upstream's URL for `path_and_query`, which starts with `/`.
    pub fn endpoint(&self, path_and_query: &str) -> String {
        format!("{}{path_and_query}", self.url.trim_end_matches('/'))
    }

    fn validate(&self, model_name: &str, profile_id: &str) -> anyhow::Result<()> {
        let invalid = |problem: &str| {
            anyhow::anyhow!("Profile {model_name}:{profile_id} has an invalid upstream: {problem}")
        };
        let url = reqwest::Url::parse(&self.url)
            .map_err(|e| invalid(&format!("url '{}' does not parse: {e}", self.url)))?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
            return Err(invalid(&format!(
                "url '{}' must be an http or https URL with a host",
                self.url
            )));
        }
        // The URL is logged and listed by /v1/models.
        if !url.username().is_empty() || url.password().is_some() {
            return Err(invalid(
                "url must not carry credentials; set 'api_key' instead",
            ));
        }
        if url.query().is_some() || url.fragment().is_some() {
            return Err(invalid(&format!(
                "url '{}' must not have a query or fragment, because the request path is appended to it",
                self.url
            )));
        }
        if self.model.as_deref().is_some_and(|model| model.is_empty()) {
            return Err(invalid(
                "'model' is empty; omit it to send the request's own model",
            ));
        }
        if let Some(key) = &self.api_key {
            if key.is_empty()
                || axum::http::HeaderValue::from_str(&format!("Bearer {key}")).is_err()
            {
                return Err(invalid(
                    "'api_key' is empty or has characters an HTTP header cannot carry",
                ));
            }
        }
        let check = &self.health_check;
        if !check.path.starts_with('/') {
            return Err(invalid(&format!(
                "health_check.path '{}' must start with '/'",
                check.path
            )));
        }
        if check.interval_ms == 0 || check.timeout_ms == 0 || check.failure_threshold == 0 {
            return Err(invalid(
                "health_check interval_ms, timeout_ms and failure_threshold must be at least 1",
            ));
        }
        Ok(())
    }
}

impl Profile {
    pub fn effective_max_instances(&self, defaults: &ModelDefaults) -> usize {
        match self.max_instances {
            Some(val) => val,
            None => defaults.max_instances_per_model.max(1),
        }
    }

    pub fn effective_max_queue_size(&self, defaults: &ModelDefaults) -> usize {
        self.max_queue_size
            .unwrap_or(defaults.max_queue_size_per_model)
    }

    pub fn effective_min_eviction_tenure_secs(&self, defaults: &ModelDefaults) -> u64 {
        self.min_eviction_tenure_secs
            .unwrap_or(defaults.min_eviction_tenure_secs)
    }

    /// Returns the effective startup timeout in seconds.
    /// With `hf_repo` or `-hf`/`-hfr`/`--hf-repo` in `llama_server_args`, uses
    /// `download_timeout_seconds` (default 3600s).
    /// Otherwise, uses `startup_timeout_seconds` (default 60s).
    pub fn effective_startup_timeout_seconds(&self) -> u64 {
        let uses_hf = self.hf_repo.is_some() || self.has_flag(&["-hf", "-hfr", "--hf-repo"]);

        if uses_hf {
            // For HF downloads, use download_timeout_seconds (default 1 hour)
            self.download_timeout_seconds.unwrap_or(3600)
        } else {
            // For local models, use startup_timeout_seconds (default 60s)
            self.startup_timeout_seconds.unwrap_or(60)
        }
    }

    pub fn supports_embeddings(&self) -> bool {
        self.has_flag(&["--embedding", "--embeddings"])
    }

    pub fn supports_rerank(&self) -> bool {
        self.has_flag(&["--rerank", "--reranking"])
    }

    pub fn supports_text_mode(&self) -> bool {
        !self.supports_embeddings() && !self.supports_rerank()
    }

    /// Whether the profile names a model for a local instance to load: a
    /// `model_path`, an `hf_repo`, or a model flag in `llama_server_args`.
    /// Only a profile with an `upstream` can be without one; this node then
    /// never starts an instance of it.
    pub fn has_model_source(&self) -> bool {
        self.model_path.is_some()
            || self.hf_repo.is_some()
            || self.has_flag(&["-m", "--model", "-hf", "-hfr", "--hf-repo"])
    }

    /// Whether only the profile's upstream can serve it.
    pub fn is_upstream_only(&self) -> bool {
        self.upstream.is_some() && !self.has_model_source()
    }

    pub fn validate(&self, model_name: &str) -> anyhow::Result<()> {
        // A profile needs something to serve it: a model source (model_path,
        // hf_repo, or a model flag in the args) for a local instance, an
        // upstream, or both.
        let has_model_path = self.model_path.is_some();
        let has_hf_repo = self.hf_repo.is_some();
        let has_hf_in_args = self.has_flag(&["-hf", "-hfr", "--hf-repo"]);

        if let Some(upstream) = &self.upstream {
            upstream.validate(model_name, &self.id)?;
        } else if !self.has_model_source() {
            return Err(anyhow::anyhow!(
                "Profile {}:{} must specify either 'model_path', 'hf_repo', or include -m/--model/-hf/-hfr/--hf-repo in llama_server_args, or name an 'upstream'",
                model_name, self.id
            ));
        }

        if has_model_path && has_hf_repo {
            return Err(anyhow::anyhow!(
                "Profile {}:{} specifies both 'model_path' and 'hf_repo'; use only one model source",
                model_name, self.id
            ));
        }

        // Warn if hf_file is specified without hf_repo. With a model source in
        // the args, Cookbook::validate reports hf_file among the overridden
        // fields instead.
        if self.hf_file.is_some()
            && !has_hf_repo
            && !has_hf_in_args
            && !self.args_are_model_source()
        {
            tracing::warn!(
                "Profile {}:{} specifies 'hf_file' without 'hf_repo'; 'hf_file' will be ignored",
                model_name,
                self.id
            );
        }

        Ok(())
    }

    /// Whether `llama_server_args` are the model source: they name a model
    /// (`-m`/`--model`) or a Hugging Face repository (`-hf`/`-hfr`/
    /// `--hf-repo`), so `build_pre_args` adds none of the profile's own
    /// `model_path`, `hf_repo`, or `hf_file`. Asks `build_pre_args` itself, so
    /// the two cannot disagree about which spellings count.
    fn args_are_model_source(&self) -> bool {
        let (_, model_in_args, hf_repo_in_args) = crate::node_state::build_pre_args(self);
        model_in_args || hf_repo_in_args
    }

    /// The profile's own model source fields that `llama_server_args`
    /// overrides (see [`Self::args_are_model_source`]).
    pub fn source_fields_overridden_by_args(&self) -> Vec<&'static str> {
        if !self.args_are_model_source() {
            return Vec::new();
        }
        [
            ("model_path", self.model_path.is_some()),
            ("hf_repo", self.hf_repo.is_some()),
            ("hf_file", self.hf_file.is_some()),
        ]
        .into_iter()
        .filter_map(|(field, set)| set.then_some(field))
        .collect()
    }

    fn has_flag(&self, needles: &[&str]) -> bool {
        let mut iter = self.llama_server_args.iter();
        iter.any(|arg| {
            let normalized = arg.trim().to_ascii_lowercase();
            needles.iter().any(|needle| {
                normalized == *needle || normalized.starts_with(&format!("{needle}="))
            })
        })
    }
}

/// Load node configuration from a YAML file with environment variable overrides.
///
/// Environment variables with the `LLAMESH_` prefix override values from the config file.
/// Use `__` (double underscore) as the nesting separator for nested fields.
///
/// Examples:
/// - `LLAMESH_NODE_ID` → `node_id`
/// - `LLAMESH_LISTEN_ADDR` → `listen_addr`
/// - `LLAMESH_MAX_VRAM_MB` → `max_vram_mb`
/// - `LLAMESH_CLUSTER__ENABLED` → `cluster.enabled`
pub fn load_config(path: &Path) -> anyhow::Result<NodeConfig> {
    let settings = config::Config::builder()
        .add_source(config::File::from(path))
        .add_source(
            config::Environment::with_prefix("LLAMESH")
                .prefix_separator("_")
                .separator("__")
                .try_parsing(true),
        )
        .build()?;

    settings
        .try_deserialize()
        .context("Failed to parse config file")
}

pub fn load_cookbook(path: &Path) -> anyhow::Result<Cookbook> {
    let contents = fs::read_to_string(path)
        .with_context(|| format!("Failed to read cookbook file: {}", path.display()))?;

    serde_yaml::from_str(&contents).context("Failed to parse cookbook file")
}

pub fn load_secrets(path: &Path) -> anyhow::Result<SecretsConfig> {
    let settings = config::Config::builder()
        .add_source(config::File::from(path))
        .build()?;

    settings
        .try_deserialize()
        .context("Failed to parse secrets file")
}

/// Load the secrets file for startup: `explicit` (the `--secrets` path) when
/// given, otherwise `default_path` if it exists.
///
/// The default file is skipped only when there is no directory entry at
/// `default_path`. Anything else must load, including a symlink whose target
/// is missing (for example, a secrets volume that is not mounted): a secrets
/// file that is present but cannot be read or parsed is an error rather than
/// being ignored, because it can hold the `auth` and TLS settings, and
/// starting without them would leave the node open or serving plaintext
/// without any sign of it.
pub fn load_startup_secrets(
    explicit: Option<&Path>,
    default_path: &Path,
) -> anyhow::Result<Option<SecretsConfig>> {
    if let Some(path) = explicit {
        return load_secrets(path)
            .map(Some)
            .with_context(|| format!("Failed to load explicit secrets file: {}", path.display()));
    }

    // `symlink_metadata` rather than `try_exists`, which follows symlinks and
    // reports a dangling one as absent.
    match std::fs::symlink_metadata(default_path) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(e).with_context(|| {
                format!(
                    "Could not determine whether default secrets file exists: {}",
                    default_path.display()
                )
            })
        }
    }

    load_secrets(default_path).map(Some).with_context(|| {
        format!(
            "Failed to load default secrets file: {}",
            default_path.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID_SECRETS: &str =
        "auth:\n  enabled: true\n  required_header: x-api-key\n  allowed_keys:\n    - test-key\n";

    #[test]
    fn startup_secrets_absent_default_is_optional() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secrets.yaml");

        assert!(load_startup_secrets(None, &path).unwrap().is_none());
    }

    #[test]
    fn startup_secrets_loads_default_auth() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secrets.yaml");
        fs::write(&path, VALID_SECRETS).unwrap();

        let auth = load_startup_secrets(None, &path)
            .unwrap()
            .unwrap()
            .auth
            .unwrap();
        assert!(auth.enabled);
        assert_eq!(auth.required_header, "x-api-key");
        assert_eq!(auth.allowed_keys, ["test-key"]);
    }

    #[test]
    fn startup_secrets_rejects_malformed_default_yaml() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secrets.yaml");
        fs::write(&path, "auth: [").unwrap();

        let error = load_startup_secrets(None, &path).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("default secrets file"), "{message}");
        assert!(message.contains(&path.display().to_string()), "{message}");
    }

    #[test]
    fn startup_secrets_rejects_invalid_default_auth() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secrets.yaml");
        fs::write(&path, "auth: invalid\n").unwrap();

        let error = load_startup_secrets(None, &path).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("default secrets file"), "{message}");
        assert!(message.contains(&path.display().to_string()), "{message}");
        assert!(
            message.contains("Failed to parse secrets file"),
            "{message}"
        );
    }

    #[test]
    fn startup_secrets_rejects_missing_explicit_path() {
        let dir = tempfile::tempdir().unwrap();
        let explicit = dir.path().join("explicit.yaml");
        let default_path = dir.path().join("secrets.yaml");

        let error = load_startup_secrets(Some(&explicit), &default_path)
            .unwrap_err()
            .to_string();
        assert!(error.contains(&explicit.display().to_string()), "{error}");
    }

    #[test]
    fn startup_secrets_explicit_path_overrides_malformed_default() {
        let dir = tempfile::tempdir().unwrap();
        let explicit = dir.path().join("explicit.yaml");
        let default_path = dir.path().join("secrets.yaml");
        fs::write(&explicit, VALID_SECRETS).unwrap();
        fs::write(&default_path, "auth: [").unwrap();

        let auth = load_startup_secrets(Some(&explicit), &default_path)
            .unwrap()
            .unwrap()
            .auth
            .unwrap();
        assert!(auth.enabled);
        assert_eq!(auth.allowed_keys, ["test-key"]);
    }

    #[test]
    fn startup_secrets_rejects_unknown_fields() {
        // Every section is optional, so a misspelt `auth` would otherwise load
        // as no auth and leave the node open.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secrets.yaml");
        for (from, to) in [("auth:", "auht:"), ("enabled:", "enabld:")] {
            fs::write(&path, VALID_SECRETS.replace(from, to)).unwrap();

            let error = format!("{:#}", load_startup_secrets(None, &path).unwrap_err());
            assert!(error.contains("unknown field"), "{error}");
            assert!(error.contains(to.trim_end_matches(':')), "{error}");
            assert!(!error.contains("test-key"), "{error}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn startup_secrets_rejects_default_symlink_without_a_target() {
        // A dangling link (a secrets volume that is not mounted) and a link
        // loop are present but unreadable, not absent.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secrets.yaml");
        for target in [dir.path().join("unmounted/secrets.yaml"), path.clone()] {
            std::os::unix::fs::symlink(&target, &path).unwrap();

            let error = format!("{:#}", load_startup_secrets(None, &path).unwrap_err());
            assert!(error.contains("default secrets file"), "{error}");
            assert!(error.contains(&path.display().to_string()), "{error}");
            fs::remove_file(&path).unwrap();
        }
    }

    fn defaults() -> ModelDefaults {
        ModelDefaults {
            max_concurrent_requests_per_instance: 4,
            max_queue_size_per_model: 32,
            max_instances_per_model: 5,
            max_wait_in_queue_ms: 60_000,
            max_request_duration_ms: 300_000,
            min_eviction_tenure_secs: 15,
        }
    }

    fn profile_with_args(args: &[&str]) -> Profile {
        Profile {
            id: "p".into(),
            description: None,
            enabled: true,
            model_path: Some("/tmp/model.gguf".into()),
            hf_repo: None,
            hf_file: None,
            idle_timeout_seconds: 10,
            max_instances: None,
            llama_server_args: args.iter().map(|s| s.to_string()).collect(),
            estimated_vram_mb: None,
            estimated_sysmem_mb: None,
            max_wait_in_queue_ms: None,
            max_request_duration_ms: None,
            startup_timeout_seconds: None,
            download_timeout_seconds: None,
            max_queue_size: None,
            min_eviction_tenure_secs: None,
            upstream: None,
        }
    }

    #[test]
    fn effective_max_instances_falls_back_to_defaults() {
        let profile = profile_with_args(&[]);
        assert_eq!(profile.effective_max_instances(&defaults()), 5);
    }

    #[test]
    fn effective_max_instances_prefers_profile_value() {
        let mut profile = profile_with_args(&[]);
        profile.max_instances = Some(2);
        assert_eq!(profile.effective_max_instances(&defaults()), 2);
    }

    #[test]
    fn effective_max_instances_supports_zero() {
        let mut profile = profile_with_args(&[]);
        profile.max_instances = Some(0);
        assert_eq!(profile.effective_max_instances(&defaults()), 0);
    }

    #[test]
    fn effective_max_queue_size_falls_back_to_defaults() {
        let profile = profile_with_args(&[]);
        assert_eq!(profile.effective_max_queue_size(&defaults()), 32);
    }

    #[test]
    fn effective_max_queue_size_prefers_profile_value() {
        let mut profile = profile_with_args(&[]);
        profile.max_queue_size = Some(100);
        assert_eq!(profile.effective_max_queue_size(&defaults()), 100);
    }

    #[test]
    fn effective_max_queue_size_supports_zero() {
        let mut profile = profile_with_args(&[]);
        profile.max_queue_size = Some(0);
        assert_eq!(profile.effective_max_queue_size(&defaults()), 0);
    }

    #[test]
    fn detects_embedding_support() {
        let profile = profile_with_args(&["--embedding"]);
        assert!(profile.supports_embeddings());
        assert!(!profile.supports_text_mode());
    }

    #[test]
    fn detects_rerank_support() {
        let profile = profile_with_args(&["--reranking"]);
        assert!(profile.supports_rerank());
        assert!(!profile.supports_text_mode());
    }

    #[test]
    fn generic_profiles_support_text_mode() {
        let profile = profile_with_args(&["-c", "4096"]);
        assert!(profile.supports_text_mode());
        assert!(!profile.supports_embeddings());
        assert!(!profile.supports_rerank());
    }

    #[test]
    fn effective_startup_timeout_defaults_to_60_for_local_models() {
        let profile = profile_with_args(&["-c", "4096"]);
        assert_eq!(profile.effective_startup_timeout_seconds(), 60);
    }

    #[test]
    fn effective_startup_timeout_uses_custom_startup_timeout() {
        let mut profile = profile_with_args(&["-c", "4096"]);
        profile.startup_timeout_seconds = Some(120);
        assert_eq!(profile.effective_startup_timeout_seconds(), 120);
    }

    #[test]
    fn effective_startup_timeout_defaults_to_3600_for_hf_models() {
        let mut profile = profile_with_args(&["-c", "4096"]);
        profile.model_path = None;
        profile.hf_repo = Some("org/model-GGUF".into());
        assert_eq!(profile.effective_startup_timeout_seconds(), 3600);
    }

    #[test]
    fn effective_startup_timeout_uses_custom_download_timeout() {
        let mut profile = profile_with_args(&["-c", "4096"]);
        profile.model_path = None;
        profile.hf_repo = Some("org/model-GGUF".into());
        profile.download_timeout_seconds = Some(7200);
        assert_eq!(profile.effective_startup_timeout_seconds(), 7200);
    }

    #[test]
    fn effective_startup_timeout_detects_hf_in_args() {
        let profile = profile_with_args(&["--hf-repo", "org/model-GGUF"]);
        assert_eq!(profile.effective_startup_timeout_seconds(), 3600);
    }

    #[test]
    fn effective_startup_timeout_detects_short_hf_alias_in_args() {
        // llama-server accepts -hf as an alias of -hfr/--hf-repo.
        let profile = profile_with_args(&["-hf", "org/model-GGUF"]);
        assert_eq!(profile.effective_startup_timeout_seconds(), 3600);
    }

    #[test]
    fn effective_startup_timeout_detects_short_hf_alias_equals_format() {
        let profile = profile_with_args(&["-hf=org/model-GGUF"]);
        assert_eq!(profile.effective_startup_timeout_seconds(), 3600);
    }

    #[test]
    fn validate_cluster_tls_requires_server_tls() {
        let mut config = NodeConfig {
            node_id: "test".into(),
            listen_addr: "0.0.0.0:8080".into(),
            public_url: None,
            max_vram_mb: 0,
            max_sysmem_mb: 0,
            max_instances_per_node: 1,
            metrics_path: ".".into(),
            default_model: "m".into(),
            model_defaults: defaults(),
            llama_cpp_ports: None,
            llama_cpp: LlamaCppConfig {
                repo_url: "".into(),
                repo_path: "".into(),
                build_path: "".into(),
                binary_path: "".into(),
                branch: "".into(),
                build_args: vec![],
                build_command_args: vec![],
                auto_update_interval_seconds: 0,
                enabled: false,
                keep_builds: 3,
            },
            cluster: ClusterConfig {
                enabled: false,
                peers: vec![],
                gossip_interval_seconds: 1,
                max_concurrent_gossip: 16,
                discovery: Default::default(),
                noise: Default::default(),
                circuit_breaker: Default::default(),
                version_mismatch_action: "warn".to_string(),
            },
            http: HttpConfig {
                request_body_limit_bytes: 1_048_576,
                idle_timeout_seconds: 120,
                body_read_timeout_ms: 30_000,
                protocol_detect_timeout_ms: 10_000,
            },
            auth: None,
            server_tls: Some(ServerTlsConfig {
                enabled: false,
                cert_path: "".into(),
                key_path: "".into(),
            }),
            cluster_tls: Some(ClusterTlsConfig {
                enabled: true,
                ca_cert_path: "".into(),
                client_cert_path: "".into(),
                client_key_path: "".into(),
            }),
            shutdown_grace_period_seconds: 30,
            max_hops: 10,
            logging: None,
            max_total_queue_entries: 0,
            upstream_read_timeout_ms: 600_000,
            wedge_detector: WedgeDetectorConfig::default(),
        };

        assert!(config.validate().is_err());

        if let Some(ref mut server_tls) = config.server_tls {
            server_tls.enabled = true;
        }
        assert!(config.validate().is_ok());
    }

    fn config_with_ports(ports: Option<LlamaCppPorts>) -> NodeConfig {
        NodeConfig {
            node_id: "test".into(),
            listen_addr: "0.0.0.0:8080".into(),
            public_url: None,
            max_vram_mb: 0,
            max_sysmem_mb: 0,
            max_instances_per_node: 1,
            metrics_path: ".".into(),
            default_model: "m".into(),
            model_defaults: defaults(),
            llama_cpp_ports: ports,
            llama_cpp: LlamaCppConfig {
                repo_url: "".into(),
                repo_path: "".into(),
                build_path: "".into(),
                binary_path: "".into(),
                branch: "".into(),
                build_args: vec![],
                build_command_args: vec![],
                auto_update_interval_seconds: 0,
                enabled: false,
                keep_builds: 3,
            },
            cluster: ClusterConfig {
                enabled: false,
                peers: vec![],
                gossip_interval_seconds: 1,
                max_concurrent_gossip: 16,
                discovery: Default::default(),
                noise: Default::default(),
                circuit_breaker: Default::default(),
                version_mismatch_action: "warn".to_string(),
            },
            http: HttpConfig {
                request_body_limit_bytes: 1_048_576,
                idle_timeout_seconds: 120,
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
            wedge_detector: WedgeDetectorConfig::default(),
        }
    }

    #[test]
    fn validate_accepts_absent_port_config() {
        // Omitting llama_cpp_ports (OS-assigned ephemeral ports) is valid.
        assert!(config_with_ports(None).validate().is_ok());
    }

    #[test]
    fn validate_accepts_empty_ports_with_valid_range() {
        // Common shape: empty explicit list plus a valid range.
        let ports = LlamaCppPorts {
            ports: Some(vec![]),
            ranges: Some(vec![PortRange {
                start: 8200,
                end: 8299,
            }]),
        };
        assert!(config_with_ports(Some(ports)).validate().is_ok());
    }

    #[test]
    fn validate_accepts_explicit_ports_only() {
        let ports = LlamaCppPorts {
            ports: Some(vec![8200, 8201]),
            ranges: None,
        };
        assert!(config_with_ports(Some(ports)).validate().is_ok());
    }

    #[test]
    fn validate_rejects_inverted_port_range() {
        let ports = LlamaCppPorts {
            ports: None,
            ranges: Some(vec![PortRange {
                start: 8299,
                end: 8200,
            }]),
        };
        assert!(config_with_ports(Some(ports)).validate().is_err());
    }

    #[test]
    fn validate_rejects_inverted_range_even_with_other_ports() {
        // An inverted range is a typo worth flagging even when other ports exist.
        let ports = LlamaCppPorts {
            ports: Some(vec![8200]),
            ranges: Some(vec![PortRange {
                start: 8299,
                end: 8250,
            }]),
        };
        assert!(config_with_ports(Some(ports)).validate().is_err());
    }

    #[test]
    fn validate_rejects_port_config_with_no_usable_ports() {
        // Configured but empty: no explicit ports and no ranges.
        let empty = LlamaCppPorts {
            ports: Some(vec![]),
            ranges: Some(vec![]),
        };
        assert!(config_with_ports(Some(empty)).validate().is_err());
        let none_none = LlamaCppPorts {
            ports: None,
            ranges: None,
        };
        assert!(config_with_ports(Some(none_none)).validate().is_err());
    }

    fn config_with_cluster(
        enabled: bool,
        gossip_interval_seconds: u64,
        max_concurrent_gossip: usize,
    ) -> NodeConfig {
        let mut config = config_with_ports(None);
        config.cluster.enabled = enabled;
        config.cluster.gossip_interval_seconds = gossip_interval_seconds;
        config.cluster.max_concurrent_gossip = max_concurrent_gossip;
        config
    }

    #[test]
    fn validate_accepts_valid_gossip_settings_when_cluster_enabled() {
        assert!(config_with_cluster(true, 5, 16).validate().is_ok());
        // A 1-second interval and a single gossip permit are the minimum valid values.
        assert!(config_with_cluster(true, 1, 1).validate().is_ok());
    }

    #[test]
    fn validate_rejects_zero_gossip_interval_when_cluster_enabled() {
        // A zero interval panics tokio::time::interval in the gossip loop.
        assert!(config_with_cluster(true, 0, 16).validate().is_err());
    }

    #[test]
    fn validate_rejects_zero_max_concurrent_gossip_when_cluster_enabled() {
        // A zero-permit semaphore makes every outbound gossip attempt time out.
        assert!(config_with_cluster(true, 5, 0).validate().is_err());
    }

    #[test]
    fn validate_ignores_zero_gossip_settings_when_cluster_disabled() {
        // The gossip loop never runs with cluster disabled, so these unused
        // fields must not be rejected (avoids breaking single-node configs).
        assert!(config_with_cluster(false, 0, 0).validate().is_ok());
    }

    #[test]
    fn validate_accepts_valid_circuit_breaker_when_cluster_enabled() {
        // Defaults are valid; explicit minimum values are accepted too, and a
        // zero probe interval is a documented value (disables probe gating).
        assert!(config_with_cluster(true, 5, 16).validate().is_ok());
        let mut config = config_with_cluster(true, 5, 16);
        config.cluster.circuit_breaker.failure_threshold = 1;
        config.cluster.circuit_breaker.success_threshold = 1;
        config.cluster.circuit_breaker.open_duration_base_ms = 1;
        config.cluster.circuit_breaker.open_duration_max_ms = 1;
        config.cluster.circuit_breaker.half_open_probe_interval_ms = 0;
        assert!(config.validate().is_ok());
    }

    #[test]
    fn validate_rejects_zero_circuit_breaker_thresholds() {
        let mut config = config_with_cluster(true, 5, 16);
        config.cluster.circuit_breaker.failure_threshold = 0;
        assert!(config.validate().is_err());

        let mut config = config_with_cluster(true, 5, 16);
        config.cluster.circuit_breaker.success_threshold = 0;
        assert!(config.validate().is_err());
    }

    #[test]
    fn validate_rejects_zero_circuit_breaker_backoff_durations() {
        let mut config = config_with_cluster(true, 5, 16);
        config.cluster.circuit_breaker.open_duration_base_ms = 0;
        assert!(config.validate().is_err());

        let mut config = config_with_cluster(true, 5, 16);
        config.cluster.circuit_breaker.open_duration_max_ms = 0;
        assert!(config.validate().is_err());
    }

    #[test]
    fn validate_rejects_circuit_breaker_base_backoff_above_max() {
        // A base larger than the cap is immediately capped, so the exponential
        // backoff never grows — almost certainly a swapped-values misconfig.
        let mut config = config_with_cluster(true, 5, 16);
        config.cluster.circuit_breaker.open_duration_base_ms = 2000;
        config.cluster.circuit_breaker.open_duration_max_ms = 1000;
        assert!(config.validate().is_err());
    }

    #[test]
    fn validate_ignores_circuit_breaker_tuning_when_breaker_disabled() {
        // A disabled breaker never uses these fields, so they must not be rejected.
        let mut config = config_with_cluster(true, 5, 16);
        config.cluster.circuit_breaker.enabled = false;
        config.cluster.circuit_breaker.failure_threshold = 0;
        config.cluster.circuit_breaker.open_duration_base_ms = 0;
        assert!(config.validate().is_ok());
    }

    #[test]
    fn validate_ignores_circuit_breaker_tuning_when_cluster_disabled() {
        // The breaker only runs in cluster mode; single-node configs must not
        // be rejected for unused breaker fields.
        let mut config = config_with_cluster(false, 5, 16);
        config.cluster.circuit_breaker.failure_threshold = 0;
        config.cluster.circuit_breaker.open_duration_base_ms = 0;
        assert!(config.validate().is_ok());
    }

    #[test]
    fn validate_accepts_valid_wedge_detector_when_enabled() {
        let mut config = config_with_ports(None);
        config.wedge_detector.enabled = true;
        config.wedge_detector.window_ms = 600_000;
        config.wedge_detector.sample_interval_ms = 5_000;
        assert!(config.validate().is_ok());
        // Equal interval and window is the boundary and is accepted.
        config.wedge_detector.sample_interval_ms = 600_000;
        assert!(config.validate().is_ok());
    }

    #[test]
    fn validate_rejects_zero_wedge_window_ms_when_enabled() {
        let mut config = config_with_ports(None);
        config.wedge_detector.enabled = true;
        config.wedge_detector.window_ms = 0;
        assert!(config.validate().is_err());
    }

    #[test]
    fn validate_rejects_zero_wedge_sample_interval_when_enabled() {
        let mut config = config_with_ports(None);
        config.wedge_detector.enabled = true;
        config.wedge_detector.sample_interval_ms = 0;
        assert!(config.validate().is_err());
    }

    #[test]
    fn validate_accepts_wedge_sample_interval_above_window() {
        // A coarse interval only raises detection latency; it does not make a
        // sustained wedge unobservable, so it is valid.
        let mut config = config_with_ports(None);
        config.wedge_detector.enabled = true;
        config.wedge_detector.window_ms = 5_000;
        config.wedge_detector.sample_interval_ms = 10_000;
        assert!(config.validate().is_ok());
    }

    #[test]
    fn validate_ignores_wedge_detector_tuning_when_disabled() {
        // The watchdog never runs when disabled, so stray zeros must not be
        // rejected (avoids breaking configs that leave the block at defaults).
        let mut config = config_with_ports(None);
        config.wedge_detector.enabled = false;
        config.wedge_detector.window_ms = 0;
        config.wedge_detector.sample_interval_ms = 0;
        assert!(config.validate().is_ok());
    }

    #[test]
    fn validate_rejects_zero_max_instances_per_node_in_standalone_mode() {
        // A standalone node with a zero local instance cap can never spawn an
        // instance and has no peers to forward to, so it can serve nothing. It
        // deserializes cleanly (the field has a default), so it must be caught.
        let mut config = config_with_cluster(false, 5, 16);
        config.max_instances_per_node = 0;
        assert!(config.validate().is_err());
    }

    #[test]
    fn validate_rejects_enabled_auth_with_empty_allowed_keys() {
        // Enabled auth with no keys rejects every request as Unauthorized, so the
        // proxy comes up healthy but serves nothing. Catch it at startup.
        let mut config = config_with_ports(None);
        config.auth = Some(AuthConfig {
            enabled: true,
            required_header: "x-api-key".into(),
            allowed_keys: vec![],
        });
        assert!(config.validate().is_err());
    }

    #[test]
    fn validate_rejects_enabled_auth_with_invalid_required_header() {
        for header in ["", "   ", "x api key", " x-api-key", "x-api-key:"] {
            let mut config = config_with_ports(None);
            config.auth = Some(AuthConfig {
                enabled: true,
                required_header: header.into(),
                allowed_keys: vec!["k".into()],
            });
            let error = config.validate().unwrap_err().to_string();
            assert!(error.contains("auth.required_header"), "{error}");
        }
    }

    #[test]
    fn validate_rejects_enabled_auth_with_empty_or_padded_key() {
        for key in ["", "   ", " secret ", "secret\n", "\tsecret"] {
            let mut config = config_with_ports(None);
            config.auth = Some(AuthConfig {
                enabled: true,
                required_header: "x-api-key".into(),
                allowed_keys: vec!["valid".into(), key.into()],
            });
            let error = format!("{:?}", config.validate().unwrap_err());
            assert!(error.contains("auth.allowed_keys"), "{error}");
            assert!(!error.contains("secret"), "{error}");
        }
    }

    #[test]
    fn validate_accepts_enabled_auth_with_keys() {
        let mut config = config_with_ports(None);
        config.auth = Some(AuthConfig {
            enabled: true,
            required_header: "x-api-key".into(),
            allowed_keys: vec!["k".into()],
        });
        assert!(config.validate().is_ok());
    }

    #[test]
    fn validate_ignores_empty_auth_keys_when_disabled() {
        // A disabled auth block never gates requests, so stray empties are fine.
        let mut config = config_with_ports(None);
        config.auth = Some(AuthConfig {
            enabled: false,
            required_header: String::new(),
            allowed_keys: vec![],
        });
        assert!(config.validate().is_ok());
    }

    #[test]
    fn validate_rejects_unknown_version_mismatch_action_when_cluster_enabled() {
        let mut config = config_with_cluster(true, 5, 16);
        config.cluster.version_mismatch_action = "reject-major".into();
        assert!(config.validate().is_err());
    }

    #[test]
    fn validate_accepts_known_version_mismatch_actions() {
        for action in ["warn", "reject_major", "reject_any"] {
            let mut config = config_with_cluster(true, 5, 16);
            config.cluster.version_mismatch_action = action.into();
            assert!(config.validate().is_ok(), "{action} should be accepted");
        }
    }

    #[test]
    fn validate_ignores_version_mismatch_action_when_cluster_disabled() {
        // The gossip handler never runs in standalone mode, so the field is moot.
        let mut config = config_with_cluster(false, 5, 16);
        config.cluster.version_mismatch_action = "bogus".into();
        assert!(config.validate().is_ok());
    }

    #[test]
    fn validate_rejects_invalid_node_id_when_cluster_noise_enabled() {
        for bad_id in [
            "",
            "#node",
            "node a",
            "node\ta",
            "node\na",
            "node\r\na",
            "node\u{00a0}a",
            "node\0a",
            "node\x1ba",
        ] {
            let mut config = config_with_cluster(true, 5, 16);
            config.cluster.noise.enabled = true;
            config.node_id = bad_id.into();
            assert!(
                config.validate().is_err(),
                "node_id {bad_id:?} should be rejected when cluster Noise is enabled"
            );
        }
    }

    #[test]
    fn validate_accepts_valid_node_id_and_ignores_when_noise_or_cluster_disabled() {
        let mut config = config_with_cluster(true, 5, 16);
        config.cluster.noise.enabled = true;
        config.node_id = "gpu_node-1.lan".into();
        assert!(config.validate().is_ok());

        for (cluster_enabled, noise_enabled) in [(true, false), (false, true), (false, false)] {
            let mut config = config_with_cluster(cluster_enabled, 5, 16);
            config.cluster.noise.enabled = noise_enabled;
            config.node_id = "node with space".into();
            assert!(
                config.validate().is_ok(),
                "cluster={cluster_enabled}, noise={noise_enabled} should not reject node_id"
            );
        }
    }

    #[test]
    fn cookbook_validate_rejects_colon_in_model_name() {
        let yaml = r#"
models:
  - name: "gpt:oss"
    profiles:
      - id: default
        model_path: /tmp/m.gguf
        idle_timeout_seconds: 10
        llama_server_args: ""
"#;
        let cookbook: Cookbook = serde_yaml::from_str(yaml).unwrap();
        assert!(cookbook.validate().is_err());
    }

    #[test]
    fn cookbook_validate_rejects_colon_in_profile_id() {
        let yaml = r#"
models:
  - name: gptoss
    profiles:
      - id: "fast:v2"
        model_path: /tmp/m.gguf
        idle_timeout_seconds: 10
        llama_server_args: ""
"#;
        let cookbook: Cookbook = serde_yaml::from_str(yaml).unwrap();
        assert!(cookbook.validate().is_err());
    }

    #[test]
    fn cookbook_validate_accepts_colon_free_names() {
        let yaml = r#"
models:
  - name: gpt-oss
    profiles:
      - id: default
        model_path: /tmp/m.gguf
        idle_timeout_seconds: 10
        llama_server_args: ""
"#;
        let cookbook: Cookbook = serde_yaml::from_str(yaml).unwrap();
        assert!(cookbook.validate().is_ok());
    }

    #[test]
    fn cookbook_validate_ignores_colon_in_disabled_entry() {
        // A disabled model/profile is skipped by build_model_index and never
        // indexed, so a colon in its (inert) name must not turn a working
        // cookbook into a startup/reload error — mirrors the duplicate-key gate.
        let yaml = r#"
models:
  - name: "retired:model"
    enabled: false
    profiles:
      - id: "old:profile"
        model_path: /tmp/m.gguf
        idle_timeout_seconds: 10
        llama_server_args: ""
"#;
        let cookbook: Cookbook = serde_yaml::from_str(yaml).unwrap();
        assert!(cookbook.validate().is_ok());
    }

    #[test]
    fn validate_rejects_zero_max_instances_per_node_in_cluster_mode() {
        // A zero cap is fatal in cluster mode too: the node still self-routes a
        // request for a model in its own cookbook (local selection is gated on
        // can_serve_locally, not the cap) and then times out on the
        // unsatisfiable cap instead of forwarding to a peer.
        let mut config = config_with_cluster(true, 5, 16);
        config.max_instances_per_node = 0;
        assert!(config.validate().is_err());
    }

    #[test]
    fn validate_accepts_positive_max_instances_per_node_in_standalone_mode() {
        // A single local instance slot is the minimum useful standalone capacity.
        let mut config = config_with_cluster(false, 5, 16);
        config.max_instances_per_node = 1;
        assert!(config.validate().is_ok());
    }

    #[test]
    fn validate_accepts_positive_max_instances_per_node_in_cluster_mode() {
        // A clustered node with at least one local slot is valid.
        let mut config = config_with_cluster(true, 5, 16);
        config.max_instances_per_node = 1;
        assert!(config.validate().is_ok());
    }

    #[test]
    fn validate_accepts_positive_http_settings() {
        // The base test config carries valid (non-zero) HTTP settings.
        assert!(config_with_ports(None).validate().is_ok());
    }

    #[test]
    fn validate_rejects_zero_request_body_limit() {
        // A 0 byte limit rejects every request carrying a body.
        let mut config = config_with_ports(None);
        config.http.request_body_limit_bytes = 0;
        assert!(config.validate().is_err());
    }

    #[test]
    fn validate_rejects_zero_idle_timeout() {
        // A 0 idle timeout tears down connections the moment they go idle.
        let mut config = config_with_ports(None);
        config.http.idle_timeout_seconds = 0;
        assert!(config.validate().is_err());
    }

    #[test]
    fn validate_rejects_zero_body_read_timeout() {
        // A 0 ms timeout elapses immediately, so body reads always time out.
        let mut config = config_with_ports(None);
        config.http.body_read_timeout_ms = 0;
        assert!(config.validate().is_err());
    }

    #[test]
    fn validate_rejects_zero_protocol_detect_timeout() {
        // A 0 ms timeout elapses immediately, so protocol detection always times out.
        let mut config = config_with_ports(None);
        config.http.protocol_detect_timeout_ms = 0;
        assert!(config.validate().is_err());
    }

    #[test]
    fn validate_profile_missing_model_source() {
        let profile = Profile {
            id: "test".into(),
            description: None,
            enabled: true,
            model_path: None,
            hf_repo: None,
            hf_file: None,
            idle_timeout_seconds: 10,
            max_instances: None,
            llama_server_args: vec!["-c".into(), "4096".into()],
            estimated_vram_mb: None,
            estimated_sysmem_mb: None,
            max_wait_in_queue_ms: None,
            max_request_duration_ms: None,
            startup_timeout_seconds: None,
            download_timeout_seconds: None,
            max_queue_size: None,
            min_eviction_tenure_secs: None,
            upstream: None,
        };
        assert!(profile.validate("test_model").is_err());
    }

    #[test]
    fn validate_profile_both_model_sources() {
        let profile = Profile {
            id: "test".into(),
            description: None,
            enabled: true,
            model_path: Some("/path/to/model.gguf".into()),
            hf_repo: Some("org/model-GGUF".into()),
            hf_file: None,
            idle_timeout_seconds: 10,
            max_instances: None,
            llama_server_args: vec![],
            estimated_vram_mb: None,
            estimated_sysmem_mb: None,
            max_wait_in_queue_ms: None,
            max_request_duration_ms: None,
            startup_timeout_seconds: None,
            download_timeout_seconds: None,
            max_queue_size: None,
            min_eviction_tenure_secs: None,
            upstream: None,
        };
        assert!(profile.validate("test_model").is_err());
    }

    #[test]
    fn validate_profile_model_in_args() {
        let profile = Profile {
            id: "test".into(),
            description: None,
            enabled: true,
            model_path: None,
            hf_repo: None,
            hf_file: None,
            idle_timeout_seconds: 10,
            max_instances: None,
            llama_server_args: vec!["-m".into(), "/path/to/model.gguf".into()],
            estimated_vram_mb: None,
            estimated_sysmem_mb: None,
            max_wait_in_queue_ms: None,
            max_request_duration_ms: None,
            startup_timeout_seconds: None,
            download_timeout_seconds: None,
            max_queue_size: None,
            min_eviction_tenure_secs: None,
            upstream: None,
        };
        assert!(profile.validate("test_model").is_ok());
    }

    #[test]
    fn validate_profile_hf_in_args() {
        let profile = Profile {
            id: "test".into(),
            description: None,
            enabled: true,
            model_path: None,
            hf_repo: None,
            hf_file: None,
            idle_timeout_seconds: 10,
            max_instances: None,
            llama_server_args: vec!["--hf-repo".into(), "org/model-GGUF".into()],
            estimated_vram_mb: None,
            estimated_sysmem_mb: None,
            max_wait_in_queue_ms: None,
            max_request_duration_ms: None,
            startup_timeout_seconds: None,
            download_timeout_seconds: None,
            max_queue_size: None,
            min_eviction_tenure_secs: None,
            upstream: None,
        };
        assert!(profile.validate("test_model").is_ok());
    }

    #[test]
    fn validate_cookbook_accepts_short_hf_alias_in_args() {
        // llama-server accepts -hf as an alias of -hfr/--hf-repo, and
        // llama.cpp's documentation uses the short form.
        let yaml = r#"
models:
  - name: foo
    profiles:
      - id: default
        llama_server_args: "-hf org/model-GGUF"
"#;
        let cb: Cookbook = serde_yaml::from_str(yaml).unwrap();
        cb.validate().unwrap();
    }

    #[test]
    fn validate_profile_short_hf_alias_equals_format() {
        let mut profile = profile_with_args(&["-hf=org/model-GGUF"]);
        profile.model_path = None;
        profile.validate("test_model").unwrap();
    }

    #[test]
    fn validate_hf_file_with_short_hf_alias_does_not_warn() {
        // model_path keeps both profiles valid, so only the hf_file warning
        // depends on whether -hf is recognized as a Hugging Face source. (The
        // args' source overrides hf_file either way, which Cookbook::validate
        // reports; see cookbook_warns_when_args_override_source_fields.)
        let mut with_alias = profile_with_args(&["-hf", "org/model-GGUF"]);
        with_alias.hf_file = Some("model-q4_k_m.gguf".into());
        let mut without_hf_source = profile_with_args(&[]);
        without_hf_source.hf_file = Some("model-q4_k_m.gguf".into());

        let capture = crate::test_support::capture_logs(tracing::Level::WARN);
        with_alias.validate("test_model").unwrap();
        let logged = capture.contents();
        assert!(
            !logged.contains("'hf_file' will be ignored"),
            "unexpected hf_file warning: {logged}"
        );

        // Control: the same hf_file without a Hugging Face source warns.
        without_hf_source.validate("test_model").unwrap();
        let logged = capture.contents();
        assert!(
            logged.contains("'hf_file' will be ignored"),
            "expected hf_file warning: {logged}"
        );
    }

    #[test]
    fn source_fields_overridden_by_args_lists_ignored_fields() {
        let mut profile = profile_with_args(&[]);
        profile.hf_file = Some("model-q4_k_m.gguf".into());
        assert!(profile.source_fields_overridden_by_args().is_empty());

        // The launch arguments carry none of the fields reported as ignored.
        let launched = |profile: &Profile| crate::node_state::build_pre_args(profile).0;

        profile.llama_server_args = vec!["-m".into(), "/models/other.gguf".into()];
        assert_eq!(
            profile.source_fields_overridden_by_args(),
            ["model_path", "hf_file"]
        );
        let args = launched(&profile);
        assert!(!args.contains(&"/tmp/model.gguf".to_string()), "{args:?}");
        assert!(!args.contains(&"model-q4_k_m.gguf".to_string()), "{args:?}");

        profile.model_path = None;
        profile.hf_repo = Some("org/model-GGUF".into());
        profile.llama_server_args = vec!["-hfr=org/other-GGUF".into()];
        assert_eq!(
            profile.source_fields_overridden_by_args(),
            ["hf_repo", "hf_file"]
        );
        let args = launched(&profile);
        assert!(!args.contains(&"org/model-GGUF".to_string()), "{args:?}");
        assert!(!args.contains(&"model-q4_k_m.gguf".to_string()), "{args:?}");

        // Only the spellings build_pre_args recognizes override the fields:
        // with "-M", which it does not, model_path is still launched.
        let mut upper = profile_with_args(&["-M", "./other.gguf"]);
        upper.hf_file = Some("model-q4_k_m.gguf".into());
        assert!(upper.source_fields_overridden_by_args().is_empty());
        assert!(launched(&upper).contains(&"/tmp/model.gguf".to_string()));

        // A model source only in the args overrides nothing.
        let mut args_only = profile_with_args(&["-hf", "org/model-GGUF"]);
        args_only.model_path = None;
        assert!(args_only.source_fields_overridden_by_args().is_empty());
    }

    #[test]
    fn cookbook_warns_when_args_override_source_fields() {
        let cookbook = |model_enabled: bool, profile_enabled: bool| -> Cookbook {
            serde_yaml::from_str(&format!(
                r#"
models:
  - name: foo
    enabled: {model_enabled}
    profiles:
      - id: default
        enabled: {profile_enabled}
        hf_file: "model-q4_k_m.gguf"
        llama_server_args: "-hf org/model-GGUF"
"#
            ))
            .unwrap()
        };

        let capture = crate::test_support::capture_logs(tracing::Level::WARN);
        cookbook(true, false).validate().unwrap();
        cookbook(false, true).validate().unwrap();
        // Disabled entries are never launched, so their fields do not matter.
        let logged = capture.contents();
        assert!(!logged.contains("sets its model source"), "{logged}");

        cookbook(true, true).validate().unwrap();
        let logged = capture.contents();
        assert!(
            logged.contains(
                "Profile foo:default sets its model source in llama_server_args, so its 'hf_file' is ignored"
            ),
            "{logged}"
        );

        // With -m, hf_file is reported once, with model_path, and not again by
        // the warning for an hf_file without hf_repo.
        let capture = crate::test_support::capture_logs(tracing::Level::WARN);
        let local: Cookbook = serde_yaml::from_str(
            r#"
models:
  - name: bar
    profiles:
      - id: default
        model_path: "./bar.gguf"
        hf_file: "bar-q4_k_m.gguf"
        llama_server_args: "-m ./other.gguf"
"#,
        )
        .unwrap();
        local.validate().unwrap();
        let logged = capture.contents();
        assert!(
            logged.contains("so its 'model_path' and 'hf_file' are ignored"),
            "{logged}"
        );
        assert!(!logged.contains("without 'hf_repo'"), "{logged}");

        // With a spelling build_pre_args does not take as a model source, the
        // hf_file is ignored for lack of hf_repo, which that warning reports.
        let capture = crate::test_support::capture_logs(tracing::Level::WARN);
        let upper: Cookbook = serde_yaml::from_str(
            r#"
models:
  - name: baz
    profiles:
      - id: default
        model_path: "./baz.gguf"
        hf_file: "baz-q4_k_m.gguf"
        llama_server_args: "-M ./other.gguf"
"#,
        )
        .unwrap();
        upper.validate().unwrap();
        let logged = capture.contents();
        assert!(logged.contains("without 'hf_repo'"), "{logged}");
        assert!(!logged.contains("sets its model source"), "{logged}");
    }

    #[test]
    fn validate_rejects_duplicate_profile_id() {
        // Two enabled profiles with the same id in one model collide on the
        // model-index key "foo:fast" and would silently shadow each other.
        let yaml = r#"
models:
  - name: foo
    profiles:
      - id: fast
        model_path: /tmp/m.gguf
        llama_server_args: ""
      - id: fast
        model_path: /tmp/m.gguf
        llama_server_args: ""
"#;
        let cb: Cookbook = serde_yaml::from_str(yaml).unwrap();
        assert!(cb.validate().is_err());
    }

    #[test]
    fn validate_rejects_case_insensitive_duplicate() {
        // "Foo:Default" and "foo:default" lowercase to the same index key.
        let yaml = r#"
models:
  - name: Foo
    profiles:
      - id: Default
        model_path: /tmp/m.gguf
        llama_server_args: ""
  - name: foo
    profiles:
      - id: default
        model_path: /tmp/m.gguf
        llama_server_args: ""
"#;
        let cb: Cookbook = serde_yaml::from_str(yaml).unwrap();
        assert!(cb.validate().is_err());
    }

    #[test]
    fn validate_allows_disabled_duplicate() {
        // A disabled profile is never indexed, so it cannot collide.
        let yaml = r#"
models:
  - name: foo
    profiles:
      - id: fast
        model_path: /tmp/m.gguf
        llama_server_args: ""
      - id: fast
        enabled: false
        model_path: /tmp/m.gguf
        llama_server_args: ""
"#;
        let cb: Cookbook = serde_yaml::from_str(yaml).unwrap();
        assert!(cb.validate().is_ok());
    }

    #[test]
    fn validate_accepts_unique_identifiers() {
        // Same profile id under different model names is fine (distinct keys).
        let yaml = r#"
models:
  - name: foo
    profiles:
      - id: fast
        model_path: /tmp/m.gguf
        llama_server_args: ""
      - id: quality
        model_path: /tmp/m.gguf
        llama_server_args: ""
  - name: bar
    profiles:
      - id: fast
        model_path: /tmp/m.gguf
        llama_server_args: ""
"#;
        let cb: Cookbook = serde_yaml::from_str(yaml).unwrap();
        assert!(cb.validate().is_ok());
    }

    #[test]
    fn example_config_and_cookbook_load_and_validate() {
        // The annotated examples users copy from must stay loadable and valid
        // as the schema evolves — not merely valid YAML. Parse them and run the
        // same validation main does, asserting the documented knobs so the
        // examples can't silently drift away from the structs. Paths are
        // relative to the crate root, where cargo runs tests from.
        //
        // Parsed directly rather than through `load_config`, which layers in
        // `LLAMESH_*` environment overrides: a developer shell or CI job with
        // such a var exported would otherwise fail these assertions on an
        // unchanged example, or mask real drift in the file.
        let config: NodeConfig = serde_yaml::from_str(
            &std::fs::read_to_string("config.example.yaml").expect("read config.example.yaml"),
        )
        .expect("config.example.yaml parses");
        config
            .validate()
            .expect("config.example.yaml passes validation");

        assert_eq!(config.max_total_queue_entries, 0);
        assert_eq!(config.model_defaults.min_eviction_tenure_secs, 15);
        assert_eq!(config.cluster.version_mismatch_action, "warn");
        assert_eq!(config.http.body_read_timeout_ms, 30_000);
        assert_eq!(config.http.protocol_detect_timeout_ms, 10_000);

        // The "# Local paths (defaults shown)" block must actually show the
        // defaults, so deleting any of these lines yields the documented path.
        assert_eq!(config.llama_cpp.repo_path, default_repo_path());
        assert_eq!(config.llama_cpp.build_path, default_build_path());
        assert_eq!(config.llama_cpp.binary_path, default_binary_path());
        assert_eq!(
            config.upstream_read_timeout_ms,
            default_upstream_read_timeout_ms()
        );
        assert!(!config.wedge_detector.enabled);
        assert!(!config.wedge_detector.cpu_only);
        assert_eq!(config.wedge_detector.window_ms, default_wedge_window_ms());
        assert_eq!(
            config.wedge_detector.sample_interval_ms,
            default_wedge_sample_interval_ms()
        );

        let cookbook =
            load_cookbook(Path::new("cookbook.example.yaml")).expect("cookbook.example.yaml loads");
        cookbook
            .validate()
            .expect("cookbook.example.yaml passes validation");
        assert!(!cookbook.models.is_empty());
    }

    #[test]
    fn cookbook_rejects_unknown_fields() {
        let valid =
            "models:\n  - name: m\n    profiles:\n      - id: p\n        model_path: /m.gguf\n";
        serde_yaml::from_str::<Cookbook>(valid).unwrap();

        for typo in [
            "modles: []\n",
            "    enabld: false\n",
            "        max_instnces: 1\n",
        ] {
            let error = serde_yaml::from_str::<Cookbook>(&format!("{valid}{typo}"))
                .unwrap_err()
                .to_string();
            let field = typo.trim().split(':').next().unwrap();
            assert!(
                error.contains(&format!("unknown field `{field}`")),
                "{error}"
            );
        }
    }

    #[test]
    fn node_config_sections_reject_unknown_fields() {
        let example = std::fs::read_to_string("config.example.yaml").unwrap();
        let example: serde_yaml::Value = serde_yaml::from_str(&example).unwrap();
        let tls = "{enabled: false, cert_path: c, key_path: k}";
        let cluster_tls =
            "{enabled: false, ca_cert_path: a, client_cert_path: c, client_key_path: k}";
        let auth = "{enabled: true, required_header: x-api-key, allowed_keys: [k]}";
        // Sections the example may leave commented out are given in full.
        for (path, section) in [
            (&["model_defaults"][..], None),
            (&["llama_cpp_ports"], None),
            (&["llama_cpp"], None),
            (&["cluster"], None),
            (&["cluster", "discovery"], Some("{}")),
            (&["cluster", "noise"], Some("{}")),
            (&["cluster", "circuit_breaker"], Some("{}")),
            (&["http"], None),
            (&["wedge_detector"], Some("{}")),
            (&["logging"], Some("{}")),
            (&["auth"], Some(auth)),
            (&["server_tls"], Some(tls)),
            (&["cluster_tls"], Some(cluster_tls)),
        ] {
            let mut config = example.clone();
            let mut target = &mut config;
            for key in path {
                target = &mut target[*key];
            }
            if let Some(section) = section {
                *target = serde_yaml::from_str(section).unwrap();
            }
            target["enabld"] = true.into();
            let error = serde_yaml::from_value::<NodeConfig>(config)
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("unknown field `enabld`"),
                "{path:?}: {error}"
            );
        }

        serde_yaml::from_str::<PortRange>("{start: 1, end: 2, stop: 3}").unwrap_err();
    }

    #[test]
    fn load_config_accepts_environment_variables_that_are_not_settings() {
        // Reruns itself in a child process, so that the variable does not reach
        // tests running in parallel.
        const VARIABLE: &str = "LLAMESH_REMOTE_HOST";
        if std::env::var_os(VARIABLE).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "config::tests::load_config_accepts_environment_variables_that_are_not_settings",
                ])
                .env(VARIABLE, "user@node.example")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success(), "{stdout}");
            assert!(stdout.contains("1 passed"), "{stdout}");
            return;
        }
        load_config(Path::new("config.example.yaml")).unwrap();
    }

    #[test]
    fn supports_embedding_variant_flags() {
        // Test both --embedding and --embeddings variants
        let p1 = profile_with_args(&["--embedding"]);
        let p2 = profile_with_args(&["--embeddings"]);
        assert!(p1.supports_embeddings());
        assert!(p2.supports_embeddings());
    }

    #[test]
    fn supports_rerank_variant_flags() {
        // Test both --rerank and --reranking variants
        let p1 = profile_with_args(&["--rerank"]);
        let p2 = profile_with_args(&["--reranking"]);
        assert!(p1.supports_rerank());
        assert!(p2.supports_rerank());
    }

    #[test]
    fn test_has_flag() {
        let p = profile_with_args(&["-c", "4096", "--model", "/path/model.gguf"]);
        assert!(p.has_flag(&["-m", "--model"]));
        assert!(p.has_flag(&["-c", "--context-size"]));
        assert!(!p.has_flag(&["--embedding"]));
    }

    // Tests for llama_server_args string parsing
    mod llama_server_args_parsing {
        use super::*;

        fn parse_cookbook(yaml: &str) -> Result<Cookbook, serde_yaml::Error> {
            serde_yaml::from_str(yaml)
        }

        #[test]
        fn parses_simple_args() {
            let yaml = r#"
models:
  - name: test
    profiles:
      - id: default
        model_path: /tmp/model.gguf
        idle_timeout_seconds: 10
        llama_server_args: "-fa on --no-kv-offload"
"#;
            let cookbook = parse_cookbook(yaml).unwrap();
            let args = &cookbook.models[0].profiles[0].llama_server_args;
            assert_eq!(args, &["-fa", "on", "--no-kv-offload"]);
        }

        #[test]
        fn parses_empty_string() {
            let yaml = r#"
models:
  - name: test
    profiles:
      - id: default
        model_path: /tmp/model.gguf
        idle_timeout_seconds: 10
        llama_server_args: ""
"#;
            let cookbook = parse_cookbook(yaml).unwrap();
            let args = &cookbook.models[0].profiles[0].llama_server_args;
            assert!(args.is_empty());
        }

        #[test]
        fn parses_quoted_args_single() {
            let yaml = r#"
models:
  - name: test
    profiles:
      - id: default
        model_path: /tmp/model.gguf
        idle_timeout_seconds: 10
        llama_server_args: "--api-key 'my secret key'"
"#;
            let cookbook = parse_cookbook(yaml).unwrap();
            let args = &cookbook.models[0].profiles[0].llama_server_args;
            assert_eq!(args, &["--api-key", "my secret key"]);
        }

        #[test]
        fn parses_quoted_args_double() {
            let yaml = r#"
models:
  - name: test
    profiles:
      - id: default
        model_path: /tmp/model.gguf
        idle_timeout_seconds: 10
        llama_server_args: '-m "/path with spaces/model.gguf"'
"#;
            let cookbook = parse_cookbook(yaml).unwrap();
            let args = &cookbook.models[0].profiles[0].llama_server_args;
            assert_eq!(args, &["-m", "/path with spaces/model.gguf"]);
        }

        #[test]
        fn parses_json_in_args() {
            let yaml = r#"
models:
  - name: test
    profiles:
      - id: default
        model_path: /tmp/model.gguf
        idle_timeout_seconds: 10
        llama_server_args: "--chat-template-kwargs '{\"reasoning_effort\": \"high\"}'"
"#;
            let cookbook = parse_cookbook(yaml).unwrap();
            let args = &cookbook.models[0].profiles[0].llama_server_args;
            assert_eq!(
                args,
                &["--chat-template-kwargs", "{\"reasoning_effort\": \"high\"}"]
            );
        }

        #[test]
        fn rejects_unmatched_quotes() {
            let yaml = r#"
models:
  - name: test
    profiles:
      - id: default
        model_path: /tmp/model.gguf
        idle_timeout_seconds: 10
        llama_server_args: "--api-key 'unmatched"
"#;
            let result = parse_cookbook(yaml);
            assert!(result.is_err());
            let err = result.unwrap_err().to_string();
            assert!(err.contains("unmatched") || err.contains("Invalid shell syntax"));
        }

        #[test]
        fn parses_key_equals_value() {
            let yaml = r#"
models:
  - name: test
    profiles:
      - id: default
        model_path: /tmp/model.gguf
        idle_timeout_seconds: 10
        llama_server_args: "--ctx-size=4096 -fa=on"
"#;
            let cookbook = parse_cookbook(yaml).unwrap();
            let args = &cookbook.models[0].profiles[0].llama_server_args;
            assert_eq!(args, &["--ctx-size=4096", "-fa=on"]);
        }

        #[test]
        fn parses_whitespace_only_as_empty() {
            let yaml = r#"
models:
  - name: test
    profiles:
      - id: default
        model_path: /tmp/model.gguf
        idle_timeout_seconds: 10
        llama_server_args: "   "
"#;
            let cookbook = parse_cookbook(yaml).unwrap();
            let args = &cookbook.models[0].profiles[0].llama_server_args;
            assert!(args.is_empty());
        }

        #[test]
        fn parses_max_queue_size() {
            let yaml = r#"
models:
  - name: test
    profiles:
      - id: default
        model_path: /tmp/model.gguf
        idle_timeout_seconds: 10
        max_queue_size: 128
        llama_server_args: ""
"#;
            let cookbook = parse_cookbook(yaml).unwrap();
            let profile = &cookbook.models[0].profiles[0];
            assert_eq!(profile.max_queue_size, Some(128));
        }

        #[test]
        fn max_queue_size_defaults_to_none() {
            let yaml = r#"
models:
  - name: test
    profiles:
      - id: default
        model_path: /tmp/model.gguf
        idle_timeout_seconds: 10
        llama_server_args: ""
"#;
            let cookbook = parse_cookbook(yaml).unwrap();
            let profile = &cookbook.models[0].profiles[0];
            assert_eq!(profile.max_queue_size, None);
        }

        #[test]
        fn profile_enabled_defaults_to_true() {
            let yaml = r#"
models:
  - name: test
    profiles:
      - id: default
        model_path: /tmp/model.gguf
        idle_timeout_seconds: 10
        llama_server_args: ""
"#;
            let cookbook = parse_cookbook(yaml).unwrap();
            assert!(cookbook.models[0].profiles[0].enabled);
        }

        #[test]
        fn parses_profile_enabled_false() {
            let yaml = r#"
models:
  - name: test
    profiles:
      - id: default
        enabled: false
        model_path: /tmp/model.gguf
        idle_timeout_seconds: 10
        llama_server_args: ""
"#;
            let cookbook = parse_cookbook(yaml).unwrap();
            assert!(!cookbook.models[0].profiles[0].enabled);
        }
    }

    mod upstream_profiles {
        use super::*;

        /// A profile from YAML, which may fail to parse or to validate.
        fn profile(yaml: &str) -> anyhow::Result<Profile> {
            let profile: Profile = serde_yaml::from_str(yaml)?;
            profile.validate("model")?;
            Ok(profile)
        }

        fn with_upstream(upstream: &str) -> anyhow::Result<Profile> {
            profile(&format!("id: default\nupstream: {upstream}"))
        }

        #[test]
        fn an_upstream_serves_a_profile_with_no_model_of_its_own() {
            let profile = with_upstream("{url: 'http://embedder.example:8081'}").unwrap();
            assert!(profile.is_upstream_only());
            assert!(profile.llama_server_args.is_empty());

            let upstream = profile.upstream.unwrap();
            assert_eq!(upstream.model, None);
            assert_eq!(upstream.max_concurrent_requests, None);
            assert_eq!(upstream.fallback_after_ms, None);
            assert_eq!(
                upstream.health_check,
                UpstreamHealthCheck {
                    path: "/v1/models".into(),
                    interval_ms: 10_000,
                    timeout_ms: 5_000,
                    failure_threshold: 3,
                }
            );
        }

        #[test]
        fn a_profile_can_have_both_an_upstream_and_a_local_model() {
            let profile = profile(
                "{id: default, model_path: /models/m.gguf, llama_server_args: '--embedding', \
                 upstream: {url: 'https://api.example/base/', model: other, api_key: key, \
                 max_concurrent_requests: 1, fallback_after_ms: 2000, \
                 health_check: {path: /health, interval_ms: 500, \
                 timeout_ms: 250, failure_threshold: 1}}}",
            )
            .unwrap();
            assert!(!profile.is_upstream_only());
            let upstream = profile.upstream.unwrap();
            assert_eq!(upstream.max_concurrent_requests, Some(1));
            assert_eq!(upstream.fallback_after_ms, Some(2000));
            // The request path is appended to the URL, whatever its trailing slash.
            assert_eq!(
                upstream.endpoint("/v1/embeddings?x=1"),
                "https://api.example/base/v1/embeddings?x=1"
            );
            assert_eq!(
                upstream.endpoint("/health"),
                "https://api.example/base/health"
            );
        }

        #[test]
        fn a_profile_needs_a_model_source_or_an_upstream() {
            let error = profile("id: default").unwrap_err().to_string();
            assert!(error.contains("or name an 'upstream'"), "{error}");
            // A model flag in the args is a model source, as it is without an upstream.
            assert!(!profile(
                "{id: default, llama_server_args: '-m /models/m.gguf', upstream: {url: 'http://h'}}"
            )
            .unwrap()
            .is_upstream_only());
        }

        #[test]
        fn invalid_upstreams_are_rejected() {
            for upstream in [
                // Not an http(s) URL with a host.
                "{url: 'embedder.example:8081'}",
                "{url: 'ftp://embedder.example'}",
                "{url: '/v1'}",
                // The request path could not be appended.
                "{url: 'http://h/v1?key=1'}",
                "{url: 'http://h/v1#top'}",
                // The URL is logged, so it must not carry credentials.
                "{url: 'http://user:secret@h'}",
                "{url: 'http://h', model: ''}",
                "{url: 'http://h', api_key: ''}",
                "{url: 'http://h', api_key: \"two\\nlines\"}",
                "{url: 'http://h', health_check: {path: health}}",
                "{url: 'http://h', health_check: {interval_ms: 0}}",
                "{url: 'http://h', health_check: {timeout_ms: 0}}",
                "{url: 'http://h', health_check: {failure_threshold: 0}}",
                // A misspelled setting must not be silently ignored.
                "{url: 'http://h', max_concurrency: 1}",
                "{url: 'http://h', health_check: {interval: 5}}",
                "{model: other}",
            ] {
                assert!(with_upstream(upstream).is_err(), "accepted {upstream}");
            }
        }

        #[test]
        fn an_invalid_upstream_fails_the_whole_cookbook() {
            let cookbook: Cookbook = serde_yaml::from_str(
                "models: [{name: m, profiles: [{id: default, model_path: /m.gguf, \
                 upstream: {url: 'http://h', health_check: {timeout_ms: 0}}}]}]",
            )
            .unwrap();
            let error = cookbook.validate().unwrap_err().to_string();
            assert!(
                error.starts_with("Profile m:default has an invalid upstream:"),
                "{error}"
            );
        }

        #[test]
        fn debug_output_leaves_out_the_api_key() {
            let profile = with_upstream("{url: 'http://h', api_key: hunter2}").unwrap();
            let printed = format!("{profile:?}");
            assert!(!printed.contains("hunter2"), "{printed}");
            assert!(printed.contains("<redacted>"), "{printed}");
        }
    }
}
