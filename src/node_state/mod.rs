#[cfg(test)]
mod drain_tests;
#[cfg(test)]
mod guardrail_tests;
mod model_index;
mod peer_state;
mod port_pool;
#[cfg(test)]
mod queue_wait_tests;
mod spawn_reservations;
#[cfg(test)]
mod upstream_client_tests;
#[cfg(test)]
mod wedge_tests;

pub use model_index::{args_hash_for_profile, build_pre_args, get_args_hash_for_key, ModelIndex};
pub use peer_state::{PeerModelStats, PeerState};
pub use port_pool::{PortLease, PortPool};
use spawn_reservations::ReservationSnapshot;
pub use spawn_reservations::{MemoryReservation, SpawnReservations};

use crate::build_manager::BuildManager;
use crate::config::{Cookbook, ModelDefaults, NodeConfig, Profile};
use crate::discovery::Discovery;
use crate::instance::{compute_args_hash, Instance, InstanceStatus};
use crate::memory_sampler::{GpuMemorySnapshot, MemorySampler};
use crate::metrics::{Metrics, NodeResourceMetricsSnapshot};
use crate::noise::NoiseContext;
use crate::wedge_detector::{
    cpu_busy_cores, evaluate_wedge, WedgeInputs, WedgeVerdict, CPU_EPS_CORES, GPU_EPS_UTIL,
};
use anyhow::Result;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{oneshot, Notify, RwLock};
use tracing::{debug, error, info, warn};

#[derive(Debug, thiserror::Error)]
pub enum NodeError {
    #[error("Node is shutting down")]
    Draining,
    #[error("Max instances for this profile reached")]
    MaxInstancesProfile,
    #[error("Max instances per node reached")]
    MaxInstancesNode,
    #[error("Queue full")]
    QueueFull,
    #[error("Queue timeout")]
    QueueTimeout,
    #[error("Queue error")]
    QueueError,
    /// The profile this request resolved was removed or disabled while it waited.
    #[error("Model not found: {0}")]
    ModelNotFound(String),
    #[error("Insufficient resources even after eviction")]
    InsufficientResources,
    #[error("Another instance with unknown memory requirements is loading")]
    UnestimatedLoadInProgress,
    #[error("Yield to pending waiters")]
    YieldToWaiters,
    #[error("Local spawn failures exhausted, try peer")]
    SpawnFailuresExhausted,
    #[error("No available ports")]
    NoAvailablePorts,
    #[error("Port {0} already in use")]
    PortInUse(u16),
    #[error("Missing value for --host in profile {0}")]
    MissingHostArg(String),
    #[error("Missing value for --port in profile {0}")]
    MissingPortArg(String),
    #[error("Invalid port '{0}' in profile {1}")]
    InvalidPortArg(String, String),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

use std::sync::atomic::AtomicI32;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

/// Transferred from a detached retirement task to its caller. Keeping this in
/// the completion channel also covers cancellation just after a successful send.
/// Capacity evictions retain it until the contender has claimed its reservation.
struct RetirementWake {
    state: NodeState,
    runtime: tokio::runtime::Handle,
}

impl Drop for RetirementWake {
    fn drop(&mut self) {
        let state = self.state.clone();
        self.runtime.spawn(async move {
            state.notify_retired_capacity().await;
        });
    }
}

/// Per-instance bookkeeping for the wedged-instance watchdog, keyed by
/// instance id. Holds the previous CPU sample (to derive a rate) and how long
/// the instance has continuously looked wedged.
#[derive(Debug)]
struct InstanceWedgeState {
    /// PID the stored CPU reading belongs to. A change means the instance
    /// respawned, so the previous tick count is stale and must be reset.
    pid: u32,
    /// Cumulative CPU busy ticks (`utime + stime`) at the previous sample.
    prev_busy_ticks: u64,
    /// When the previous sample was taken, for the true elapsed interval.
    prev_sample_at: Instant,
    /// When this instance first looked wedged in the current streak; cleared
    /// whenever it shows activity. A kill fires once this exceeds `window_ms`.
    wedged_since: Option<Instant>,
}

/// Mutable state for the wedged-instance watchdog. One per node, behind a
/// synchronous leaf mutex held only for the per-tick update (never across an
/// `.await`).
#[derive(Debug, Default)]
struct WedgeDetectorState {
    per_instance: HashMap<String, InstanceWedgeState>,
    /// Newest NVML per-process sample timestamp seen so far, passed back as
    /// `last_seen_ts` next tick so an old activity burst is not re-counted.
    gpu_last_seen_ts: Option<u64>,
    /// Whether per-process GPU utilization has ever reported a busy process on
    /// this node. Until it has, an absent GPU reading on a GPU node is
    /// untrustworthy (the driver may not surface per-process util on this
    /// hardware), so the watchdog will not flag on idle CPU alone.
    gpu_util_trusted: bool,
}

/// NodeState holds all runtime state for a mesh proxy node.
///
/// # Lock Ordering (CRITICAL - READ BEFORE MODIFYING)
///
/// To prevent deadlocks, locks MUST be acquired in the following order:
///
/// ```text
/// 1. instances (read or write)
///    └─► 2. queues (read or write)
///        └─► 3. pending_tokens (read or write)
///            └─► 4. Individual Instance locks (via instances.get())
/// ```
///
/// ## Key Patterns
///
/// - **notify_queue()**: Acquires `pending_tokens` while holding `queues`, so a
///   notified waiter is always visible in one of the two.
///
/// - **try_get_or_spawn()**: Acquires `instances` write lock, may call
///   `notify_queue()` which needs `queues` → must release `instances` first.
///
/// - **eviction paths**: Identify victims under read lock, then re-verify
///   and remove under write lock to avoid TOCTOU races.
///
/// ## Rules
///
/// 1. Never hold multiple top-level locks simultaneously if avoidable
/// 2. If you must hold multiple locks, follow the order above STRICTLY
/// 3. Always release higher-numbered locks before acquiring lower-numbered
/// 4. Use `drop(guard)` explicitly when releasing mid-function for clarity
/// 5. Add `// LOCK_ORDER: ...` comments when acquiring locks in complex paths
#[derive(Clone)]
pub struct NodeState {
    pub config: Arc<NodeConfig>,
    /// Unix timestamp (seconds) when this node started, captured once in
    /// `new()`. Used as the stable `created` value for models in `/v1/models`,
    /// so a model's reported creation time is fixed for the process lifetime
    /// rather than changing on every request.
    pub started_at_unix: u64,
    gossip_epoch: u64,
    gossip_seq: Arc<AtomicU64>,
    pub cookbook: Arc<RwLock<Cookbook>>,
    /// Monotonic counter incremented on each cookbook reload.
    /// `get_instance_for_model` captures it with the profile it resolved and
    /// re-reads it on every queue retry, re-resolving `model:profile` when the
    /// counter has moved. Instance insertion reads it again so a spawn that
    /// straddles a reload is not published as a live instance of the definition
    /// that reload replaced.
    pub cookbook_version: Arc<AtomicU64>,
    pub instances: Arc<RwLock<HashMap<String, Arc<RwLock<Instance>>>>>,
    pub port_pool: Arc<PortPool>,
    pub http_client: reqwest::Client,
    pub cluster_client: reqwest::Client,
    /// Noise context for accepting connections (when enabled)
    pub noise_context: Option<Arc<NoiseContext>>,
    pub metrics: Arc<Metrics>,
    pub peers: Arc<RwLock<HashMap<String, PeerState>>>,
    pub queues: Arc<RwLock<HashMap<String, VecDeque<QueueEntry>>>>,
    /// Pending tokens for waiters who have been notified but haven't acquired a slot yet.
    /// Prevents fresh requests from bypassing queued waiters during the notification-to-acquisition window.
    pub pending_tokens: Arc<RwLock<HashMap<String, HashSet<u64>>>>,
    /// Counter for generating unique pending tokens
    pending_token_counter: Arc<AtomicU64>,
    pub draining: Arc<AtomicBool>,
    pub build_manager: Arc<BuildManager>,
    pub rebuild_lock: Arc<tokio::sync::Mutex<()>>,
    /// Serializes metrics snapshot writes: the periodic persistence tick and
    /// readiness-triggered writes share one temp-file path, so concurrent
    /// writers would interleave writes and renames. Held across snapshot
    /// construction too, so the file is only ever replaced by a newer state.
    metrics_persist_lock: Arc<tokio::sync::Mutex<()>>,
    pub shutdown_notify: Arc<Notify>,
    /// Non-zero exit code recorded when a second shutdown signal triggers forced exit.
    pub forced_exit_code: Arc<AtomicI32>,
    /// Index for O(1) model lookups
    model_index: Arc<ModelIndex>,
    /// Memory sampler for VRAM and system memory measurement.
    pub memory_sampler: Arc<MemorySampler>,
    /// mDNS peer discovery (if enabled)
    pub discovery: Option<Arc<Discovery>>,
    /// Circuit breaker for peer connections
    pub circuit_breaker: Arc<crate::circuit_breaker::CircuitBreaker>,
    /// Notified when cluster capacity changes (instance idle, terminated, peer update).
    /// Used by route_or_wait() to efficiently wait for capacity.
    pub capacity_notify: Arc<Notify>,
    /// Pending spawn counts and process-lifetime memory commitments. Additions
    /// require `instances.write()`; the synchronous registry lock is a leaf.
    pub spawn_reservations: Arc<SpawnReservations>,
    /// Active cold-start eviction sequence and cooldown per launch configuration.
    cold_oom_recoveries: Arc<parking_lot::Mutex<HashMap<String, (Instant, ColdOomRecoveryStage)>>>,
    /// Model:profile keys that failed to spawn due to InsufficientResources
    /// and need eviction of existing instances to proceed. Used by the drain
    /// scheduler to decide when to drain an incumbent model.
    pub needs_eviction: Arc<RwLock<HashSet<String>>>,
    /// Signalled to trigger an immediate gossip round to peers (e.g., after
    /// an instance stops, starts, or is drained). Complements the periodic
    /// gossip interval for latency-sensitive state changes.
    pub gossip_trigger: Arc<Notify>,
    /// Signalled (with a stored permit) once the gossip round that announces
    /// this node is draining has been sent to every peer, so shutdown can
    /// wait for it before the process exits.
    pub drain_gossip_sent: Arc<Notify>,
    /// Per-peer count of requests this node has forwarded and that haven't
    /// completed yet. Updated instantly on route decisions and completions so
    /// routing does not have to wait for the next gossip tick to see that a
    /// peer just received work. Bridges the up-to-`gossip_interval` staleness
    /// of `peer.current_requests` during bursts.
    pub peer_pending_forwards: Arc<RwLock<HashMap<String, Arc<AtomicUsize>>>>,
    /// Most recent peer version we have logged a version-mismatch for, keyed by
    /// peer `node_id`. Lets `process_gossip_message` log version skew only when a
    /// peer's version is first seen or changes, instead of on every gossip round
    /// (which floods logs for the whole duration of a rolling upgrade). This is a
    /// synchronous leaf mutex, held only for the map read/insert/remove and never
    /// across `.await`, so it is outside the async lock ordering documented above.
    pub logged_peer_versions: Arc<std::sync::Mutex<HashMap<String, String>>>,
    /// Bookkeeping for the wedged-instance watchdog (`detect_and_kill_wedged_instances`).
    /// Synchronous leaf mutex, only touched by the single detector task and
    /// never held across an `.await`, so it is outside the async lock ordering.
    wedge_state: Arc<std::sync::Mutex<WedgeDetectorState>>,
    /// The external upstreams the cookbook names. Its lock is a synchronous
    /// leaf, never held across an `.await`.
    pub upstreams: Arc<crate::upstream::Upstreams>,
    #[cfg(test)]
    test_hooks: Arc<guardrail_tests::TestHooks>,
}

/// Recovery state for a cold-start OOM sequence on one launch configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ColdOomRecoveryStage {
    /// Stage 1 evicted idle instances; the next OOM failure may escalate to stage 2.
    Stage1Done,
    /// Recovery is in progress or stage 2 already ran; suppress further evictions until cooldown expires.
    Exhausted,
}

/// Next action returned by [`NodeState::claim_cold_oom_recovery`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ColdOomAction {
    RunStage1,
    RunStage2,
    Cooldown,
}

use crate::security;

pub struct QueueEntry {
    token: u64,
    tx: oneshot::Sender<PendingQueuePermit>,
}

/// Removes a queued request's entry if the request is dropped while it waits,
/// for example when its client disconnects. The timeout and error paths
/// remove the entry themselves and disarm the guard; without it, a cancelled
/// request's entry stays in the queue, counted as waiting, until the queue is
/// next pruned or notified.
struct QueueEntryGuard {
    queues: Arc<RwLock<HashMap<String, VecDeque<QueueEntry>>>>,
    key: String,
    token: u64,
    armed: bool,
    /// The request's span, so the removal is logged with its request id.
    span: tracing::Span,
}

impl QueueEntryGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for QueueEntryGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }

        use tracing::Instrument;

        let queues = self.queues.clone();
        let key = self.key.clone();
        let token = self.token;

        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(
                    async move {
                        if remove_queue_entry_from(&queues, &key, token).await {
                            info!(event = "queue_cancelled", model_key = %key, token = token);
                        }
                    }
                    .instrument(self.span.clone()),
                );
            }
            Err(_) => {
                warn!(
                    token = token,
                    model_key = %key,
                    "Queue entry cleanup skipped: tokio runtime unavailable during drop"
                );
            }
        }
    }
}

async fn remove_queue_entry_from(
    queues: &RwLock<HashMap<String, VecDeque<QueueEntry>>>,
    key: &str,
    token: u64,
) -> bool {
    // LOCK_ORDER: queues (2) only
    let mut queues = queues.write().await;
    let mut remove_empty_queue = false;
    let removed = if let Some(queue) = queues.get_mut(key) {
        let before = queue.len();
        queue.retain(|entry| entry.token != token);
        remove_empty_queue = queue.is_empty();
        queue.len() != before
    } else {
        false
    };

    if remove_empty_queue {
        queues.remove(key);
    }

    removed
}

/// Owns a promoted queue token until the request either acquires capacity,
/// requeues, errors, or is cancelled. A request that leaves without using its
/// wake passes it to the next one in the queue, on drop or by `hand_off`.
pub struct PendingQueuePermit {
    key: String,
    token: u64,
    state: NodeState,
    released: bool,
}

impl PendingQueuePermit {
    /// Remove the token of a request that used its wake or queued again.
    async fn release(&mut self) {
        if self.released {
            return;
        }
        self.state.remove_pending_token(&self.key, self.token).await;
        self.released = true;
    }

    /// Remove the token of a request that is leaving, and wake the next one.
    async fn hand_off(mut self) {
        self.state.hand_off_wake(&self.key, self.token).await;
        self.released = true;
    }
}

impl Drop for PendingQueuePermit {
    fn drop(&mut self) {
        if self.released {
            return;
        }

        let state = self.state.clone();
        let key = self.key.clone();
        let token = self.token;

        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(async move { state.hand_off_wake(&key, token).await });
            }
            Err(_) => {
                warn!(
                    token = token,
                    model_key = %key,
                    "Pending queue token cleanup skipped: tokio runtime unavailable during drop"
                );
            }
        }
    }
}

/// Drop-guard that decrements a per-peer pending-forward counter. Ensures the
/// counter is always released on cancellation, error, or normal completion.
pub struct PeerForwardGuard {
    counter: Arc<AtomicUsize>,
    released: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResourceSnapshot {
    pub llamesh_vram_mb: u64,
    pub llamesh_sysmem_mb: u64,
    pub external_vram_mb: u64,
    pub effective_vram_mb: u64,
    pub effective_sysmem_mb: u64,
    pub device_vram_used_mb: u64,
    pub device_vram_total_mb: u64,
    pub gpu_telemetry_available: bool,
    /// Number of llama-server instances managed on this node at snapshot time.
    pub active_instances: u64,
}

/// One observation supplies both the admission baseline and eviction credits.
/// Unmapped processes (including ones still stopping) consume memory but cannot
/// be selected as victims.
struct ResourceAccounting {
    resources: ResourceSnapshot,
    reservations: ReservationSnapshot,
    instance_memory: HashMap<String, (u64, u64)>,
}

#[derive(Debug)]
struct SpawnPlan {
    victims: Vec<String>,
    revision: u64,
}

/// Who asks for an admission plan, which decides how a memory shortfall is
/// logged. A request's own spawn attempt logs it as a warning. Queue rechecks
/// log it at debug level: they run after every enqueue and on every
/// maintenance tick while a request waits, and the request already logged the
/// warning when its own attempt was blocked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AdmissionCheck {
    Spawn,
    QueueRecheck,
}

impl ResourceSnapshot {
    fn from_samples(
        llamesh_vram_mb: u64,
        llamesh_sysmem_mb: u64,
        device_vram: Option<GpuMemorySnapshot>,
        active_instances: u64,
    ) -> Self {
        let (device_vram_used_mb, device_vram_total_mb, gpu_telemetry_available) = match device_vram
        {
            Some(snapshot) => (snapshot.used_mb, snapshot.total_mb, true),
            None => (0, 0, false),
        };
        let external_vram_mb = device_vram_used_mb.saturating_sub(llamesh_vram_mb);
        let effective_vram_mb = llamesh_vram_mb + external_vram_mb;

        Self {
            llamesh_vram_mb,
            llamesh_sysmem_mb,
            external_vram_mb,
            effective_vram_mb,
            effective_sysmem_mb: llamesh_sysmem_mb,
            device_vram_used_mb,
            device_vram_total_mb,
            gpu_telemetry_available,
            active_instances,
        }
    }
}

impl PeerForwardGuard {
    /// Explicitly release the guard without waiting for Drop. Idempotent.
    pub fn release(&mut self) {
        if !self.released {
            self.counter.fetch_sub(1, Ordering::Relaxed);
            self.released = true;
        }
    }
}

impl Drop for PeerForwardGuard {
    fn drop(&mut self) {
        self.release();
    }
}

/// RAII guard for an `in_flight_requests` slot reservation on an instance.
///
/// `try_get_or_spawn` increments `in_flight_requests` synchronously when it
/// returns Ok. The caller (`get_instance_for_model`) then awaits readiness on
/// the instance, which exposes the slot to cancellation if the calling
/// future is dropped between the increment and the responsibility transfer
/// to the router's `RequestGuard`. This guard closes that gap: it owns the
/// release until the caller explicitly detaches it on a successful return.
///
/// On Drop without prior detach, decrements `in_flight_requests` via a
/// spawned task (Drop is sync; the lock is async) and notifies waiters /
/// drains so the instance can become idle and be evicted.
pub struct SlotReleaseGuard {
    state: Arc<NodeState>,
    instance: Arc<RwLock<Instance>>,
    released: bool,
}

impl SlotReleaseGuard {
    pub fn new(state: Arc<NodeState>, instance: Arc<RwLock<Instance>>) -> Self {
        Self {
            state,
            instance,
            released: false,
        }
    }

    /// Caller has taken responsibility for the slot release (e.g. by handing
    /// the instance to a `RequestGuard` whose Drop or whose paired
    /// `cleanup_fut` will perform the decrement). Subsequent Drop becomes a
    /// no-op. Returns the inner instance Arc for convenience.
    pub fn detach(mut self) -> Arc<RwLock<Instance>> {
        self.released = true;
        self.instance.clone()
    }
}

impl Drop for SlotReleaseGuard {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        let inst = self.instance.clone();
        let state = self.state.clone();
        tokio::spawn(async move {
            // A request that leaves while its instance loads keeps its slot
            // until the load ends. Otherwise a load whose requests all left
            // would be idle, and the idle sweep or a capacity eviction would
            // kill it partway, so a client that retries after a timeout
            // would restart the load every time instead of finding it done.
            // Subscribe before checking, as the readiness wake is not stored.
            let ready_signal = inst.read().await.ready_signal.clone();
            let load_ended = ready_signal.notified();
            if inst.read().await.is_loading() {
                load_ended.await;
            }
            let (model, profile, became_idle) = {
                let mut i = inst.write().await;
                let became_idle = i.release_request_slot();
                (i.model_name.clone(), i.profile_id.clone(), became_idle)
            };
            if became_idle {
                state.notify_instance_idle(&inst).await;
            } else {
                state.notify_queue(&model, &profile).await;
            }
        });
    }
}

/// How long an idle pooled connection to a local `llama-server` may be reused.
///
/// `llama-server` closes a keep-alive connection that receives no new request
/// within 5 seconds (cpp-httplib's `CPPHTTPLIB_KEEPALIVE_TIMEOUT_SECOND`), while
/// reqwest pools idle connections for 90 seconds by default. A request sent on a
/// pooled connection near that boundary races the server's close and fails
/// before any response arrives; it cannot be retried safely because the proxy
/// cannot know whether a generation request was processed. Retiring idle
/// connections well before the server does keeps every reused connection one
/// the server is still waiting on, at the cost of an occasional loopback
/// reconnect.
const LOCAL_UPSTREAM_POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(2);

/// Build the HTTP client used for requests to local `llama-server` instances.
///
/// `read_timeout_ms` bounds inactivity (silence) from the instance, not total
/// duration: reqwest resets it on every received chunk, so a slow-but-active
/// stream is unaffected while a stalled upstream (which would otherwise hold
/// its in-flight slot forever and block graceful drain) is aborted. 0 disables
/// it.
fn build_local_upstream_client(read_timeout_ms: u64) -> reqwest::Result<reqwest::Client> {
    let mut builder =
        reqwest::Client::builder().pool_idle_timeout(LOCAL_UPSTREAM_POOL_IDLE_TIMEOUT);
    if read_timeout_ms > 0 {
        builder = builder.read_timeout(Duration::from_millis(read_timeout_ms));
    }
    builder.build()
}

impl NodeState {
    pub async fn new(
        config: NodeConfig,
        cookbook: Cookbook,
        build_manager: BuildManager,
    ) -> Result<Self> {
        let cluster_client = security::build_cluster_client(&config.cluster_tls)?;
        let http_client = build_local_upstream_client(config.upstream_read_timeout_ms)?;

        let metrics = Metrics::load(std::path::Path::new(&config.metrics_path), &cookbook).await;
        let model_index = Arc::new(ModelIndex::new(&cookbook));

        // Initialize circuit breaker (before moving config into Arc)
        let circuit_breaker = Arc::new(crate::circuit_breaker::CircuitBreaker::new(
            config.cluster.circuit_breaker.clone(),
        ));

        // Initialize Noise protocol if enabled for cluster communication.
        let noise_context = if config.cluster.enabled && config.cluster.noise.enabled {
            match crate::noise::initialize(&config.cluster.noise, config.node_id.clone()).await {
                Ok(ctx) => {
                    info!(
                        pubkey = %ctx.public_key_display(),
                        "Initialized Noise Protocol for cluster communication"
                    );
                    Some(Arc::new(ctx))
                }
                Err(e) => {
                    error!(error = %e, "Failed to initialize Noise Protocol");
                    return Err(e.into());
                }
            }
        } else {
            None
        };

        // Initialize mDNS discovery if enabled
        let discovery = if config.cluster.enabled && config.cluster.discovery.mdns {
            let listen_addr = config.listen_addr.parse::<std::net::SocketAddr>()?;

            let public_key = noise_context
                .as_ref()
                .map(|ctx| ctx.public_key_display())
                .unwrap_or_default();

            match Discovery::new(&config.cluster, &config.node_id, listen_addr, &public_key) {
                Ok(disc) => {
                    info!(
                        service_name = %config.cluster.discovery.service_name,
                        "mDNS discovery enabled"
                    );
                    Some(Arc::new(disc))
                }
                Err(e) => {
                    warn!(error = %e, "Failed to initialize mDNS discovery, continuing without it");
                    None
                }
            }
        } else {
            None
        };

        // Initialize port pool
        let port_pool = Arc::new(PortPool::new(config.llama_cpp_ports.clone()));

        let upstreams = Arc::new(crate::upstream::Upstreams::new(&config)?);
        upstreams.reconcile(&cookbook);

        Ok(Self {
            config: Arc::new(config),
            gossip_epoch: rand::random_range(1..=u64::MAX),
            gossip_seq: Arc::new(AtomicU64::new(0)),
            started_at_unix: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            cookbook: Arc::new(RwLock::new(cookbook)),
            cookbook_version: Arc::new(AtomicU64::new(0)),
            instances: Arc::new(RwLock::new(HashMap::new())),
            port_pool,
            http_client,
            cluster_client,
            noise_context,
            metrics: Arc::new(metrics),
            peers: Arc::new(RwLock::new(HashMap::new())),
            queues: Arc::new(RwLock::new(HashMap::new())),
            pending_tokens: Arc::new(RwLock::new(HashMap::new())),
            pending_token_counter: Arc::new(AtomicU64::new(0)),
            draining: Arc::new(AtomicBool::new(false)),
            build_manager: Arc::new(build_manager),
            rebuild_lock: Arc::new(tokio::sync::Mutex::new(())),
            metrics_persist_lock: Arc::new(tokio::sync::Mutex::new(())),
            shutdown_notify: Arc::new(Notify::new()),
            forced_exit_code: Arc::new(AtomicI32::new(0)),
            model_index,
            memory_sampler: Arc::new(MemorySampler::new()),
            discovery,
            circuit_breaker,
            capacity_notify: Arc::new(Notify::new()),
            spawn_reservations: Arc::new(SpawnReservations::default()),
            cold_oom_recoveries: Arc::default(),
            #[cfg(test)]
            test_hooks: Arc::new(guardrail_tests::TestHooks::default()),
            needs_eviction: Arc::new(RwLock::new(HashSet::new())),
            gossip_trigger: Arc::new(Notify::new()),
            drain_gossip_sent: Arc::new(Notify::new()),
            peer_pending_forwards: Arc::new(RwLock::new(HashMap::new())),
            logged_peer_versions: Arc::new(std::sync::Mutex::new(HashMap::new())),
            wedge_state: Arc::new(std::sync::Mutex::new(WedgeDetectorState::default())),
            upstreams,
        })
    }

    /// Reload the cookbook from the given path. Returns Ok(()) if successful.
    /// Increments `cookbook_version` so queued requests and in-flight spawns
    /// can detect the reload.
    pub async fn reload_cookbook(&self, path: &std::path::Path) -> Result<()> {
        let new_cookbook = crate::config::load_cookbook(path)?;
        new_cookbook.validate()?;

        let model_count = new_cookbook.models.len();

        // Update model index
        self.model_index.rebuild(&new_cookbook).await;
        self.metrics.migrate_args_hashes(&new_cookbook).await;
        self.upstreams.reconcile(&new_cookbook);

        // Update cookbook
        let mut cookbook = self.cookbook.write().await;
        *cookbook = new_cookbook;
        drop(cookbook);

        let new_version = self.cookbook_version.fetch_add(1, Ordering::SeqCst) + 1;

        info!(
            event = "cookbook_reload",
            model_count = model_count,
            version = new_version,
            path = %path.display(),
            "Cookbook reloaded successfully"
        );

        // Reconcile running instances against the new cookbook. Instances whose
        // model/profile is no longer enabled, or whose args_hash no longer
        // matches the cookbook, are marked draining so the eviction loop
        // terminates them gracefully once their in-flight requests complete.
        let orphaned = self.reconcile_instances_with_cookbook().await;
        if orphaned > 0 {
            // Run an eviction pass immediately so already-idle orphans are
            // stopped now rather than waiting up to 10s for the next periodic
            // tick.
            if let Err(e) = self.check_idle_instances().await {
                error!("Post-reload eviction pass failed: {}", e);
            }
        }

        // Wake all queued waiters so they re-attempt with the updated cookbook.
        // A config change (e.g. reduced context length) may lower VRAM estimates
        // enough to unblock previously-stuck spawns.
        self.notify_all_queues().await;

        // Trigger instant gossip so peers learn about model changes immediately
        self.gossip_trigger.notify_one();

        Ok(())
    }

    /// Find running instances whose `(model, profile, args_hash)` no longer
    /// matches the current cookbook and mark them as `draining`. The regular
    /// eviction loop terminates them once their in-flight requests finish.
    ///
    /// Returns the number of instances newly marked draining.
    async fn reconcile_instances_with_cookbook(&self) -> usize {
        use crate::node_state::model_index::build_pre_args;

        let instances = self.instances.read().await;
        let mut newly_drained = 0usize;

        for inst_lock in instances.values() {
            // Snapshot the instance's identity while holding only the inner read lock.
            let (model_name, profile_id, inst_args_hash, inst_id, already_forced) = {
                let inst = inst_lock.read().await;
                (
                    inst.model_name.clone(),
                    inst.profile_id.clone(),
                    inst.args_hash.clone(),
                    inst.id.clone(),
                    inst.draining.load(Ordering::Relaxed)
                        && !inst.draining_for_competitor.load(Ordering::Relaxed),
                )
            };

            if already_forced {
                continue;
            }

            let reason = match self
                .resolve_model(&format!("{model_name}:{profile_id}"))
                .await
            {
                // Whole model missing, model disabled, or profile removed: model_index
                // only contains enabled models/profiles, so None covers all three.
                None => Some("model_or_profile_missing_or_disabled"),
                Some((_, new_profile)) => {
                    let (pre_args, _, _) = build_pre_args(&new_profile);
                    let new_hash = compute_args_hash(&pre_args);
                    if new_hash != inst_args_hash {
                        Some("args_changed")
                    } else {
                        None
                    }
                }
            };

            if let Some(reason) = reason {
                let inst = inst_lock.read().await;
                inst.draining.store(true, Ordering::Relaxed);
                inst.draining_for_competitor.store(false, Ordering::Relaxed);
                drop(inst);
                info!(
                    event = "instance_orphaned_by_reload",
                    instance_id = %inst_id,
                    model = %model_name,
                    profile = %profile_id,
                    reason = reason,
                    "Instance marked draining: no longer matches cookbook"
                );
                newly_drained += 1;
            }
        }

        newly_drained
    }

    pub async fn get_available_port(&self) -> Result<PortLease, NodeError> {
        self.port_pool
            .get_available_port()
            .await
            .map_err(|e| match e {
                port_pool::PortError::NoAvailablePorts => NodeError::NoAvailablePorts,
                port_pool::PortError::PortInUse(p) => NodeError::PortInUse(p),
            })
    }

    pub async fn release_port(&self, port: u16) {
        self.port_pool.release_port(port).await;
    }

    pub async fn reserve_specific_port(&self, port: u16) -> Result<PortLease, NodeError> {
        self.port_pool
            .reserve_specific_port(port)
            .await
            .map_err(|e| match e {
                port_pool::PortError::NoAvailablePorts => NodeError::NoAvailablePorts,
                port_pool::PortError::PortInUse(p) => NodeError::PortInUse(p),
            })
    }

    pub async fn resolve_model(&self, model_name: &str) -> Option<(String, Profile)> {
        self.model_index.resolve(model_name).await
    }

    /// Seconds without direct gossip before a peer is considered stale.
    pub fn peer_timeout_secs(&self) -> u64 {
        self.config
            .cluster
            .gossip_interval_seconds
            .saturating_mul(3)
            .max(15)
    }

    /// Seconds without gossip before a dead peer is pruned from the peer map.
    pub fn peer_prune_secs(&self) -> u64 {
        self.peer_timeout_secs().saturating_mul(10).max(300)
    }

    /// Check whether any non-stale peer (regardless of readiness or circuit
    /// breaker state) advertises support for a model. The
    /// patient-mesh forwarder uses this to distinguish "no peer advertises
    /// this model" (404) from "every peer that advertises it is currently
    /// unavailable" (wait for capacity).
    pub async fn any_peer_advertises_model(&self, model_name: &str) -> bool {
        let peers = self.peers.read().await;
        let parts: Vec<&str> = model_name.split(':').collect();
        let base_model = parts[0];
        let profile_id = if parts.len() > 1 { parts[1] } else { "default" };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let timeout = self.peer_timeout_secs();
        peers.values().any(|p| {
            p.node_id != self.config.node_id
                && now.saturating_sub(p.last_seen) <= timeout
                && peer_supports_profile(p, base_model, profile_id)
        })
    }

    /// Whether some peer could take a forwarded request now: one that is not
    /// stale, is ready, is not blocked by its circuit breaker, and advertises
    /// at least one model, as [`Self::find_peer_for_model`] requires.
    pub async fn has_forwarding_target(&self) -> bool {
        let peers = self.peers.read().await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let timeout = self.peer_timeout_secs();
        peers.values().any(|peer| {
            peer.node_id != self.config.node_id
                && now.saturating_sub(peer.last_seen) <= timeout
                && peer.ready
                && !peer.supported_models.is_empty()
                && self.circuit_breaker.should_allow_sync(&peer.node_id)
        })
    }

    /// Find a peer that supports a model (case-insensitive).
    /// Used when local cookbook doesn't have the model but a peer might.
    /// Returns the PeerState of the best candidate peer, if any.
    pub async fn find_peer_for_model(
        &self,
        model_name: &str,
        excluded_peers: &HashSet<String>,
    ) -> Option<PeerState> {
        let peers = self.peers.read().await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        let timeout = self.peer_timeout_secs();

        // Parse model:profile from request
        let parts: Vec<&str> = model_name.split(':').collect();
        let base_model = parts[0];
        let profile_id = if parts.len() > 1 { parts[1] } else { "default" };

        let mut candidates: Vec<&PeerState> = Vec::new();

        for peer in peers.values() {
            // Never route to self even if a self entry exists in peers
            if peer.node_id == self.config.node_id {
                continue;
            }
            // Skip stale peers
            if now.saturating_sub(peer.last_seen) > timeout {
                continue;
            }
            // Skip peers that aren't ready
            if !peer.ready {
                continue;
            }
            // Skip peers with open circuit breaker
            if !self.circuit_breaker.should_allow_sync(&peer.node_id) {
                continue;
            }
            // Skip peers rejected earlier in this request or denied a recovery probe.
            if excluded_peers.contains(&peer.node_id) {
                continue;
            }
            // Check if peer supports this model (case-insensitive)
            if peer_supports_profile(peer, base_model, profile_id) {
                candidates.push(peer);
            }
        }

        if candidates.is_empty() {
            info!(
                event = "no_peer_for_model",
                model = %model_name,
                "No peer found that supports this model"
            );
            return None;
        }

        // Pick best candidate: prefer one with model already loaded, then lowest queue
        candidates.sort_by(|a, b| {
            let requested_key = format!("{base_model}:{profile_id}").to_lowercase();
            let loaded_a = a
                .loaded_models
                .iter()
                .any(|m| m.to_lowercase() == requested_key);
            let loaded_b = b
                .loaded_models
                .iter()
                .any(|m| m.to_lowercase() == requested_key);

            // Prefer loaded model
            match (loaded_a, loaded_b) {
                (true, false) => std::cmp::Ordering::Less,
                (false, true) => std::cmp::Ordering::Greater,
                _ => {
                    // Then by queue length
                    a.total_queue_length.cmp(&b.total_queue_length)
                }
            }
        });

        let chosen = candidates.first().cloned().cloned();
        if let Some(ref peer) = chosen {
            info!(
                event = "peer_found_for_model",
                model = %model_name,
                peer = %peer.node_id,
                "Found peer that supports model not in local cookbook"
            );
        }
        chosen
    }

    /// The llama.cpp version of the binary new instances would currently be
    /// spawned from: the build manager's version, which before one is
    /// recorded (the startup window, or while initial-build retries are still
    /// failing) is derived from the resolved configured binary path — the
    /// same attribution used when spawning instances. `None` for unmanaged
    /// binaries.
    pub async fn current_llama_cpp_version(&self) -> Option<String> {
        let version = self.build_manager.get_version().await;
        (version != "unknown").then_some(version)
    }

    /// Get parsed model params for a model:profile key from a ready instance
    /// that is still current: not draining, and (when both are known) spawned
    /// from the currently live binary. After a managed binary swap, old
    /// instances keep serving in-flight requests while draining — their
    /// params describe the outgoing binary/config and must not be advertised
    /// for new requests.
    pub async fn get_parsed_params_for_model(
        &self,
        model_name: &str,
        profile_id: &str,
        current_llama_cpp_version: Option<&str>,
    ) -> Option<crate::instance::ParsedModelParams> {
        let instances = self.instances.read().await;
        for inst_lock in instances.values() {
            let inst = inst_lock.read().await;
            if inst.model_name == model_name
                && inst.profile_id == profile_id
                && !inst.draining.load(std::sync::atomic::Ordering::Relaxed)
                && *inst.status.lock() == crate::instance::InstanceStatus::Ready
            {
                if let (Some(instance_version), Some(current_version)) =
                    (inst.llama_cpp_version.as_deref(), current_llama_cpp_version)
                {
                    if instance_version != current_version {
                        continue;
                    }
                }
                if let Some(params) = inst.get_parsed_params() {
                    return Some(params);
                }
            }
        }
        None
    }

    pub async fn calculate_resource_snapshot(&self) -> ResourceSnapshot {
        let instances = self.instances.read().await;
        let snapshot = self
            .resource_accounting_for_instances(&instances)
            .await
            .resources;
        drop(instances);
        self.observe_resource_snapshot(&snapshot);
        snapshot
    }

    pub async fn calculate_current_load(&self) -> (u64, u64) {
        let snapshot = self.calculate_resource_snapshot().await;
        (snapshot.effective_vram_mb, snapshot.effective_sysmem_mb)
    }

    /// Current total queued requests across all model queues, matching
    /// `total_queue_length` in `/cluster/nodes`.
    pub async fn total_queue_length(&self) -> u64 {
        // LOCK_ORDER: queues (2)
        let queues = self.queues.read().await;
        queues.values().map(|q| q.len() as u64).sum()
    }

    async fn resource_accounting_for_instances(
        &self,
        instances: &HashMap<String, Arc<RwLock<Instance>>>,
    ) -> ResourceAccounting {
        // Read readiness before sampling: a concurrent Ready transition must
        // not turn an earlier partial load sample into the final allocation.
        let reservations = self.spawn_reservations.snapshot();
        let mut vram = 0u64;
        let mut sysmem = 0u64;
        let mut promised_vram = 0u64;
        let mut promised_sysmem = 0u64;
        let mut instance_memory = HashMap::new();

        for (id, record) in &reservations.entries {
            let (live_vram, live_sysmem) = record.pid.map_or((None, None), |pid| {
                (
                    self.memory_sampler.sample_vram(pid),
                    self.memory_sampler.sample_sysmem(pid),
                )
            });
            let observed_vram = live_vram.unwrap_or(0);
            let observed_sysmem = live_sysmem.unwrap_or(0);
            let committed_vram = if !record.ready || live_vram.is_none() {
                record.estimate.0.saturating_sub(observed_vram)
            } else {
                0
            };
            let committed_sysmem = if !record.ready || live_sysmem.is_none() {
                record.estimate.1.saturating_sub(observed_sysmem)
            } else {
                0
            };
            vram = vram.saturating_add(observed_vram);
            sysmem = sysmem.saturating_add(observed_sysmem);
            promised_vram = promised_vram.saturating_add(committed_vram);
            promised_sysmem = promised_sysmem.saturating_add(committed_sysmem);
            instance_memory.insert(
                id.clone(),
                (
                    observed_vram.saturating_add(committed_vram),
                    observed_sysmem.saturating_add(committed_sysmem),
                ),
            );
        }

        // Instances constructed outside the scheduler have no registry lease.
        for (id, inst_lock) in instances {
            let inst = inst_lock.read().await;
            if inst.memory_reservation.is_none() {
                let (v, s) = self.get_memory_for_instance(&inst).await;
                vram = vram.saturating_add(v);
                sysmem = sysmem.saturating_add(s);
                instance_memory.insert(id.clone(), (v, s));
            }
        }
        let mut resources = ResourceSnapshot::from_samples(
            vram,
            sysmem,
            self.memory_sampler.sample_device_vram(),
            (instances.len() + reservations.node_total()) as u64,
        );
        // External usage must be derived from observed allocations, never
        // estimates: max(observed + promised, device) loses external memory.
        resources.effective_vram_mb = resources.effective_vram_mb.saturating_add(promised_vram);
        resources.effective_sysmem_mb = resources
            .effective_sysmem_mb
            .saturating_add(promised_sysmem);
        ResourceAccounting {
            resources,
            reservations,
            instance_memory,
        }
    }

    fn observe_resource_snapshot(&self, snapshot: &ResourceSnapshot) {
        self.metrics
            .observe_node_resources(NodeResourceMetricsSnapshot {
                llamesh_vram_mb: snapshot.llamesh_vram_mb,
                llamesh_sysmem_mb: snapshot.llamesh_sysmem_mb,
                external_vram_mb: snapshot.external_vram_mb,
                effective_vram_mb: snapshot.effective_vram_mb,
                effective_sysmem_mb: snapshot.effective_sysmem_mb,
                device_vram_used_mb: snapshot.device_vram_used_mb,
                device_vram_total_mb: snapshot.device_vram_total_mb,
                gpu_telemetry_available: snapshot.gpu_telemetry_available,
                active_instances: snapshot.active_instances,
                max_vram_mb: self.config.max_vram_mb,
                max_sysmem_mb: self.config.max_sysmem_mb,
            });
    }

    /// Get memory estimate for an instance. Prefers live sample, falls back to learned values.
    async fn get_memory_for_instance(&self, inst: &Instance) -> (u64, u64) {
        // Try live sample first if process is running
        if let Some(pid) = inst.get_pid() {
            let (live_vram, live_sysmem) = self.memory_sampler.sample(pid);
            if live_vram > 0 || live_sysmem > 0 {
                return (live_vram, live_sysmem);
            }
        }

        // Fall back to learned values
        if let Some((vram, sysmem)) = self.metrics.get_learned_memory(&inst.args_hash).await {
            return (vram, sysmem);
        }

        // Unknown - return 0 (should rarely happen after cold-start blocking)
        (0, 0)
    }

    /// Get memory estimate for spawning a new instance with given args_hash.
    async fn get_memory_estimate(&self, args_hash: &str, profile: &Profile) -> (u64, u64) {
        let (vram, sysmem) = self
            .metrics
            .get_learned_memory(args_hash)
            .await
            .unwrap_or_default();
        // A positive RSS observation does not establish GPU telemetry. Zero
        // learned values may mean unavailable sampling, so retain the cookbook
        // fallback independently for each dimension.
        (
            if vram > 0 {
                vram
            } else {
                profile.estimated_vram_mb.unwrap_or(0)
            },
            if sysmem > 0 {
                sysmem
            } else {
                profile.estimated_sysmem_mb.unwrap_or(0)
            },
        )
    }

    /// Get memory estimate for a model:profile key (for routing decisions).
    /// Returns (vram_mb, sysmem_mb) - (0, 0) if unknown.
    async fn get_memory_estimate_for_key(&self, key: &str) -> (u64, u64) {
        if let Some((_, profile)) = self.resolve_model(key).await {
            let (pre_args, _, _) = build_pre_args(&profile);
            let args_hash = compute_args_hash(&pre_args);
            self.get_memory_estimate(&args_hash, &profile).await
        } else {
            (0, 0)
        }
    }

    // Helper to update peak memory for instances of a model (based on learned/live values)
    async fn update_peak_memory(&self, model_name: &str, profile_id: &str) {
        let instances = self.instances.read().await;
        let display_name = format!("{model_name}:{profile_id}");

        for inst_lock in instances.values() {
            let inst = inst_lock.read().await;
            if inst.model_name == model_name && inst.profile_id == profile_id && inst.is_ready() {
                let (v, s) = self.get_memory_for_instance(&inst).await;
                if v > 0 || s > 0 {
                    let hash_metrics = self.metrics.get_hash_metrics(&inst.args_hash).await;
                    hash_metrics.observe_memory(v, s);
                    hash_metrics.add_display_name(&display_name);
                }
            }
        }
    }

    /// Stop an instance and perform cleanup: log termination, stop process, update metrics.
    /// reason: "idle", "error", "manual", or "capacity"
    async fn stop_and_cleanup_instance(&self, inst: &Instance, reason: &str) {
        let (vram, sysmem) = self.get_memory_for_instance(inst).await;

        match reason {
            "error" => {
                warn!(
                    event = "instance_terminate",
                    reason = "error",
                    instance_id = %inst.id,
                    model = %inst.model_name,
                    profile = %inst.profile_id,
                    freed_vram_mb = vram,
                    freed_sysmem_mb = sysmem,
                    "Removing crashed instance"
                );
            }
            "capacity" => {
                info!(
                    event = "instance_terminate",
                    reason = "capacity",
                    instance_id = %inst.id,
                    model = %inst.model_name,
                    profile = %inst.profile_id,
                    freed_vram_mb = vram,
                    freed_sysmem_mb = sysmem,
                    "Evicting instance to free capacity"
                );
            }
            _ => {
                info!(
                    event = "instance_terminate",
                    reason = reason,
                    instance_id = %inst.id,
                    model = %inst.model_name,
                    profile = %inst.profile_id,
                    freed_vram_mb = vram,
                    freed_sysmem_mb = sysmem,
                    "Stopping instance"
                );
            }
        }

        // Record this completed load before stopping it, without reacquiring
        // the instances map while the caller holds an instance read guard.
        if inst.is_ready() && (vram > 0 || sysmem > 0) {
            self.metrics
                .get_hash_metrics(&inst.args_hash)
                .await
                .observe_memory(vram, sysmem);
        }
        if let Err(e) = inst.stop().await {
            error!("Failed to stop instance {}: {}", inst.id, e);
        }

        // Trigger instant gossip so peers learn about freed capacity immediately
        self.gossip_trigger.notify_one();
    }

    /// Transfer every removed victim before the first await after map removal.
    /// Cleanup survives caller cancellation, including port release and victims
    /// whose child has already been transferred to another reaper.
    fn retire_instances(
        &self,
        instances: tokio::sync::OwnedRwLockWriteGuard<HashMap<String, Arc<RwLock<Instance>>>>,
        victims: Vec<(Arc<RwLock<Instance>>, &'static str)>,
        defer_wake: bool,
    ) -> oneshot::Receiver<Option<RetirementWake>> {
        let state = self.clone();
        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            #[cfg(test)]
            guardrail_tests::pause_at(&state.test_hooks.before_retire).await;
            drop(instances);
            for (inst_lock, reason) in victims {
                let port = {
                    let inst = inst_lock.read().await;
                    state.stop_and_cleanup_instance(&inst, reason).await;
                    if let Some(memory) = &inst.memory_reservation {
                        memory.wait_released().await;
                    }
                    inst.port
                };
                // Release the port only after the process has exited so a
                // concurrent spawn cannot bind or probe the dying process.
                state.release_port(port).await;
            }
            // On cancellation the failed send drops the wake here, after actual
            // release. Otherwise the caller decides when freed capacity is public.
            #[cfg(test)]
            let test_hooks = state.test_hooks.clone();
            let wake = if defer_wake {
                Some(RetirementWake {
                    state,
                    runtime: tokio::runtime::Handle::current(),
                })
            } else {
                state.notify_retired_capacity().await;
                None
            };
            let _ = tx.send(wake);
            #[cfg(test)]
            guardrail_tests::pause_at(&test_hooks.after_retirement_send).await;
        });
        rx
    }

    async fn notify_retired_capacity(&self) {
        self.maybe_cancel_drains().await;
        self.notify_all_queues().await;
        self.gossip_trigger.notify_one();
    }

    /// Wake queued requests after `instance` finished its last request.
    pub async fn notify_instance_idle(&self, instance: &RwLock<Instance>) {
        self.maybe_cancel_drains().await;
        let retire = {
            let inst = instance.read().await;
            inst.draining.load(Ordering::Relaxed)
                && !inst.draining_for_competitor.load(Ordering::Relaxed)
        };
        if retire {
            // It takes no more requests, yet holds its memory and its place in
            // the instance limits until it is removed. Removal wakes the queues.
            let state = self.clone();
            tokio::spawn(async move {
                if let Err(e) = state.check_idle_instances().await {
                    error!("Eviction pass after drain failed: {}", e);
                }
            });
        } else {
            self.notify_all_queues().await;
        }
    }

    /// Side-effect-free admission plan shared by spawning and queue rechecks.
    async fn plan_spawn(
        &self,
        instances: &HashMap<String, Arc<RwLock<Instance>>>,
        model: &str,
        profile: &Profile,
        required: (u64, u64),
        check: AdmissionCheck,
    ) -> Result<SpawnPlan, NodeError> {
        let accounting = self.resource_accounting_for_instances(instances).await;
        let count = Self::count_profile_instances(instances, model, &profile.id).await;
        if count
            + accounting
                .reservations
                .profile_count(&format!("{model}:{}", profile.id))
            >= profile.effective_max_instances(&self.config.model_defaults)
        {
            return Err(NodeError::MaxInstancesProfile);
        }
        let victims = self
            .pick_victims_from_accounting(instances, &accounting, required, check)
            .await?;
        // Evicting incumbents cannot resolve an unknown footprint. Queue
        // without scheduling a drain until the first load is ready or reaped.
        if required == (0, 0) && accounting.reservations.has_unestimated_load() {
            return Err(NodeError::UnestimatedLoadInProgress);
        }
        Ok(SpawnPlan {
            victims,
            revision: accounting.reservations.revision,
        })
    }

    #[cfg(test)]
    async fn pick_victims(
        &self,
        instances_map: &HashMap<String, Arc<RwLock<Instance>>>,
        required_vram: u64,
        required_sysmem: u64,
    ) -> Result<Vec<String>, NodeError> {
        let accounting = self.resource_accounting_for_instances(instances_map).await;
        self.pick_victims_from_accounting(
            instances_map,
            &accounting,
            (required_vram, required_sysmem),
            AdmissionCheck::Spawn,
        )
        .await
    }

    async fn pick_victims_from_accounting(
        &self,
        instances_map: &HashMap<String, Arc<RwLock<Instance>>>,
        accounting: &ResourceAccounting,
        (required_vram, required_sysmem): (u64, u64),
        check: AdmissionCheck,
    ) -> Result<Vec<String>, NodeError> {
        struct Candidate {
            id: String,
            last_activity: std::time::Instant,
            vram: u64,
            sysmem: u64,
        }

        let mut candidates = Vec::new();
        let resource_snapshot = &accounting.resources;
        self.observe_resource_snapshot(resource_snapshot);
        let mut curr_vram = resource_snapshot.effective_vram_mb;
        let mut curr_sysmem = resource_snapshot.effective_sysmem_mb;
        let mut curr_instances = instances_map.len() + accounting.reservations.node_total();

        for (id, inst_lock) in instances_map.iter() {
            let inst = inst_lock.read().await;
            let (inst_vram, inst_sysmem) = accounting
                .instance_memory
                .get(id)
                .copied()
                .unwrap_or_default();

            // Can only evict idle instances
            if inst.in_flight_requests == 0 {
                candidates.push(Candidate {
                    id: id.clone(),
                    last_activity: inst.last_activity,
                    vram: inst_vram,
                    sysmem: inst_sysmem,
                });
            }
        }

        let max_vram = self.config.max_vram_mb;
        let max_sysmem = self.config.max_sysmem_mb;

        let fits = |vram: u64, sysmem: u64, count: usize| {
            vram.saturating_add(required_vram) <= max_vram
                && sysmem.saturating_add(required_sysmem) <= max_sysmem
                && count < self.config.max_instances_per_node
        };
        if fits(curr_vram, curr_sysmem, curr_instances) {
            return Ok(Vec::new());
        }

        candidates.sort_by_key(|c| c.last_activity);

        let idle_count = candidates.len();
        let mut victims = Vec::new();

        for candidate in candidates {
            curr_vram = curr_vram.saturating_sub(candidate.vram);
            curr_sysmem = curr_sysmem.saturating_sub(candidate.sysmem);
            curr_instances = curr_instances.saturating_sub(1);
            victims.push(candidate.id);

            if fits(curr_vram, curr_sysmem, curr_instances) {
                return Ok(victims);
            }
        }

        if curr_vram.saturating_add(required_vram) <= max_vram
            && curr_sysmem.saturating_add(required_sysmem) <= max_sysmem
        {
            return Err(NodeError::MaxInstancesNode);
        }

        // Log detailed info about why resources are insufficient
        let busy_count = instances_map.len() - idle_count;
        macro_rules! log_shortfall {
            ($level:ident) => {
                $level!(
                    event = "insufficient_resources",
                    curr_vram_mb = curr_vram,
                    curr_sysmem_mb = curr_sysmem,
                    llamesh_vram_mb = resource_snapshot.llamesh_vram_mb,
                    external_vram_mb = resource_snapshot.external_vram_mb,
                    device_vram_used_mb = resource_snapshot.device_vram_used_mb,
                    gpu_telemetry_available = resource_snapshot.gpu_telemetry_available,
                    required_vram_mb = required_vram,
                    required_sysmem_mb = required_sysmem,
                    max_vram_mb = max_vram,
                    max_sysmem_mb = max_sysmem,
                    total_instances = instances_map.len(),
                    busy_instances = busy_count,
                    idle_candidates = idle_count,
                    "Cannot free enough resources for new instance"
                )
            };
        }
        match check {
            AdmissionCheck::Spawn => log_shortfall!(warn),
            AdmissionCheck::QueueRecheck => log_shortfall!(debug),
        }
        Err(NodeError::InsufficientResources)
    }

    /// Admit at most one eviction sequence per hash per minute, even when
    /// separate requests handle different stages or instances of the same profile.
    fn claim_cold_oom_recovery(&self, hash: &str) -> ColdOomAction {
        let mut recent = self.cold_oom_recoveries.lock();
        recent.retain(|_, (at, _)| at.elapsed() < Duration::from_secs(60));
        match recent.get_mut(hash) {
            None => {
                if recent.len() >= 128 {
                    return ColdOomAction::Cooldown;
                }
                recent.insert(
                    hash.to_owned(),
                    (Instant::now(), ColdOomRecoveryStage::Exhausted),
                );
                ColdOomAction::RunStage1
            }
            Some((_, stage @ ColdOomRecoveryStage::Stage1Done)) => {
                *stage = ColdOomRecoveryStage::Exhausted;
                ColdOomAction::RunStage2
            }
            Some((_, ColdOomRecoveryStage::Exhausted)) => ColdOomAction::Cooldown,
        }
    }

    /// Allow one subsequent cold-start OOM for this hash to escalate to stage 2.
    fn mark_cold_oom_stage1_done(&self, hash: &str) {
        let mut recent = self.cold_oom_recoveries.lock();
        if let Some((_, stage)) = recent.get_mut(hash) {
            *stage = ColdOomRecoveryStage::Stage1Done;
        }
    }

    /// Close any pending stage-2 escalation once the profile becomes ready,
    /// keeping the cooldown active for the remainder of the window.
    fn finish_cold_oom_recovery(&self, hash: &str) {
        let mut recent = self.cold_oom_recoveries.lock();
        if let Some((_, stage @ ColdOomRecoveryStage::Stage1Done)) = recent.get_mut(hash) {
            *stage = ColdOomRecoveryStage::Exhausted;
        }
    }

    /// Evict all idle instances (cold-start OOM stage 1).
    /// Returns the count of evicted instances.
    async fn evict_all_idle_instances(&self) -> usize {
        // First pass: identify idle instances under read lock
        let mut to_remove = Vec::new();
        {
            let instances = self.instances.read().await;
            for (id, inst_lock) in instances.iter() {
                let inst = inst_lock.read().await;
                // A failed startup, including the one that triggered this
                // recovery, is retired on its own; evicting it frees nothing
                // for the retry and must not count as progress.
                if inst.in_flight_requests == 0
                    && !inst.has_failed()
                    && !inst.draining.load(std::sync::atomic::Ordering::Relaxed)
                {
                    to_remove.push((id.clone(), inst.port));
                }
            }
        }

        if to_remove.is_empty() {
            return 0;
        }

        info!(
            event = "cold_oom_evict_stage1",
            count = to_remove.len(),
            "Evicting all idle instances for cold-start OOM recovery"
        );

        // Verify the whole batch before removing anything: cancellation at an
        // instance-lock await must not strand an already-removed victim.
        let mut instances = self.instances.clone().write_owned().await;
        let mut verified = Vec::new();
        for (id, _) in to_remove {
            if let Some(inst_lock) = instances.get(&id) {
                if inst_lock.read().await.in_flight_requests == 0 {
                    verified.push(id);
                }
            }
        }
        let removed: Vec<_> = verified
            .into_iter()
            .filter_map(|id| instances.remove(&id).map(|inst| (inst, "cold_oom_stage1")))
            .collect();
        let evicted_count = removed.len();
        let _ = self.retire_instances(instances, removed, false).await;
        evicted_count
    }

    /// Gracefully evict all instances (cold-start OOM stage 2).
    /// Marks all instances as draining and waits for active requests to complete.
    async fn evict_all_instances_gracefully(&self) {
        // First, mark all instances as draining to prevent new requests
        let mut instances_to_drain = Vec::new();
        {
            let instances = self.instances.read().await;
            for (id, inst_lock) in instances.iter() {
                let inst = inst_lock.read().await;
                inst.draining
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                inst.draining_for_competitor.store(false, Ordering::Relaxed);
                instances_to_drain.push((id.clone(), inst.memory_reservation.clone()));
            }
        }

        if instances_to_drain.is_empty() {
            return;
        }

        info!(
            event = "cold_oom_evict_stage2_start",
            count = instances_to_drain.len(),
            "Draining all instances for cold-start OOM recovery (waiting for active requests)"
        );

        // Wait for all instances to become idle with timeout to prevent indefinite blocking
        // (e.g., slowloris-style attacks or hung clients)
        // Use shutdown_grace_period_seconds as the timeout - if OOM recovery takes longer,
        // force eviction to prevent complete service unavailability
        let drain_timeout = Duration::from_secs(self.config.shutdown_grace_period_seconds);
        let drain_start = std::time::Instant::now();
        let mut last_log = drain_start;
        loop {
            let mut total_in_flight: usize = 0;
            {
                let instances = self.instances.read().await;
                for (id, _) in &instances_to_drain {
                    if let Some(inst_lock) = instances.get(id) {
                        let inst = inst_lock.read().await;
                        total_in_flight += inst.in_flight_requests;
                    }
                }
            }

            if drain_start.elapsed() >= drain_timeout {
                warn!(
                    event = "cold_oom_evict_stage2_timeout",
                    elapsed_secs = drain_start.elapsed().as_secs(),
                    timeout_secs = self.config.shutdown_grace_period_seconds,
                    "Drain timeout exceeded during OOM recovery, forcing eviction"
                );
                break;
            }
            if total_in_flight == 0 {
                info!(
                    event = "cold_oom_evict_stage2_drain_complete",
                    "All instances drained, proceeding with eviction"
                );
                break;
            }

            // Log progress every 10 seconds
            let now = std::time::Instant::now();
            if now.duration_since(last_log) >= Duration::from_secs(10) {
                warn!(
                    event = "cold_oom_evict_stage2_waiting",
                    elapsed_secs = drain_start.elapsed().as_secs(),
                    timeout_secs = self.config.shutdown_grace_period_seconds,
                    in_flight_requests = total_in_flight,
                    instances_to_drain = instances_to_drain.len(),
                    "Still waiting for in-flight requests to complete during OOM recovery"
                );
                last_log = now;
            }

            // Wait a bit before checking again
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        let mut instances = self.instances.clone().write_owned().await;
        let removed = instances_to_drain
            .iter()
            .filter_map(|(id, _)| instances.remove(id).map(|inst| (inst, "cold_oom_stage2")))
            .collect();
        let _ = self.retire_instances(instances, removed, false).await;
        // An instance that went idle may have been removed by another pass
        // that is still stopping it.
        for (_, memory) in instances_to_drain {
            if let Some(memory) = memory {
                memory.wait_released().await;
            }
        }
    }

    /// Mark all running instances as draining after a binary swap.
    ///
    /// Draining instances will not receive new requests (checked in instance selection).
    /// Idle ones are stopped at once, the others when their in-flight request count drops to 0. New requests will spawn fresh instances using
    /// the new binary.
    pub async fn drain_instances_for_binary_update(&self) {
        let instances = self.instances.read().await;
        let mut drained_count = 0usize;
        for (id, inst_lock) in instances.iter() {
            let inst = inst_lock.read().await;
            // A mandatory update must also promote an existing scheduler drain.
            inst.draining_for_competitor.store(false, Ordering::Relaxed);
            // Only drain instances that aren't already draining
            if !inst.draining.load(std::sync::atomic::Ordering::Relaxed) {
                inst.draining
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                drained_count += 1;
                info!(
                    event = "instance_drain_binary_update",
                    instance_id = %id,
                    model = %inst.model_name,
                    profile = %inst.profile_id,
                    in_flight = inst.in_flight_requests,
                    "Marked instance as draining after binary swap"
                );
            }
        }
        drop(instances);

        if drained_count > 0 {
            info!(
                event = "binary_update_drain_started",
                count = drained_count,
                "Marked all running instances as draining for binary update"
            );
            // Stop the idle ones now, not on the next maintenance tick: until
            // then they count against the limits that replacements need.
            if let Err(e) = self.check_idle_instances().await {
                error!("Eviction pass after binary update failed: {}", e);
            }
            // Notify capacity change so waiting requests can spawn new instances
            // with the updated binary
            self.notify_all_queues().await;
            self.gossip_trigger.notify_one();
        }
    }

    pub async fn get_instance_for_model(
        self: &Arc<Self>,
        model_name: &str,
        profile: &Profile,
        reserve_slot: bool,
        resolved_cookbook_version: u64,
        queue_deadline: Option<tokio::time::Instant>,
    ) -> Result<Arc<RwLock<Instance>>, NodeError> {
        // Borrowed until a reload replaces it, so the common path does not
        // copy the profile.
        let mut profile = std::borrow::Cow::Borrowed(profile);
        // The caller sampled the version before it resolved `profile`, so a
        // reload at any point after that resolution is seen below.
        let mut resolved_version = resolved_cookbook_version;
        if !reserve_slot {
            return self
                .try_get_or_spawn_resolved(
                    model_name,
                    &profile,
                    false,
                    "prewarm",
                    false,
                    resolved_version,
                )
                .await;
        }

        let has_request_deadline = queue_deadline.is_some();
        // Preserve the router's deadline across local queueing and reloads.
        // Direct callers start their wait budget here; None = infinite wait.
        let queue_deadline = queue_deadline.or_else(|| {
            self.queue_timeout_duration(&profile)
                .map(|timeout| tokio::time::Instant::now() + timeout)
        });

        let mut consecutive_spawn_failures = 0u32;

        // Token for this request - None = fresh request, Some = notified waiter with priority.
        // The permit owns pending-token cleanup if this future is cancelled.
        let mut my_token: Option<PendingQueuePermit> = None;
        // Track when we first started waiting in queue (for metrics)
        let mut queue_start: Option<std::time::Instant> = None;

        loop {
            // A reload while this request waited (or during the fairness awaits
            // below) replaced the profile captured above. Spawn the definition
            // that is live now, or fail if it was removed or disabled. A
            // reload that lands during the resolve itself is retried; the
            // queue key and the deadline captured above stay as they were.
            if self
                .adopt_reloaded_profile(
                    model_name,
                    &mut profile,
                    &mut resolved_version,
                    &mut my_token,
                )
                .await?
            {
                continue;
            }
            // After repeated spawn failures, give up on local spawning and return
            // an error so the router can try forwarding to a peer node.
            // 3 attempts covers cold-start recovery (evict idle, evict all) plus
            // one more try — if it still fails, the binary is likely broken.
            const MAX_LOCAL_SPAWN_FAILURES: u32 = 3;
            if consecutive_spawn_failures >= MAX_LOCAL_SPAWN_FAILURES {
                if let Some(token) = my_token.take() {
                    token.hand_off().await;
                }
                warn!(
                    event = "spawn_failures_exhausted",
                    model = %model_name,
                    profile = %profile.id,
                    failures = consecutive_spawn_failures,
                    "Giving up on local spawning after repeated failures"
                );
                return Err(NodeError::SpawnFailuresExhausted);
            }
            // If node is draining, stop waiting and let the request fail fast
            if self.draining.load(Ordering::Relaxed) {
                if let Some(token) = my_token.take() {
                    token.hand_off().await;
                }
                return Err(NodeError::Draining);
            }
            // Check timeout only if configured (None = infinite wait)
            if let Some(deadline) = queue_deadline {
                if tokio::time::Instant::now() >= deadline {
                    // Clean up pending token if we have one
                    if let Some(token) = my_token.take() {
                        token.hand_off().await;
                    }
                    // A waiter can be woken just before its deadline and hit
                    // this check on the next iteration, before re-queueing.
                    // Count it like an in-queue expiry, including time spent
                    // waiting in the router. Direct callers that never queued
                    // keep their existing retry-loop timeout accounting.
                    if queue_start.is_some() || has_request_deadline {
                        self.record_queue_timeout(model_name);
                    }
                    return Err(NodeError::QueueTimeout);
                }
            }

            // FAIRNESS CHECK: Fresh requests must yield to queued/pending waiters
            // Notified waiters (with token) skip this check to claim their priority slot
            if my_token.is_none() && self.has_pending_waiters(model_name, &profile.id).await {
                let woken = self
                    .notify_waiters_for_available_slots(model_name, &profile.id)
                    .await;
                if woken > 0 {
                    info!(
                        event = "queue_wake_available_capacity",
                        model = %model_name,
                        profile = %profile.id,
                        woken = woken
                    );
                }

                // If the only waiters were stale closed receivers, the wake pass
                // has pruned them and this request can try normal dispatch.
                if !self.has_pending_waiters(model_name, &profile.id).await {
                    continue;
                }

                // There are waiters ahead of us - join the queue instead of trying to grab slot
                let key = format!("{}:{}", model_name, profile.id);
                #[cfg(test)]
                guardrail_tests::pause_at(&self.test_hooks.before_enqueue).await;
                let (tx, rx) = oneshot::channel();
                let queue_token;
                let mut queue_guard;

                {
                    // LOCK_ORDER: queues (2)
                    let mut queues = self.queues.write().await;

                    // Shutdown sets `draining` and then wakes every queued
                    // request, taking this lock to find them. Checking here, with
                    // no await before the push below, means a request is either
                    // queued before that wake and woken by it, or not queued at
                    // all; checking after an await would leave a request that is
                    // cancelled in between queued, with nothing to remove it,
                    // holding shutdown open.
                    if self.draining.load(Ordering::Relaxed) {
                        return Err(NodeError::Draining);
                    }

                    // Check global queue limit first (if configured)
                    if self.config.max_total_queue_entries > 0 {
                        let total: usize = queues.values().map(|q| q.len()).sum();
                        if total >= self.config.max_total_queue_entries {
                            info!(event = "queue_drop", reason = "global_limit", model = %model_name, total = total);
                            self.metrics
                                .record_queue_drop(crate::metrics::QueueDropReason::GlobalLimit);
                            return Err(NodeError::QueueFull);
                        }
                    }

                    let queue = queues.entry(key.clone()).or_insert_with(VecDeque::new);
                    let removed = Self::remove_closed_queue_entries(queue);
                    if removed > 0 {
                        info!(
                            event = "queue_prune_closed",
                            model = %model_name,
                            removed = removed
                        );
                    }
                    let max_queue = profile.effective_max_queue_size(&self.config.model_defaults);
                    // 0 = unlimited queue size
                    if max_queue > 0 && queue.len() >= max_queue {
                        info!(event = "queue_drop", reason = "full", model = %model_name);
                        self.metrics
                            .record_queue_drop(crate::metrics::QueueDropReason::Full);
                        return Err(NodeError::QueueFull);
                    }
                    queue_token = self.pending_token_counter.fetch_add(1, Ordering::SeqCst);
                    queue.push_back(QueueEntry {
                        token: queue_token,
                        tx,
                    });
                    // Created in the same poll as the push, so a cancellation
                    // at any later await removes the entry.
                    queue_guard = QueueEntryGuard {
                        queues: self.queues.clone(),
                        key: key.clone(),
                        token: queue_token,
                        armed: true,
                        span: tracing::Span::current(),
                    };
                    // Start queue wait timer on first enqueue
                    if queue_start.is_none() {
                        queue_start = Some(std::time::Instant::now());
                    }
                    // Warn about large queues (potential memory pressure)
                    let queue_len = queue.len();
                    if queue_len > 100 && queue_len % 100 == 0 {
                        warn!(event = "queue_large", model = %model_name, queue_length = queue_len,
                            "Queue growing large - consider increasing capacity");
                    }
                    info!(event = "queue_enqueue", model = %model_name, queue_length = queue_len, reason = "fairness");
                }

                // The waiters ahead may have left, or capacity opened, before
                // this request became visible in the queue.
                self.wake_queue_if_admissible(model_name, &profile).await;

                // Wait for queue notification with optional timeout
                let wait_result = match queue_deadline {
                    Some(deadline) => {
                        let remaining =
                            deadline.saturating_duration_since(tokio::time::Instant::now());
                        if remaining.is_zero() {
                            self.record_queue_timeout(model_name);
                            self.remove_queue_entry(&key, queue_token).await;
                            queue_guard.disarm();
                            self.remove_pending_token(&key, queue_token).await;
                            return Err(NodeError::QueueTimeout);
                        }
                        match tokio::time::timeout(remaining, rx).await {
                            Ok(result) => result,
                            Err(_) => {
                                self.record_queue_timeout(model_name);
                                self.remove_queue_entry(&key, queue_token).await;
                                queue_guard.disarm();
                                self.remove_pending_token(&key, queue_token).await;
                                return Err(NodeError::QueueTimeout);
                            }
                        }
                    }
                    None => rx.await, // Infinite wait
                };

                match wait_result {
                    Ok(token) => {
                        queue_guard.disarm();
                        my_token = Some(token);
                        continue; // Now retry with priority token
                    }
                    Err(_) => {
                        self.remove_queue_entry(&key, queue_token).await;
                        queue_guard.disarm();
                        self.remove_pending_token(&key, queue_token).await;
                        return Err(NodeError::QueueError);
                    }
                }
            }

            // The fairness path above awaits. Re-check once more so a reload
            // in that window fails a removed profile here instead of spawning it.
            if self
                .adopt_reloaded_profile(
                    model_name,
                    &mut profile,
                    &mut resolved_version,
                    &mut my_token,
                )
                .await?
            {
                continue;
            }

            match self
                .try_get_or_spawn_resolved(
                    model_name,
                    &profile,
                    true,
                    "demand",
                    my_token.is_some(),
                    resolved_version,
                )
                .await
            {
                Ok(inst) => {
                    // try_get_or_spawn incremented in_flight_requests
                    // synchronously and returned Ok. The awaits below (token
                    // release, ready_signal, status re-read) are cancellation
                    // points; without an RAII guard, a cancelled caller would
                    // leak the slot and block the instance's drain forever.
                    // SlotReleaseGuard transfers responsibility to the caller
                    // only on the explicit detach() at the Ready returns.
                    let slot_guard = SlotReleaseGuard::new(self.clone(), inst.clone());

                    // Successfully acquired slot - clean up pending token and record metrics
                    if let Some(mut token) = my_token.take() {
                        token.release().await;
                        // While pending, the token held back a wake for a
                        // request that queued behind it.
                        self.notify_waiters_for_available_slots(model_name, &profile.id)
                            .await;
                    }
                    // Record queue wait time if we waited
                    if let Some(start) = queue_start {
                        self.metrics
                            .observe_queue_wait(start.elapsed().as_millis() as u64);
                    }

                    // Register for the readiness wake before reading the
                    // status: the readiness task wakes only waiters that
                    // already exist (`notify_waiters` stores no permit), so
                    // a waiter created after reading `Starting` would miss a
                    // transition in between and wait forever.
                    let ready_signal = inst.read().await.ready_signal.clone();
                    let ready = ready_signal.notified();
                    let mut r = inst.read().await;
                    if r.is_loading() {
                        drop(r);
                        ready.await;
                        r = inst.read().await;
                    }
                    if r.is_ready() {
                        self.finish_cold_oom_recovery(&r.args_hash);
                        return Ok(slot_guard.detach());
                    }
                    // Only one waiter handles a failed load. The others retry
                    // as new arrivals, without counting the shared failure.
                    if !r.claim_startup_failure() {
                        continue;
                    }
                    let cold_oom = r.is_cold_start_oom().then(|| r.args_hash.clone());
                    drop(r);
                    drop(slot_guard);
                    consecutive_spawn_failures += 1;
                    if consecutive_spawn_failures >= MAX_LOCAL_SPAWN_FAILURES {
                        continue; // No more retries to free capacity for.
                    }

                    if let Some(hash) = cold_oom {
                        match self.claim_cold_oom_recovery(&hash) {
                            ColdOomAction::RunStage1 => {
                                let evicted = self.evict_all_idle_instances().await;
                                if evicted > 0 {
                                    info!(
                                        event = "cold_oom_retry",
                                        stage = 1,
                                        model = %model_name,
                                        evicted,
                                        "Retrying after evicting idle instances"
                                    );
                                    self.mark_cold_oom_stage1_done(&hash);
                                    continue;
                                }
                                info!(
                                    event = "cold_oom_retry",
                                    stage = 2,
                                    model = %model_name,
                                    "Escalating to graceful eviction of all instances"
                                );
                                self.evict_all_instances_gracefully().await;
                                continue;
                            }
                            ColdOomAction::RunStage2 => {
                                info!(
                                    event = "cold_oom_retry",
                                    stage = 2,
                                    model = %model_name,
                                    "Escalating to graceful eviction of all instances"
                                );
                                self.evict_all_instances_gracefully().await;
                                continue;
                            }
                            ColdOomAction::Cooldown => {}
                        }
                    }

                    // A broken profile may never see another capacity change.
                    // Back off between attempts without extending the deadline.
                    let retry = tokio::time::Instant::now()
                        + Duration::from_millis(250 * u64::from(consecutive_spawn_failures));
                    let until = queue_deadline.map_or(retry, |d| d.min(retry));
                    let shutdown = self.shutdown_notify.notified();
                    if !self.draining.load(Ordering::Relaxed) {
                        let _ = tokio::time::timeout_at(until, shutdown).await;
                    }
                }
                Err(e) => {
                    // Determine the reason string for logging
                    let spawn_error_reason = match &e {
                        NodeError::MaxInstancesProfile => "max_instances_profile",
                        NodeError::MaxInstancesNode => "max_instances_node",
                        NodeError::QueueFull => "queue_full",
                        NodeError::InsufficientResources => "insufficient_resources",
                        NodeError::UnestimatedLoadInProgress => "unestimated_load_in_progress",
                        NodeError::YieldToWaiters => "yield_to_waiters",
                        _ => "other",
                    };

                    if matches!(
                        e,
                        NodeError::MaxInstancesProfile
                            | NodeError::MaxInstancesNode
                            | NodeError::QueueFull
                            | NodeError::InsufficientResources
                            | NodeError::UnestimatedLoadInProgress
                            | NodeError::YieldToWaiters
                    ) {
                        info!(
                            event = "spawn_blocked",
                            model = %model_name,
                            profile = %profile.id,
                            reason = spawn_error_reason,
                            "Instance spawn blocked, queueing request"
                        );

                        let key = format!("{}:{}", model_name, profile.id);
                        #[cfg(test)]
                        guardrail_tests::pause_at(&self.test_hooks.before_enqueue).await;
                        let (tx, rx) = oneshot::channel();
                        let queue_token;
                        let mut queue_guard;

                        {
                            // LOCK_ORDER: queues (2)
                            let mut queues = self.queues.write().await;

                            // As above: checked under the queues lock, with no
                            // await before the push, so shutdown's wake either
                            // finds this request or it is never queued.
                            if self.draining.load(Ordering::Relaxed) {
                                return Err(NodeError::Draining);
                            }

                            // Check global queue limit first (if configured)
                            if self.config.max_total_queue_entries > 0 {
                                let total: usize = queues.values().map(|q| q.len()).sum();
                                if total >= self.config.max_total_queue_entries {
                                    info!(event = "queue_drop", reason = "global_limit", model = %model_name, total = total);
                                    self.metrics.record_queue_drop(
                                        crate::metrics::QueueDropReason::GlobalLimit,
                                    );
                                    return Err(NodeError::QueueFull);
                                }
                            }

                            let queue = queues.entry(key.clone()).or_insert_with(VecDeque::new);
                            let removed = Self::remove_closed_queue_entries(queue);
                            if removed > 0 {
                                info!(
                                    event = "queue_prune_closed",
                                    model = %model_name,
                                    removed = removed
                                );
                            }
                            let max_queue =
                                profile.effective_max_queue_size(&self.config.model_defaults);
                            // 0 = unlimited queue size
                            if max_queue > 0 && queue.len() >= max_queue {
                                info!(event = "queue_drop", reason = "full", model = %model_name);
                                self.metrics
                                    .record_queue_drop(crate::metrics::QueueDropReason::Full);
                                return Err(NodeError::QueueFull);
                            }
                            queue_token = self.pending_token_counter.fetch_add(1, Ordering::SeqCst);
                            queue.push_back(QueueEntry {
                                token: queue_token,
                                tx,
                            });
                            // As above: in the same poll as the push.
                            queue_guard = QueueEntryGuard {
                                queues: self.queues.clone(),
                                key: key.clone(),
                                token: queue_token,
                                armed: true,
                                span: tracing::Span::current(),
                            };
                            // Start queue wait timer on first enqueue
                            if queue_start.is_none() {
                                queue_start = Some(std::time::Instant::now());
                            }
                            // Warn about large queues (potential memory pressure)
                            let queue_len = queue.len();
                            if queue_len > 100 && queue_len % 100 == 0 {
                                warn!(event = "queue_large", model = %model_name, queue_length = queue_len,
                                    "Queue growing large - consider increasing capacity");
                            }
                            info!(event = "queue_enqueue", model = %model_name, queue_length = queue_len, spawn_error = spawn_error_reason);
                        }

                        #[cfg(test)]
                        guardrail_tests::pause_at(&self.test_hooks.after_enqueue).await;

                        // Kept until queued again: leaving above instead passes
                        // the wake on.
                        if let Some(mut token) = my_token.take() {
                            token.release().await;
                        }

                        // Track that this model needs eviction to spawn (outside queues lock)
                        if matches!(
                            e,
                            NodeError::InsufficientResources | NodeError::MaxInstancesNode
                        ) {
                            self.needs_eviction.write().await.insert(key.clone());
                        }

                        // Close the lost-wake window for reservation-gated
                        // blocks: an in-flight spawn whose reservation tipped
                        // the capacity check above may have been abandoned
                        // before this request became visible in the queue, in
                        // which case its abandon notification found nobody to
                        // wake. The waiters this request yielded to may have left
                        // in the same window. Now that we are enqueued, re-check
                        // the gate and wake the queue's front waiter if it cleared.
                        if matches!(
                            e,
                            NodeError::MaxInstancesProfile
                                | NodeError::MaxInstancesNode
                                | NodeError::InsufficientResources
                                | NodeError::UnestimatedLoadInProgress
                                | NodeError::YieldToWaiters
                        ) {
                            self.wake_queue_if_admissible(model_name, &profile).await;
                        }

                        // Wait for queue notification with optional timeout
                        let wait_result = match queue_deadline {
                            Some(deadline) => {
                                let remaining =
                                    deadline.saturating_duration_since(tokio::time::Instant::now());
                                if remaining.is_zero() {
                                    self.record_queue_timeout(model_name);
                                    self.remove_queue_entry(&key, queue_token).await;
                                    queue_guard.disarm();
                                    self.remove_pending_token(&key, queue_token).await;
                                    return Err(NodeError::QueueTimeout);
                                }
                                match tokio::time::timeout(remaining, rx).await {
                                    Ok(result) => result,
                                    Err(_) => {
                                        self.record_queue_timeout(model_name);
                                        self.remove_queue_entry(&key, queue_token).await;
                                        queue_guard.disarm();
                                        self.remove_pending_token(&key, queue_token).await;
                                        return Err(NodeError::QueueTimeout);
                                    }
                                }
                            }
                            None => rx.await, // Infinite wait
                        };

                        match wait_result {
                            Ok(token) => {
                                queue_guard.disarm();
                                my_token = Some(token);
                                continue;
                            }
                            Err(_) => {
                                self.remove_queue_entry(&key, queue_token).await;
                                queue_guard.disarm();
                                self.remove_pending_token(&key, queue_token).await;
                                return Err(NodeError::QueueError);
                            }
                        }
                    } else {
                        // Clean up token for non-retriable errors
                        if let Some(token) = my_token.take() {
                            token.hand_off().await;
                        }
                        return Err(e);
                    }
                }
            }
        }
    }

    pub(crate) fn record_queue_timeout(&self, model_name: &str) -> NodeError {
        info!(event = "queue_drop", reason = "timeout", model = %model_name);
        self.metrics
            .record_queue_drop(crate::metrics::QueueDropReason::Timeout);
        NodeError::QueueTimeout
    }

    /// Get queue timeout duration. Returns None for infinite wait.
    fn queue_timeout_duration(&self, profile: &Profile) -> Option<Duration> {
        effective_queue_timeout(profile, &self.config.model_defaults)
    }

    /// Compute args_hash for a "model:profile" or "model" key.
    /// Returns None if model/profile not found in cookbook.
    pub async fn get_args_hash_for_key(&self, key: &str) -> Option<String> {
        get_args_hash_for_key(&self.cookbook, key).await
    }

    /// `Ok(true)` means a reload landed during the lookup and the caller
    /// should retry. `Err` is a profile that no longer resolves; the queue
    /// permit is released the same way as the other error exits.
    async fn adopt_reloaded_profile(
        self: &Arc<Self>,
        model_name: &str,
        profile: &mut std::borrow::Cow<'_, Profile>,
        resolved_version: &mut u64,
        token: &mut Option<PendingQueuePermit>,
    ) -> Result<bool, NodeError> {
        match self
            .refresh_profile_after_reload(model_name, profile, resolved_version)
            .await
        {
            Ok(retry) => Ok(retry),
            Err(error) => {
                if let Some(mut permit) = token.take() {
                    permit.release().await;
                }
                // A reload wakes one waiter per queue. This request leaves
                // without taking capacity, so pass the wake on: the next
                // request queued for the removed profile then fails the same
                // way instead of waiting for an unrelated event. Spawned, so
                // the wake survives this request being cancelled.
                let state = Arc::clone(self);
                let model = model_name.to_string();
                let profile_id = profile.id.clone();
                tokio::spawn(async move { state.notify_queue(&model, &profile_id).await });
                Err(error)
            }
        }
    }

    /// Re-resolve `profile` when the cookbook has moved since `resolved_version`.
    /// `Ok(true)` means a further reload landed during the lookup.
    async fn refresh_profile_after_reload(
        &self,
        model_name: &str,
        profile: &mut std::borrow::Cow<'_, Profile>,
        resolved_version: &mut u64,
    ) -> Result<bool, NodeError> {
        let observed = self.cookbook_version.load(Ordering::SeqCst);
        if observed == *resolved_version {
            return Ok(false);
        }
        let key = format!("{model_name}:{}", profile.id);
        let resolved = self.resolve_model(&key).await;
        // The index read and the version bump are not one atomic step. A
        // reload in between may have published a newer definition than the
        // one just read; leave the captured version stale so the caller
        // resolves again.
        if self.cookbook_version.load(Ordering::SeqCst) != observed {
            return Ok(true);
        }
        match resolved {
            Some((_, current)) => {
                *profile = std::borrow::Cow::Owned(current);
                *resolved_version = observed;
                Ok(false)
            }
            None => Err(NodeError::ModelNotFound(key)),
        }
    }

    /// `Some(reason)` when `profile` is gone or its launch args no longer match
    /// the cookbook. Compared the same way as reload reconciliation.
    async fn profile_replaced_since_resolve(
        &self,
        model_name: &str,
        profile: &Profile,
    ) -> Option<&'static str> {
        match self
            .resolve_model(&format!("{model_name}:{}", profile.id))
            .await
        {
            None => Some("model_or_profile_missing_or_disabled"),
            Some((_, current)) => {
                let (spawned_args, _, _) = build_pre_args(profile);
                let (current_args, _, _) = build_pre_args(&current);
                if compute_args_hash(&spawned_args) != compute_args_hash(&current_args) {
                    Some("args_changed")
                } else {
                    None
                }
            }
        }
    }

    /// Samples `cookbook_version` for callers that resolved `profile` at this
    /// call. Production queueing goes through `try_get_or_spawn_resolved` with
    /// the version from the last successful resolve. Tests call this wrapper.
    #[cfg(test)]
    async fn try_get_or_spawn(
        &self,
        model_name: &str,
        profile: &Profile,
        reserve_slot: bool,
        reason: &str,
        has_priority_token: bool,
    ) -> Result<Arc<RwLock<Instance>>, NodeError> {
        // Direct callers resolved `profile` at this call. Sample before the
        // first await so a reload during spawn is visible at insertion.
        let resolved_cookbook_version = self.cookbook_version.load(Ordering::SeqCst);
        self.try_get_or_spawn_resolved(
            model_name,
            profile,
            reserve_slot,
            reason,
            has_priority_token,
            resolved_cookbook_version,
        )
        .await
    }

    async fn try_get_or_spawn_resolved(
        &self,
        model_name: &str,
        profile: &Profile,
        reserve_slot: bool,
        reason: &str,
        has_priority_token: bool,
        resolved_cookbook_version: u64,
    ) -> Result<Arc<RwLock<Instance>>, NodeError> {
        // A profile served only by its upstream has no model to load. The
        // router sends no request for one here; this covers a prewarm, and a
        // request that was queued when a reload removed the model source.
        if profile.is_upstream_only() {
            return Err(NodeError::ModelNotFound(format!(
                "{model_name}:{}",
                profile.id
            )));
        }
        // Defer retirement wakes across all retries until admission or failure.
        // Dropping the future at any await releases already-completed wakes;
        // in-progress retirements retain theirs until all victims are reaped.
        let mut retirement_wakes = Vec::new();
        // Loop for lock-free eviction retry logic
        loop {
            // 1. Acquire Write Lock
            let mut instances_map = self.instances.clone().write_owned().await;

            // FAIRNESS: Re-check pending waiters under lock to close TOCTOU gap.
            // Fresh requests (no priority token) must yield if notified waiters exist.
            if reserve_slot
                && !has_priority_token
                && self.has_pending_waiters(model_name, &profile.id).await
            {
                return Err(NodeError::YieldToWaiters);
            }

            // 2. Prune crashed instances before making scheduling decisions.
            let mut crashed_instances = Vec::new();
            for (id, inst_lock) in instances_map.iter() {
                let inst = inst_lock.read().await;
                if !inst.is_alive() {
                    warn!(
                        instance_id = %inst.id,
                        model = %inst.model_name,
                        profile = %inst.profile_id,
                        "Detected crashed instance; reclaiming resources"
                    );
                    crashed_instances.push((
                        id.clone(),
                        inst.model_name.clone(),
                        inst.profile_id.clone(),
                        inst.port,
                    ));
                }
            }

            if !crashed_instances.is_empty() {
                let removed = crashed_instances
                    .iter()
                    .filter_map(|(id, _, _, _)| {
                        instances_map.remove(id).map(|inst| (inst, "error"))
                    })
                    .collect();
                let _ = self.retire_instances(instances_map, removed, false).await;
                for (_, model, profile, _) in crashed_instances {
                    self.update_peak_memory(&model, &profile).await;
                }
                continue;
            }

            // 2. Check for existing available instance (pick fewest in-flight)
            // Skip instances marked as draining (e.g., after a binary swap) — they should
            // only finish their in-flight requests and then be terminated.
            let max_concurrent = self
                .config
                .model_defaults
                .max_concurrent_requests_per_instance;
            let mut best_instance: Option<Arc<tokio::sync::RwLock<Instance>>> = None;
            let mut best_in_flight = usize::MAX;
            for inst_lock in instances_map.values() {
                if reserve_slot {
                    let inst = inst_lock.read().await;
                    if inst.model_name == model_name && inst.profile_id == profile.id {
                        // A failed startup can still have a live process
                        // until the readiness task stops it.
                        if !inst.is_alive() || inst.has_failed() {
                            continue;
                        }
                        if inst.draining.load(std::sync::atomic::Ordering::Relaxed) {
                            continue;
                        }
                        let has_capacity =
                            max_concurrent == 0 || inst.in_flight_requests < max_concurrent;
                        if has_capacity && inst.in_flight_requests < best_in_flight {
                            best_in_flight = inst.in_flight_requests;
                            best_instance = Some(inst_lock.clone());
                        }
                    }
                } else {
                    let inst = inst_lock.read().await;
                    if inst.model_name == model_name
                        && inst.profile_id == profile.id
                        && !inst.has_failed()
                        && !inst.draining.load(std::sync::atomic::Ordering::Relaxed)
                    {
                        return Ok(inst_lock.clone());
                    }
                }
            }
            if let Some(inst_lock) = best_instance {
                let mut inst = inst_lock.write().await;
                // Re-check capacity and draining after upgrading to write lock
                let still_has_capacity =
                    max_concurrent == 0 || inst.in_flight_requests < max_concurrent;
                let is_draining = inst.draining.load(std::sync::atomic::Ordering::Relaxed);
                if still_has_capacity && inst.is_alive() && !inst.has_failed() && !is_draining {
                    inst.in_flight_requests += 1;
                    inst.last_activity = std::time::Instant::now();
                    return Ok(inst_lock.clone());
                }
                // Lost the race or instance started draining — fall through to spawn/queue
            }

            let profile_key = format!("{}:{}", model_name, profile.id);
            let (pre_args, _model_arg_present, _hf_repo_arg_present) = build_pre_args(profile);
            let args_hash = compute_args_hash(&pre_args);
            let (required_vram, required_sysmem) =
                self.get_memory_estimate(&args_hash, profile).await;
            let plan = self
                .plan_spawn(
                    &instances_map,
                    model_name,
                    profile,
                    (required_vram, required_sysmem),
                    AdmissionCheck::Spawn,
                )
                .await?;

            if !plan.victims.is_empty() {
                // No new assignments can occur under the map write lock. A
                // reservation can still disappear independently, so commit
                // only if the accounting revision remains current. Otherwise
                // re-plan rather than evicting an unnecessary warm instance.
                let Some(removed_instances) =
                    self.spawn_reservations.with_revision(plan.revision, || {
                        plan.victims
                            .iter()
                            .filter_map(|id| instances_map.remove(id))
                            .collect::<Vec<_>>()
                    })
                else {
                    continue;
                };

                let retirement = self.retire_instances(
                    instances_map,
                    removed_instances
                        .into_iter()
                        .map(|inst| (inst, "capacity"))
                        .collect(),
                    true,
                );

                // Stop instances (they're already removed from map)
                // Note: We do NOT call notify_queue here. The current request triggered
                // the eviction and will continue looping to claim the freed capacity.
                // Notifying here would wake waiters for the EVICTED instance's profile,
                // causing a race where they spawn the wrong profile and get immediately
                // evicted again (profile thrashing bug).
                retirement_wakes.push(retirement.await.map_err(anyhow::Error::from)?);

                #[cfg(test)]
                guardrail_tests::pause_at(&self.test_hooks.after_capacity_retire).await;

                // Restart loop to grab the space we just freed
                continue;
            }

            // 5. Spawn Preparation
            // Parse --host and --port overrides from profile args
            let mut host = "127.0.0.1".to_string();
            let mut host_overridden = false;
            let mut port_override: Option<u16> = None;

            let mut iter = profile.llama_server_args.iter();
            while let Some(arg) = iter.next() {
                if arg == "--host" {
                    if let Some(h) = iter.next() {
                        host = h.clone();
                        host_overridden = true;
                    } else {
                        return Err(NodeError::MissingHostArg(profile.id.clone()));
                    }
                } else if let Some(val) = arg.strip_prefix("--host=") {
                    host = val.to_string();
                    host_overridden = true;
                }

                if arg == "--port" {
                    if let Some(p) = iter.next() {
                        let parsed = p.parse::<u16>().map_err(|_| {
                            NodeError::InvalidPortArg(p.clone(), profile.id.clone())
                        })?;
                        port_override = Some(parsed);
                    } else {
                        return Err(NodeError::MissingPortArg(profile.id.clone()));
                    }
                } else if let Some(val) = arg.strip_prefix("--port=") {
                    let parsed = val.parse::<u16>().map_err(|_| {
                        NodeError::InvalidPortArg(val.to_string(), profile.id.clone())
                    })?;
                    port_override = Some(parsed);
                }
            }

            // Reserve count and memory under the admission lock. The guard
            // wakes waiters if abandoned; any spawned child retains its memory
            // lease until exit. Count hands off to the map at insertion.
            let abandon_state = self.clone();
            let abandon_runtime = tokio::runtime::Handle::current();
            let mut spawn_reservation = self.spawn_reservations.reserve(
                profile_key,
                (required_vram, required_sysmem),
                Some(Box::new(move || {
                    abandon_runtime.spawn(async move {
                        abandon_state.maybe_cancel_drains().await;
                        abandon_state.notify_all_queues().await;
                        abandon_state.gossip_trigger.notify_one();
                    });
                })),
            );

            // Release outer write lock before entering retry loop (will re-acquire as needed)
            drop(instances_map);

            #[cfg(test)]
            guardrail_tests::pause_at(&self.test_hooks.after_reserve).await;

            // Retry loop for port allocation and spawn (handles TOCTOU race on ports)
            const MAX_SPAWN_RETRIES: usize = 3;
            let mut spawn_attempt = 0;
            let (instance_id, port, inst_arc, is_cold_start, backend_api_key) = loop {
                spawn_attempt += 1;
                let spawn_generation = self.build_manager.binary_generation();

                // The key requests to the instance must carry, resolved right
                // before the process starts and reads any `--api-key-file`
                // itself. Reading the file can block, so it runs off the
                // async workers.
                let key_args = pre_args.clone();
                let backend_api_key = match tokio::task::spawn_blocking(move || {
                    crate::instance::backend_api_key(&key_args)
                })
                .await
                {
                    Ok(Ok(key)) => key,
                    Ok(Err(e)) => {
                        error!(
                            event = "instance_spawn_failed",
                            model = %model_name,
                            profile = %profile.id,
                            error = %format!("{e:#}"),
                            "Cannot start instance: its llama-server API key is unusable"
                        );
                        return Err(NodeError::Other(anyhow::anyhow!(
                            "Invalid API key configuration for backend instance"
                        )));
                    }
                    Err(e) => return Err(NodeError::Other(e.into())),
                };

                let instance_id = spawn_reservation.memory().id().to_string();
                let port_overridden = port_override.is_some();
                let port_lease = match port_override {
                    Some(p) => self.reserve_specific_port(p).await?,
                    None => match self.get_available_port().await {
                        Ok(p) => p,
                        Err(e) => {
                            error!("Failed to get available port: {}", e);
                            return Err(e);
                        }
                    },
                };

                let port = port_lease.port();

                #[cfg(test)]
                guardrail_tests::pause_at(&self.test_hooks.after_port).await;

                // Build final args: pre_args + host/port
                let mut args = pre_args.clone();
                if !host_overridden {
                    args.push("--host".to_string());
                    args.push(host.clone());
                }
                if !port_overridden {
                    args.push("--port".to_string());
                    args.push(port.to_string());
                }

                // Check if this is a cold start (no learned memory for this args_hash)
                let is_cold_start = !self.metrics.has_memory_data(&args_hash).await;

                // Resolve the binary path once and exec the resolved path, so
                // a concurrent rebuild's symlink swap cannot split the version
                // attribution from the binary the process actually runs. The
                // llama.cpp version is derived from the resolved managed-build
                // directory name itself (".../<base>-<commit>/bin/..."), which
                // also attributes correctly during the startup window before
                // the build check has recorded a version. Unmanaged binaries
                // (no managed-build layout) yield None.
                let configured_binary = self.config.llama_cpp.binary_path.clone();
                let resolved_binary = tokio::fs::canonicalize(&configured_binary)
                    .await
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or(configured_binary);
                let llama_cpp_version = crate::build_manager::version_from_resolved_binary(
                    std::path::Path::new(&resolved_binary),
                );

                let mut new_instance = Instance::new(
                    instance_id.clone(),
                    model_name.to_string(),
                    profile.id.clone(),
                    host.clone(),
                    port,
                    args_hash.clone(),
                    is_cold_start,
                );
                new_instance.memory_reservation = Some(spawn_reservation.memory());
                new_instance.llama_cpp_version = llama_cpp_version;
                new_instance.backend_api_key = backend_api_key.clone();
                if reserve_slot {
                    // Claim the spawning request's slot before the instance
                    // is shared: once it is in the map, concurrent requests
                    // (including ready-time woken waiters) can attach and
                    // increment the count, and a late `= 1` assignment would
                    // overwrite their increments, undercounting active
                    // requests for the rest of the instance's life.
                    new_instance.in_flight_requests = 1;
                }
                let inst_arc = Arc::new(RwLock::new(new_instance));

                // Resample immediately before every exec, including port
                // retries. Our own promise is already included exactly once;
                // do not add the candidate estimate again. Preparation above
                // may have waited while external VRAM usage changed.
                {
                    let instances = self.instances.read().await;
                    let resources = self
                        .resource_accounting_for_instances(&instances)
                        .await
                        .resources;
                    if resources.effective_vram_mb > self.config.max_vram_mb
                        || resources.effective_sysmem_mb > self.config.max_sysmem_mb
                    {
                        drop(instances);
                        port_lease.release().await;
                        return Err(NodeError::InsufficientResources);
                    }
                }

                // Try to spawn BEFORE inserting into map to avoid race condition
                // where is_alive() returns false because child is None
                let spawn_result = {
                    let inst = inst_arc.read().await;
                    inst.spawn(&resolved_binary, &args)
                };

                match spawn_result {
                    Ok(()) => {
                        // Spawn succeeded - NOW insert into map and update peak memory.
                        // The process was exec'd from `profile` as resolved at
                        // `resolved_cookbook_version`. A reload since then may
                        // have replaced that definition. Re-check before taking
                        // the instances write lock; a further bump under the
                        // lock is treated as a change, because resolving there
                        // would await while holding the lock.
                        let mut replaced_reason: Option<&'static str> = None;
                        let version_seen = self.cookbook_version.load(Ordering::SeqCst);
                        if version_seen != resolved_cookbook_version {
                            replaced_reason = self
                                .profile_replaced_since_resolve(model_name, profile)
                                .await;
                        }
                        let version_checked = self.cookbook_version.load(Ordering::SeqCst);
                        if version_checked != version_seen {
                            replaced_reason = Some("cookbook_changed");
                        }

                        #[cfg(test)]
                        guardrail_tests::pause_at(&self.test_hooks.before_insert).await;
                        let mut instances_map = self.instances.write().await;

                        // Re-check capacity constraints to close the race window between
                        // dropping the lock to spawn and re-acquiring it for insertion.
                        // These re-checks intentionally count the MAP ONLY (not spawn
                        // reservations — our own is still held and would self-block).
                        // With reservations gating admission they should never fire;
                        // they remain as defense in depth.
                        let current_profile_count =
                            Self::count_profile_instances(&instances_map, model_name, &profile.id)
                                .await;
                        let max_profile =
                            profile.effective_max_instances(&self.config.model_defaults);
                        if current_profile_count >= max_profile {
                            drop(instances_map);
                            {
                                let inst = inst_arc.read().await;
                                let _ = inst.stop().await;
                            }
                            port_lease.release().await;
                            warn!(
                                event = "spawn_profile_race_detected",
                                model = %model_name,
                                profile = %profile.id,
                                current = current_profile_count,
                                max = max_profile,
                                "Killed just-spawned instance due to profile capacity race"
                            );
                            return Err(NodeError::MaxInstancesProfile);
                        }

                        let current_count = instances_map.len();
                        let max_node = self.config.max_instances_per_node;
                        if current_count >= max_node {
                            // Race detected: another spawn filled capacity while we were spawning
                            drop(instances_map);
                            // Kill the process we just spawned
                            {
                                let inst = inst_arc.read().await;
                                let _ = inst.stop().await;
                            }
                            port_lease.release().await;
                            warn!(
                                event = "spawn_race_detected",
                                model = %model_name,
                                profile = %profile.id,
                                current = current_count,
                                max = max_node,
                                "Killed just-spawned instance due to capacity race"
                            );
                            return Err(NodeError::MaxInstancesNode);
                        }

                        // A build swap since this attempt read the generation may
                        // have run its drain pass before this instance was in the
                        // map, so drain it here, before it becomes visible. If the
                        // swap came before canonicalize, the instance already runs
                        // the new build and is drained once needlessly. A cookbook
                        // reload in the same window is the same shape: the process
                        // already has the old args, and the spawning request still
                        // uses it, but it must not take later requests.
                        if self.cookbook_version.load(Ordering::SeqCst) != version_checked {
                            replaced_reason = Some("cookbook_changed");
                        }
                        let current_generation = self.build_manager.binary_generation();
                        let binary_swap = current_generation != spawn_generation;
                        if binary_swap || replaced_reason.is_some() {
                            // Not shared yet, so try_read cannot fail.
                            let inst = inst_arc.try_read().expect("unshared instance");
                            inst.draining.store(true, Ordering::Relaxed);
                            if let Some(reason) = replaced_reason {
                                info!(
                                    event = "instance_spawned_across_cookbook_reload",
                                    instance_id = %instance_id,
                                    model = %model_name,
                                    profile = %profile.id,
                                    reason = reason,
                                    "Marked instance spawned across cookbook reload as draining"
                                );
                            }
                            if binary_swap {
                                info!(
                                    event = "instance_spawned_across_binary_swap",
                                    instance_id = %instance_id,
                                    model = %model_name,
                                    profile = %profile.id,
                                    spawn_generation,
                                    current_generation,
                                    "Marked instance spawned across binary swap as draining"
                                );
                            }
                        }

                        instances_map.insert(instance_id.clone(), inst_arc.clone());
                        port_lease.handoff();
                        // The instance is now counted via the map; release the
                        // reservation while still holding the lock so the
                        // hand-off is atomic for concurrent capacity checks.
                        spawn_reservation.handoff();
                        drop(instances_map);
                        // INVARIANT: no awaits between the map insertion above
                        // and this function's return. The spawning request's
                        // in_flight slot was pre-claimed on the instance, and
                        // the SlotReleaseGuard protecting it is only created
                        // by the caller after we return (in the same poll);
                        // an await here would open a cancellation window that
                        // leaks the claimed slot on a mapped instance,
                        // permanently blocking idle eviction. update_peak_memory
                        // runs in the readiness task instead.
                        break (instance_id, port, inst_arc, is_cold_start, backend_api_key);
                    }
                    Err(e) => {
                        error!(
                            event = "instance_spawn_failed",
                            model = %model_name,
                            profile = %profile.id,
                            attempt = spawn_attempt,
                            max_attempts = MAX_SPAWN_RETRIES,
                            port = port,
                            error = %format!("{e:#}"),
                            "Failed to start new instance"
                        );

                        // Cleanup the failed attempt - just release port (instance was never in map)
                        port_lease.release().await;

                        // If we've exhausted retries or have a port override (can't try different port), fail
                        if spawn_attempt >= MAX_SPAWN_RETRIES || port_override.is_some() {
                            return Err(NodeError::Other(e));
                        }

                        // Otherwise retry with a new port
                        warn!(
                            event = "instance_spawn_retry",
                            model = %model_name,
                            profile = %profile.id,
                            attempt = spawn_attempt + 1,
                            "Retrying instance spawn with new port"
                        );
                    }
                }
            };
            // Suppress unused warning - port is logged in events
            let _ = port;

            let inst_clone = inst_arc.clone();
            let startup_timeout = profile.effective_startup_timeout_seconds();
            let eviction_tenure_secs =
                profile.effective_min_eviction_tenure_secs(&self.config.model_defaults);
            let api_key = backend_api_key;

            let http_client = self.http_client.clone();
            let metrics = self.metrics.clone();
            let memory_sampler = self.memory_sampler.clone();
            let needs_eviction = self.needs_eviction.clone();
            let gossip_trigger = self.gossip_trigger.clone();
            let model_key = format!("{}:{}", model_name, profile.id);
            let args_hash_clone = args_hash.clone();
            let is_cold = is_cold_start;
            let ready_state = self.clone();
            let ready_model = model_name.to_string();
            let ready_profile = profile.id.clone();
            tokio::spawn(async move {
                let ready =
                    Instance::wait_for_ready(&inst_clone, startup_timeout, api_key, &http_client)
                        .await;
                let inst = inst_clone.read().await;
                if let Err(e) = ready {
                    // Name the server's own reason, which otherwise appears
                    // only among its startup output.
                    let error = match inst.startup_failure_reason() {
                        Some(reason) => format!("{e}; llama-server reported: {reason}"),
                        None => e.to_string(),
                    };
                    error!(
                        event = "instance_startup_failed",
                        instance_id = %inst.id,
                        model = %inst.model_name,
                        profile = %inst.profile_id,
                        error = %error,
                        "Instance failed to become ready"
                    );
                    inst.end_startup_log();
                    let _ = inst.stop().await;
                    // LOCK_ORDER: release the instance lock (4) before the
                    // eviction pass acquires `instances` (1).
                    drop(inst);

                    // The stopped instance still occupies its map slot — and
                    // its model:profile capacity count — until an eviction
                    // pass removes it. Requests that queued behind this spawn
                    // (gated by its reservation) would wait up to a full
                    // periodic eviction tick before retrying; run a pass now
                    // so they are woken immediately (check_idle_instances
                    // removes dead instances and ends with
                    // notify_all_queues). Same precedent as the immediate
                    // pass after a cookbook reload.
                    if let Err(e) = ready_state.check_idle_instances().await {
                        error!("Eviction pass after failed startup failed: {}", e);
                    }
                } else {
                    info!(
                        event = "instance_ready",
                        instance_id = %inst.id,
                        model = %inst.model_name,
                        profile = %inst.profile_id,
                        port = inst.port,
                        startup_ms = inst.start_time.elapsed().as_millis() as u64,
                        "Instance ready"
                    );
                    // Parse model params from startup log now that instance is ready
                    inst.parse_and_store_startup_params();
                    inst.end_startup_log();

                    // Persist the parsed params on the hash's metrics entry so
                    // /v1/models can report them after this instance is gone
                    // (and across restarts, via the metrics snapshot). The
                    // llama.cpp version captured at spawn time is recorded
                    // alongside so values from a different binary are not
                    // served after an upgrade — reading the version here
                    // instead would mislabel the params if a rebuild swapped
                    // the binary while this instance was loading.
                    if let Some(params) = inst.get_parsed_params() {
                        ready_state
                            .metrics
                            .get_hash_metrics(&inst.args_hash)
                            .await
                            .set_parsed_params(params, inst.llama_cpp_version.clone());
                    }

                    // Set eviction tenure — instance cannot be drained by competitors until this expires
                    {
                        let mut evictable = inst.evictable_after.lock();
                        *evictable = Some(
                            std::time::Instant::now()
                                + std::time::Duration::from_secs(eviction_tenure_secs),
                        );
                    }

                    // Clear needs_eviction — this model no longer needs eviction to spawn
                    needs_eviction.write().await.remove(&model_key);

                    // Trigger instant gossip so peers learn about new model availability
                    gossip_trigger.notify_one();

                    let spare_slots = if max_concurrent == 0 {
                        usize::MAX
                    } else {
                        max_concurrent.saturating_sub(inst.in_flight_requests)
                    };
                    let instance_id = inst.id.clone();
                    let pid = inst.get_pid();
                    // LOCK_ORDER: release the instance lock (4) before
                    // notify_queue acquires `queues` (2).
                    drop(inst);

                    // Partial startup samples must never teach a subsequent
                    // spawn a smaller estimate. Record only completed loads.
                    ready_state
                        .update_peak_memory(&ready_model, &ready_profile)
                        .await;
                    // Releasing excess startup commitment can also make room
                    // for another profile, even without a request completing.
                    ready_state.notify_all_queues().await;

                    // Wake queued waiters for this model:profile, up to the
                    // ready instance's spare concurrency — and before the
                    // cold-start sampling sleep below, so waiters near their
                    // queue timeout are not held up by it. Requests that
                    // queued while this spawn was in flight (gated by the
                    // spawn reservation) would otherwise sleep until some
                    // unrelated slot-release event, even though the instance
                    // is ready with free slots. Woken waiters re-check
                    // capacity themselves, so this can only ever wake too
                    // many (they re-queue), never admit too many.
                    let mut woken = 0usize;
                    while woken < spare_slots
                        && ready_state.notify_queue(&ready_model, &ready_profile).await
                    {
                        woken += 1;
                    }

                    // Persist immediately rather than waiting for the periodic
                    // loop: a restart inside the persistence interval would
                    // otherwise drop the just-recorded parsed params (and this
                    // instance's display-name/request accounting) on the floor.
                    ready_state.persist_metrics_snapshot().await;

                    if is_cold {
                        // Cold start: sample memory after ready and store learned value
                        if let Some(pid) = pid {
                            // Wait a moment for memory to stabilize after model load
                            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                            let (vram, sysmem) = memory_sampler.sample(pid);
                            if vram > 0 || sysmem > 0 {
                                let hash_metrics = metrics.get_hash_metrics(&args_hash_clone).await;
                                hash_metrics.observe_memory(vram, sysmem);
                                info!(
                                    instance_id = %instance_id,
                                    args_hash = %args_hash_clone,
                                    vram_mb = vram,
                                    sysmem_mb = sysmem,
                                    "Learned memory usage for cold start"
                                );
                            }
                        }
                    }
                }
            });

            info!(
                event = "instance_spawn",
                model = %model_name,
                profile = %profile.id,
                instance_id = %instance_id,
                port = port,
                reason = %reason,
                "Started instance"
            );
            return Ok(inst_arc.clone());
        }
    }

    async fn count_profile_instances(
        instances_map: &HashMap<String, Arc<RwLock<Instance>>>,
        model_name: &str,
        profile_id: &str,
    ) -> usize {
        let mut count = 0;
        for inst_lock in instances_map.values() {
            let inst = inst_lock.read().await;
            if inst.model_name == model_name && inst.profile_id == profile_id {
                count += 1;
            }
        }
        count
    }

    pub async fn get_gossip_peer_state(&self) -> PeerState {
        // Only the gossip loop builds outgoing snapshots, sequentially.
        let mut peer = self.get_self_peer_state().await;
        peer.gossip_epoch = self.gossip_epoch;
        peer.gossip_seq = self
            .gossip_seq
            .fetch_add(1, Ordering::Relaxed)
            .checked_add(1)
            .expect("Gossip sequence exhausted");
        peer
    }

    pub async fn get_self_peer_state(&self) -> PeerState {
        let resources = self.calculate_resource_snapshot().await;
        let instances = self.instances.read().await;
        let active_instances = resources.active_instances as usize;
        let max_instances = self.config.max_instances_per_node;

        // Collect currently loaded models and count instances per model
        let mut loaded_models = Vec::new();
        let mut instance_counts: HashMap<String, usize> = HashMap::new();
        for inst_lock in instances.values() {
            let inst = inst_lock.read().await;
            // A draining instance takes no new requests, so it is not warm.
            if *inst.status.lock() == InstanceStatus::Ready
                && !inst.draining.load(Ordering::Relaxed)
            {
                let key = format!("{}:{}", inst.model_name, inst.profile_id);
                loaded_models.push(key.clone());
                *instance_counts.entry(key).or_default() += 1;
            }
        }
        drop(instances);

        let mut total_queue_length = 0;
        let mut model_stats = HashMap::new();
        {
            let queues = self.queues.read().await;
            for (key, queue) in queues.iter() {
                total_queue_length += queue.len();

                // Calculate TPS and memory for this model by looking up hash metrics
                let (tps, vram_mb, sysmem_mb) =
                    if let Some(args_hash) = self.get_args_hash_for_key(key).await {
                        let hash_metrics = self.metrics.get_hash_metrics(&args_hash).await;
                        let (estimated_vram, estimated_sysmem) =
                            self.get_memory_estimate_for_key(key).await;
                        (
                            hash_metrics.tokens_per_second(),
                            estimated_vram,
                            estimated_sysmem,
                        )
                    } else {
                        (0.0, 0, 0)
                    };

                model_stats.insert(
                    key.clone(),
                    PeerModelStats {
                        tps,
                        queue_len: queue.len(),
                        vram_mb,
                        sysmem_mb,
                        instance_count: instance_counts.get(key).copied().unwrap_or(0),
                    },
                );
            }
        }

        // Also include loaded models that don't have queues yet (for memory info)
        for key in loaded_models.iter() {
            if !model_stats.contains_key(key) {
                let (tps, vram_mb, sysmem_mb) =
                    if let Some(args_hash) = self.get_args_hash_for_key(key).await {
                        let hash_metrics = self.metrics.get_hash_metrics(&args_hash).await;
                        let (estimated_vram, estimated_sysmem) =
                            self.get_memory_estimate_for_key(key).await;
                        (
                            hash_metrics.tokens_per_second(),
                            estimated_vram,
                            estimated_sysmem,
                        )
                    } else {
                        (0.0, 0, 0)
                    };
                model_stats.insert(
                    key.clone(),
                    PeerModelStats {
                        tps,
                        queue_len: 0,
                        vram_mb,
                        sysmem_mb,
                        instance_count: instance_counts.get(key).copied().unwrap_or(0),
                    },
                );
            }
        }

        // Use public_url if set and non-empty, otherwise derive from listen_addr
        let address = self
            .config
            .public_url
            .as_ref()
            .filter(|url| !url.is_empty())
            .cloned()
            .unwrap_or_else(|| {
                let addr = &self.config.listen_addr;
                let scheme = if self
                    .config
                    .server_tls
                    .as_ref()
                    .map(|t| t.enabled)
                    .unwrap_or(false)
                {
                    "https"
                } else {
                    "http"
                };
                if let Ok(mut socket) = addr.parse::<std::net::SocketAddr>() {
                    if socket.ip().is_unspecified() {
                        socket.set_ip(if socket.is_ipv4() {
                            std::net::Ipv4Addr::LOCALHOST.into()
                        } else {
                            std::net::Ipv6Addr::LOCALHOST.into()
                        });
                    }
                    return format!("{scheme}://{socket}");
                }
                format!("{scheme}://{addr}")
            });

        let supported_models = {
            let cookbook = self.cookbook.read().await;
            cookbook
                .models
                .iter()
                .filter(|m| m.enabled)
                .flat_map(|model| {
                    let model_defaults = &self.config.model_defaults;
                    model.profiles.iter().filter_map(move |profile| {
                        if !profile.enabled {
                            return None;
                        }
                        if profile.effective_max_instances(model_defaults) == 0 {
                            return None;
                        }
                        // Only its upstream serves this profile, and an
                        // upstream is used by the node that names it alone.
                        if profile.is_upstream_only() {
                            return None;
                        }
                        // Use bare model name for default profile
                        if profile.id == "default" {
                            Some(model.name.clone())
                        } else {
                            Some(format!("{}:{}", model.name, profile.id))
                        }
                    })
                })
                .collect()
        };

        // Reflect the llama.cpp commit of the binary currently serving, so the
        // cluster view (`/cluster/nodes`) and gossip carry per-node llama.cpp
        // version for skew detection. Matches the value surfaced via `/metrics`
        // (`proxy_build_info`) and `/metrics/json`.
        let llama_cpp_version = self.build_manager.get_version().await;

        PeerState {
            node_id: self.config.node_id.clone(),
            address,
            address_from_source: false,
            version: env!("CARGO_PKG_VERSION").to_string(),
            llama_cpp_version,
            last_seen: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            started_at_unix: self.started_at_unix,
            gossip_epoch: 0,
            gossip_seq: 0,
            supported_models,
            model_stats,
            active_instances,
            max_instances,
            current_requests: self.metrics.current_requests.load(Ordering::Relaxed),
            available_vram: self
                .config
                .max_vram_mb
                .saturating_sub(resources.effective_vram_mb),
            available_sysmem: self
                .config
                .max_sysmem_mb
                .saturating_sub(resources.effective_sysmem_mb),
            llamesh_vram_mb: resources.llamesh_vram_mb,
            llamesh_sysmem_mb: resources.llamesh_sysmem_mb,
            external_vram_mb: resources.external_vram_mb,
            device_vram_used_mb: resources.device_vram_used_mb,
            device_vram_total_mb: resources.device_vram_total_mb,
            gpu_telemetry_available: resources.gpu_telemetry_available,
            max_vram: self.config.max_vram_mb,
            max_sysmem: self.config.max_sysmem_mb,
            total_queue_length,
            ready: self.can_serve_locally(),
            loaded_models,
        }
    }

    /// Returns true if the local node can serve requests
    /// (not draining and binary exists)
    pub fn can_serve_locally(&self) -> bool {
        !self.draining.load(Ordering::Relaxed) && self.build_manager.can_serve()
    }

    /// Record that this node has just decided to forward a request to `peer_id`.
    /// The returned guard decrements the counter on drop, so callers can rely
    /// on scope-based cleanup even on cancellation or error paths.
    pub async fn track_peer_forward(&self, peer_id: &str) -> PeerForwardGuard {
        let counter = {
            let map = self.peer_pending_forwards.read().await;
            map.get(peer_id).cloned()
        };
        let counter = match counter {
            Some(c) => c,
            None => {
                let mut map = self.peer_pending_forwards.write().await;
                map.entry(peer_id.to_string())
                    .or_insert_with(|| Arc::new(AtomicUsize::new(0)))
                    .clone()
            }
        };
        counter.fetch_add(1, Ordering::Relaxed);
        PeerForwardGuard {
            counter,
            released: false,
        }
    }

    /// Select the best node to handle a request.
    ///
    /// If `prefer_local` is true (e.g., the request was already forwarded from another peer),
    /// the local node is strongly preferred to avoid ping-pong routing loops.
    pub async fn select_best_node(
        &self,
        model_name: &str,
        profile: &Profile,
        prefer_local: bool,
        excluded_peers: &HashSet<String>,
    ) -> Option<PeerState> {
        let mut candidates = Vec::new();
        let requested_profile = profile.id.clone();
        let requested_key = format!("{model_name}:{requested_profile}");

        // Add self only if we can serve requests locally
        // This excludes us when: draining or binary missing
        if self.can_serve_locally() {
            let self_peer = self.get_self_peer_state().await;
            if peer_supports_profile(&self_peer, model_name, &requested_profile) {
                // If prefer_local is set (forwarded request), return self immediately
                // This prevents ping-pong routing loops between nodes
                if prefer_local {
                    info!(
                        event = "route_decision",
                        chosen_node = %self_peer.node_id,
                        candidate_nodes = ?[&self_peer.node_id],
                        "Route decision made (prefer_local)"
                    );
                    return Some(self_peer);
                }
                candidates.push(self_peer);
            }
        }

        // Add peers
        let peers = self.peers.read().await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        // 3x gossip interval as timeout, minimum 15s
        let timeout = self.peer_timeout_secs();

        for peer in peers.values() {
            if peer.node_id == self.config.node_id {
                continue;
            }
            if now.saturating_sub(peer.last_seen) > timeout {
                continue;
            }
            if peer.max_instances == 0 {
                continue;
            }
            // Skip peers that aren't ready (draining, etc.)
            if !peer.ready {
                continue;
            }
            // Skip peers with open circuit breaker (unless checking would cause await in sync context)
            // We check circuit state synchronously here using a try_read approach
            if !self.circuit_breaker.should_allow_sync(&peer.node_id) {
                tracing::debug!(
                    peer_id = %peer.node_id,
                    "Skipping peer due to open circuit breaker"
                );
                continue;
            }
            // Skip peers rejected earlier in this request or denied a recovery probe.
            if excluded_peers.contains(&peer.node_id) {
                continue;
            }

            if peer_supports_profile(peer, model_name, &requested_profile) {
                candidates.push(peer.clone());
            }
        }

        // Get local learned memory estimate for this model (used when peer doesn't have stats)
        let local_memory_estimate = self.get_memory_estimate_for_key(&requested_key).await;

        // Snapshot the local pending-forwards map once. This reflects routing
        // decisions made *since* the last gossip tick, which would otherwise
        // be invisible until the next gossip cycle (up to
        // `gossip_interval_seconds`). Using this closes the staleness window
        // that caused bursty load to pile onto one peer.
        let pending_snapshot: HashMap<String, usize> = {
            let map = self.peer_pending_forwards.read().await;
            map.iter()
                .map(|(k, v)| (k.clone(), v.load(Ordering::Relaxed)))
                .collect()
        };
        // Requests this node only relays, to peers or to external upstreams.
        let total_relayed: usize =
            pending_snapshot.values().sum::<usize>() + self.upstreams.active_requests();
        let self_node_id = self.config.node_id.as_str();

        // Intelligent Routing Formula:
        // Score = load_score + cold_start_cost - performance_bonus
        //
        // load_score: Penalizes busy nodes
        //   = (queue_length × 50) + (effective_current_requests × 50)
        //
        // effective_current_requests adjusts the gossip-based count for staleness:
        //   - For peers: peer.current_requests + pending_forwards_from_self_to_peer
        //   - For self:  current_requests - sum(pending_forwards_to_peers)
        //                - requests_held_for_external_upstreams
        //                (subtract out requests we're relaying — those don't
        //                 use our GPU, they just keep our edge counter busy)
        //
        // cold_start_cost: Penalizes nodes that need to start/evict instances
        //   - Model loaded: 0
        //   - Model fits without eviction: +30 (cold start latency)
        //   - Model needs eviction: +500 + (eviction_count × 200)
        //   - Model can't fit (even with full eviction): +10000
        //
        // performance_bonus: Rewards fast nodes with headroom
        //   = min(tps, 200) × 5 + (remaining_instance_slots × 50)
        //
        // Score all candidates and sort
        let mut scored: Vec<(PeerState, f64)> = candidates
            .into_iter()
            .map(|c| {
                let is_self = c.node_id == self_node_id;
                let effective_current = if is_self {
                    c.current_requests.saturating_sub(total_relayed as u64)
                } else {
                    let pending = pending_snapshot.get(&c.node_id).copied().unwrap_or(0) as u64;
                    c.current_requests.saturating_add(pending)
                };
                let score = calculate_node_score(
                    &c,
                    &requested_key,
                    local_memory_estimate,
                    effective_current,
                );
                (c, score)
            })
            .collect();
        scored.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));

        if let Some((chosen, _)) = scored.first() {
            let scores: Vec<String> = scored
                .iter()
                .map(|(c, s)| format!("{}={:.0}", c.node_id, s))
                .collect();
            info!(
                event = "route_decision",
                chosen_node = %chosen.node_id,
                scores = ?scores,
                "Route decision made"
            );
        }

        scored.into_iter().next().map(|(c, _)| c)
    }

    /// Check if there are pending waiters (either in queue or notified-but-not-yet-acquired)
    /// for a given model:profile. Used to ensure fresh requests don't bypass queued waiters.
    async fn has_pending_waiters(&self, model_name: &str, profile_id: &str) -> bool {
        let key = format!("{model_name}:{profile_id}");

        // Check queue
        {
            let queues = self.queues.read().await;
            if let Some(queue) = queues.get(&key) {
                if !queue.is_empty() {
                    return true;
                }
            }
        }

        // Check pending tokens (waiters notified but not yet acquired slot)
        {
            let pending = self.pending_tokens.read().await;
            if let Some(set) = pending.get(&key) {
                if !set.is_empty() {
                    return true;
                }
            }
        }

        false
    }

    fn remove_closed_queue_entries(queue: &mut VecDeque<QueueEntry>) -> usize {
        let before = queue.len();
        queue.retain(|entry| !entry.tx.is_closed());
        before - queue.len()
    }

    async fn pending_token_count(&self, key: &str) -> usize {
        let pending = self.pending_tokens.read().await;
        pending.get(key).map(|set| set.len()).unwrap_or(0)
    }

    async fn available_ready_slots_for_model(&self, model_name: &str, profile_id: &str) -> usize {
        let max_concurrent = self
            .config
            .model_defaults
            .max_concurrent_requests_per_instance;
        let instances = self.instances.read().await;
        let mut available = 0usize;

        for inst_lock in instances.values() {
            let inst = inst_lock.read().await;
            if inst.model_name != model_name || inst.profile_id != profile_id {
                continue;
            }
            if !inst.is_alive() || inst.draining.load(Ordering::Relaxed) {
                continue;
            }
            if *inst.status.lock() != InstanceStatus::Ready {
                continue;
            }

            if max_concurrent == 0 {
                available = available.saturating_add(1);
            } else if inst.in_flight_requests < max_concurrent {
                available = available.saturating_add(max_concurrent - inst.in_flight_requests);
            }
        }

        available
    }

    async fn notify_waiters_for_available_slots(
        &self,
        model_name: &str,
        profile_id: &str,
    ) -> usize {
        let key = format!("{model_name}:{profile_id}");
        let available = self
            .available_ready_slots_for_model(model_name, profile_id)
            .await;
        if available == 0 {
            return 0;
        }

        let pending = self.pending_token_count(&key).await;
        let wake_budget = available.saturating_sub(pending);
        if wake_budget == 0 {
            return 0;
        }

        let mut woken = 0usize;
        for _ in 0..wake_budget {
            if self.notify_queue(model_name, profile_id).await {
                woken += 1;
            } else {
                break;
            }
        }

        woken
    }

    async fn wake_queue_if_admissible(&self, model: &str, profile: &Profile) {
        self.notify_waiters_for_available_slots(model, &profile.id)
            .await;
        let (args, _, _) = build_pre_args(profile);
        let required = self
            .get_memory_estimate(&compute_args_hash(&args), profile)
            .await;
        let can_spawn = {
            let instances = self.instances.read().await;
            self.plan_spawn(
                &instances,
                model,
                profile,
                required,
                AdmissionCheck::QueueRecheck,
            )
            .await
            .is_ok()
        };
        if can_spawn {
            self.notify_queue(model, &profile.id).await;
        }
    }

    /// External GPU users do not emit instance lifecycle events. Recheck
    /// memory-blocked queues on the normal maintenance tick so they cannot
    /// sleep forever after device headroom returns.
    async fn wake_admissible_queues(&self) {
        let keys: Vec<_> = self.queues.read().await.keys().cloned().collect();
        for key in keys {
            let queued = self
                .queues
                .read()
                .await
                .get(&key)
                .is_some_and(|q| !q.is_empty());
            if !queued {
                continue;
            }
            if let Some((model, profile)) = self.resolve_model(&key).await {
                self.wake_queue_if_admissible(&model, &profile).await;
            }
        }
        self.capacity_notify.notify_waiters();
    }

    /// Remove a pending token after waiter successfully acquires slot or times out.
    async fn remove_pending_token(&self, key: &str, token: u64) {
        let mut pending = self.pending_tokens.write().await;
        let mut remove_empty = false;
        if let Some(set) = pending.get_mut(key) {
            if set.remove(&token) {
                self.metrics.dec_pending_tokens();
            }
            remove_empty = set.is_empty();
        }
        if remove_empty {
            pending.remove(key);
        }
    }

    /// The token goes first: a request about to queue behind it either sees it
    /// gone when it rechecks capacity, or is already queued and woken here.
    async fn hand_off_wake(&self, key: &str, token: u64) {
        self.remove_pending_token(key, token).await;
        self.notify_queue_by_key(key).await;
    }

    /// Remove a queued waiter by its preassigned token. This is used on timeout
    /// to avoid dead queue entries consuming per-model or global queue slots.
    async fn remove_queue_entry(&self, key: &str, token: u64) -> bool {
        remove_queue_entry_from(&self.queues, key, token).await
    }

    /// Notify one waiter for a specific model that capacity is available.
    /// Pops waiters from the queue until one successfully receives the notification.
    /// Dropped/closed receivers are skipped. Promotes the queued token to pending
    /// for the notified waiter.
    pub async fn notify_queue(&self, model_name: &str, profile_id: &str) -> bool {
        let key = format!("{model_name}:{profile_id}");
        self.notify_queue_by_key(&key).await
    }

    /// Mark the node draining before waking shutdown, local queue, and capacity waiters.
    pub async fn begin_shutdown_drain(&self) {
        self.draining.store(true, Ordering::Relaxed);
        self.shutdown_notify.notify_waiters();
        self.notify_all_queues().await;
    }

    /// Notify one waiter per model, or every waiter when the node is draining.
    /// Called when overall node capacity frees up (e.g., instance crash, eviction).
    pub async fn notify_all_queues(&self) {
        let keys: Vec<String> = {
            let queues = self.queues.read().await;
            queues.keys().cloned().collect()
        };

        for key in keys {
            while self.notify_queue_by_key(&key).await {
                if !self.draining.load(Ordering::Relaxed) {
                    break;
                }
            }
        }

        // Wake any cluster-aware waiters (route_or_wait callers)
        self.capacity_notify.notify_waiters();
    }

    async fn notify_queue_by_key(&self, key: &str) -> bool {
        loop {
            // LOCK_ORDER: queues (2), then pending_tokens (3) while promoting.
            // The entry is popped only after the last await before the send,
            // so a cancelled caller leaves the waiter in the queue.
            let mut queues = self.queues.write().await;
            let Some(queue) = queues.get_mut(key) else {
                return false;
            };
            let Some(token) = queue.front().map(|entry| entry.token) else {
                return false;
            };
            let permit = self.promote_pending_token(key.to_string(), token).await;
            let entry = queue.pop_front().expect("queues lock is held");
            if queue.is_empty() {
                queues.remove(key);
            }
            drop(queues);

            match entry.tx.send(permit) {
                Ok(()) => {
                    info!(event = "queue_dequeue", model_key = %key, token = entry.token);
                    return true;
                }
                Err(mut returned) => {
                    returned.release().await;
                    // Receiver dropped; try the next queued waiter for this model.
                }
            }
        }
    }

    async fn promote_pending_token(&self, key: String, token: u64) -> PendingQueuePermit {
        {
            // LOCK_ORDER: pending_tokens (3) - the caller may hold queues (2)
            let mut pending = self.pending_tokens.write().await;
            let inserted = pending.entry(key.clone()).or_default().insert(token);
            if inserted {
                self.metrics.inc_pending_tokens();
            }
        }

        PendingQueuePermit {
            key,
            token,
            state: self.clone(),
            released: false,
        }
    }

    // ── Drain Scheduling ─────────────────────────────────────────────────

    /// Check if any queued model needs eviction of this instance's resources.
    /// Returns true if there's a model:profile in `needs_eviction` that belongs
    /// to a different model AND still has a non-empty queue.
    pub async fn has_queued_competitors_needing_eviction(&self, inst_model: &str) -> bool {
        let needs = self.needs_eviction.read().await;
        if needs.is_empty() {
            return false;
        }
        let queues = self.queues.read().await;
        needs.iter().any(|key| {
            let model = key.split(':').next().unwrap_or("");
            model != inst_model && queues.get(key).map(|q| !q.is_empty()).unwrap_or(false)
        })
    }

    /// Check if the given model has pending requests (in queue or pending tokens).
    pub async fn has_pending_for_model(&self, model: &str, profile: &str) -> bool {
        let key = format!("{model}:{profile}");
        let queues = self.queues.read().await;
        let has_queue = queues.get(&key).map(|q| !q.is_empty()).unwrap_or(false);
        if has_queue {
            return true;
        }
        drop(queues);
        let pending = self.pending_tokens.read().await;
        pending.get(&key).map(|s| !s.is_empty()).unwrap_or(false)
    }

    /// Cancel scheduler drains that are no longer needed (competitors were handled by
    /// peers or timed out). Notifies the drained model's queue so its
    /// pending requests can resume being dispatched.
    pub async fn maybe_cancel_drains(&self) {
        let candidates: Vec<(Arc<RwLock<Instance>>, String, String, String)> = {
            let instances = self.instances.read().await;
            let mut candidates = Vec::new();
            for inst_lock in instances.values() {
                let inst = inst_lock.read().await;
                if inst.draining_for_competitor.load(Ordering::Relaxed) {
                    candidates.push((
                        inst_lock.clone(),
                        inst.model_name.clone(),
                        inst.profile_id.clone(),
                        inst.id.clone(),
                    ));
                }
            }
            candidates
        };

        for (inst_lock, model_name, profile_id, instance_id) in candidates {
            if self
                .has_queued_competitors_needing_eviction(&model_name)
                .await
            {
                continue;
            }

            let inst = inst_lock.write().await;
            if inst.id != instance_id
                || inst.model_name != model_name
                || inst.profile_id != profile_id
                || !inst.draining_for_competitor.load(Ordering::Relaxed)
            {
                continue;
            }
            inst.draining
                .store(false, std::sync::atomic::Ordering::Relaxed);
            inst.draining_for_competitor.store(false, Ordering::Relaxed);
            info!(
                event = "drain_cancelled",
                model = %model_name,
                profile = %profile_id,
                instance_id = %instance_id,
                "Drain cancelled — no more competitors needing eviction"
            );
            drop(inst);
            self.notify_queue(&model_name, &profile_id).await;
        }
    }

    /// Write the metrics snapshot to `metrics_path` (atomic write-then-rename).
    /// Called by the periodic background loop and immediately after events
    /// whose data would otherwise be lost to a restart inside the persistence
    /// interval (e.g. newly recorded parsed model params).
    pub async fn persist_metrics_snapshot(&self) {
        let _guard = self.metrics_persist_lock.lock().await;
        let version = self.build_manager.get_version().await;
        let build_status = self.build_manager.build_status();
        let snapshot = self
            .metrics
            .snapshot(
                self.config.node_id.clone(),
                version,
                Some(build_status),
                self.started_at_unix,
            )
            .await;
        let path = std::path::Path::new(&self.config.metrics_path);
        if let Ok(json) = serde_json::to_string_pretty(&snapshot) {
            // Atomic write: write to temp file then rename
            let tmp_path = path.with_extension("tmp");
            if tokio::fs::write(&tmp_path, json).await.is_ok() {
                if let Err(e) = tokio::fs::rename(&tmp_path, path).await {
                    tracing::warn!(
                        "Failed to rename metrics file: {}. Metrics file may be stale.",
                        e
                    );
                }
            }
        }
    }

    pub async fn run_background_tasks(self: Arc<Self>) {
        info!("Starting background tasks loop");
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;

            // Memory sampling: update learned memory with peak values
            self.sample_all_instance_memory().await;
            let _ = self.calculate_resource_snapshot().await;

            // Eviction
            if let Err(e) = self.check_idle_instances().await {
                error!("Error in eviction loop: {}", e);
            }
            self.wake_admissible_queues().await;

            // Metrics Persistence
            self.persist_metrics_snapshot().await;
        }
    }

    /// Sample memory for all running instances and update learned values.
    async fn sample_all_instance_memory(&self) {
        let instances = self.instances.read().await;
        for inst_lock in instances.values() {
            let inst = inst_lock.read().await;
            if !inst.is_ready() {
                continue;
            }
            if let Some(pid) = inst.get_pid() {
                let (vram, sysmem) = self.memory_sampler.sample(pid);
                if vram > 0 || sysmem > 0 {
                    let hash_metrics = self.metrics.get_hash_metrics(&inst.args_hash).await;
                    hash_metrics.observe_memory(vram, sysmem);
                }
            }
        }
    }

    async fn check_idle_instances(&self) -> Result<()> {
        enum EvictionReason {
            /// Idle past `idle_timeout_seconds`; carries the `last_activity`
            /// observed in pass 1 so pass 2 backs off if fresh work ran.
            Idle(Instant),
            /// Profile removed from or changed in the current cookbook.
            Orphaned,
            Crashed,
            /// Instance was draining (e.g., after binary swap) and has no in-flight requests.
            Drained,
        }

        // 1. Identify victims (Read Lock)
        let instances_map = self.instances.read().await;
        let mut to_evict: Vec<(String, Arc<RwLock<Instance>>, EvictionReason)> = Vec::new();

        for (id, inst_lock) in instances_map.iter() {
            let inst = inst_lock.read().await;
            if !inst.is_alive() {
                to_evict.push((id.clone(), inst_lock.clone(), EvictionReason::Crashed));
                continue;
            }

            // Draining instances with no in-flight requests should be terminated immediately
            // (no idle timeout wait). This handles binary-swap draining.
            if inst.draining.load(std::sync::atomic::Ordering::Relaxed)
                && inst.in_flight_requests == 0
            {
                to_evict.push((id.clone(), inst_lock.clone(), EvictionReason::Drained));
                continue;
            }

            if inst.in_flight_requests == 0 {
                // Defense-in-depth against orphaned instances: if the profile
                // no longer resolves in the cookbook, or its args_hash has
                // drifted from the current cookbook, drain immediately rather
                // than waiting for an idle_timeout that was tied to the old
                // profile. The normal reconcile path in `reload_cookbook` also
                // marks these as `draining`; this branch catches any race or
                // instances spawned by paths that bypass reload reconciliation.
                let reason = match self
                    .resolve_model(&format!("{}:{}", inst.model_name, inst.profile_id))
                    .await
                {
                    None => Some(EvictionReason::Orphaned),
                    Some((_, profile)) => {
                        use crate::node_state::model_index::build_pre_args;
                        let (pre_args, _, _) = build_pre_args(&profile);
                        let new_hash = compute_args_hash(&pre_args);
                        if new_hash != inst.args_hash {
                            Some(EvictionReason::Orphaned)
                        } else if inst.is_ready()
                            && inst.last_activity.elapsed().as_secs() > profile.idle_timeout_seconds
                        {
                            Some(EvictionReason::Idle(inst.last_activity))
                        } else {
                            None
                        }
                    }
                };

                if let Some(reason) = reason {
                    to_evict.push((id.clone(), inst_lock.clone(), reason));
                }
            }
        }
        drop(instances_map);

        if to_evict.is_empty() {
            return Ok(());
        }

        // 2. Remove and Stop (Write Lock + Non-blocking Stop)
        let mut instances_map = self.instances.clone().write_owned().await;
        let mut confirmed_victims = Vec::new();

        for (id, inst_lock, reason) in to_evict {
            // Re-verify status under write lock to avoid race with new requests
            if let Some(current_lock) = instances_map.get(&id) {
                // We must check if it is still idle.
                // It is safe to acquire inner read lock while holding outer write lock.
                let inst = current_lock.read().await;
                let still_eligible = match reason {
                    EvictionReason::Crashed => true,
                    EvictionReason::Idle(sampled_last_activity) => {
                        inst.in_flight_requests == 0
                            && inst.is_ready()
                            && inst.last_activity == sampled_last_activity
                    }
                    EvictionReason::Orphaned => inst.in_flight_requests == 0,
                    EvictionReason::Drained => {
                        inst.draining.load(std::sync::atomic::Ordering::Relaxed)
                            && inst.in_flight_requests == 0
                    }
                };

                if still_eligible {
                    confirmed_victims.push((id.clone(), inst_lock.clone(), reason));
                } else {
                    info!(
                        "Instance {} became active or recovered during eviction check; skipping",
                        id
                    );
                }
            }
        }

        if !confirmed_victims.is_empty() {
            let removed = confirmed_victims
                .into_iter()
                .filter_map(|(id, _, reason)| {
                    let reason = match reason {
                        EvictionReason::Idle(_) | EvictionReason::Orphaned => "idle",
                        EvictionReason::Crashed => "error",
                        EvictionReason::Drained => "drained",
                    };
                    instances_map.remove(&id).map(|inst| (inst, reason))
                })
                .collect();
            let _ = self.retire_instances(instances_map, removed, false).await;
        }

        Ok(())
    }

    /// Detect and stop local instances that are wedged: holding a request slot
    /// while flat at ~0% CPU and ~0% GPU. Such an instance can never finish the
    /// request, so its slot stays pinned forever — stalling graceful drain and
    /// blocking idle eviction. Stopping the process makes the stuck upstream
    /// call error out, releasing the slot through the normal request-cleanup
    /// path (exactly the effect of an operator killing the PID by hand).
    ///
    /// Runs as a background task only when `wedge_detector.enabled`; it is out
    /// of the request hot path entirely, sampling instance activity on its own
    /// interval and acting only after a sustained no-activity window.
    pub async fn detect_and_kill_wedged_instances(&self) {
        // 1. Snapshot Ready, in-flight, local instances and their pids. A still-
        //    loading instance is excluded so a slow model load is never mistaken
        //    for a wedge; an instance with no slot held cannot be wedged.
        let candidates: Vec<(String, u32, usize, usize, Instant)> = {
            let instances = self.instances.read().await;
            let mut v = Vec::new();
            for (id, inst_lock) in instances.iter() {
                let inst = inst_lock.read().await;
                if inst.in_flight_requests == 0 || !inst.is_ready() {
                    continue;
                }
                if let Some(pid) = inst.get_pid() {
                    // last_activity is set on each new slot assignment, so it
                    // identifies the work that is wedging — captured here to
                    // re-verify the same request still holds the slot at kill.
                    v.push((
                        id.clone(),
                        pid,
                        inst.in_flight_requests,
                        inst.streams_awaiting_downstream.load(Ordering::Relaxed),
                        inst.last_activity,
                    ));
                }
            }
            v
        };

        let gpu_present = self.memory_sampler.has_gpu();

        // 2. Sample activity for the candidate pids with no locks held: CPU is a
        //    per-pid /proc read; GPU is a single NVML sweep covering all pids.
        let cpu_now: HashMap<String, Option<u64>> = candidates
            .iter()
            .map(|(id, pid, _, _, _)| (id.clone(), self.memory_sampler.sample_cpu_busy_ticks(*pid)))
            .collect();
        let prev_gpu_ts = self.wedge_state.lock().unwrap().gpu_last_seen_ts;
        let (gpu_util, gpu_new_ts, gpu_usable) =
            self.memory_sampler.sample_process_gpu_sm_util(prev_gpu_ts);
        if gpu_present && !gpu_usable && !candidates.is_empty() {
            tracing::debug!(
                "Wedge detector: per-process GPU utilization unavailable this tick; \
                 not treating idle CPU alone as wedged on this GPU node"
            );
        }

        let ticks_per_sec = procfs::ticks_per_second();
        let window = Duration::from_millis(self.config.wedge_detector.window_ms);
        let now = Instant::now();

        // 3. Decide per instance under the leaf lock; collect confirmed kills
        //    along with last_activity observed this tick (for a TOCTOU recheck
        //    that the same request still holds the slot).
        let mut to_kill: Vec<(String, u32, Duration, Instant)> = Vec::new();
        {
            let mut state = self.wedge_state.lock().unwrap();

            if let Some(ts) = gpu_new_ts {
                state.gpu_last_seen_ts = Some(ts);
            }
            if gpu_util.values().any(|&u| u > GPU_EPS_UTIL) {
                // A busy process surfaced: positive proof per-process GPU util
                // works on this node, so an absent reading can mean "idle GPU".
                state.gpu_util_trusted = true;
            }
            // Trust an *absent* GPU reading as "idle GPU" only when the signal
            // has proven itself (latch) AND this tick's sweep was usable. A
            // degraded driver (a device returning NotSupported/GpuLost) would
            // otherwise make a CPU-idle but GPU-busy decode read as wedged.
            let gpu_util_trusted = state.gpu_util_trusted && gpu_usable;

            // Prune bookkeeping for instances no longer holding a slot.
            let live: HashSet<&String> = candidates.iter().map(|(id, _, _, _, _)| id).collect();
            state.per_instance.retain(|id, _| live.contains(id));

            for (id, pid, in_flight, awaiting_downstream, last_activity) in &candidates {
                let busy_now = cpu_now.get(id).copied().flatten();

                // CPU rate against the previous sample for this exact pid.
                let cpu_busy = match (state.per_instance.get(id), busy_now) {
                    (Some(prev), Some(busy)) if prev.pid == *pid => {
                        let interval = now.duration_since(prev.prev_sample_at).as_secs_f64();
                        Some(cpu_busy_cores(
                            busy,
                            prev.prev_busy_ticks,
                            ticks_per_sec,
                            interval,
                        ))
                    }
                    // First observation, respawn (pid changed), or unreadable
                    // CPU: no usable delta this tick.
                    _ => None,
                };

                let verdict = evaluate_wedge(&WedgeInputs {
                    in_flight: *in_flight,
                    awaiting_downstream: *awaiting_downstream,
                    cpu_busy_cores: cpu_busy,
                    // On a degraded sweep, suppress per-pid readings entirely: a
                    // Some(low) from a working device could otherwise mask a busy
                    // process on a device whose query failed (multi-GPU node).
                    gpu_sm_util: if gpu_usable {
                        gpu_util.get(pid).copied()
                    } else {
                        None
                    },
                    gpu_present,
                    cpu_only: self.config.wedge_detector.cpu_only,
                    gpu_util_trusted,
                    cpu_eps_cores: CPU_EPS_CORES,
                    gpu_eps_util: GPU_EPS_UTIL,
                });

                let st = state
                    .per_instance
                    .entry(id.clone())
                    .or_insert(InstanceWedgeState {
                        pid: *pid,
                        prev_busy_ticks: busy_now.unwrap_or(0),
                        prev_sample_at: now,
                        wedged_since: None,
                    });
                // Reset on respawn so a recycled pid never reuses a stale delta.
                if st.pid != *pid {
                    st.pid = *pid;
                    st.wedged_since = None;
                }

                match verdict {
                    WedgeVerdict::WedgedThisTick => {
                        let since = *st.wedged_since.get_or_insert(now);
                        let wedged_for = now.duration_since(since);
                        if wedged_for >= window {
                            to_kill.push((id.clone(), *pid, wedged_for, *last_activity));
                        }
                    }
                    WedgeVerdict::NotWedged => {
                        st.wedged_since = None;
                    }
                }

                // Advance the CPU baseline for the next tick.
                if let Some(busy) = busy_now {
                    st.prev_busy_ticks = busy;
                    st.prev_sample_at = now;
                }
            }
        }

        // 4. Stop the confirmed-wedged instances (escalates to the write lock).
        for (id, pid, wedged_for, sampled_last_activity) in to_kill {
            self.kill_wedged_instance(&id, pid, wedged_for, sampled_last_activity)
                .await;
        }
    }

    /// Stop one wedged instance, mirroring the confirmed-victim teardown in
    /// `check_idle_instances`: re-verify under the write lock (it may have
    /// recovered or respawned since the sample), remove it from the map,
    /// stop the process, release its port, and wake any queued waiters.
    async fn kill_wedged_instance(
        &self,
        id: &str,
        expected_pid: u32,
        wedged_for: Duration,
        sampled_last_activity: Instant,
    ) {
        let retirement = {
            let mut instances = self.instances.clone().write_owned().await;
            let Some(inst_lock) = instances.get(id).cloned() else {
                return; // already gone
            };
            // Re-verify under the write lock: still the same process, still
            // holding a slot that is not waiting on its client, and the same
            // request is still on it. `last_activity` is stamped on every new
            // slot assignment, so if it advanced, the wedged request was
            // released and fresh work took the instance (even if the slot count
            // is unchanged) — its work is not described by the stale wedge
            // verdict, so back off and let the next cycle re-confirm.
            let inst = inst_lock.read().await;
            let still_wedged = inst.in_flight_requests
                > inst.streams_awaiting_downstream.load(Ordering::Relaxed)
                && inst.get_pid() == Some(expected_pid)
                && inst.last_activity == sampled_last_activity;
            if !still_wedged {
                info!(
                    instance_id = %id,
                    "Wedged instance recovered, respawned, took new work, or began waiting on its client before kill; skipping"
                );
                return;
            }
            warn!(
                event = "instance_wedged",
                instance_id = %id,
                model = %inst.model_name,
                profile = %inst.profile_id,
                pid = expected_pid,
                wedged_for_secs = wedged_for.as_secs(),
                "Stopping wedged instance: held a request slot with no CPU or GPU activity"
            );
            drop(inst);
            self.metrics
                .wedged_instances_killed_total
                .fetch_add(1, Ordering::Relaxed);
            instances.remove(id);
            self.retire_instances(instances, vec![(inst_lock, "wedged")], false)
        };
        let _ = retirement.await;
    }

    pub async fn shutdown_all_instances(&self) {
        info!("Shutting down all instances...");
        let mut instances_map = self.instances.write().await;
        let instances: Vec<_> = instances_map.drain().map(|(_, inst)| inst).collect();
        drop(instances_map);

        futures::future::join_all(instances.into_iter().map(|inst_lock| async move {
            let port = {
                let inst = inst_lock.read().await;
                self.stop_and_cleanup_instance(&inst, "manual").await;
                inst.port
            };
            self.release_port(port).await;
        }))
        .await;
        info!("All instances shut down.");
    }

    /// Immediately `SIGKILL` every running or tearing-down child instance.
    ///
    /// Used on a second shutdown signal so forced exit never leaves child
    /// processes orphaned on PID 1 holding VRAM or ports.
    pub async fn force_kill_all_instances(&self) {
        info!("Force-killing all instances...");

        // Send SIGKILL synchronously to every PID still held by a reservation
        // (which covers both active instances and children already transferred
        // to a graceful reaper during an in-progress shutdown or eviction).
        #[cfg(unix)]
        for commitment in self.spawn_reservations.snapshot().entries.values() {
            if let Some(pid) = commitment.pid {
                let _ = nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(pid as i32),
                    nix::sys::signal::Signal::SIGKILL,
                );
            }
        }

        let instances: Vec<_> = {
            let mut instances_map = self.instances.write().await;
            instances_map.drain().map(|(_, inst)| inst).collect()
        };

        futures::future::join_all(instances.into_iter().map(|inst_lock| async move {
            let inst = inst_lock.read().await;
            if let Err(e) = inst.force_stop().await {
                error!("Failed to force-kill instance {}: {}", inst.id, e);
            }
        }))
        .await;

        // Give any in-flight reapers a brief bounded window to observe the
        // SIGKILL exit and clear their reservations before process exit.
        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while self
            .spawn_reservations
            .snapshot()
            .entries
            .values()
            .any(|entry| entry.pid.is_some())
            && Instant::now() < wait_deadline
        {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    pub async fn is_idle(&self) -> bool {
        // Check current requests
        if self.metrics.current_requests.load(Ordering::Relaxed) > 0 {
            return false;
        }

        // Check queues
        let queues = self.queues.read().await;
        for queue in queues.values() {
            if !queue.is_empty() {
                return false;
            }
        }
        true
    }
}

/// Whether `peer` advertises `model_name:profile_id`. Like local model
/// resolution, the match ignores case. A peer advertises a model's `default`
/// profile by the bare model name.
fn peer_supports_profile(peer: &PeerState, model_name: &str, profile_id: &str) -> bool {
    let requested = format!("{model_name}:{profile_id}");
    peer.supported_models.iter().any(|entry| {
        entry.eq_ignore_ascii_case(&requested)
            || (entry.eq_ignore_ascii_case(model_name)
                && profile_id.eq_ignore_ascii_case("default"))
    })
}

/// Calculate routing score for a node. Lower score = better choice.
///
/// Score formula:
///   score = load_score + cold_start_cost - performance_bonus
///
/// Where:
/// - load_score = (queue_length × 50) + (effective_current_requests × 50)
/// - cold_start_cost depends on whether model is loaded and memory availability
/// - performance_bonus = min(tps, 200) × 5 + (remaining_slots × 50)
///
/// `effective_current_requests` is the caller-adjusted in-flight count. For
/// peers, it's `peer.current_requests + local_pending_forwards_to_peer` so
/// bursts get reflected instantly instead of waiting for gossip. For self,
/// it's `current_requests - sum_of_local_pending_forwards` so forwarded
/// requests (which don't use local GPU) don't inflate self's load score.
fn calculate_node_score(
    peer: &PeerState,
    model_key: &str,
    local_memory_estimate: (u64, u64),
    effective_current_requests: u64,
) -> f64 {
    let stats = peer.model_stats.get(model_key);

    // Extract model statistics (TPS, memory requirements, instance count)
    let tps = stats.map(|s| s.tps).unwrap_or(0.0);
    let (vram_required, sysmem_required) = stats
        .map(|s| (s.vram_mb, s.sysmem_mb))
        .filter(|(v, s)| *v > 0 || *s > 0)
        .unwrap_or(local_memory_estimate);
    let model_instance_count = stats.map(|s| s.instance_count).unwrap_or(0);

    // Check if model is already loaded
    let model_loaded = peer.loaded_models.iter().any(|m| m == model_key);

    // Calculate base load score (penalizes busy nodes)
    // Per-request penalty increased from 10 to 50 so that 1 busy instance
    // on a warm node makes cold-starting on an idle node more attractive.
    let load_score =
        (peer.total_queue_length as f64 * 50.0) + (effective_current_requests as f64 * 50.0);

    // Calculate cold start cost
    let cold_start_cost = if model_loaded {
        // Model already loaded - no cold start cost
        // But check if we have room for more instances (for load balancing)
        if model_instance_count > 0 {
            0.0
        } else {
            // Model is in loaded_models but instance_count is 0 (shouldn't happen, but handle it)
            0.0
        }
    } else {
        // Model not loaded - need to spawn a new instance
        calculate_cold_start_cost(peer, vram_required, sysmem_required)
    };

    // Calculate performance bonus
    // TPS bonus: capped at 1000 (200 TPS × 5)
    let tps_bonus = tps.min(200.0) * 5.0;

    // Headroom bonus: reward nodes with room for more instances
    let remaining_slots = peer.max_instances.saturating_sub(peer.active_instances);
    let headroom_bonus = (remaining_slots as f64).min(4.0) * 50.0; // Cap at 200 (4 slots × 50)

    // Final score (lower is better)
    load_score + cold_start_cost - tps_bonus - headroom_bonus
}

/// Calculate the cold start cost for spawning a model on a node.
///
/// Returns:
/// - 30 if model fits without eviction (just cold start latency)
/// - 500 + (eviction_count × 200) if eviction is needed
/// - 10000 if model can't fit even with full eviction
fn calculate_cold_start_cost(peer: &PeerState, vram_required: u64, sysmem_required: u64) -> f64 {
    // Cold start penalty reduced from 200 to 30 to favor spawning on idle nodes
    // over queueing behind busy instances on warm nodes.
    const COLD_START_PENALTY: f64 = 30.0;
    const EVICTION_BASE_PENALTY: f64 = 500.0;
    const EVICTION_PER_INSTANCE: f64 = 200.0;
    const CANNOT_FIT_PENALTY: f64 = 10000.0;

    // If memory requirements are unknown (0), assume model fits (optimistic)
    if vram_required == 0 && sysmem_required == 0 {
        return COLD_START_PENALTY;
    }

    // Check if model fits with current available memory
    let fits_vram = vram_required == 0 || peer.available_vram >= vram_required;
    let fits_sysmem = sysmem_required == 0 || peer.available_sysmem >= sysmem_required;

    if fits_vram && fits_sysmem {
        // Model fits without eviction
        return COLD_START_PENALTY;
    }

    // Model doesn't fit - estimate eviction cost
    // We need to estimate how many instances would need to be evicted

    // If max capacity isn't enough, model can't fit. Eviction can't free VRAM
    // held by other processes.
    let evictable_max_vram = peer.max_vram.saturating_sub(peer.external_vram_mb);
    let total_vram_ok = vram_required == 0 || evictable_max_vram >= vram_required;
    let total_sysmem_ok = sysmem_required == 0 || peer.max_sysmem >= sysmem_required;

    if !total_vram_ok || !total_sysmem_ok {
        // Model can never fit on this node
        return CANNOT_FIT_PENALTY;
    }

    // Estimate eviction count based on memory deficit
    let vram_deficit = vram_required.saturating_sub(peer.available_vram);
    let sysmem_deficit = sysmem_required.saturating_sub(peer.available_sysmem);

    // Rough estimate: assume each instance uses avg memory
    // avg_vram_per_instance = (evictable_max_vram - available_vram) / active_instances
    let eviction_count = if peer.active_instances == 0 {
        // No instances to evict, but somehow memory is insufficient
        // This shouldn't happen, but handle it conservatively
        1
    } else {
        let used_vram = evictable_max_vram.saturating_sub(peer.available_vram);
        let used_sysmem = peer.max_sysmem.saturating_sub(peer.available_sysmem);

        let avg_vram = if used_vram > 0 {
            used_vram / peer.active_instances as u64
        } else {
            1 // Avoid division issues
        };
        let avg_sysmem = if used_sysmem > 0 {
            used_sysmem / peer.active_instances as u64
        } else {
            1
        };

        // How many instances to evict to free enough memory?
        let vram_evictions = if avg_vram > 0 && vram_deficit > 0 {
            vram_deficit.div_ceil(avg_vram)
        } else {
            0
        };
        let sysmem_evictions = if avg_sysmem > 0 && sysmem_deficit > 0 {
            sysmem_deficit.div_ceil(avg_sysmem)
        } else {
            0
        };

        vram_evictions.max(sysmem_evictions).max(1) as usize
    };

    // Cap eviction count at active_instances
    let eviction_count = eviction_count.min(peer.active_instances);

    EVICTION_BASE_PENALTY + (eviction_count as f64 * EVICTION_PER_INSTANCE)
}

/// Get effective queue timeout. Returns None for infinite wait (when configured value is 0).
fn effective_queue_timeout(profile: &Profile, defaults: &ModelDefaults) -> Option<Duration> {
    let ms = profile
        .max_wait_in_queue_ms
        .unwrap_or(defaults.max_wait_in_queue_ms);
    if ms == 0 {
        None // 0 = infinite wait
    } else {
        Some(Duration::from_millis(ms))
    }
}

/// Legacy helper for tests - returns ms value (1 if infinite)
#[cfg(test)]
fn effective_queue_timeout_ms(profile: &Profile, defaults: &ModelDefaults) -> u64 {
    effective_queue_timeout(profile, defaults)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(1) // For test compatibility
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build_manager::BuildManager;
    use crate::config::{ClusterConfig, HttpConfig, LlamaCppConfig, Model, ModelDefaults};
    use crate::memory_sampler::{GpuDeviceMemory, GpuMemorySnapshot};

    fn sample_peer(supported: Vec<&str>) -> PeerState {
        PeerState {
            node_id: "peer-a".into(),
            address: "http://peer-a".into(),
            address_from_source: false,
            version: "0.1.0".into(),
            llama_cpp_version: "unknown".into(),
            last_seen: 0,
            started_at_unix: 0,
            gossip_epoch: 0,
            gossip_seq: 0,
            supported_models: supported.into_iter().map(|s| s.to_string()).collect(),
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
            model_stats: HashMap::new(),
            ready: true,
            loaded_models: vec![],
        }
    }

    #[test]
    fn peer_matches_explicit_profile_entry() {
        let peer = sample_peer(vec!["gpt:fast"]);
        assert!(peer_supports_profile(&peer, "gpt", "fast"));
        assert!(!peer_supports_profile(&peer, "gpt", "default"));
    }

    #[test]
    fn peer_matches_default_profile_with_base_name() {
        let peer = sample_peer(vec!["gpt"]);
        assert!(peer_supports_profile(&peer, "gpt", "default"));
        assert!(!peer_supports_profile(&peer, "gpt", "quality"));
    }

    #[test]
    fn peer_profile_match_ignores_case() {
        // Local resolution accepts `GPT:DEFAULT` for the `default` profile, so
        // a peer advertising it by the bare name must match too.
        let peer = sample_peer(vec!["gpt", "gpt:fast"]);
        assert!(peer_supports_profile(&peer, "GPT", "DEFAULT"));
        assert!(peer_supports_profile(&peer, "gpt", "Default"));
        assert!(peer_supports_profile(&peer, "Gpt", "FAST"));
        assert!(!peer_supports_profile(&peer, "gpt", "quality"));
    }

    #[test]
    fn peer_rejects_missing_profile() {
        let peer = sample_peer(vec!["other:fast"]);
        assert!(!peer_supports_profile(&peer, "gpt", "fast"));
    }

    pub(super) fn sample_profile() -> Profile {
        Profile {
            id: "default".into(),
            description: None,
            enabled: true,
            model_path: Some("/tmp/model.gguf".into()),
            hf_repo: None,
            hf_file: None,
            idle_timeout_seconds: 0,
            max_instances: Some(1),
            llama_server_args: Vec::new(),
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

    fn sample_defaults() -> ModelDefaults {
        ModelDefaults {
            max_concurrent_requests_per_instance: 1,
            max_queue_size_per_model: 1,
            max_instances_per_model: 1,
            max_wait_in_queue_ms: 500,
            max_request_duration_ms: 300_000,
            min_eviction_tenure_secs: 15,
        }
    }

    pub(super) fn attach_live_test_child(inst: &Instance) {
        let child = tokio::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("spawn sleep test child");
        *inst.child.lock() = Some(child);
    }

    pub(super) fn gpu_snapshot(used_mb: u64, total_mb: u64) -> GpuMemorySnapshot {
        GpuMemorySnapshot {
            used_mb,
            free_mb: total_mb.saturating_sub(used_mb),
            total_mb,
            devices: vec![GpuDeviceMemory {
                index: 0,
                used_mb,
                free_mb: total_mb.saturating_sub(used_mb),
                total_mb,
            }],
        }
    }

    #[test]
    fn resource_snapshot_includes_external_vram() {
        let snapshot =
            ResourceSnapshot::from_samples(6000, 1200, Some(gpu_snapshot(10_000, 24_000)), 2);

        assert_eq!(snapshot.llamesh_vram_mb, 6000);
        assert_eq!(snapshot.external_vram_mb, 4000);
        assert_eq!(snapshot.effective_vram_mb, 10_000);
        assert_eq!(snapshot.effective_sysmem_mb, 1200);
        assert!(snapshot.gpu_telemetry_available);
        assert_eq!(snapshot.active_instances, 2);
    }

    #[test]
    fn resource_snapshot_keeps_tracked_peak_when_device_sample_is_lower() {
        let snapshot =
            ResourceSnapshot::from_samples(6000, 1200, Some(gpu_snapshot(5000, 24_000)), 1);

        assert_eq!(snapshot.external_vram_mb, 0);
        assert_eq!(snapshot.effective_vram_mb, 6000);
    }

    #[test]
    fn queue_timeout_uses_profile_override() {
        let mut profile = sample_profile();
        profile.max_wait_in_queue_ms = Some(1234);
        let defaults = sample_defaults();

        assert_eq!(effective_queue_timeout_ms(&profile, &defaults), 1234);
    }

    #[test]
    fn queue_timeout_falls_back_to_defaults() {
        let profile = sample_profile();
        let mut defaults = sample_defaults();
        defaults.max_wait_in_queue_ms = 42;

        assert_eq!(effective_queue_timeout_ms(&profile, &defaults), 42);
    }

    #[test]
    fn queue_timeout_clamps_to_minimum_millisecond() {
        let profile = sample_profile();
        let mut defaults = sample_defaults();
        defaults.max_wait_in_queue_ms = 0;

        assert_eq!(effective_queue_timeout_ms(&profile, &defaults), 1);
    }

    // --- Integration-like test for dynamic peer discovery ---

    pub(super) fn minimal_node_config() -> NodeConfig {
        NodeConfig {
            node_id: "node-local".to_string(),
            listen_addr: "0.0.0.0:8080".to_string(),
            public_url: None,
            max_vram_mb: 1024,
            max_sysmem_mb: 1024,
            max_instances_per_node: 10,
            metrics_path: "./metrics.json".to_string(),
            default_model: "test".to_string(),
            model_defaults: sample_defaults(),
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
                peers: vec![], // Start with NO peers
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

    async fn exclusion_test_state(cookbook: Cookbook) -> NodeState {
        let mut config = minimal_node_config();
        // Existing executable establishes local eligibility without spawning it.
        config.llama_cpp.binary_path = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        config.cluster.circuit_breaker.failure_threshold = 1;
        let build_manager = BuildManager::new(config.llama_cpp.clone());
        NodeState::new(config, cookbook, build_manager)
            .await
            .unwrap()
    }

    fn fresh_selection_peer(id: &str) -> PeerState {
        let mut peer = sample_peer(vec!["remote-model:default"]);
        peer.node_id = id.to_owned();
        peer.last_seen = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        peer
    }

    #[tokio::test]
    async fn peer_selectors_exclude_multiple_peers_before_ranking() {
        let state = exclusion_test_state(Cookbook { models: vec![] }).await;
        let mut first = fresh_selection_peer("drained-a");
        first.loaded_models = vec!["remote-model:default".into()];
        let mut second = fresh_selection_peer("drained-b");
        second.loaded_models = first.loaded_models.clone();
        let mut remaining = fresh_selection_peer("remaining");
        remaining.total_queue_length = 100;
        remaining.current_requests = 100;
        {
            let mut peers = state.peers.write().await;
            for peer in [first, second, remaining] {
                peers.insert(peer.node_id.clone(), peer);
            }
        }
        let mut excluded = HashSet::from(["drained-a".into(), "drained-b".into()]);
        let profile = sample_profile();
        for prefer_local in [false, true] {
            assert_eq!(
                state
                    .find_peer_for_model("remote-model", &excluded)
                    .await
                    .unwrap()
                    .node_id,
                "remaining"
            );
            assert_eq!(
                state
                    .select_best_node("remote-model", &profile, prefer_local, &excluded)
                    .await
                    .unwrap()
                    .node_id,
                "remaining"
            );
        }
        excluded.insert("remaining".into());
        assert!(state
            .find_peer_for_model("remote-model", &excluded)
            .await
            .is_none());
        assert!(state
            .select_best_node("remote-model", &profile, false, &excluded)
            .await
            .is_none());
        // Fresh readiness information cannot override this request's exclusions.
        state
            .peers
            .write()
            .await
            .insert("drained-a".into(), fresh_selection_peer("drained-a"));
        assert!(state
            .find_peer_for_model("remote-model", &excluded)
            .await
            .is_none());
        assert!(state
            .select_best_node("remote-model", &profile, false, &excluded)
            .await
            .is_none());
    }

    #[tokio::test]
    async fn peer_selectors_keep_readiness_staleness_model_and_circuit_filters() {
        let state = exclusion_test_state(Cookbook { models: vec![] }).await;
        let mut stale = fresh_selection_peer("stale");
        stale.last_seen = 0;
        let mut unready = fresh_selection_peer("unready");
        unready.ready = false;
        let mut wrong_model = fresh_selection_peer("wrong-model");
        wrong_model.supported_models = vec!["other-model".into()];
        let open = fresh_selection_peer("open-circuit");
        state
            .circuit_breaker
            .record_failure("open-circuit", None)
            .await;
        assert!(!state.circuit_breaker.should_allow_sync("open-circuit"));
        {
            let mut peers = state.peers.write().await;
            for peer in [
                stale,
                unready,
                wrong_model,
                open,
                fresh_selection_peer("eligible"),
            ] {
                peers.insert(peer.node_id.clone(), peer);
            }
        }
        let excluded = HashSet::new();
        assert_eq!(
            state
                .find_peer_for_model("remote-model", &excluded)
                .await
                .unwrap()
                .node_id,
            "eligible"
        );
        assert_eq!(
            state
                .select_best_node("remote-model", &sample_profile(), false, &excluded)
                .await
                .unwrap()
                .node_id,
            "eligible"
        );
        // Removing the valid candidate exposes all filters; no invalid peer can win.
        state.peers.write().await.remove("eligible");
        assert!(state
            .find_peer_for_model("remote-model", &excluded)
            .await
            .is_none());
        assert!(state
            .select_best_node("remote-model", &sample_profile(), false, &excluded)
            .await
            .is_none());
    }

    #[tokio::test]
    async fn peer_exclusions_do_not_suppress_eligible_local_self() {
        let state = exclusion_test_state(Cookbook {
            models: vec![Model {
                name: "remote-model".into(),
                description: None,
                enabled: true,
                profiles: vec![sample_profile()],
            }],
        })
        .await;
        assert!(state.can_serve_locally());
        let excluded = HashSet::from([
            "drained-a".into(),
            "drained-b".into(),
            state.config.node_id.clone(),
        ]);
        for prefer_local in [false, true] {
            assert_eq!(
                state
                    .select_best_node("remote-model", &sample_profile(), prefer_local, &excluded)
                    .await
                    .unwrap()
                    .node_id,
                state.config.node_id
            );
        }
    }

    #[tokio::test]
    async fn select_best_node_picks_dynamic_peer() {
        let config = minimal_node_config();
        let cookbook = Cookbook { models: vec![] };
        let build_manager = BuildManager::new(config.llama_cpp.clone());

        let state = NodeState::new(config, cookbook, build_manager)
            .await
            .unwrap();

        // 1. Initially no peers, and local cookbook is empty.
        let profile = sample_profile();
        let result = state
            .select_best_node("remote-model", &profile, false, &HashSet::new())
            .await;
        // Should be None because we don't support it and we have no peers.
        assert!(result.is_none());

        // 2. Simulate discovering a peer via gossip
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        let peer = PeerState {
            node_id: "remote-peer".into(),
            address: "http://remote-peer".into(),
            address_from_source: false,
            version: "0.1.0".into(),
            llama_cpp_version: "unknown".into(),
            last_seen: now, // Recent
            started_at_unix: 0,
            gossip_epoch: 0,
            gossip_seq: 0,
            supported_models: vec!["remote-model:default".into()], // Supports our model
            active_instances: 0,
            max_instances: 10,
            current_requests: 0,
            available_vram: 10000,
            available_sysmem: 10000,
            llamesh_vram_mb: 0,
            llamesh_sysmem_mb: 0,
            external_vram_mb: 0,
            device_vram_used_mb: 0,
            device_vram_total_mb: 0,
            gpu_telemetry_available: false,
            max_vram: 16000,
            max_sysmem: 64000,
            total_queue_length: 0,
            model_stats: HashMap::new(),
            ready: true,
            loaded_models: vec![],
        };

        {
            let mut peers_lock = state.peers.write().await;
            peers_lock.insert(peer.node_id.clone(), peer);
        }

        // 3. Now select_best_node should find the peer
        let result = state
            .select_best_node("remote-model", &profile, false, &HashSet::new())
            .await;
        assert!(result.is_some());
        let picked = result.unwrap();
        assert_eq!(picked.node_id, "remote-peer");
    }

    #[tokio::test]
    async fn notify_queue_promotes_preassigned_queue_token() {
        let mut config = minimal_node_config();
        config.cluster.enabled = false;
        let build_manager = BuildManager::new(config.llama_cpp.clone());
        let state = NodeState::new(config, Cookbook { models: vec![] }, build_manager)
            .await
            .unwrap();

        let key = "test:default".to_string();
        let token = 42;
        let (tx, rx) = oneshot::channel();
        {
            let mut queues = state.queues.write().await;
            queues.insert(key.clone(), VecDeque::from([QueueEntry { token, tx }]));
        }

        state.notify_queue("test", "default").await;

        let mut permit = rx.await.unwrap();
        assert_eq!(permit.token, token);
        let queues = state.queues.read().await;
        assert!(queues.get(&key).is_none_or(|queue| queue.is_empty()));
        drop(queues);

        let pending = state.pending_tokens.read().await;
        assert!(pending.get(&key).is_some_and(|set| set.contains(&token)));
        drop(pending);

        permit.release().await;
        let pending = state.pending_tokens.read().await;
        assert!(!pending.get(&key).is_some_and(|set| set.contains(&token)));
    }

    #[tokio::test]
    async fn notify_queue_drops_pending_token_when_receiver_is_cancelled() {
        let mut config = minimal_node_config();
        config.cluster.enabled = false;
        let build_manager = BuildManager::new(config.llama_cpp.clone());
        let state = NodeState::new(config, Cookbook { models: vec![] }, build_manager)
            .await
            .unwrap();

        let key = "test:default".to_string();
        let token = 43;
        let (tx, rx) = oneshot::channel();
        {
            let mut queues = state.queues.write().await;
            queues.insert(key.clone(), VecDeque::from([QueueEntry { token, tx }]));
        }

        assert!(state.notify_queue("test", "default").await);

        {
            let pending = state.pending_tokens.read().await;
            assert!(pending.get(&key).is_some_and(|set| set.contains(&token)));
        }
        assert_eq!(
            state.metrics.queue_pending_tokens.load(Ordering::Relaxed),
            1
        );

        drop(rx);
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        let pending = state.pending_tokens.read().await;
        assert!(!pending.get(&key).is_some_and(|set| set.contains(&token)));
        assert_eq!(
            state.metrics.queue_pending_tokens.load(Ordering::Relaxed),
            0
        );
    }

    #[tokio::test]
    async fn notify_waiters_for_available_slots_wakes_queued_waiter() {
        let mut config = minimal_node_config();
        config.cluster.enabled = false;
        config.model_defaults.max_concurrent_requests_per_instance = 1;
        let build_manager = BuildManager::new(config.llama_cpp.clone());
        let state = NodeState::new(config, Cookbook { models: vec![] }, build_manager)
            .await
            .unwrap();

        let inst = Instance::new(
            "inst-a".into(),
            "test".into(),
            "default".into(),
            "127.0.0.1".into(),
            8000,
            "hash".into(),
            false,
        );
        *inst.status.lock() = InstanceStatus::Ready;
        attach_live_test_child(&inst);
        state
            .instances
            .write()
            .await
            .insert("inst-a".into(), Arc::new(RwLock::new(inst)));

        let key = "test:default".to_string();
        let token = 44;
        let (tx, rx) = oneshot::channel();
        {
            let mut queues = state.queues.write().await;
            queues.insert(key.clone(), VecDeque::from([QueueEntry { token, tx }]));
        }

        let woken = state
            .notify_waiters_for_available_slots("test", "default")
            .await;

        assert_eq!(woken, 1);
        let mut permit = rx.await.unwrap();
        assert_eq!(permit.token, token);
        let queues = state.queues.read().await;
        assert!(queues.get(&key).is_none_or(|queue| queue.is_empty()));
        drop(queues);

        let pending = state.pending_tokens.read().await;
        assert!(pending.get(&key).is_some_and(|set| set.contains(&token)));
        drop(pending);

        permit.release().await;
    }

    #[tokio::test]
    async fn spawn_reservation_blocks_profile_admission_before_spawn() {
        let mut config = minimal_node_config();
        config.cluster.enabled = false;
        config.llama_cpp.binary_path = "/nonexistent/llamesh-test/llama-server".into();
        let build_manager = BuildManager::new(config.llama_cpp.clone());
        let state = Arc::new(
            NodeState::new(config, Cookbook { models: vec![] }, build_manager)
                .await
                .unwrap(),
        );
        let profile = sample_profile(); // max_instances = 1

        // Simulate a concurrent request mid-spawn: its capacity checks have
        // passed and its reservation is held, but its instance has not
        // reached the instances map yet.
        let guard = state
            .spawn_reservations
            .reserve("test:default".to_string(), (0, 0), None);

        let err = state
            .try_get_or_spawn("test", &profile, false, "test", false)
            .await
            .unwrap_err();
        assert!(
            matches!(err, NodeError::MaxInstancesProfile),
            "in-flight reservation must gate profile admission, got: {err:?}"
        );
        assert!(
            state.instances.read().await.is_empty(),
            "the losing contender must not have spawned anything"
        );

        // Once the in-flight spawn resolves (here: released), admission
        // proceeds past the capacity gate again — and fails much later at
        // the actual process spawn, since the binary path does not exist.
        drop(guard);
        let err = state
            .try_get_or_spawn("test", &profile, false, "test", false)
            .await
            .unwrap_err();
        assert!(
            !matches!(err, NodeError::MaxInstancesProfile),
            "a released reservation must not gate admission, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn spawn_reservation_counts_toward_node_capacity() {
        let mut config = minimal_node_config();
        config.max_vram_mb = 1_000_000;
        config.max_sysmem_mb = 1_000_000;
        config.cluster.enabled = false;
        config.max_instances_per_node = 1;
        config.llama_cpp.binary_path = "/nonexistent/llamesh-test/llama-server".into();
        let build_manager = BuildManager::new(config.llama_cpp.clone());
        let state = Arc::new(
            NodeState::new(config, Cookbook { models: vec![] }, build_manager)
                .await
                .unwrap(),
        );
        let profile = sample_profile();

        // A different profile's in-flight spawn occupies the node's only
        // slot. It is not in the map, so it cannot be evicted to make room.
        let _guard =
            state
                .spawn_reservations
                .reserve("other-model:default".to_string(), (0, 0), None);

        let err = state
            .try_get_or_spawn("test", &profile, false, "test", false)
            .await
            .unwrap_err();
        assert!(
            matches!(err, NodeError::MaxInstancesNode),
            "in-flight reservation must count toward node capacity, got: {err:?}"
        );
        assert!(state.instances.read().await.is_empty());
    }

    #[tokio::test]
    async fn spawn_reservation_released_at_insertion_on_successful_spawn() {
        let mut config = minimal_node_config();
        config.max_vram_mb = 1_000_000;
        config.max_sysmem_mb = 1_000_000;
        config.cluster.enabled = false;
        // The spawned process must stay alive past the assertions: a process
        // that exits immediately fails the background readiness check, whose
        // failure path runs an eviction pass that could remove the instance
        // from the map before the assertions run. Use a script that ignores
        // the llama-server args and sleeps.
        let fake_server = std::env::temp_dir().join(format!(
            "llamesh-fake-server-{}",
            ulid::Ulid::new().to_string()
        ));
        tokio::fs::write(&fake_server, "#!/bin/sh\nsleep 300\n")
            .await
            .unwrap();
        let mut perms = tokio::fs::metadata(&fake_server)
            .await
            .unwrap()
            .permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        tokio::fs::set_permissions(&fake_server, perms)
            .await
            .unwrap();
        config.llama_cpp.binary_path = fake_server.to_string_lossy().to_string();
        let build_manager = BuildManager::new(config.llama_cpp.clone());
        let state = Arc::new(
            NodeState::new(config, Cookbook { models: vec![] }, build_manager)
                .await
                .unwrap(),
        );
        let profile = sample_profile();

        let inst = state
            .try_get_or_spawn("test", &profile, false, "test", false)
            .await
            .expect("spawn should succeed with a spawnable binary");

        // The instance is in the map and the reservation has been handed off.
        assert_eq!(state.instances.read().await.len(), 1);
        assert_eq!(
            state.spawn_reservations.node_total(),
            0,
            "reservation must be released when the instance is inserted"
        );
        assert_eq!(state.spawn_reservations.profile_count("test:default"), 0);

        // Cleanup: stop the child and remove the fake server script.
        let inst = inst.read().await;
        let _ = inst.stop().await;
        let _ = tokio::fs::remove_file(&fake_server).await;
    }

    #[tokio::test]
    async fn get_instance_prunes_closed_waiter_before_queue_full() {
        let mut config = minimal_node_config();
        config.cluster.enabled = false;
        config.model_defaults.max_concurrent_requests_per_instance = 1;
        config.model_defaults.max_queue_size_per_model = 1;
        let build_manager = BuildManager::new(config.llama_cpp.clone());
        let state = Arc::new(
            NodeState::new(config, Cookbook { models: vec![] }, build_manager)
                .await
                .unwrap(),
        );

        let profile = sample_profile();
        let inst = Instance::new(
            "inst-a".into(),
            "test".into(),
            "default".into(),
            "127.0.0.1".into(),
            8000,
            "hash".into(),
            false,
        );
        *inst.status.lock() = InstanceStatus::Ready;
        attach_live_test_child(&inst);
        state
            .instances
            .write()
            .await
            .insert("inst-a".into(), Arc::new(RwLock::new(inst)));

        let key = "test:default".to_string();
        let (tx, rx) = oneshot::channel();
        drop(rx);
        {
            let mut queues = state.queues.write().await;
            queues.insert(key.clone(), VecDeque::from([QueueEntry { token: 45, tx }]));
        }

        let instance = state
            .get_instance_for_model(
                "test",
                &profile,
                true,
                state.cookbook_version.load(Ordering::SeqCst),
                None,
            )
            .await
            .expect("closed queue entry should be pruned before queue capacity is enforced");

        assert_eq!(instance.read().await.id, "inst-a");
        assert_eq!(instance.read().await.in_flight_requests, 1);
        let queues = state.queues.read().await;
        assert!(queues.get(&key).is_none_or(|queue| queue.is_empty()));
    }

    #[tokio::test]
    async fn parsed_params_skip_draining_and_version_mismatched_instances() {
        let config = minimal_node_config();
        let build_manager = BuildManager::new(config.llama_cpp.clone());
        let state = NodeState::new(config, Cookbook { models: vec![] }, build_manager)
            .await
            .unwrap();

        let mut inst = Instance::new(
            "inst-a".into(),
            "test".into(),
            "default".into(),
            "127.0.0.1".into(),
            8000,
            "hash".into(),
            false,
        );
        inst.llama_cpp_version = Some("aaaa1111".into());
        *inst.status.lock() = InstanceStatus::Ready;
        *inst.parsed_params.lock() = Some(crate::instance::ParsedModelParams {
            n_ctx: Some(4096),
            ..Default::default()
        });
        let inst = Arc::new(RwLock::new(inst));
        state
            .instances
            .write()
            .await
            .insert("inst-a".into(), inst.clone());

        // Ready, not draining, matching (or unknown) binary: served.
        assert!(state
            .get_parsed_params_for_model("test", "default", Some("aaaa1111"))
            .await
            .is_some());
        assert!(state
            .get_parsed_params_for_model("test", "default", None)
            .await
            .is_some());

        // Spawned from a different binary than the currently live one (e.g.
        // lingering during a post-swap drain window): not advertised.
        assert!(state
            .get_parsed_params_for_model("test", "default", Some("bbbb2222"))
            .await
            .is_none());

        // Draining instances describe the outgoing binary/config: skipped.
        inst.read()
            .await
            .draining
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(state
            .get_parsed_params_for_model("test", "default", Some("aaaa1111"))
            .await
            .is_none());
    }

    #[tokio::test]
    async fn slot_release_guard_decrements_on_drop() {
        // Regression test for the cancel-safety hole in get_instance_for_model:
        // when the caller's future is cancelled between try_get_or_spawn
        // returning Ok (which already incremented in_flight_requests) and the
        // Ready return that hands the instance to the router, the slot would
        // leak forever, blocking the instance's drain. SlotReleaseGuard's
        // Drop is responsible for closing that gap.
        let mut config = minimal_node_config();
        config.cluster.enabled = false;
        let build_manager = BuildManager::new(config.llama_cpp.clone());
        let state = Arc::new(
            NodeState::new(config, Cookbook { models: vec![] }, build_manager)
                .await
                .unwrap(),
        );

        let inst = Instance::new(
            "inst-x".into(),
            "test".into(),
            "default".into(),
            "127.0.0.1".into(),
            8000,
            "hash".into(),
            false,
        );
        *inst.status.lock() = InstanceStatus::Ready;
        let inst_arc = Arc::new(RwLock::new(inst));
        // Simulate try_get_or_spawn's increment.
        inst_arc.write().await.in_flight_requests = 1;

        // Drop the guard without detaching — the cancellation case.
        let guard = SlotReleaseGuard::new(state.clone(), inst_arc.clone());
        drop(guard);

        // Drop is sync but spawns the decrement task; wait for it.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let in_flight = inst_arc.read().await.in_flight_requests;
            if in_flight == 0 {
                break;
            }
            if std::time::Instant::now() > deadline {
                panic!(
                    "in_flight_requests did not drain after SlotReleaseGuard drop; got {in_flight}"
                );
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn slot_release_guard_holds_slot_until_load_ends() {
        // A request that leaves while its instance loads must keep the slot
        // until the load ends: an instance with no slots held is idle, and
        // the idle sweep would kill the load partway.
        for outcome in [InstanceStatus::Ready, InstanceStatus::Failed] {
            let mut config = minimal_node_config();
            config.cluster.enabled = false;
            let build_manager = BuildManager::new(config.llama_cpp.clone());
            let state = Arc::new(
                NodeState::new(config, Cookbook { models: vec![] }, build_manager)
                    .await
                    .unwrap(),
            );
            let inst = Instance::new(
                "inst-loading".into(),
                "test".into(),
                "default".into(),
                "127.0.0.1".into(),
                8000,
                "hash".into(),
                false,
            );
            assert!(inst.is_loading());
            let inst_arc = Arc::new(RwLock::new(inst));
            inst_arc.write().await.in_flight_requests = 1;

            drop(SlotReleaseGuard::new(state.clone(), inst_arc.clone()));
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            assert_eq!(
                inst_arc.read().await.in_flight_requests,
                1,
                "the slot must be held while the instance loads"
            );

            // The load ends, as the readiness task reports it.
            {
                let inst = inst_arc.read().await;
                *inst.status.lock() = outcome.clone();
                inst.ready_signal.notify_waiters();
            }
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                while inst_arc.read().await.in_flight_requests != 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("slot not released after the load ended ({outcome:?})"));
        }
    }

    #[tokio::test]
    async fn slot_release_guard_no_op_after_detach() {
        // On the success path, get_instance_for_model calls .detach() to
        // transfer the slot release to the caller's RequestGuard /
        // cleanup_fut. The guard's own Drop must NOT then double-decrement.
        let mut config = minimal_node_config();
        config.cluster.enabled = false;
        let build_manager = BuildManager::new(config.llama_cpp.clone());
        let state = Arc::new(
            NodeState::new(config, Cookbook { models: vec![] }, build_manager)
                .await
                .unwrap(),
        );

        let inst = Instance::new(
            "inst-y".into(),
            "test".into(),
            "default".into(),
            "127.0.0.1".into(),
            8000,
            "hash".into(),
            false,
        );
        let inst_arc = Arc::new(RwLock::new(inst));
        inst_arc.write().await.in_flight_requests = 1;

        let guard = SlotReleaseGuard::new(state.clone(), inst_arc.clone());
        let returned = guard.detach();
        // detach returns the same Arc so the caller can dispatch.
        assert!(Arc::ptr_eq(&returned, &inst_arc));

        // Give any (incorrectly spawned) decrement task a chance to run.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        // The slot must still be reserved: caller now owns the release.
        assert_eq!(inst_arc.read().await.in_flight_requests, 1);
    }

    #[tokio::test]
    async fn remove_queue_entry_drops_empty_queue() {
        let mut config = minimal_node_config();
        config.cluster.enabled = false;
        let build_manager = BuildManager::new(config.llama_cpp.clone());
        let state = NodeState::new(config, Cookbook { models: vec![] }, build_manager)
            .await
            .unwrap();

        let key = "test:default".to_string();
        let token = 43;
        let (tx, _rx) = oneshot::channel();
        {
            let mut queues = state.queues.write().await;
            queues.insert(key.clone(), VecDeque::from([QueueEntry { token, tx }]));
        }

        assert!(state.remove_queue_entry(&key, token).await);
        let queues = state.queues.read().await;
        assert!(!queues.contains_key(&key));
    }

    #[tokio::test]
    async fn self_peer_state_excludes_disabled_profiles_from_supported_models() {
        let mut config = minimal_node_config();
        // No live build to read a version from, wherever the tests run.
        config.llama_cpp.binary_path = "/nonexistent/llama-server".into();
        config.cluster.enabled = false;

        let default_profile = sample_profile();

        let mut fast_profile = sample_profile();
        fast_profile.id = "fast".into();

        let mut disabled_profile = sample_profile();
        disabled_profile.id = "disabled".into();
        disabled_profile.enabled = false;

        let mut zero_capacity_profile = sample_profile();
        zero_capacity_profile.id = "zero-capacity".into();
        zero_capacity_profile.max_instances = Some(0);

        let cookbook = Cookbook {
            models: vec![Model {
                name: "local-model".into(),
                description: None,
                enabled: true,
                profiles: vec![
                    default_profile,
                    fast_profile,
                    disabled_profile,
                    zero_capacity_profile,
                ],
            }],
        };
        let build_manager = BuildManager::new(config.llama_cpp.clone());
        let state = NodeState::new(config, cookbook, build_manager)
            .await
            .unwrap();

        let self_peer = state.get_self_peer_state().await;

        assert!(self_peer.supported_models.contains(&"local-model".into()));
        assert!(self_peer
            .supported_models
            .contains(&"local-model:fast".into()));
        assert!(!self_peer
            .supported_models
            .contains(&"local-model:disabled".into()));
        assert!(!self_peer
            .supported_models
            .contains(&"local-model:zero-capacity".into()));

        // The self peer reports its llama.cpp version from the build manager.
        // With no build recorded and no managed live binary, get_version()
        // yields the "unknown" sentinel, which is what gossip and
        // /cluster/nodes will carry for this node.
        assert_eq!(self_peer.llama_cpp_version, "unknown");
    }

    #[tokio::test]
    async fn a_profile_served_only_by_its_upstream_is_neither_advertised_nor_started() {
        let mut config = minimal_node_config();
        config.cluster.enabled = false;
        let upstream: crate::config::UpstreamConfig =
            serde_yaml::from_str("{url: 'http://127.0.0.1:9'}").unwrap();

        let mut with_local_model = sample_profile();
        with_local_model.id = "with-local-model".into();
        with_local_model.upstream = Some(upstream.clone());

        let mut upstream_only = sample_profile();
        upstream_only.id = "upstream-only".into();
        upstream_only.model_path = None;
        upstream_only.upstream = Some(upstream);

        let cookbook = Cookbook {
            models: vec![Model {
                name: "local-model".into(),
                description: None,
                enabled: true,
                profiles: vec![with_local_model, upstream_only.clone()],
            }],
        };
        let build_manager = BuildManager::new(config.llama_cpp.clone());
        let state = NodeState::new(config, cookbook, build_manager)
            .await
            .unwrap();

        // Peers hear only of what this node can run itself.
        assert_eq!(
            state.get_self_peer_state().await.supported_models,
            ["local-model:with-local-model"]
        );

        // Neither a request nor a prewarm starts an instance with no model.
        for reserve_slot in [true, false] {
            match state
                .try_get_or_spawn("local-model", &upstream_only, reserve_slot, "test", false)
                .await
            {
                Err(NodeError::ModelNotFound(key)) => {
                    assert_eq!(key, "local-model:upstream-only")
                }
                other => panic!("unexpected outcome: {:?}", other.err()),
            }
        }
        assert!(state.instances.read().await.is_empty());
    }

    #[tokio::test]
    async fn requests_held_for_upstreams_do_not_count_as_this_nodes_load() {
        let state = exclusion_test_state(Cookbook {
            models: vec![Model {
                name: "remote-model".into(),
                description: None,
                enabled: true,
                profiles: vec![sample_profile()],
            }],
        })
        .await;
        let mut peer = fresh_selection_peer("peer");
        peer.current_requests = 20;
        state.peers.write().await.insert(peer.node_id.clone(), peer);
        let chosen = || async {
            state
                .select_best_node("remote-model", &sample_profile(), false, &HashSet::new())
                .await
                .unwrap()
                .node_id
        };

        // A hundred requests in flight make this node the worse choice...
        state.metrics.current_requests.store(100, Ordering::Relaxed);
        assert_eq!(chosen().await, "peer");
        // ...unless it is only relaying them to an upstream.
        for _ in 0..100 {
            state.upstreams.request_started();
        }
        assert_eq!(chosen().await, state.config.node_id);
    }

    #[tokio::test]
    async fn cookbook_reload_migrates_legacy_hashes_without_resetting_live_metrics() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let mut config = minimal_node_config();
        config.cluster.enabled = false;
        config.metrics_path = dir.path().join("metrics.json").to_str().unwrap().into();
        let seed = Metrics::new();
        // Old sorted-token hash of both profiles below, including implicit args.
        let legacy = "fcee904ff6c41ab3";
        seed.get_hash_metrics(legacy).await.observe_memory(100, 200);
        seed.inc_requests();
        let snapshot = seed
            .snapshot("test".into(), "test-build".into(), None, 0)
            .await;
        tokio::fs::write(&config.metrics_path, serde_json::to_vec(&snapshot).unwrap())
            .await
            .unwrap();
        let build_manager = BuildManager::new(config.llama_cpp.clone());
        let state = NodeState::new(config, Cookbook { models: vec![] }, build_manager)
            .await
            .unwrap();
        let source = state.metrics.get_hash_metrics(legacy).await;
        source.observe_latency(17);
        source.observe_memory(110, 210);
        let source_updated = source.last_memory_update.lock().clone();
        let cookbook_yaml = r#"
models:
  - name: model
    profiles:
      - id: first
        model_path: /models/test.gguf
        llama_server_args: "-c 4096 -b 2048"
      - id: second
        model_path: /models/test.gguf
        llama_server_args: "-c 2048 -b 4096"
"#;
        let cookbook: Cookbook = serde_yaml::from_str(cookbook_yaml).unwrap();
        let existing_hash = args_hash_for_profile(&cookbook.models[0].profiles[0]);
        let added_hash = args_hash_for_profile(&cookbook.models[0].profiles[1]);
        let existing = state.metrics.get_hash_metrics(&existing_hash).await;
        existing.observe_memory(999, 2000);
        existing.observe_latency(23);
        let unrelated = state.metrics.get_hash_metrics("live-unrelated").await;
        unrelated.observe_latency(29);
        state.metrics.inc_requests();
        state.metrics.inc_errors();
        // Reload must use live state, even if the disk snapshot is now invalid.
        tokio::fs::write(&state.config.metrics_path, b"invalid snapshot")
            .await
            .unwrap();
        let cookbook_path = dir.path().join("cookbook.yaml");
        tokio::fs::write(&cookbook_path, cookbook_yaml)
            .await
            .unwrap();
        state.reload_cookbook(&cookbook_path).await.unwrap();
        assert_eq!(
            state.get_args_hash_for_key("model:second").await,
            Some(added_hash.clone())
        );
        let added = state.metrics.get_hash_metrics(&added_hash).await;
        assert_eq!(added.peak_vram_mb.load(Ordering::Relaxed), 110);
        assert_eq!(added.peak_sysmem_mb.load(Ordering::Relaxed), 210);
        assert_eq!(
            added
                .latency_samples
                .lock()
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            vec![17]
        );
        assert_eq!(*added.last_memory_update.lock(), source_updated);
        assert!(!Arc::ptr_eq(&source, &added));
        added.observe_latency(31);
        assert_eq!(source.latency_samples.lock().len(), 1);
        assert_eq!(state.metrics.requests_total.load(Ordering::Relaxed), 2);
        assert_eq!(state.metrics.errors_total.load(Ordering::Relaxed), 1);
        assert_eq!(state.metrics.current_requests.load(Ordering::Relaxed), 1);
        assert!(Arc::ptr_eq(
            &existing,
            &state.metrics.get_hash_metrics(&existing_hash).await
        ));
        assert_eq!(existing.peak_vram_mb.load(Ordering::Relaxed), 999);
        assert_eq!(
            existing
                .latency_samples
                .lock()
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            vec![23]
        );
        assert!(Arc::ptr_eq(
            &unrelated,
            &state.metrics.get_hash_metrics("live-unrelated").await
        ));
        assert_eq!(
            unrelated
                .latency_samples
                .lock()
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            vec![29]
        );
        let hashes = state
            .metrics
            .snapshot("test".into(), "test-build".into(), None, 0)
            .await
            .hashes;
        assert!(!hashes.contains_key(legacy));
        state.reload_cookbook(&cookbook_path).await.unwrap();
        assert!(Arc::ptr_eq(
            &added,
            &state.metrics.get_hash_metrics(&added_hash).await
        ));
        assert_eq!(added.latency_samples.lock().len(), 2);
    }

    #[tokio::test]
    async fn wildcard_listener_gossip_uses_resolvable_loopback_placeholder() {
        for (listen, expected) in [
            ("0.0.0.0:8080", "http://127.0.0.1:8080"),
            ("[::]:8080", "http://[::1]:8080"),
            ("[fd00::1]:8080", "http://[fd00::1]:8080"),
        ] {
            let mut config = minimal_node_config();
            config.cluster.enabled = false;
            config.listen_addr = listen.into();
            let build_manager = BuildManager::new(config.llama_cpp.clone());
            let state = NodeState::new(config, Cookbook { models: vec![] }, build_manager)
                .await
                .unwrap();
            assert_eq!(state.get_self_peer_state().await.address, expected);
        }
    }

    #[tokio::test]
    async fn count_profile_instances_filters_by_model_and_profile() {
        let mut instances = HashMap::new();
        instances.insert(
            "match-a".into(),
            Arc::new(RwLock::new(Instance::new(
                "match-a".into(),
                "model-a".into(),
                "default".into(),
                "127.0.0.1".into(),
                8100,
                "hash".into(),
                false,
            ))),
        );
        instances.insert(
            "match-b".into(),
            Arc::new(RwLock::new(Instance::new(
                "match-b".into(),
                "model-a".into(),
                "default".into(),
                "127.0.0.1".into(),
                8101,
                "hash".into(),
                false,
            ))),
        );
        instances.insert(
            "different-profile".into(),
            Arc::new(RwLock::new(Instance::new(
                "different-profile".into(),
                "model-a".into(),
                "fast".into(),
                "127.0.0.1".into(),
                8102,
                "hash".into(),
                false,
            ))),
        );
        instances.insert(
            "different-model".into(),
            Arc::new(RwLock::new(Instance::new(
                "different-model".into(),
                "model-b".into(),
                "default".into(),
                "127.0.0.1".into(),
                8103,
                "hash".into(),
                false,
            ))),
        );

        let count = NodeState::count_profile_instances(&instances, "model-a", "default").await;

        assert_eq!(count, 2);
    }

    #[tokio::test]
    async fn pick_victims_evicts_lru() {
        // Setup
        let config = minimal_node_config();
        let profile_small = sample_profile();
        let model_small = Model {
            name: "small".into(),
            description: None,
            enabled: true,
            profiles: vec![profile_small.clone()],
        };
        let cookbook = Cookbook {
            models: vec![model_small],
        };
        let build_manager = BuildManager::new(config.llama_cpp.clone());
        let state = NodeState::new(config, cookbook, build_manager)
            .await
            .unwrap();
        state
            .memory_sampler
            .set_device_vram_override(Some(gpu_snapshot(300, 1024)));

        // Set up learned memory for the test args_hash (100MB VRAM each)
        let test_args_hash = "test_args_hash".to_string();
        let hash_metrics = state.metrics.get_hash_metrics(&test_args_hash).await;
        hash_metrics.observe_memory(100, 0);

        // Manually populate instances
        // Inst A: Last activity 1000s ago (Oldest)
        let mut inst_a = Instance::new(
            "inst-a".into(),
            "small".into(),
            "default".into(),
            "host".into(),
            8000,
            test_args_hash.clone(),
            false,
        );
        inst_a.last_activity = std::time::Instant::now() - std::time::Duration::from_secs(1000);
        inst_a.in_flight_requests = 0; // Idle

        // Inst B: Last activity 10s ago (Newest)
        let mut inst_b = Instance::new(
            "inst-b".into(),
            "small".into(),
            "default".into(),
            "host".into(),
            8001,
            test_args_hash.clone(),
            false,
        );
        inst_b.last_activity = std::time::Instant::now() - std::time::Duration::from_secs(10);
        inst_b.in_flight_requests = 0; // Idle

        // Inst C: Active (Cannot be evicted)
        let mut inst_c = Instance::new(
            "inst-c".into(),
            "small".into(),
            "default".into(),
            "host".into(),
            8002,
            test_args_hash.clone(),
            false,
        );
        inst_c.last_activity = std::time::Instant::now() - std::time::Duration::from_secs(10000);
        inst_c.in_flight_requests = 1;

        {
            let mut instances = state.instances.write().await;
            instances.insert("inst-a".into(), Arc::new(RwLock::new(inst_a)));
            instances.insert("inst-b".into(), Arc::new(RwLock::new(inst_b)));
            instances.insert("inst-c".into(), Arc::new(RwLock::new(inst_c)));
        }

        // Max VRAM is 1024.
        // Current Usage: 3 * 100 = 300 (from learned memory).
        // Remaining: 724.

        // Case 1: Request 100MB. 300+100 <= 1024. No eviction needed.
        let map = state.instances.read().await;
        let victims = state.pick_victims(&map, 100, 0).await.unwrap();
        assert!(victims.is_empty());

        // Case 2: Request 900MB. 300+900 = 1200 > 1024. Need to free 176MB.
        // Removing 1 instance (100MB) -> 200+900 = 1100 > 1024. Still not enough.
        // Removing 2 instances (200MB) -> 100+900 = 1000 <= 1024. OK.
        // Victims should be [inst-a, inst-b] in order? Or just the set.
        // pick_victims returns candidates sorted by LRU.
        // inst-a is oldest (1000s ago). inst-b is next (10s ago). inst-c is active (ignored).

        // Note: pick_victims returns sufficient victims to satisfy requirement.
        let victims = state.pick_victims(&map, 900, 0).await.unwrap();
        assert_eq!(victims.len(), 2);
        assert_eq!(victims[0], "inst-a");
        assert_eq!(victims[1], "inst-b");
    }

    #[tokio::test]
    async fn test_get_available_port_skips_occupied() {
        let mut config = minimal_node_config();
        // Use a safe range for this test
        config.llama_cpp_ports = Some(crate::config::LlamaCppPorts {
            ports: None,
            ranges: Some(vec![crate::config::PortRange {
                start: 30000,
                end: 30005,
            }]),
        });

        let cookbook = Cookbook { models: vec![] };
        let build_manager = BuildManager::new(config.llama_cpp.clone());
        let state = NodeState::new(config, cookbook, build_manager)
            .await
            .unwrap();

        // Bind port 30000 manually
        let port = 30000;
        let _listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
            .await
            .expect("Failed to bind test port");

        // The first port in range is 30000. It should be skipped.
        let picked = state.get_available_port().await.unwrap().handoff();
        assert_ne!(picked, port);
        assert_eq!(picked, 30001);

        // Verify port_pool reservations
        assert!(state.port_pool.is_reserved(30001).await);
        assert!(!state.port_pool.is_reserved(30000).await);
    }

    #[tokio::test]
    async fn test_is_idle_with_no_instances() {
        let config = minimal_node_config();
        let cookbook = Cookbook { models: vec![] };
        let build_manager = BuildManager::new(config.llama_cpp.clone());
        let state = NodeState::new(config, cookbook, build_manager)
            .await
            .unwrap();

        // No instances, no requests - should be idle
        assert!(state.is_idle().await);
    }

    #[tokio::test]
    async fn test_calculate_current_load_empty() {
        let config = minimal_node_config();
        let cookbook = Cookbook { models: vec![] };
        let build_manager = BuildManager::new(config.llama_cpp.clone());
        let state = NodeState::new(config, cookbook, build_manager)
            .await
            .unwrap();
        state
            .memory_sampler
            .set_device_vram_override(Some(gpu_snapshot(0, 1024)));

        // No instances - load should be zero
        let load = state.calculate_current_load().await;
        assert_eq!(load.0, 0); // vram
        assert_eq!(load.1, 0); // sysmem
    }

    #[tokio::test]
    async fn test_calculate_current_load_includes_external_vram() {
        let config = minimal_node_config();
        let cookbook = Cookbook { models: vec![] };
        let build_manager = BuildManager::new(config.llama_cpp.clone());
        let state = NodeState::new(config, cookbook, build_manager)
            .await
            .unwrap();

        state
            .memory_sampler
            .set_device_vram_override(Some(gpu_snapshot(700, 1024)));

        let load = state.calculate_current_load().await;
        assert_eq!(load.0, 700);
        assert_eq!(load.1, 0);

        let peer = state.get_self_peer_state().await;
        assert_eq!(peer.available_vram, 324);
        assert_eq!(peer.external_vram_mb, 700);
        assert_eq!(peer.device_vram_used_mb, 700);
        assert!(peer.gpu_telemetry_available);
    }

    #[tokio::test]
    async fn pick_victims_accounts_for_external_vram() {
        let config = minimal_node_config();
        let profile_small = sample_profile();
        let model_small = Model {
            name: "small".into(),
            description: None,
            enabled: true,
            profiles: vec![profile_small],
        };
        let cookbook = Cookbook {
            models: vec![model_small],
        };
        let build_manager = BuildManager::new(config.llama_cpp.clone());
        let state = NodeState::new(config, cookbook, build_manager)
            .await
            .unwrap();
        state
            .memory_sampler
            .set_device_vram_override(Some(gpu_snapshot(700, 1024)));

        let test_args_hash = "test_args_hash".to_string();
        let hash_metrics = state.metrics.get_hash_metrics(&test_args_hash).await;
        hash_metrics.observe_memory(100, 0);

        let mut inst_a = Instance::new(
            "inst-a".into(),
            "small".into(),
            "default".into(),
            "host".into(),
            8000,
            test_args_hash.clone(),
            false,
        );
        inst_a.last_activity = std::time::Instant::now() - std::time::Duration::from_secs(1000);
        inst_a.in_flight_requests = 0;

        let mut inst_b = Instance::new(
            "inst-b".into(),
            "small".into(),
            "default".into(),
            "host".into(),
            8001,
            test_args_hash.clone(),
            false,
        );
        inst_b.last_activity = std::time::Instant::now() - std::time::Duration::from_secs(10);
        inst_b.in_flight_requests = 0;

        let mut inst_c = Instance::new(
            "inst-c".into(),
            "small".into(),
            "default".into(),
            "host".into(),
            8002,
            test_args_hash,
            false,
        );
        inst_c.in_flight_requests = 1;

        {
            let mut instances = state.instances.write().await;
            instances.insert("inst-a".into(), Arc::new(RwLock::new(inst_a)));
            instances.insert("inst-b".into(), Arc::new(RwLock::new(inst_b)));
            instances.insert("inst-c".into(), Arc::new(RwLock::new(inst_c)));
        }

        let map = state.instances.read().await;
        let victims = state.pick_victims(&map, 400, 0).await.unwrap();
        assert_eq!(victims, vec!["inst-a"]);
    }

    #[tokio::test]
    async fn memory_estimate_uses_cookbook_until_learned() {
        let config = minimal_node_config();
        let cookbook = Cookbook { models: vec![] };
        let build_manager = BuildManager::new(config.llama_cpp.clone());
        let state = NodeState::new(config, cookbook, build_manager)
            .await
            .unwrap();

        let mut profile = sample_profile();
        profile.estimated_vram_mb = Some(321);
        profile.estimated_sysmem_mb = Some(654);
        let (pre_args, _, _) = build_pre_args(&profile);
        let args_hash = compute_args_hash(&pre_args);

        assert_eq!(
            state.get_memory_estimate(&args_hash, &profile).await,
            (321, 654)
        );

        let hash_metrics = state.metrics.get_hash_metrics(&args_hash).await;
        hash_metrics.observe_memory(123, 456);

        assert_eq!(
            state.get_memory_estimate(&args_hash, &profile).await,
            (123, 456)
        );
    }

    #[tokio::test]
    async fn test_effective_queue_timeout_default() {
        // Test with None profile timeout - should use model defaults
        let defaults = sample_defaults();
        let profile = sample_profile();
        let timeout = effective_queue_timeout_ms(&profile, &defaults);
        assert_eq!(timeout, defaults.max_wait_in_queue_ms);
    }

    #[tokio::test]
    async fn test_effective_queue_timeout_override() {
        let defaults = sample_defaults();
        let mut profile = sample_profile();
        profile.max_wait_in_queue_ms = Some(999);
        let timeout = effective_queue_timeout_ms(&profile, &defaults);
        assert_eq!(timeout, 999);
    }

    #[tokio::test]
    async fn test_evict_all_idle_instances() {
        let config = minimal_node_config();
        let cookbook = Cookbook { models: vec![] };
        let build_manager = BuildManager::new(config.llama_cpp.clone());
        let state = NodeState::new(config, cookbook, build_manager)
            .await
            .unwrap();

        // Add some instances - 2 idle, 1 active
        let test_args_hash = "test_args_hash".to_string();
        let hash_metrics = state.metrics.get_hash_metrics(&test_args_hash).await;
        hash_metrics.observe_memory(100, 0);

        let mut inst_a = Instance::new(
            "inst-a".into(),
            "model".into(),
            "default".into(),
            "host".into(),
            8000,
            test_args_hash.clone(),
            false,
        );
        inst_a.in_flight_requests = 0; // Idle

        let mut inst_b = Instance::new(
            "inst-b".into(),
            "model".into(),
            "default".into(),
            "host".into(),
            8001,
            test_args_hash.clone(),
            false,
        );
        inst_b.in_flight_requests = 0; // Idle

        let mut inst_c = Instance::new(
            "inst-c".into(),
            "model".into(),
            "default".into(),
            "host".into(),
            8002,
            test_args_hash.clone(),
            false,
        );
        inst_c.in_flight_requests = 1; // Active

        // The failed load that triggered this recovery: idle, but retired on
        // its own, so it is neither evicted nor counted.
        let inst_d = Instance::new(
            "inst-d".into(),
            "model".into(),
            "default".into(),
            "host".into(),
            8003,
            test_args_hash.clone(),
            true,
        );
        *inst_d.status.lock() = InstanceStatus::Failed;

        {
            let mut instances = state.instances.write().await;
            instances.insert("inst-a".into(), Arc::new(RwLock::new(inst_a)));
            instances.insert("inst-b".into(), Arc::new(RwLock::new(inst_b)));
            instances.insert("inst-c".into(), Arc::new(RwLock::new(inst_c)));
            instances.insert("inst-d".into(), Arc::new(RwLock::new(inst_d)));
        }

        // Should have 4 instances
        assert_eq!(state.instances.read().await.len(), 4);

        // Evict all idle instances
        let evicted = state.evict_all_idle_instances().await;
        assert_eq!(evicted, 2); // Should evict the 2 idle ones

        // The active instance and the failed load are left
        assert_eq!(state.instances.read().await.len(), 2);
        assert!(state.instances.read().await.contains_key("inst-c"));
        assert!(state.instances.read().await.contains_key("inst-d"));
    }

    #[tokio::test]
    async fn test_evict_all_idle_instances_none_idle() {
        let config = minimal_node_config();
        let cookbook = Cookbook { models: vec![] };
        let build_manager = BuildManager::new(config.llama_cpp.clone());
        let state = NodeState::new(config, cookbook, build_manager)
            .await
            .unwrap();

        // Add active instance only
        let test_args_hash = "test_args_hash".to_string();

        let mut inst_a = Instance::new(
            "inst-a".into(),
            "model".into(),
            "default".into(),
            "host".into(),
            8000,
            test_args_hash.clone(),
            false,
        );
        inst_a.in_flight_requests = 1; // Active

        {
            let mut instances = state.instances.write().await;
            instances.insert("inst-a".into(), Arc::new(RwLock::new(inst_a)));
        }

        // Evict all idle - should return 0 since none are idle
        let evicted = state.evict_all_idle_instances().await;
        assert_eq!(evicted, 0);

        // Instance should still be there
        assert_eq!(state.instances.read().await.len(), 1);
    }

    #[tokio::test]
    async fn test_instance_cold_start_flag() {
        // Test that is_cold_start flag is correctly set
        let inst = Instance::new(
            "test".into(),
            "model".into(),
            "default".into(),
            "host".into(),
            8000,
            "hash".into(),
            true, // cold start
        );
        assert!(inst.is_cold_start);

        let inst2 = Instance::new(
            "test2".into(),
            "model".into(),
            "default".into(),
            "host".into(),
            8001,
            "hash".into(),
            false, // warm start
        );
        assert!(!inst2.is_cold_start);
    }

    #[tokio::test]
    async fn test_instance_draining_flag() {
        let inst = Instance::new(
            "test".into(),
            "model".into(),
            "default".into(),
            "host".into(),
            8000,
            "hash".into(),
            false,
        );

        // Should not be draining initially
        assert!(!inst.draining.load(std::sync::atomic::Ordering::Relaxed));

        // Set draining
        inst.draining
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(inst.draining.load(std::sync::atomic::Ordering::Relaxed));
    }

    // ========== Scoring Function Tests ==========

    #[test]
    fn test_cold_start_cost_model_fits_without_eviction() {
        let peer = PeerState {
            node_id: "test".into(),
            address: "http://test".into(),
            address_from_source: false,
            version: "0.1.0".into(),
            llama_cpp_version: "unknown".into(),
            last_seen: 0,
            started_at_unix: 0,
            gossip_epoch: 0,
            gossip_seq: 0,
            supported_models: vec![],
            active_instances: 2,
            max_instances: 8,
            current_requests: 0,
            available_vram: 8000,
            available_sysmem: 16000,
            llamesh_vram_mb: 0,
            llamesh_sysmem_mb: 0,
            external_vram_mb: 0,
            device_vram_used_mb: 0,
            device_vram_total_mb: 0,
            gpu_telemetry_available: false,
            max_vram: 16000,
            max_sysmem: 64000,
            total_queue_length: 0,
            model_stats: HashMap::new(),
            ready: true,
            loaded_models: vec![],
        };

        // Model fits easily
        let cost = calculate_cold_start_cost(&peer, 4000, 8000);
        assert!(
            (cost - 30.0).abs() < 0.1,
            "Expected 30 for cold start, got {cost}"
        );
    }

    #[test]
    fn test_cold_start_cost_unknown_memory() {
        let peer = PeerState {
            node_id: "test".into(),
            address: "http://test".into(),
            address_from_source: false,
            version: "0.1.0".into(),
            llama_cpp_version: "unknown".into(),
            last_seen: 0,
            started_at_unix: 0,
            gossip_epoch: 0,
            gossip_seq: 0,
            supported_models: vec![],
            active_instances: 0,
            max_instances: 8,
            current_requests: 0,
            available_vram: 0,
            available_sysmem: 0,
            llamesh_vram_mb: 0,
            llamesh_sysmem_mb: 0,
            external_vram_mb: 0,
            device_vram_used_mb: 0,
            device_vram_total_mb: 0,
            gpu_telemetry_available: false,
            max_vram: 16000,
            max_sysmem: 64000,
            total_queue_length: 0,
            model_stats: HashMap::new(),
            ready: true,
            loaded_models: vec![],
        };

        // Unknown memory (0, 0) should be optimistic (just cold start)
        let cost = calculate_cold_start_cost(&peer, 0, 0);
        assert!(
            (cost - 30.0).abs() < 0.1,
            "Expected 30 for unknown memory, got {cost}"
        );
    }

    #[test]
    fn test_cold_start_cost_needs_eviction() {
        let peer = PeerState {
            node_id: "test".into(),
            address: "http://test".into(),
            address_from_source: false,
            version: "0.1.0".into(),
            llama_cpp_version: "unknown".into(),
            last_seen: 0,
            started_at_unix: 0,
            gossip_epoch: 0,
            gossip_seq: 0,
            supported_models: vec![],
            active_instances: 2,
            max_instances: 8,
            current_requests: 0,
            available_vram: 2000, // Only 2GB available
            available_sysmem: 16000,
            llamesh_vram_mb: 0,
            llamesh_sysmem_mb: 0,
            external_vram_mb: 0,
            device_vram_used_mb: 0,
            device_vram_total_mb: 0,
            gpu_telemetry_available: false,
            max_vram: 16000, // 16GB total
            max_sysmem: 64000,
            total_queue_length: 0,
            model_stats: HashMap::new(),
            ready: true,
            loaded_models: vec![],
        };

        // Model needs 8GB, only 2GB available - needs eviction
        let cost = calculate_cold_start_cost(&peer, 8000, 0);
        // Should be: 500 (base) + N * 200 (per instance)
        assert!(
            cost >= 500.0,
            "Expected eviction penalty >= 500, got {cost}"
        );
        assert!(cost < 10000.0, "Should not be cannot-fit penalty");
    }

    #[test]
    fn test_cold_start_cost_model_cannot_fit() {
        let peer = PeerState {
            node_id: "test".into(),
            address: "http://test".into(),
            address_from_source: false,
            version: "0.1.0".into(),
            llama_cpp_version: "unknown".into(),
            last_seen: 0,
            started_at_unix: 0,
            gossip_epoch: 0,
            gossip_seq: 0,
            supported_models: vec![],
            active_instances: 2,
            max_instances: 8,
            current_requests: 0,
            available_vram: 8000,
            available_sysmem: 16000,
            llamesh_vram_mb: 0,
            llamesh_sysmem_mb: 0,
            external_vram_mb: 0,
            device_vram_used_mb: 0,
            device_vram_total_mb: 0,
            gpu_telemetry_available: false,
            max_vram: 16000,
            max_sysmem: 64000,
            total_queue_length: 0,
            model_stats: HashMap::new(),
            ready: true,
            loaded_models: vec![],
        };

        // Model needs more VRAM than node has total
        let cost = calculate_cold_start_cost(&peer, 32000, 0);
        assert!(
            (cost - 10000.0).abs() < 0.1,
            "Expected 10000 for cannot-fit, got {cost}"
        );
    }

    #[test]
    fn test_cold_start_cost_counts_external_vram_as_not_evictable() {
        let mut peer = sample_peer(vec![]);
        peer.max_vram = 24_000;
        peer.external_vram_mb = 20_000;
        peer.available_vram = 4_000;
        for active_instances in [0, 1] {
            peer.active_instances = active_instances;
            assert_eq!(calculate_cold_start_cost(&peer, 16_000, 0), 10_000.0);
        }

        // Llamesh holds 16000 MB in two instances; both must go for 12000 MB.
        peer.active_instances = 2;
        peer.external_vram_mb = 8_000;
        peer.available_vram = 0;
        assert_eq!(calculate_cold_start_cost(&peer, 12_000, 0), 900.0);
    }

    #[test]
    fn test_node_score_prefers_loaded_model_when_idle() {
        let model_key = "gpt:fast";

        // Node with model loaded and IDLE
        let mut loaded_idle_peer = PeerState {
            node_id: "loaded".into(),
            address: "http://loaded".into(),
            address_from_source: false,
            version: "0.1.0".into(),
            llama_cpp_version: "unknown".into(),
            last_seen: 0,
            started_at_unix: 0,
            gossip_epoch: 0,
            gossip_seq: 0,
            supported_models: vec!["gpt:fast".into()],
            active_instances: 1,
            max_instances: 8,
            current_requests: 0, // Idle
            available_vram: 8000,
            available_sysmem: 32000,
            llamesh_vram_mb: 0,
            llamesh_sysmem_mb: 0,
            external_vram_mb: 0,
            device_vram_used_mb: 0,
            device_vram_total_mb: 0,
            gpu_telemetry_available: false,
            max_vram: 16000,
            max_sysmem: 64000,
            total_queue_length: 0, // No queue
            model_stats: HashMap::new(),
            ready: true,
            loaded_models: vec!["gpt:fast".into()],
        };
        loaded_idle_peer.model_stats.insert(
            "gpt:fast".into(),
            PeerModelStats {
                tps: 50.0,
                queue_len: 0,
                vram_mb: 8000,
                sysmem_mb: 16000,
                instance_count: 1,
            },
        );

        // Node without model loaded (but can fit it)
        let unloaded_peer = PeerState {
            node_id: "unloaded".into(),
            address: "http://unloaded".into(),
            address_from_source: false,
            version: "0.1.0".into(),
            llama_cpp_version: "unknown".into(),
            last_seen: 0,
            started_at_unix: 0,
            gossip_epoch: 0,
            gossip_seq: 0,
            supported_models: vec!["gpt:fast".into()],
            active_instances: 0,
            max_instances: 8,
            current_requests: 0,
            available_vram: 16000,
            available_sysmem: 64000,
            llamesh_vram_mb: 0,
            llamesh_sysmem_mb: 0,
            external_vram_mb: 0,
            device_vram_used_mb: 0,
            device_vram_total_mb: 0,
            gpu_telemetry_available: false,
            max_vram: 16000,
            max_sysmem: 64000,
            total_queue_length: 0,
            model_stats: HashMap::new(),
            ready: true,
            loaded_models: vec![],
        };

        let local_mem = (8000, 16000);
        let loaded_score = calculate_node_score(
            &loaded_idle_peer,
            model_key,
            local_mem,
            loaded_idle_peer.current_requests,
        );
        let unloaded_score = calculate_node_score(
            &unloaded_peer,
            model_key,
            local_mem,
            unloaded_peer.current_requests,
        );

        // IDLE loaded node should still win (TPS bonus + no cold start)
        assert!(
            loaded_score < unloaded_score,
            "Idle loaded node ({loaded_score}) should score better than idle unloaded ({unloaded_score})"
        );
    }

    #[test]
    fn test_node_score_prefers_unloaded_when_loaded_is_busy() {
        let model_key = "gpt:fast";

        // Node with model loaded but BUSY
        let mut loaded_busy_peer = PeerState {
            node_id: "loaded".into(),
            address: "http://loaded".into(),
            address_from_source: false,
            version: "0.1.0".into(),
            llama_cpp_version: "unknown".into(),
            last_seen: 0,
            started_at_unix: 0,
            gossip_epoch: 0,
            gossip_seq: 0,
            supported_models: vec!["gpt:fast".into()],
            active_instances: 1,
            max_instances: 8,
            current_requests: 5, // Busy!
            available_vram: 8000,
            available_sysmem: 32000,
            llamesh_vram_mb: 0,
            llamesh_sysmem_mb: 0,
            external_vram_mb: 0,
            device_vram_used_mb: 0,
            device_vram_total_mb: 0,
            gpu_telemetry_available: false,
            max_vram: 16000,
            max_sysmem: 64000,
            total_queue_length: 2, // Queue building
            model_stats: HashMap::new(),
            ready: true,
            loaded_models: vec!["gpt:fast".into()],
        };
        loaded_busy_peer.model_stats.insert(
            "gpt:fast".into(),
            PeerModelStats {
                tps: 50.0,
                queue_len: 2,
                vram_mb: 8000,
                sysmem_mb: 16000,
                instance_count: 1,
            },
        );

        // Node without model loaded (but idle and can fit it)
        let unloaded_peer = PeerState {
            node_id: "unloaded".into(),
            address: "http://unloaded".into(),
            address_from_source: false,
            version: "0.1.0".into(),
            llama_cpp_version: "unknown".into(),
            last_seen: 0,
            started_at_unix: 0,
            gossip_epoch: 0,
            gossip_seq: 0,
            supported_models: vec!["gpt:fast".into()],
            active_instances: 0,
            max_instances: 8,
            current_requests: 0, // Idle
            available_vram: 16000,
            available_sysmem: 64000,
            llamesh_vram_mb: 0,
            llamesh_sysmem_mb: 0,
            external_vram_mb: 0,
            device_vram_used_mb: 0,
            device_vram_total_mb: 0,
            gpu_telemetry_available: false,
            max_vram: 16000,
            max_sysmem: 64000,
            total_queue_length: 0, // No queue
            model_stats: HashMap::new(),
            ready: true,
            loaded_models: vec![],
        };

        let local_mem = (8000, 16000);
        let loaded_score = calculate_node_score(
            &loaded_busy_peer,
            model_key,
            local_mem,
            loaded_busy_peer.current_requests,
        );
        let unloaded_score = calculate_node_score(
            &unloaded_peer,
            model_key,
            local_mem,
            unloaded_peer.current_requests,
        );

        // Busy loaded node should LOSE to idle unloaded node
        // Cold-starting on idle node is better than queuing behind busy instance
        assert!(
            unloaded_score < loaded_score,
            "Idle unloaded node ({unloaded_score}) should score better than busy loaded ({loaded_score})"
        );
    }

    #[test]
    fn test_node_score_penalizes_busy_nodes() {
        let model_key = "gpt:fast";
        let local_mem = (8000, 16000);

        // Idle node
        let idle_peer = PeerState {
            node_id: "idle".into(),
            address: "http://idle".into(),
            address_from_source: false,
            version: "0.1.0".into(),
            llama_cpp_version: "unknown".into(),
            last_seen: 0,
            started_at_unix: 0,
            gossip_epoch: 0,
            gossip_seq: 0,
            supported_models: vec!["gpt:fast".into()],
            active_instances: 1,
            max_instances: 8,
            current_requests: 0,
            available_vram: 8000,
            available_sysmem: 32000,
            llamesh_vram_mb: 0,
            llamesh_sysmem_mb: 0,
            external_vram_mb: 0,
            device_vram_used_mb: 0,
            device_vram_total_mb: 0,
            gpu_telemetry_available: false,
            max_vram: 16000,
            max_sysmem: 64000,
            total_queue_length: 0,
            model_stats: HashMap::new(),
            ready: true,
            loaded_models: vec!["gpt:fast".into()],
        };

        // Busy node (same model loaded)
        let busy_peer = PeerState {
            node_id: "busy".into(),
            address: "http://busy".into(),
            address_from_source: false,
            version: "0.1.0".into(),
            llama_cpp_version: "unknown".into(),
            last_seen: 0,
            started_at_unix: 0,
            gossip_epoch: 0,
            gossip_seq: 0,
            supported_models: vec!["gpt:fast".into()],
            active_instances: 1,
            max_instances: 8,
            current_requests: 10, // Many in-flight
            available_vram: 8000,
            available_sysmem: 32000,
            llamesh_vram_mb: 0,
            llamesh_sysmem_mb: 0,
            external_vram_mb: 0,
            device_vram_used_mb: 0,
            device_vram_total_mb: 0,
            gpu_telemetry_available: false,
            max_vram: 16000,
            max_sysmem: 64000,
            total_queue_length: 5, // Queued requests
            model_stats: HashMap::new(),
            ready: true,
            loaded_models: vec!["gpt:fast".into()],
        };

        let idle_score =
            calculate_node_score(&idle_peer, model_key, local_mem, idle_peer.current_requests);
        let busy_score =
            calculate_node_score(&busy_peer, model_key, local_mem, busy_peer.current_requests);

        // Idle should score better (lower)
        assert!(
            idle_score < busy_score,
            "Idle node ({idle_score}) should score better than busy ({busy_score})"
        );
    }

    #[test]
    fn test_node_score_rewards_high_tps() {
        let model_key = "gpt:fast";
        let local_mem = (8000, 16000);

        // Slow node
        let mut slow_peer = PeerState {
            node_id: "slow".into(),
            address: "http://slow".into(),
            address_from_source: false,
            version: "0.1.0".into(),
            llama_cpp_version: "unknown".into(),
            last_seen: 0,
            started_at_unix: 0,
            gossip_epoch: 0,
            gossip_seq: 0,
            supported_models: vec!["gpt:fast".into()],
            active_instances: 1,
            max_instances: 8,
            current_requests: 0,
            available_vram: 8000,
            available_sysmem: 32000,
            llamesh_vram_mb: 0,
            llamesh_sysmem_mb: 0,
            external_vram_mb: 0,
            device_vram_used_mb: 0,
            device_vram_total_mb: 0,
            gpu_telemetry_available: false,
            max_vram: 16000,
            max_sysmem: 64000,
            total_queue_length: 0,
            model_stats: HashMap::new(),
            ready: true,
            loaded_models: vec!["gpt:fast".into()],
        };
        slow_peer.model_stats.insert(
            "gpt:fast".into(),
            PeerModelStats {
                tps: 10.0,
                queue_len: 0,
                vram_mb: 8000,
                sysmem_mb: 16000,
                instance_count: 1,
            },
        );

        // Fast node (same setup, higher TPS)
        let mut fast_peer = slow_peer.clone();
        fast_peer.node_id = "fast".into();
        fast_peer.model_stats.insert(
            "gpt:fast".into(),
            PeerModelStats {
                tps: 100.0,
                queue_len: 0,
                vram_mb: 8000,
                sysmem_mb: 16000,
                instance_count: 1,
            },
        );

        let slow_score =
            calculate_node_score(&slow_peer, model_key, local_mem, slow_peer.current_requests);
        let fast_score =
            calculate_node_score(&fast_peer, model_key, local_mem, fast_peer.current_requests);

        // Fast should score better (lower)
        assert!(
            fast_score < slow_score,
            "Fast node ({fast_score}) should score better than slow ({slow_score})"
        );
    }

    #[test]
    fn test_node_score_effective_current_adjusts_for_pending_forwards() {
        // Models the fix: a peer that *gossip* reports as idle but to which
        // we've already forwarded 5 requests since the last gossip tick
        // should score as "5 in-flight" for routing purposes.
        let model_key = "gpt:fast";
        let local_mem = (8000, 16000);

        let peer = PeerState {
            node_id: "peer".into(),
            address: "http://peer".into(),
            address_from_source: false,
            version: "0.1.0".into(),
            llama_cpp_version: "unknown".into(),
            last_seen: 0,
            started_at_unix: 0,
            gossip_epoch: 0,
            gossip_seq: 0,
            supported_models: vec!["gpt:fast".into()],
            active_instances: 1,
            max_instances: 8,
            current_requests: 0, // stale gossip value — peer *looks* idle
            available_vram: 8000,
            available_sysmem: 32000,
            llamesh_vram_mb: 0,
            llamesh_sysmem_mb: 0,
            external_vram_mb: 0,
            device_vram_used_mb: 0,
            device_vram_total_mb: 0,
            gpu_telemetry_available: false,
            max_vram: 16000,
            max_sysmem: 64000,
            total_queue_length: 0,
            model_stats: {
                let mut m = HashMap::new();
                m.insert(
                    "gpt:fast".into(),
                    PeerModelStats {
                        tps: 50.0,
                        queue_len: 0,
                        vram_mb: 8000,
                        sysmem_mb: 16000,
                        instance_count: 1,
                    },
                );
                m
            },
            ready: true,
            loaded_models: vec!["gpt:fast".into()],
        };

        // Score as if gossip were the only truth: peer looks empty.
        let naive_score = calculate_node_score(&peer, model_key, local_mem, 0);
        // Score with 5 pending local forwards layered on top.
        let effective_score = calculate_node_score(&peer, model_key, local_mem, 5);

        // 5 extra requests × 50 = +250 to load_score. Effective score must
        // be strictly higher so routing will diversify to other candidates.
        assert!(
            effective_score > naive_score,
            "pending-forward adjustment must raise score: naive={naive_score} effective={effective_score}"
        );
        assert!(
            (effective_score - naive_score - 250.0).abs() < 1e-6,
            "5 pending forwards should add exactly 250 (= 5×50) to load_score, got delta {}",
            effective_score - naive_score
        );
    }

    #[test]
    fn test_peer_forward_guard_releases_on_drop() {
        let counter = Arc::new(AtomicUsize::new(0));
        {
            counter.fetch_add(1, Ordering::Relaxed);
            let _g = PeerForwardGuard {
                counter: counter.clone(),
                released: false,
            };
            assert_eq!(counter.load(Ordering::Relaxed), 1);
        }
        assert_eq!(
            counter.load(Ordering::Relaxed),
            0,
            "Drop must decrement the counter"
        );
    }

    #[test]
    fn test_peer_forward_guard_release_is_idempotent() {
        let counter = Arc::new(AtomicUsize::new(1));
        let mut g = PeerForwardGuard {
            counter: counter.clone(),
            released: false,
        };
        g.release();
        g.release();
        g.release();
        assert_eq!(
            counter.load(Ordering::Relaxed),
            0,
            "Repeated release() calls must not underflow"
        );
    }

    #[tokio::test]
    async fn check_idle_instances_skips_loading_and_respects_activity_refresh() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let config = minimal_node_config();
        let mut profile = sample_profile();
        profile.idle_timeout_seconds = 10;
        let (pre_args, _, _) = build_pre_args(&profile);
        let args_hash = compute_args_hash(&pre_args);

        let cookbook = Cookbook {
            models: vec![crate::config::Model {
                name: "slow-model".into(),
                description: None,
                enabled: true,
                profiles: vec![profile],
            }],
        };
        let build_manager = BuildManager::new(config.llama_cpp.clone());
        let state = NodeState::new(config, cookbook, build_manager)
            .await
            .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut req = [0u8; 512];
                let _ = sock.read(&mut req).await;
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
            }
        });
        let reserved_port = state.reserve_specific_port(port).await.unwrap().handoff();

        let mut inst = Instance::new(
            "slow-inst".into(),
            "slow-model".into(),
            "default".into(),
            "127.0.0.1".into(),
            reserved_port,
            args_hash,
            false,
        );
        // Simulate a prewarm that has been loading longer than idle_timeout_seconds.
        inst.last_activity = Instant::now() - Duration::from_secs(60);
        inst.in_flight_requests = 0;
        *inst.child.lock() = Some(
            tokio::process::Command::new("sleep")
                .arg("30")
                .kill_on_drop(true)
                .spawn()
                .expect("spawn sleeper"),
        );
        let inst_arc = Arc::new(RwLock::new(inst));
        state
            .instances
            .write()
            .await
            .insert("slow-inst".into(), inst_arc.clone());

        // 1. While still Starting, the instance must not be idle-evicted.
        state.check_idle_instances().await.unwrap();
        assert!(
            state.instances.read().await.contains_key("slow-inst"),
            "loading instance must not be idle-evicted before becoming ready"
        );

        // 2. Becoming Ready refreshes last_activity, so an immediate sweep does not evict it.
        Instance::wait_for_ready(&inst_arc, 5, None, &state.http_client)
            .await
            .unwrap();
        let _ = server.await;
        assert!(inst_arc.read().await.is_ready());
        state.check_idle_instances().await.unwrap();
        assert!(
            state.instances.read().await.contains_key("slow-inst"),
            "freshly ready instance must get a full idle timeout window"
        );

        // 3. After a long in-flight request completes, last_activity refreshes so the
        //    instance is not evicted immediately upon becoming idle.
        {
            let mut guard = inst_arc.write().await;
            guard.in_flight_requests = 1;
            guard.last_activity = Instant::now() - Duration::from_secs(60);
            assert!(guard.release_request_slot());
        }
        state.check_idle_instances().await.unwrap();
        assert!(
            state.instances.read().await.contains_key("slow-inst"),
            "instance that just finished a long request must not be immediately evicted"
        );

        // 4. Dropping a SlotReleaseGuard after a long wait also refreshes last_activity.
        {
            let mut guard = inst_arc.write().await;
            guard.in_flight_requests = 1;
            guard.last_activity = Instant::now() - Duration::from_secs(60);
        }
        drop(SlotReleaseGuard::new(
            Arc::new(state.clone()),
            inst_arc.clone(),
        ));
        tokio::time::timeout(Duration::from_secs(2), async {
            while inst_arc.read().await.in_flight_requests != 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("SlotReleaseGuard drop should release in-flight slot");
        state.check_idle_instances().await.unwrap();
        assert!(
            state.instances.read().await.contains_key("slow-inst"),
            "instance released via SlotReleaseGuard must refresh last_activity"
        );

        // 5. Once genuinely idle past idle_timeout_seconds while Ready, it is evicted.
        inst_arc.write().await.last_activity = Instant::now() - Duration::from_secs(60);
        state.check_idle_instances().await.unwrap();
        assert!(
            !state.instances.read().await.contains_key("slow-inst"),
            "ready instance idle past idle_timeout_seconds must be evicted"
        );
        assert!(
            !state.port_pool.is_reserved(reserved_port).await,
            "eviction must release the instance's port"
        );
    }

    #[tokio::test]
    async fn peer_selectors_ignore_self_peer_entry() {
        let mut config = minimal_node_config();
        config.cluster.enabled = true;
        config.cluster.noise.enabled = false;
        config.cluster.discovery.mdns = false;
        let build_manager = BuildManager::new(config.llama_cpp.clone());
        let state = NodeState::new(config, Cookbook { models: vec![] }, build_manager)
            .await
            .unwrap();

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut self_peer = state.get_self_peer_state().await;
        self_peer.last_seen = now;
        self_peer.ready = true;
        self_peer.supported_models = vec!["remote-only:default".into()];
        self_peer.loaded_models = vec!["remote-only:default".into()];
        state
            .peers
            .write()
            .await
            .insert(self_peer.node_id.clone(), self_peer);

        assert!(!state.any_peer_advertises_model("remote-only:default").await);
        assert!(!state.has_forwarding_target().await);
        assert!(state
            .find_peer_for_model("remote-only:default", &HashSet::new())
            .await
            .is_none());
        assert!(state
            .select_best_node("remote-only", &sample_profile(), false, &HashSet::new())
            .await
            .is_none());
    }

    async fn spawn_test_shell_child(script: &str) -> (tokio::process::Child, u32) {
        use tokio::io::AsyncReadExt;

        let mut child = tokio::process::Command::new("sh")
            .args(["-c", script])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("spawn test shell child");
        let mut stdout = child.stdout.take().unwrap();
        let mut ready = [0u8; 5];
        tokio::time::timeout(Duration::from_secs(5), stdout.read_exact(&mut ready))
            .await
            .expect("child timed out signaling readiness")
            .expect("child failed to write ready marker");
        assert_eq!(&ready, b"ready");
        let pid = child.id().expect("child pid");
        (child, pid)
    }

    #[tokio::test]
    async fn shutdown_all_instances_stops_children_concurrently() {
        let mut config = minimal_node_config();
        config.cluster.enabled = false;
        let build_manager = BuildManager::new(config.llama_cpp.clone());
        let state = NodeState::new(config, Cookbook { models: vec![] }, build_manager)
            .await
            .unwrap();

        // Each child traps SIGTERM and sleeps 1.5s before exiting.
        // Stopping 3 serially takes >= 4.5s; stopping concurrently takes ~1.5s.
        let mut pids = Vec::new();
        for i in 0..3 {
            let (child, pid) = spawn_test_shell_child(
                "trap 'sleep 1.5; exit 0' TERM; printf ready; while :; do sleep 0.1; done",
            )
            .await;
            pids.push(pid);
            let inst = Instance::new(
                format!("concurrent-stop-{i}"),
                "test".into(),
                "default".into(),
                "127.0.0.1".into(),
                19000 + i as u16,
                "hash".into(),
                false,
            );
            *inst.child.lock() = Some(child);
            state
                .instances
                .write()
                .await
                .insert(inst.id.clone(), Arc::new(RwLock::new(inst)));
        }

        let started = Instant::now();
        state.shutdown_all_instances().await;
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_millis(3500),
            "shutdown_all_instances should stop instances concurrently (~1.5s, not >=4.5s); took {elapsed:?}"
        );
        assert!(state.instances.read().await.is_empty());
        #[cfg(unix)]
        for pid in pids {
            assert!(
                nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), None).is_err(),
                "child pid {pid} should be terminated and reaped"
            );
        }
    }

    #[tokio::test]
    async fn force_kill_all_instances_kills_sigterm_ignoring_children() {
        let mut config = minimal_node_config();
        config.cluster.enabled = false;
        let build_manager = BuildManager::new(config.llama_cpp.clone());
        let state = Arc::new(
            NodeState::new(config, Cookbook { models: vec![] }, build_manager)
                .await
                .unwrap(),
        );

        // Child 1: still registered in `state.instances` and ignoring SIGTERM.
        let (child_active, pid_active) =
            spawn_test_shell_child("trap '' TERM; printf ready; exec sleep 60").await;
        let mut inst_active = Instance::new(
            "force-kill-active".into(),
            "test".into(),
            "default".into(),
            "127.0.0.1".into(),
            19010,
            "hash".into(),
            false,
        );
        let mut res_active = state
            .spawn_reservations
            .reserve("test:default".into(), (0, 0), None);
        res_active.memory().set_pid(pid_active);
        inst_active.memory_reservation = Some(res_active.memory());
        *inst_active.child.lock() = Some(child_active);
        res_active.handoff();

        // Child 2: already in a graceful `shutdown_all_instances` (10s SIGTERM wait)
        // and ignoring SIGTERM, tracked via `spawn_reservations`.
        let (child_stopping, pid_stopping) =
            spawn_test_shell_child("trap '' TERM; printf ready; exec sleep 60").await;
        let mut inst_stopping = Instance::new(
            "force-kill-stopping".into(),
            "test".into(),
            "default".into(),
            "127.0.0.1".into(),
            19011,
            "hash".into(),
            false,
        );
        let mut res_stopping =
            state
                .spawn_reservations
                .reserve("test:default".into(), (0, 0), None);
        res_stopping.memory().set_pid(pid_stopping);
        inst_stopping.memory_reservation = Some(res_stopping.memory());
        *inst_stopping.child.lock() = Some(child_stopping);
        res_stopping.handoff();

        state.instances.write().await.insert(
            inst_stopping.id.clone(),
            Arc::new(RwLock::new(inst_stopping)),
        );

        // Start graceful shutdown on child 2 (it will drain `instances` and enter
        // the 10s SIGTERM grace window).
        let shutdown_state = state.clone();
        let graceful_task = tokio::spawn(async move {
            shutdown_state.shutdown_all_instances().await;
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while !state.instances.read().await.is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("graceful shutdown should drain instances map");

        // Insert child 1 into `instances` so `force_kill_all_instances` must handle
        // both active map entries and already-draining reservations.
        state
            .instances
            .write()
            .await
            .insert(inst_active.id.clone(), Arc::new(RwLock::new(inst_active)));

        let started = Instant::now();
        state.force_kill_all_instances().await;
        let elapsed = started.elapsed();

        graceful_task.await.unwrap();
        assert!(
            elapsed < Duration::from_secs(3),
            "force_kill_all_instances should kill SIGTERM-ignoring children immediately; took {elapsed:?}"
        );
        assert!(state.instances.read().await.is_empty());
        #[cfg(unix)]
        for pid in [pid_active, pid_stopping] {
            assert!(
                nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), None).is_err(),
                "child pid {pid} should be dead and reaped after force_kill_all_instances"
            );
        }
    }
}
