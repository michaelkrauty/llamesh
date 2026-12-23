# llamesh — Technical Specification

This document describes the actual behavior of llamesh as implemented. It serves as a detailed technical reference for the system's design, configuration, and behavior.

---

## High-Level Overview

`llamesh` ("the proxy") is a single binary that you run on one or more nodes. Each node:

* Listens on a single public HTTP(S) port.
* Accepts the same OpenAI-compatible HTTP endpoints that `llama-server` exposes (e.g. `/v1/completions`, `/v1/chat/completions`, `/v1/embeddings`) so a client can talk to the proxy exactly as it would talk to `llama-server`, plus the additional proxy/cluster/admin endpoints documented below ([reference](https://github.com/ggml-org/llama.cpp/tree/master/tools/server)).
* Resolves the requested `model` into a configured model/profile via a YAML "cookbook".
* Starts, stops, and routes to local `llama-server` instances, with multiple instances allowed per `(model, profile)` configuration up to its configured limit.
* Optionally serves a profile from an **external upstream**, an OpenAI-compatible endpoint it does not start, and falls back to a local instance or a peer while that endpoint is unavailable.
* Optionally participates in a **mesh** of peers (multi-node). Any node can receive traffic and forward requests to a peer node based on capacity and performance.

The system is a drop-in replacement for a direct `llama-server` endpoint, but adds:

* Auto-spawn, auto-scale, and idle-evict model instances.
* Cluster-wide routing and load balancing.
* Support for the major `llama-server` serving modes that exist upstream (chat/completions, embeddings, grammar-constrained outputs via the appropriate grammar flags, e.g. `--grammar-file`, plus optional reranking when/if supported) by configuring **per-profile / per-instance** `llama-server` CLI flags (there are no separate node-level toggles for these modes).
* Centralized metrics and health endpoints.
* Safe build/update management for `llama.cpp` binaries.
* Tight control of memory usage via configurable guardrails.

---

## Core Concepts

### Models and Profiles

* A **model** is a logical name exposed to clients in the OpenAI `model` field (e.g. `"gpt-oss-20b"`).
* A **profile** is a specific configuration for a model (e.g. `fast`, `quality`, `balanced`) that controls:

  * `llama-server` launch arguments (context size, batch size, KV behavior, etc.).
  * Expected VRAM and system memory usage.

Each `(model, profile)` pair corresponds to a specific `llama-server` command line.

### Nodes

* Each running proxy process is a **node**.
* Nodes can run standalone or as part of a mesh (cluster).
* In mesh mode, nodes exchange metadata about capabilities and load, and can forward requests to each other.

### Instances

* An **instance** is a single `llama-server` child process managed by the proxy.
* Multiple instances of the same `(model, profile)` can be running simultaneously on one node.
* Instances are created on-demand, shared across concurrent requests, and evicted after an idle timeout.

### External Upstreams

* An **external upstream** is an OpenAI-compatible endpoint that the proxy does not start: an inference server on another machine, or a hosted API.
* A profile can name one. While the upstream is healthy it serves every request for the profile, and the node starts no instance of the profile.
* While the upstream is unhealthy, or when it fails a request before the client has been sent anything, the request is served as if the profile had no upstream: by a local instance when the profile also defines a model, or by a peer.

---

## Rust Project Layout

```text
src/
├─ main.rs            — CLI, initialization, signal handling, background task spawning (gossip, build manager, cookbook watcher, binary swap watcher)
├─ config.rs          — YAML config loading with env var overrides, cookbook loading, validation
├─ api.rs             — Axum HTTP server, OpenAI endpoints, admin endpoints, protocol detection dispatch
├─ router.rs          — Per-request routing, model resolution, peer forwarding, streaming proxy
├─ node_state/
│  ├─ mod.rs          — NodeState facade: instances, queues, resource tracking, routing scores, eviction
│  ├─ model_index.rs  — Model/profile resolution with O(1) lookup, args hash computation
│  ├─ peer_state.rs   — Peer state types for cluster gossip
│  ├─ port_pool.rs    — Port allocation for llama-server instances
│  └─ spawn_reservations.rs — Memory reservations for instances that are spawning or loading
├─ instance.rs        — llama-server process lifecycle, health polling, startup log parsing
├─ upstream.rs        — External upstreams: health checks, turn-taking, reconciliation with the cookbook
├─ cluster.rs         — Mesh gossip loop, peer metadata exchange, mDNS integration
├─ build_manager.rs   — llama.cpp clone, build, smoke test, atomic symlink swap, version signaling
├─ circuit_breaker.rs — Per-peer circuit breaker (Closed/Open/HalfOpen with exponential backoff)
├─ metrics.rs         — Prometheus metrics, JSON snapshots, per-args-hash tracking
├─ memory_sampler.rs  — Real-time VRAM (NVML) and system memory (procfs) sampling
├─ wedge_detector.rs  — Decision logic for the wedged-instance watchdog
├─ connection.rs      — Client disconnect detection from the TCP socket state
├─ protocol_detect.rs — Single-port multiplexing: TLS vs HTTP/1.1 vs HTTP/2 (h2c) vs Noise protocol detection
├─ noise/
│  ├─ mod.rs          — Noise Protocol context and error types
│  ├─ handshake.rs    — Noise_XX handshake with HMAC token verification
│  ├─ transport.rs    — Encrypted HTTP-over-Noise request/response transport
│  ├─ keypair.rs      — X25519 static keypair management
│  ├─ token.rs        — Cluster shared-secret token generation and storage
│  ├─ known_peers.rs  — TOFU known-peers store with file persistence
│  └─ permissions.rs  — File permission enforcement for secrets
├─ discovery/
│  ├─ mod.rs          — Peer discovery abstraction
│  └─ mdns.rs         — mDNS automatic LAN peer discovery
├─ errors.rs          — AppError/ApiError types for structured HTTP error responses
├─ logging.rs         — Structured JSON logging with daily rotation
├─ health.rs          — /healthz, /readyz probes
├─ security.rs        — TLS/mTLS setup, API key auth
└─ util.rs            — Retry with backoff, error-chain formatting, byte helpers
```

Additional files:

* `src/bin/mock_llama_server.rs` — Mock `llama-server` binary used by integration tests.
* `tests/` — Integration tests (`integration_test*.rs`, `loop_prevention_test.rs`, `stress_test.rs`) with shared test helpers in `tests/common/mod.rs`, and `log_tools_test.py` for the scripts in `scripts/log-tools`.

---

## Configuration

Configuration is split into three main pieces:

1. **Node config**: Basic settings for this node.
2. **Cookbook**: Model/profile definitions and expected resource usage.
3. **Secrets / security config**: TLS and auth (typically another file or env vars).

An unknown setting in the cookbook, the secrets file, or any section of the node config is an error. Only an unknown top-level setting in the node config is ignored, because each `LLAMESH_*` environment variable is read as one.

### 1. Node Config (YAML)

Example `config.yaml`:

```yaml
node_id: "node-a"
listen_addr: "127.0.0.1:8080"             # this machine only; clustering and remote clients need a reachable address
public_url: "https://node-a.example.com"  # optional, used in cluster metadata

# Resource guardrails (memory in MiB)
max_vram_mb: 71680       # 71680 MiB (70 GiB)
max_sysmem_mb: 153600    # 153600 MiB (150 GiB)

# Global instance limit (optional, default: 100)
max_instances_per_node: 100

# Shutdown grace period (seconds)
shutdown_grace_period_seconds: 30

# Max forwarding hops for loop prevention (default: 10)
max_hops: 10

# Path for metrics JSON snapshot (default: "./node-metrics.json")
metrics_path: "./node-metrics.json"

# Global queue limit across all models (default: 0, disabled)
max_total_queue_entries: 0

# Default model if client omits `model`
default_model: "gpt-oss-20b:fast"

# Per-model defaults
model_defaults:
  max_concurrent_requests_per_instance: 0   # required; 0 = unlimited
  max_queue_size_per_model: 0               # required; 0 = unlimited
  max_instances_per_model: 4
  max_wait_in_queue_ms: 60000
  max_request_duration_ms: 0                # 0 = unlimited
  min_eviction_tenure_secs: 15              # min serve time before drain for a competing model; 0 = immediate

# Optional static port configuration for llama.cpp instances
llama_cpp_ports:
  # You can mix explicit ports and one or more contiguous ranges (inclusive).
  ports: [8200, 8201, 8300]
  ranges:
    - start: 8200
      end: 8299
    - start: 8400
      end: 8499

# Llama.cpp build config
llama_cpp:
  repo_url: "https://github.com/ggml-org/llama.cpp.git"
  repo_path: "./llama.cpp"
  build_path: "./llama.cpp/build"
  binary_path: "./llama.cpp/bin/llama-server"
  branch: "master"                       # use release tag (e.g., "b6115") to pin version
  build_args:
    - "-DGGML_CUDA=ON"
    - "-DGGML_CUDA_FA_ALL_QUANTS=ON"
  build_command_args:
    - "-j32"
  auto_update_interval_seconds: 86400  # once per day; set to 0 when pinning to specific version
  enabled: true                        # set to false to disable auto-build
  keep_builds: 3                       # previous complete builds kept for rollback; active always kept (default: 3)

# Cluster / mesh config
cluster:
  enabled: true

  # Peer discovery
  discovery:
    mdns: true                           # Automatic LAN discovery (default: true)
    service_name: "_llama-mesh._tcp.local"

  # Explicit peers for WAN/cross-subnet (additive with mDNS)
  # Uses same port as listen_addr (protocol multiplexing)
  peers: []
    # - "node-b.example.com:8080"
    # - "node-c.example.com:8080"

  # Noise Protocol encryption (default: enabled)
  noise:
    enabled: true                        # Without this or cluster_tls, HTTP gossip is unauthenticated
    tofu: true                           # Trust-On-First-Use (default: true)
    config_dir: ~/.llama-mesh/           # Secrets directory (default)
    # private_key_path: null             # Override: config_dir/node.key
    # known_peers_path: null             # Override: config_dir/known_peers
    # previous_key_path: null            # Reserved for key rotation; currently has no effect
    allowed_keys: []                     # Enterprise: pin specific node keys
    session_ttl_seconds: 3600            # Reserved for session caching; currently has no effect

  # Gossip settings
  gossip_interval_seconds: 5
  max_concurrent_gossip: 16

  # Circuit breaker for peer connections
  circuit_breaker:
    enabled: true
    failure_threshold: 5                 # Failures before opening circuit
    success_threshold: 2                 # Successes needed to close circuit
    open_duration_base_ms: 5000          # Base backoff (doubles each time circuit opens)
    open_duration_max_ms: 60000          # Maximum backoff cap
    half_open_probe_interval_ms: 1000    # Min interval between recovery probes (0 = no gating)

  # Action when a peer runs a different llamesh version (default: "warn")
  version_mismatch_action: "warn"

# HTTP server options
http:
  request_body_limit_bytes: 1048576      # maximum collected body size for inference, prewarm, and HTTP gossip
  idle_timeout_seconds: 120
  body_read_timeout_ms: 30000            # timeout for reading request body (default: 30s)
  protocol_detect_timeout_ms: 10000      # timeout for protocol detection on new connections (default: 10s)

# Wedged-instance watchdog (optional, disabled by default). Stops a local
# instance that holds a request slot while flat at ~0% CPU and ~0% GPU — a hung
# upstream whose slot would otherwise stay pinned forever (see Idle Eviction).
wedge_detector:
  enabled: false                         # opt-in; not run when disabled (default: false)
  window_ms: 600000                      # sustained no-activity time before a kill (default: 10m)
  sample_interval_ms: 5000               # activity sampling cadence (default: 5s)
  cpu_only: false                        # assert no GPU of any vendor; only then is idle CPU a wedge (default: false)

# File logging (optional, disabled by default)
# logging:
#   enabled: true
#   directory: "./logs"
#   filename: "proxy.log"
#   max_keep_files: 7       # daily files kept, including the current day's (>= 1)
#   compression: true       # gzip compress rotated files

# API auth (optional, but set it up before listening on a reachable address).
# Keep this section in secrets.yaml, with random keys you generate.
# auth:
#   enabled: true
#   required_header: "x-api-key"
#   allowed_keys: []        # startup fails if empty while auth is enabled

# TLS for client -> node (public API)
server_tls:
  enabled: true
  cert_path: "./tls/server.crt"
  key_path: "./tls/server.key"

# DEPRECATED: mTLS for node <-> node (use noise protocol instead)
# cluster_tls:
#   enabled: true
#   ca_cert_path: "./tls/ca.crt"
#   client_cert_path: "./tls/node-a.crt"
#   client_key_path: "./tls/node-a.key"
```

When NVIDIA NVML is available, `max_vram_mb` is enforced against device-wide
used VRAM, not only memory attributed to `llama-server` children. GPU memory
used by other processes is treated as non-evictable external usage and reduces
the node's spawn capacity.

#### Environment Variable Overrides

Scalar config fields can be overridden via environment variables using the `LLAMESH_` prefix; sequence fields such as `cluster.peers` cannot be overridden with comma-delimited or JSON strings:

* Top-level fields use `_` as separator: `LLAMESH_NODE_ID`, `LLAMESH_MAX_VRAM_MB`, `LLAMESH_LISTEN_ADDR`
* Nested fields use `__` (double underscore): `LLAMESH_CLUSTER__ENABLED`, `LLAMESH_HTTP__IDLE_TIMEOUT_SECONDS`

Settings are applied in this order, later ones winning: `config.yaml`, then the scalar `LLAMESH_` overrides, then the `auth`, `server_tls`, and `cluster_tls` sections of `secrets.yaml`. A section supplied there replaces the earlier one entirely, not key by key, so an override such as `LLAMESH_AUTH__ENABLED` has no effect when `secrets.yaml` has an `auth` section. Use the environment variables for config overrides, not for secrets (secrets use `secrets.yaml` or Noise token files).

#### Cluster Security Examples

All nodes in a cluster must share the same cluster token, and each must listen on an address the others can reach. A node without a token generates its own on first start, so copy one node's `cluster_token` file to the others, or set the same `CLUSTER_TOKEN` environment variable on each. Do not copy `node.key`, which is unique to its node.

**Hobbyist (automatic LAN discovery):** Enable cluster - mDNS discovers LAN peers, node keys auto-generated:

```yaml
cluster:
  enabled: true
  gossip_interval_seconds: 5
```

**Enterprise (WAN only):** Disable mDNS, explicit peers, pin allowed keys:

```yaml
cluster:
  enabled: true
  gossip_interval_seconds: 5
  discovery:
    mdns: false
  peers: ["node-b.internal:8080", "node-c.internal:8080"]
  noise:
    tofu: false
    allowed_keys:
      - "noise25519:xAbC123...="
      - "noise25519:yDeF456...="
```

**Hybrid (LAN + WAN):** mDNS for local, explicit peers for remote:

```yaml
cluster:
  enabled: true
  gossip_interval_seconds: 5
  discovery:
    mdns: true
  peers: ["remote-dc.example:8080"]
  noise:
    tofu: false
    allowed_keys:
      - "noise25519:xAbC123...="
```

**Secrets Location:** `~/.llama-mesh/` (mode 700)
- `cluster_token` (mode 600) - Auto-generated, copy to other nodes
- `node.key` (mode 600) - Auto-generated per node
- `known_peers` (mode 600) - TOFU-managed trusted peers

**Environment Variable Overrides:**
- `CLUSTER_TOKEN` - Overrides file-based token
- `NODE_PRIVATE_KEY` - Base64-encoded Noise static X25519 private key

`llama_cpp_ports` lets operators constrain which local TCP ports `llama-server` instances may bind to. If omitted, the proxy uses OS-assigned ephemeral ports; if provided, it will choose ports from the configured explicit `ports` list and/or one or more `ranges`, skipping any that are already in use.

### 2. Cookbook (Model & Profile Definitions)

**Hot Reloading:** The cookbook file is watched for changes using filesystem events. When you modify `cookbook.yaml`, the proxy automatically reloads the configuration without requiring a restart. This allows you to add new models, modify profiles, or disable models on-the-fly. A running instance whose launch arguments changed, or whose model or profile was removed or disabled, is marked draining at once: it takes no new requests and stops when its in-flight requests finish, and new requests start an instance with the new configuration. Other running instances are unaffected. Launch arguments are compared through the profile's args hash, which leaves out `--host` and `--port` and sorts option groups while keeping each option with its values (including negative numbers). Reordering independent options does not drain the instance; swapping values between options does. A request still queued when the cookbook reloads uses the reloaded definition; a request whose profile was removed or disabled while it waited gets `404` `model_not_found`. An external upstream that a reload leaves unchanged keeps its health and its waiting requests; one that is removed or changed is replaced as described under **External Upstreams** below.

Example `cookbook.yaml`:

```yaml
models:
  - name: "gpt-oss-20b"
    description: "General-purpose 20B model"
    enabled: true                      # optional, default true
    profiles:
      - id: "fast"
        enabled: true                       # optional, default true
        description: "Lower context, higher throughput"
        model_path: "./models/gpt-oss-20b-q4_K_M.gguf"
        idle_timeout_seconds: 600         # optional, default 300
        startup_timeout_seconds: 60        # optional, default 60 (for local models)
        download_timeout_seconds: 3600     # optional, default 3600 (for HF downloads)
        max_instances: 4                   # 0 = never run on this node, route to peers (see below), omit = use defaults
        max_wait_in_queue_ms: 45000
        max_request_duration_ms: 0         # optional, default 0 (unlimited)
        max_queue_size: 128                # optional, overrides global max_queue_size_per_model
        estimated_vram_mb: 12000           # optional, used until runtime memory is learned
        estimated_sysmem_mb: 8192          # optional, used until runtime memory is learned
        llama_server_args: "--alias gpt-oss-20b-fast -c 32768 -b 2048 -fa on --kv-unified"

      - id: "quality"
        description: "Larger context, more careful settings"
        model_path: "./models/gpt-oss-20b-q6_K.gguf"
        idle_timeout_seconds: 900
        max_instances: 2
        llama_server_args: "--alias gpt-oss-20b-quality -c 131072 -b 1024 -fa on --kv-unified"

  - name: "qwen3-vl-8b"
    description: "Vision-language model"
    profiles:
      - id: "default"
        description: "Balanced profile"
        model_path: "./models/qwen3-vl-8b-q4_K_M.gguf"
        idle_timeout_seconds: 600
        max_instances: 3
        llama_server_args: "--alias qwen3-vl-8b -c 262144 -b 1024 -fa on --kv-unified"

  # Example using Hugging Face to automatically download models
  - name: "qwen2.5-0.5b"
    description: "Small model downloaded from Hugging Face"
    profiles:
      - id: "default"
        description: "Default profile using Hugging Face model"
        hf_repo: "ggml-org/Qwen2.5-0.5B-Instruct-GGUF"
        hf_file: "qwen2.5-0.5b-instruct-q4_k_m.gguf"
        idle_timeout_seconds: 300
        download_timeout_seconds: 1800     # 30 minutes for download + model loading
        max_instances: 4
        llama_server_args: "--alias qwen2.5-0.5b -c 32768 -fa on"
```

**Model Source Options:**

Each profile must specify a model source using one of these approaches, unless it names an external upstream (see **External Upstreams** below):

* **`model_path`**: Path to a local GGUF model file.
* **`hf_repo`** + **`hf_file`** (optional): Hugging Face repository and file. The model will be automatically downloaded when needed.
  * `hf_repo`: The Hugging Face repository (e.g., `"ggml-org/Qwen2.5-0.5B-Instruct-GGUF"`).
  * `hf_file`: (Optional) Specific file within the repository (e.g., `"qwen2.5-0.5b-instruct-q4_k_m.gguf"`). If omitted, `llama-server` will use the default file.
  * `download_timeout_seconds`: Maximum time for download + model loading. Default: 3600 seconds (1 hour).

You can also specify model source directly in `llama_server_args` using `-m`/`--model` or `-hf`/`-hfr`/`--hf-repo` flags. A model source in `llama_server_args` takes precedence: the profile's `model_path`, `hf_repo`, and `hf_file` are then ignored, and loading or reloading the cookbook logs a warning naming them for each enabled profile. To choose a file from a repository given in the arguments, pass `-hff`/`--hf-file` there too.

**Startup Timeouts:**

* **`startup_timeout_seconds`**: Maximum time to wait for a local model to load and become ready. Default: 60 seconds. Used for local sources, including `model_path` and `-m`/`--model` launch args, when no Hugging Face source is specified.
* **`download_timeout_seconds`**: Maximum time to wait for a Hugging Face model to download and become ready. Default: 3600 seconds (1 hour). Used when `hf_repo` or `-hf`/`-hfr`/`--hf-repo` launch args specify a Hugging Face source. This timeout covers both the download time and the model loading time.

**External Upstreams:**

A profile can name an `upstream`: an OpenAI-compatible endpoint that the proxy does not start, such as an inference server on another machine or a hosted API.

```yaml
models:
  - name: "embedder"
    profiles:
      - id: "default"
        model_path: "./models/embedder.Q8_0.gguf"   # optional: the profile's own model
        llama_server_args: "--embedding -c 8192"
        upstream:
          url: "http://embedder.example:8081"
          model: "embedder-v1"             # optional
          api_key: "upstream-key"          # optional
          max_concurrent_requests: 1       # optional
          fallback_after_ms: 30000         # optional
          health_check:                    # optional; these are the defaults
            path: "/v1/models"
            interval_ms: 10000
            timeout_ms: 5000
            failure_threshold: 3
```

* `url`: The upstream's base URL, `http` or `https`, without credentials, query, or fragment. The path and query of the client's request are appended, so here a request for `/v1/embeddings` goes to `http://embedder.example:8081/v1/embeddings`.
* `model`: The model name sent to the upstream. Without it the upstream gets the body a local instance would get: the client's bytes, unchanged except that a `stream` field is taken out of an embedding or reranking request, whose response is never streamed. With it the JSON body is re-encoded with its `model` replaced, unless the request already names that model.
* `api_key`: Sent as `Authorization: Bearer <api_key>` with requests and health checks, in place of any `Authorization` header the client sent. It is not logged.
* `max_concurrent_requests`: How many requests the upstream is given at once. Default: `model_defaults.max_concurrent_requests_per_instance`; `0` means unlimited.
* `fallback_after_ms`: How long a request waits for its turn before it is served without the upstream; see below. `0` means it does not wait. Default: unset, which keeps it waiting.
* `health_check`: The proxy sends `GET <url><path>` every `interval_ms`, and a `2xx` response within `timeout_ms` passes. The upstream is healthy from the first check that passes until `failure_threshold` checks in a row fail, and healthy again from the next that passes. Only these checks decide its health, so the path must keep answering while the upstream is busy with requests. A new or changed upstream is unhealthy until its first check, which is made at once, passes.

An unknown setting in the `upstream` block is an error, as are a zero `interval_ms`, `timeout_ms`, or `failure_threshold`.

While the upstream is healthy, it serves every request for the profile:

* The request is sent with the client's method, path, query, and body, and with the client's headers except the hop-by-hop fields, `Host`, `Content-Length` (set again from the body that is sent), the mesh's hop count, and, when API auth is enabled, the header that carries this node's API key. Redirects are not followed.
* Any response is relayed as it is, whatever its status, with `x-llamesh-backend: upstream` added to its headers. A response from a `llama-server` instance does not carry that header. An error status is the upstream's answer: the request is not tried elsewhere.
* Requests beyond `max_concurrent_requests` wait their turn, in arrival order. A busy upstream is not an unhealthy one, so a waiting request is not given to a local instance. The wait counts toward `max_wait_in_queue_ms`, and at most `max_queue_size` requests wait; a request beyond either fails with `503` `queue_timeout` or `queue_full`, as it would in the queue for a local instance. Waiting requests do not count toward `max_total_queue_entries` or in the queue length the node reports to its peers. With `fallback_after_ms` set, a request that has waited that long is served without the upstream instead.
* `max_request_duration_ms` bounds a request once it is sent. A request that reaches it fails with `502` `upstream_error` and is not tried elsewhere.
* The node starts no instance of the profile. An instance left from a time when the upstream was unavailable stops after its idle timeout.
* When the client disconnects, the proxy closes its connection to the upstream.

A request is served without the upstream when the upstream is unhealthy, or gives it no response: the connection cannot be made, times out (the upstream stops answering its keepalive probes), or closes before the response is complete (for a streamed response, before its head arrives). When the upstream becomes unhealthy, the requests waiting their turn and the requests it has not yet answered are also served without it, and the proxy closes its connections for the latter. The client has been sent nothing of the upstream's response in any of these cases. A streamed response that breaks off after its head has been relayed ends early for the client. Without the upstream:

* A profile that defines a model is served as it would be with no `upstream` setting: by a local instance or a peer, through the routing described under **Request Lifecycle**.
* A profile with only an `upstream` is served by a peer that advertises the same model and profile, if there is one. Otherwise the request fails with `503` `upstream_unavailable`.

A request already queued for a local instance stays there when the upstream becomes healthy again; later requests go to the upstream.

An upstream belongs to the node whose cookbook names it, and peers are not told of it. A profile with only an upstream is not advertised to peers, so they do not forward requests for it; a profile that also defines a model is advertised as before. To use an upstream from several nodes, name it in the cookbook of each. Each node then applies `max_concurrent_requests` on its own.

When a cookbook reload removes or changes an upstream, requests waiting for a turn at it are served without it, and requests it has not yet answered are left to finish. A changed upstream starts again as a new one.

**Default Arguments:**

`llama_server_args` may be omitted, which is the same as an empty string. It is merged with proxy-managed connection settings. By default the proxy appends `--host 127.0.0.1`, an auto-chosen `--port`, `-c 0` (max context size), and `--fit off` (disable auto-optimization) for each instance; if you explicitly include `--host`, `--port`, `-c`/`--ctx-size`, or `-fit`/`--fit` in `llama_server_args`, those values override the defaults. The `-c 0` default tells llama-server to use the model's maximum trained context length. The `--fit off` default ensures your hand-crafted cookbook settings are not overridden by llama-server's automatic optimization feature.

A profile with only an `upstream` has no instance to start, so none of the settings that govern instances apply to it.

Model and profile `enabled` fields are independent. A profile is available only
when both its parent model and the profile are enabled. `enabled: false` on a
profile removes that profile from local routing, `/v1/models`, prewarm, and
cluster advertisements while leaving sibling profiles available. If a cookbook
reload disables a profile, existing instances for that profile are drained
gracefully and stopped once idle.

`max_instances: 0` on a profile does not disable it. The node never starts an
instance of the profile and does not advertise it to peers, but still lists it
in `/v1/models` and accepts requests for it, which are routed to a peer that
serves the profile. When no peer serves it, a request waits for one up to
`max_wait_in_queue_ms` and then fails with `503` `queue_timeout` (with `0`, it
waits indefinitely). Use `enabled: false` to remove a profile from a node.

To mirror upstream `llama-server` behaviors ([docs](https://github.com/ggml-org/llama.cpp/tree/master/tools/server)), you typically configure different profiles with appropriate flags:

* **Speculative decoding**: Add an additional "draft" model/profile in the cookbook and reference it via `llama_server_args` (for example `-md /models/draft.gguf`); the proxy will manage such instances like any other.
* **Embeddings**: Create a profile whose `llama_server_args` include `--embedding` (and optionally `--pooling`, `-ub`, etc.), matching the upstream examples. That profile will then be addressable via the OpenAI `/v1/embeddings` endpoint on the proxy; there is no node-level `--embedding` toggle.
* **Reranking (optional / version-dependent)**: When the deployed `llama-server` version exposes reranking support, create a profile with the documented reranking flag(s) from `tools/server`; the proxy can then route dedicated reranking requests to those instances. If reranking is not available in your `llama-server` build, keep such profiles disabled with `enabled: false`; there is no node-level `--reranking` toggle.
* **Grammar-constrained outputs**: Configure profiles whose `llama_server_args` enable grammars (e.g. `--grammar-file` or other grammar-related flags supported by your `llama-server` build). The proxy does not have a node-level grammar setting; grammar is entirely per-instance via the underlying `llama-server` CLI.

**Endpoint-Type Enforcement:**

Profiles must match the request type. An embedding request (`/v1/embeddings`) is routed only to profiles configured with `--embedding`. A reranking request (`/v1/rerank`) is routed only to reranking-capable profiles. A text completion request is routed only to non-embedding, non-reranking profiles. This prevents misrouting requests to incompatible instances. The profile's `llama_server_args` decide this whether a local instance or the profile's external upstream answers. A profile with only an upstream accepts every request type and leaves the answer to the upstream.

**Model name syntax:**

* Clients use `<model_name>[:<profile_id>]` in the OpenAI `model` field, e.g.:

  * `"gpt-oss-20b"` -> implicitly `gpt-oss-20b:default` (if `default` exists).
  * `"gpt-oss-20b:fast"` -> `gpt-oss-20b` with `fast` profile.

### 3. Persistent Metrics Store

Per node, metrics snapshots are stored as JSON files at the path specified by `metrics_path` (default: `./node-metrics.json`). Metrics are keyed by the SHA-256 hash of llama-server launch arguments, not by model name, since the same model can have different profiles with different resource characteristics. The `display_names` field maps each hash back to human-readable `model:profile` names.

Earlier versions hashed the arguments as individually sorted tokens. Data stored under a profile's earlier hash is moved to its current hash at startup and on every cookbook reload, for disabled profiles too, without overwriting data already stored under the current hash; if several profiles shared an earlier hash, each gets a copy. Entries that no profile maps to are kept.

```json
{
  "node_id": "node-a",
  "version": "1.4.0",
  "llama_cpp_version": "7099-d23355afc",
  "started_at_unix": 1700000000,
  "requests_total": 1234,
  "errors_total": 12,
  "current_requests": 3,
  "is_building": false,
  "last_build_error": null,
  "last_build_at": "2025-11-20T19:00:00Z",
  "node_resources": {
    "llamesh_vram_mb": 20480,
    "llamesh_sysmem_mb": 8192,
    "external_vram_mb": 4096,
    "effective_vram_mb": 24576,
    "effective_sysmem_mb": 8192,
    "device_vram_used_mb": 24576,
    "device_vram_total_mb": 81920,
    "gpu_telemetry_available": true,
    "active_instances": 3,
    "max_vram_mb": 71680,
    "max_sysmem_mb": 131072
  },
  "hashes": {
    "<sha256-of-launch-args>": {
      "display_names": ["model-name:profile"],
      "requests_total": 500,
      "errors_total": 5,
      "tokens_generated_total": 50000,
      "avg_latency_ms": 430.0,
      "total_latency_ms": 215000,
      "p95_latency_ms": 1200,
      "peak_vram_mb": 28672,
      "peak_sysmem_mb": 13312,
      "sample_count": 100
    }
  },
  "updated_at": "2025-11-20T19:00:00Z"
}
```

The format is internal; stability is not guaranteed, but it must be:

* Single file per node.
* Atomically updated (write to temp, then rename).
* Treated as a persistence/offline-analysis artifact, **not** the primary metrics API (use `/metrics` endpoints for live scraping).

---

## Building and Running

### Dependencies

* Rust (stable, e.g. 1.88+).
* CMake, a C/C++ compiler, and dependencies for `llama.cpp`.
* `git` available on PATH.
* `llama.cpp` repo will be cloned automatically based on config, or you can pre-clone it.

### Build

```bash
git clone https://github.com/michaelkrauty/llamesh.git
cd llamesh
cargo build --release
```

### Run

```bash
./target/release/llamesh \
  --config ./config.yaml \
  --cookbook ./cookbook.yaml
```

All file locations are configurable, but the defaults are self-contained:

* By default, the proxy looks for `config.yaml`, `cookbook.yaml`, and optional `secrets.yaml` in its working directory. A present but unreadable or invalid secrets file is a startup error.
* You can override these with CLI flags such as `--config PATH`, `--cookbook PATH`, `--secrets PATH`, and with config options like `llama_cpp.repo_path`, `metrics_path`, and `logging.directory`.
* Paths such as `llama_cpp.repo_path`, `llama_cpp.build_path`, `llama_cpp.binary_path`, TLS cert/key paths, metrics file path, and log directory are resolved relative to the working directory when relative, and may be set to absolute paths for more advanced deployments.

Recommended to run as a systemd service or under a supervisor. `deploy/install.sh` installs `deploy/llamesh.service` as a systemd user unit. The unit sets `KillMode=mixed`, so that stopping or restarting the service signals only the proxy, which drains (see **Graceful Shutdown**); a supervisor that signals every process of the service at once, as systemd does with its default `KillMode=control-group`, stops the `llama-server` instances mid-request.

---

## OpenAI-Compatible API

The proxy treats `llama-server` as the source of truth for OpenAI-style request/response behavior. For any supported `/v1/*` endpoint, it forwards the HTTP method, path, and JSON body to the selected `llama-server` instance and streams the response back verbatim, with no schema translation beyond model/profile resolution, optional auth handling, and removal of `stream` when it is `true` on embedding or rerank requests.

### Completions

**Endpoint:** `POST /v1/completions`

Behavior:

* Same request/response semantics as upstream `llama-server` and OpenAI's `/v1/completions` (see the [llama.cpp tools/server docs](https://github.com/ggml-org/llama.cpp/tree/master/tools/server) and the [DeepWiki summary](https://deepwiki.com/ggml-org/llama.cpp/5.2-server?utm_source=openai)).
* Uses the same model resolution and routing steps as **Chat Completions** below (including default model behavior and error handling).
* Supports `stream: true` for SSE streaming, forwarded verbatim from the chosen `llama-server` instance.

### Chat Completions

**Endpoint:** `POST /v1/chat/completions`

Request (example):

```json
{
  "model": "gpt-oss-20b:fast",
  "messages": [
    { "role": "system", "content": "You are a helpful assistant." },
    { "role": "user", "content": "Explain speculative decoding." }
  ],
  "temperature": 0.7,
  "max_tokens": 512,
  "stream": true
}
```

Behavior:

* If `model` is omitted, substitute `default_model` from config. Only an absent field takes this default path. The substituted name is added to the body sent on, so a peer serves the same model rather than its own default.
* If `model` is present but is not a non-empty string (e.g. `null`, a number, boolean, object, or empty string), reject with a 400 `invalid_request_error` (see **Error Model & HTTP Semantics**). A present-but-invalid `model` is treated as a client error rather than an implicit request for the default.
* If `model` cannot be resolved to `(model_name, profile)` defined in the local cookbook, try a cluster peer; return a 404 JSON error only if no peer advertises it (see **Error Model & HTTP Semantics**).
* Otherwise, route according to routing algorithm (see below), and pass the `llama-server` response bytes through unchanged, including SSE bytes for streaming responses. SSE parsing only feeds metrics.

### Models Listing

**Endpoint:** `GET /v1/models`

Response:

```json
{
  "data": [
    {
      "id": "gpt-oss-20b:fast",
      "object": "model",
      "created": 1732113600,
      "owned_by": "node-a",
      "permission": [],
      "root": "gpt-oss-20b",
      "parent": null,
      "metadata": {
        "model": "gpt-oss-20b",
        "profile_id": "fast",
        "profile_description": "Lower context, higher throughput",
        "idle_timeout_seconds": 600,
        "estimated_tokens_per_second": 42.5,
        "parsed_model_params": {
          "n_ctx": 4096,
          "n_ctx_train": 131072,
          "n_slots": 4
        }
      }
    },
    {
      "id": "gpt-oss-20b:quality",
      "object": "model",
      "created": 1732113600,
      "owned_by": "node-a",
      "permission": [],
      "root": "gpt-oss-20b",
      "parent": null,
      "metadata": {
        "model": "gpt-oss-20b",
        "profile_id": "quality",
        "profile_description": "Larger context, more careful settings",
        "parsed_model_params": null
      }
    }
  ],
  "object": "list"
}
```

Implementation notes:

* `owned_by` is set to the `node_id` of the node that hosts the model.
* `created` is a stable Unix timestamp (seconds), not the request time, so a given model reports the same value across requests. For locally served models it is this node's start time; for models advertised by cluster peers it is the owning peer's start time (carried in gossip), so the value is consistent across every front-end node that serves the model. Peers that do not advertise a start time (older versions) fall back to the querying node's start time.
* Metadata includes `model`, `profile_id`, `profile_description`, `idle_timeout_seconds`, `estimated_tokens_per_second` (from learned metrics), and `parsed_model_params` (an object extracted from the instance startup log). Parsed params are persisted per `args_hash` in the metrics snapshot when an instance becomes ready, so they remain available after the instance is evicted and across proxy restarts; a running instance's values take precedence. The llama.cpp version is recorded alongside, and persisted params observed under a different binary than the one currently live are withheld until the next instance startup refreshes them. The field is `null` only for profiles that have never had a ready instance on this node (or whose launch args — and therefore hash — changed since, or whose params predate a llama.cpp upgrade). At default llama.cpp log verbosity it carries the effective context window (`n_ctx`) and the resolved slot count (`n_slots`), both read from the instance's slot-init line. The trained context length (`n_ctx_train`) is present only when the requested context exceeds it, since that is the only case llama.cpp reports it at this verbosity (in a capacity warning); the opposite case is reported at a level this verbosity hides. The model-metadata fields (architecture, layer/head counts, etc.) are additionally populated on older builds or when the instance is launched at raised verbosity, and are `null` otherwise.
* A profile with an external upstream also has `metadata.upstream`: `{ "url": "<upstream url>", "healthy": true }`, where `healthy` is the outcome of its health checks. A profile with only an upstream has no instance to measure, so its `estimated_tokens_per_second` is `0` and its `parsed_model_params` is `null`.
* For models advertised by cluster peers, metadata is `{ "source": "cluster", "advertised_by": "<peer_node_id>", "cluster_url": "<peer_url>" }`.
* When in cluster mode, returns the union of models supported by the cluster.

### Retrieve a Model

**Endpoint:** `GET /v1/models/{model}`

Returns the single model object — the same shape as one element of the `GET /v1/models` `data` array — whose `id` matches the path parameter. The default profile is addressed by the bare model name and any other profile as `model:profile`. The catalog searched is identical to `GET /v1/models`, so a model advertised only by a cluster peer is retrievable too. If no local profile or peer advertises the id, the response is `404 Not Found` with the standard error envelope (`type` `model_not_found`).

### Embeddings

**Endpoint:** `POST /v1/embeddings`

Request (example):

```json
{
  "model": "nomic-embed:default",
  "input": [
    "Llama.cpp is a lightweight C/C++ inference engine.",
    "Mesh proxy nodes can route requests across a cluster."
  ]
}
```

Behavior:

* Resolves `model` to a cookbook profile whose `llama_server_args` include `--embedding`. The example uses the `nomic-embed` model from `cookbook.example.yaml`.
* Forwards the request to a matching `llama-server` instance (or starts one) and returns an OpenAI-compatible embeddings response.
* If no embedding-capable profile exists for the requested model, returns a 404 `model_not_found` error (the endpoint itself is always present; capability is per-profile / per-instance).

### Reranking

**Endpoints:** `POST /v1/rerank`, `POST /v1/reranking`, `POST /rerank`

All three paths are aliases and produce the same behavior. The `/v1/reranking` and `/rerank` paths exist for compatibility with different client libraries.

This endpoint is always exposed by the proxy; whether a given `model` can be used for reranking depends on the configured reranking-capable profiles whose `llama_server_args` include the appropriate reranking flags.

Request (example):

```json
{
  "model": "bge-reranker:default",
  "query": "what does speculative decoding do?",
  "documents": [
    "Speculative decoding speeds up sampling by using a smaller draft model.",
    "Mesh routing picks nodes based on capacity and latency."
  ]
}
```

Behavior:

* Resolves `model` to a reranking-capable profile in the cookbook. The example uses the `bge-reranker` model from `cookbook.example.yaml`.
* Forwards the request to a reranking-capable `llama-server` instance using whatever reranking HTTP endpoint and JSON schema are defined by the deployed `llama-server` version (see `tools/server` docs), and returns its response unchanged.
* If the requested model resolves to a profile whose `llama_server_args` include neither `--rerank` nor `--reranking`, returns a 404 `model_not_found` error with `param: "model"`.
* If the profile is configured for reranking but the `llama-server` instance rejects the request, the instance's error status and body are relayed to the client unchanged.

### Endpoints Summary

| Endpoint | Method | Description |
|----------|--------|-------------|
| `/v1/completions` | POST | Text completions |
| `/v1/chat/completions` | POST | Chat completions |
| `/v1/embeddings` | POST | Embeddings |
| `/v1/rerank` | POST | Reranking |
| `/v1/reranking` | POST | Reranking (alias) |
| `/rerank` | POST | Reranking (bare path alias) |
| `/v1/models` | GET | Model listing |
| `/v1/models/{model}` | GET | Retrieve a single model |
| `/healthz` | GET | Liveness probe |
| `/health` | GET | Liveness probe (llama-server compatibility alias) |
| `/readyz` | GET | Readiness probe |
| `/version` | GET | Proxy version (and llama.cpp version when authorized) |
| `/metrics` | GET | Prometheus metrics |
| `/metrics/json` | GET | JSON metrics |
| `/cluster/nodes` | GET | Cluster node view |
| `/cluster/gossip` | POST | Internal peer gossip (node-to-node) |
| `/admin/prewarm` | POST | Pre-warm a model/profile |
| `/admin/rebuild-llama` | POST | Trigger llama.cpp rebuild |

### Error Model & HTTP Semantics

The proxy follows the same general error envelope and HTTP semantics as OpenAI's API and the `llama.cpp` server (`tools/server`) so that standard OpenAI clients behave as expected ([reference](https://github.com/ggml-org/llama.cpp/tree/master/tools/server)).

#### Error JSON Envelope

Errors that the proxy's request handlers generate on the OpenAI-compatible endpoints, and its API-key authentication, body-read timeout, and draining errors on every endpoint, use a JSON body of the form below. An error response from a `llama-server` instance, an external upstream, or a cluster peer is relayed with its own status and body, except recognized peer saturation 5xx errors and attributed peer drain rejections, which are consumed and retried or waited on. A request the HTTP router rejects before any handler runs, such as one with the wrong method, gets the router's plain response; relayed errors and router rejections need not follow this form.

```json
{
  "error": {
    "message": "human-readable description",
    "type": "short_machine_identifier",
    "param": "optional_parameter_name_or_null",
    "code": "optional_error_code_or_null"
  }
}
```

The fields are:

* `message`: Human-readable explanation of the error, suitable for logs or user-facing messages.
* `type`: Short, machine-readable identifier (e.g. `"invalid_request_error"`, `"model_not_found"`, `"no_capacity"`, `"queue_full"`, `"queue_timeout"`, `"authentication_error"`).
* `param`: Optional name of the offending parameter (e.g. `"model"`, `"max_tokens"`), or `null` when not applicable.
* `code`: Optional, implementation-defined code (string or `null`), which operators can use for finer-grained diagnostics.
* `origin_node_id`: Optional string, present only on locally generated `draining` errors and identifying the generating node. Other local errors omit it; relays preserve the original body and never add or rewrite it.

This is intentionally compatible with the error envelope used by OpenAI and the upstream `llama.cpp` server, so existing client libraries can parse it without modification.

#### Status Codes & Canonical Error Types

The proxy uses standard HTTP status codes with the following canonical mappings:

* `400 Bad Request`:
  * `type`: `"invalid_request_error"` on the inference endpoints. Prewarm and HTTP gossip answer malformed JSON with a plain-text body instead.
  * Conditions:
    * Malformed JSON.
    * An inference request body larger than `request_body_limit_bytes`, whether or not it declares its length, or one that cannot be read. A body of exactly `request_body_limit_bytes` is accepted.
    * Invalid `model` values; other parameter validation is delegated to the backend.
    * Missing required fields.
    * `X-Llama-Mesh-Hops` exceeds `max_hops`.
* `401 Unauthorized`:
  * `type`: `"authentication_error"`.
  * Conditions:
    * API auth enabled and required header missing or invalid.
* `403 Forbidden`:
  * `type`: `"forbidden"`.
  * Conditions:
    * API key is valid but not allowed to access requested resource/model (if such policies are implemented).
* `404 Not Found`:
  * `type`: `"model_not_found"` for unknown models/profiles.
  * May be used for other missing resources if additional endpoints are added.
* `408 Request Timeout`:
  * `type`: `"request_timeout"`.
  * Conditions:
    * Request body read timed out (`body_read_timeout_ms`). This bounds body collection for inference endpoints, administrative prewarm, and HTTP gossip, including HTTPS and h2c ingress. It does not limit subsequent model loading or handler processing.
* `409 Conflict`:
  * Returned by `POST /admin/rebuild-llama` while a rebuild is already in progress. Like prewarm handler errors (`400`, `404`, and `503`), its body is `{"status": "error", "message": "...", ...}` rather than the error envelope. The health probes, including `/readyz` while the node is draining, likewise report `{"status": ..., "message": ...}`.
* `413 Payload Too Large`:
  * Administrative prewarm or HTTP gossip JSON exceeds `request_body_limit_bytes`, including streamed bodies without a declared length. The body is plain text. An inference request body over the limit gets `400` `invalid_request_error` instead.
* `415 Unsupported Media Type`:
  * Administrative prewarm or HTTP gossip received a body without `Content-Type: application/json`. The body is plain text. The inference endpoints do not check the content type.
* `422 Unprocessable Entity`:
  * HTTP gossip received well-formed JSON that is not a gossip message. The body is plain text.
* `500 Internal Server Error`:
  * `type`: `"internal_error"`.
  * Conditions:
    * Unexpected, non-recoverable internal failures not covered by other codes.
* `502 Bad Gateway`:
  * `type`: `"upstream_error"`.
  * Conditions:
    * A request to a local `llama-server` instance failed before its response was complete (for example, the connection was refused or reset, or `upstream_read_timeout_ms` elapsed). Error responses from an instance are relayed with their own status.
    * A request that fell back to a peer after local spawning failed repeatedly got a non-streaming response whose body could not be read.
    * A request to an external upstream ran for `max_request_duration_ms`; any other failure there is served without the upstream.
  * The `message` names the step that failed followed by its underlying causes, for example `Upstream error: error sending request for url (...): operation timed out`.
  * Other failures to get a response from a cluster peer (a connection, handshake, or transport error, or a non-streaming body that breaks off) do not end the request. The node waits for cluster capacity to change and routes the request again, to a peer or a local instance. While it waits, the request can still fail with `queue_timeout` or `draining`. If the peer was the fallback after repeated local spawn failures and never responded, the client gets the original local error instead.
* `503 Service Unavailable`:
  * `type`: `"no_capacity"`, `"queue_full"`, `"queue_timeout"`, `"spawn_failures_exhausted"`, `"upstream_unavailable"`, or `"draining"`.
  * Conditions:
    * `no_capacity`: No node or instance has capacity to serve the request.
    * `queue_full`: Per-model or global queue is full (always 503, not configurable).
    * `queue_timeout`: Request waited in queue longer than `max_wait_in_queue_ms`.
    * `spawn_failures_exhausted`: Local instance spawn failed repeatedly and no peer could serve the request.
    * `upstream_unavailable`: Only an external upstream serves the profile on this node, the request is served without it (see **External Upstreams**), and no peer advertises the profile.
    * `draining`: Node is shutting down and not accepting new requests.

For inference `503` responses it generates and draining rejections, the proxy includes a `Retry-After` header hinting how long to wait before retrying: `5` seconds for transient conditions (`queue_full`, `queue_timeout`, `draining`), `10` seconds for `upstream_unavailable`, and `30` seconds for capacity-bound conditions (`no_capacity`, `spawn_failures_exhausted`). Prewarm spawn/admission failures and health/readiness `503` responses do not include this header.

### Health and Readiness

The proxy exposes standard Kubernetes-style probes:

* `GET /healthz` (also available as `GET /health` for llama-server compatibility):

  * 200 if process up, config parsed, and:

    * At least one model is defined in cookbook, AND
    * `llama.cpp` binary exists.
  * Non-200 (503) otherwise.
  * A forwarding-only node, a cluster member (`cluster.enabled`) with an empty cookbook, returns 200 without either: it routes every request to its peers and never starts an instance.

* `GET /readyz`:

  * 200 only if all of:

    * Not draining or shutting down.
    * `llama.cpp` binary exists.
    * At least one model is defined in cookbook.
  * Response body includes a `can_spawn` boolean field indicating whether the node has resources to spawn new instances.
  * Returns 503 if draining, no binary, or no models configured.
  * A forwarding-only node needs neither models nor a binary: it returns 200 with `can_spawn: false` while it is not draining and has a peer it could forward a request to (one that is not stale, is ready, is not blocked by its circuit breaker, and advertises at least one model), and 503 otherwise.

For full semantics (including drain/shutdown behavior), see **Health, Readiness, and Shutdown** below.

### Metrics

* `GET /metrics` -> Prometheus-style metrics (canonical source for real-time scraping).
* `GET /metrics/json` -> JSON-encoded metrics for ad-hoc inspection or tooling.

Key `proxy_*` series exposed. Gauges reflect the current moment; most counters are cumulative and persist across restarts via the metrics snapshot. Several are per-process and reset on restart instead: the **Abandoned requests**, **Streaming** and **External upstreams** groups, `proxy_instances_crashed_total`, and the `proxy_queue_wait_*` counters.

* **Request handling** — `proxy_requests_total`, `proxy_errors_total`, and `proxy_current_requests` count inference requests admitted into routing, their errors, and those still in flight, respectively. They exclude failures before routing admission, such as authentication, body/JSON parsing, invalid model values, and local endpoint incompatibility. A request held for an external upstream, waiting its turn or sent and not yet answered in full, is in flight.
* **Abandoned requests** (per-process, reset on restart) — `proxy_requests_abandoned_total` (inference requests whose client went away before they were answered, each logged as `request_abandoned`; `requests_abandoned_total` in `/metrics/json`).
* **Queueing** — `proxy_queue_length` (waiting now), `proxy_queue_drops_total{reason}` (`full` / `timeout` / `global_limit`), `proxy_queue_wait_total_ms` and `proxy_queue_wait_count` (cumulative wait time and count), `proxy_queue_pending_tokens`.
* **Node resources** — `proxy_node_active_instances`; `proxy_node_effective_vram_mb` / `proxy_node_max_vram_mb` (VRAM used for admission vs the configured guardrail) and the `_sysmem_` equivalents; `proxy_node_llamesh_vram_mb`, `proxy_node_llamesh_sysmem_mb` (VRAM and system memory attributed to llamesh-managed instances), `proxy_node_external_vram_mb`, `proxy_node_device_vram_used_mb`, `proxy_node_device_vram_total_mb`; `proxy_node_gpu_telemetry_available` (1/0).
* **Cluster health & recovery** — `proxy_circuit_breaker_state{peer}` (0=closed, 1=open, 2=half-open), `proxy_wedged_instances_killed_total` (local instances stopped by the wedged-instance watchdog), `proxy_instances_crashed_total` (local instances that exited abnormally — a fault signal or non-zero exit, excluding a graceful `SIGTERM` — observed by the liveness check; per-process, resets on restart).
* **Streaming** (per-process, reset on restart) — `proxy_peer_stream_body_aborts_total` (forwarded peer streams whose body aborted mid-stream), `proxy_skipped_stream_cleanups_total` (cleanups skipped during shutdown), `proxy_token_counting_disabled_total`.
* **External upstreams** (per-process, reset on restart; present when the cookbook names an upstream) — `proxy_upstream_healthy{model}` (1/0), `proxy_upstream_requests_total{model}` (responses relayed from the upstream, whatever their status), `proxy_upstream_failures_total{model}` (requests sent to the upstream that got no response and were served without it). `model` is the profile's `model:profile`. Requests an upstream serves are not counted in the `proxy_hash_*` family.
* **Per model:profile** — the `proxy_hash_*` family (`requests_total`, `errors_total`, `tokens_generated_total`, `total_latency_ms`, `p95_latency_ms`, `peak_vram_mb`, `peak_sysmem_mb`), labeled by `hash` (the profile's args hash) and `names` (comma-separated display names). `proxy_hash_p95_latency_ms` is a gauge over the last 100 locally served request latency samples. Names are sorted lexically so an unchanged name set retains the same label value across restarts.
* **Build** — `proxy_build_info{version=...,llama_cpp_version=...}` (info series, value `1`; aggregate with `count by (version) (proxy_build_info)`).

### Cluster / Admin

* `GET /cluster/nodes` -> current view of nodes and their capacities.
* `POST /cluster/gossip` -> internal peer gossip endpoint (used by nodes to exchange state). When Noise is enabled without cluster mTLS, plain HTTP gossip is rejected. With both disabled it is accepted without authentication, even when API auth is enabled (see **Cluster / Mesh Design > Security**).
* `POST /admin/prewarm` -> request pre-warming with JSON `{"model":"name:profile"}`, resolved only against the local cookbook. Success returns 200 `{"status":"ok","message":"Model prewarmed"}`; a missing or non-string `model` returns 400 `{"status":"error","message":"Missing model field"}`, an unresolved model returns 404 `{"status":"error","message":"Model not found"}`, a profile with only an external upstream returns 400 `{"status":"error","message":"..."}` because it has no instance to start, and a spawn/admission failure returns 503 `{"status":"error","message":"..."}`. A cold prewarm starts loading without waiting for readiness.
* `POST /admin/rebuild-llama` -> trigger on-demand `llama.cpp` rebuild.

While draining, both administrative POST handlers reject new authorized requests with 503, error type `draining`, and `Retry-After: 5`, including over existing connections. Authentication and drain admission are checked before reading a prewarm body; its configured body deadline and byte limit still apply to admitted requests. Prewarm rechecks draining after body extraction before starting work.

---

## Request Lifecycle

### 1. Accept Request

* Parse HTTP request.
* Enforce auth (if enabled).
* Parse JSON and extract `model`, `stream`, and other settings.
* Attach or generate a `session_id`:

  * Prefer header `x-session-id` if present.
  * Otherwise, generate ULID/UUID.
* Log an entry with `request_id`, `session_id`, `model`, `node_id`.

### 2. Model Resolution

* Parse `model` string as `<model>[:<profile>]`.
* Look up in cookbook:

  * If `<profile>` omitted, use profile with `id == "default"` if present.
* If the profile has an external upstream that is healthy, the request is sent there, as described under **External Upstreams** in the cookbook reference, and the steps below are skipped. They apply when the profile has no upstream, and when the request is served without it. A profile with only an upstream is then treated as not found locally, except that the error when no peer supports it is `503` `upstream_unavailable`.
* If not found locally:

  * If cluster is enabled, check whether any cluster peer supports the model. If a peer supports it, forward the request to that peer.
* If not found locally and no cluster peer supports it:

  * Return JSON error: `{ "error": { "type": "model_not_found", "message": ... } }` with 404.

### 3. Routing (Cluster vs Local)

If `cluster.enabled == false`:

* Route locally (see Local Node Routing below).

If `cluster.enabled == true`:

* Pull latest cluster snapshot (gossip data):

  * For each node: models supported, resource usage (including external VRAM when device telemetry is available), tokens/sec, queue lengths, loaded models, ready state, etc.
* Filter candidate nodes:

  * Node supports requested `(model, profile)`.
  * Node not in drain/shutdown state (`ready` flag is true).
  * Node's circuit breaker is not open.
  * Node has been seen within `max(3 × gossip_interval_seconds, 15)` seconds (staleness check).
* `prefer_local`: Forwarded requests (hops > 0) prefer local service when the node can serve the profile; otherwise onward forwarding remains possible, subject to the hop limit.
* For models absent from the local cookbook, select only among eligible peers, preferring a peer with the model loaded, then the lowest total queue length. For locally resolved models, score each candidate using the following formula:

```
score = load_score + cold_start_cost - performance_bonus

load_score = (queue_length * 50) + (effective_current_requests * 50)

cold_start_cost:
  Model already loaded:               0
  Model fits without eviction:       +30
  Model needs eviction:             +500 + (eviction_count * 200)
  Model cannot fit:               +10000

performance_bonus = min(tps, 200) * 5 + min(remaining_slots, 4) * 50
```

`effective_current_requests` adjusts the gossip-based in-flight count to close the staleness window between gossip ticks:
  * For peers: `peer.current_requests + pending_forwards_to_peer`, where `pending_forwards_to_peer` is the number of requests this node has forwarded to that peer that have not yet completed. This makes bursts visible to the scorer immediately instead of after the next gossip tick.
  * For self: `self.current_requests - sum(pending_forwards_to_all_peers) - requests_held_for_external_upstreams`. The edge counter includes forwarded-out requests and requests held for external upstreams, which don't consume local GPU, so we subtract them to reflect true local processing load.

Lowest score wins.

* Peers with the model already loaded are preferred (reflected in cold_start_cost of 0).
* If no candidate is available, the router waits on a capacity notification rather than returning an immediate 503. Router capacity waits and local queueing share one `max_wait_in_queue_ms` deadline, taken from the resolved profile or the node default for a model absent from the local cookbook; `0` means no limit. A model absent locally returns `404` if only stale peers advertise it (using the peer-selection staleness window above); non-stale peers still count while not ready, draining, or circuit-open. A model already selected for this request waits out that deadline instead of returning `404`.

* When a peer reports saturation, cannot be reached, or already has a recovery probe in flight, the router selects again at once without it. Each candidate, including this node, is tried at most once before the request waits; after the wait, every peer is a candidate again. A capacity notification that arrives during the attempts ends the following wait immediately.
* A peer whose non-5xx response to a non-streaming request breaks off before its body is complete may already have generated the result, so the request is not sent again: the client gets `502` `upstream_error`.
* A complete peer response with exactly `503`, `error.type == "draining"`, and `error.origin_node_id` equal to the dispatched peer's node ID triggers immediate reselection, without waiting for capacity. That peer stays excluded until the request next waits for capacity, even if later gossip advertises it as ready. A newly selected self enters local acquisition in the same request. If no candidate remains, ordinary routing waits within the same queue deadline; spawn-failure fallback instead returns its original local error after exhausting peers.
* Legacy drain responses without an origin, malformed origins, and drains attributed to another node pass through unchanged. All complete `503 draining` responses are neutral for the immediate peer's circuit breaker and do not alter shared peer readiness. Exclusions are request-local and apply to every peer dispatch path, including spawn-failure fallback.

* If chosen node == self:

  * Route locally.
  * If local spawning fails repeatedly (3 consecutive failures), fall back to forwarding to a peer that supports the model before returning an error.
* Else:

  * Forward request to chosen node using Noise encryption when enabled, or HTTP/TLS/mTLS when Noise is disabled, fully streaming response back to client. A failed Noise attempt does not downgrade transport.

### 4. Local Node Routing

On chosen node (or standalone):

1. Look up or create a **model context** structure that tracks:

   * Existing instances for this `(model, profile)`.
   * Per-model queue.
2. Prune any crashed instances before attempting to find or spawn an instance.
3. For each instance, check:

   * `in_flight_requests < max_concurrent_requests_per_instance` (where 0 means unlimited).
   * Instance is not in `draining` state (from binary swap drain).
4. If at least one instance has capacity:

   * Scan all matching instances under read lock, track the one with fewest in-flight requests.
   * Upgrade to write lock on the winner, re-check capacity (handles races).
   * Dispatch the request to that instance. Requests to local instances share one HTTP client that retires idle pooled connections after 2 seconds, well below `llama-server`'s 5-second keep-alive. Streamed requests are sent with `Connection: close`, because `llama-server` closes its connection after every streamed response without announcing it. Together these ensure a request is never sent on a connection the instance is closing.
5. If no instance has capacity and total instances < `max_instances` for that profile and resource guardrails allow:

   * Reserve the capacity slot (per-profile and node-wide) and estimated VRAM/sysmem before releasing the instances lock. Slot accounting transfers to the instances map on insertion; memory commitments follow the process through loading and teardown, including cancellation and failure cleanup.
   * Start a new instance with spawn retry and port rotation (up to 3 retries on OS-level failure).
   * After spawn, perform post-spawn race detection as defense in depth: if another request somehow raced and consumed capacity, kill the just-spawned process to avoid waste (with reservations gating admission, this path is not expected to fire).
   * Queue the request until the instance is ready.
6. If no new instance can be started (due to guardrails or `max_instances` reached):

   * If per-model queue length < `max_queue_size_per_model` (or unlimited when 0) and global queue < `max_total_queue_entries` (or unlimited when 0):

     * Enqueue the request.
   * Else:

     * Return 503 with `queue_full` error.

**Queue wait behavior:**

* Each request has a `max_wait_in_queue_ms` configured globally or per model.
* A `max_wait_in_queue_ms` of 0 means infinite wait (no timeout).
* After enqueueing, recheck admission, including capacity obtainable by evicting idle instances, to close notification races. Periodic maintenance also rechecks queued profiles against current memory usage so an external GPU consumer freeing memory can unblock them without an instance lifecycle event. A spawn attempt that cannot free enough memory logs an `insufficient_resources` warning with the memory figures; these rechecks log the same entry at `DEBUG`, so a request that waits for memory does not repeat the warning on every maintenance tick.
* An abandoned spawn wakes queues after its retained memory commitment is released, including when child reaping outlives the cancelled request.
* Removed instances are cleaned up independently of the requesting future. Cancellation cannot strand later victims in an eviction batch or suppress the wake after memory is released. Capacity-driven eviction defers that wake until the contender finishes admission or abandons it, preserving its opportunity to claim the freed capacity.
* The timeout runs from when the router starts looking for capacity, so time spent waiting in the router before the request was queued locally counts toward it. If it passes while the request is waiting (and the timeout is non-zero):

  * Remove it from the queue and return 503 `queue_timeout`.
* A request that is cancelled while queued, for example because its client disconnected, is removed from the queue, so it no longer counts toward the queue length or the queue limits.

**Priority token fairness:**

A priority token system prevents queue bypass. When a request is dequeued, it receives a priority token that guarantees it will be served next, preventing newly-arriving requests from stealing capacity ahead of queued requests.

### 5. Instance Management

Each instance is a `llama-server` process spawned by the proxy:

* On spawn:

  * Allocate a local TCP port (e.g. via OS or preconfigured port range).
  * Build command line from cookbook `model_path` + `llama_server_args` plus auto-assigned `--host`/`--port` and defaults (`-c 0`, `--fit off`):

    * Example:

      * `/path/to/llama-server -m /models/gpt-oss-20b-q4_K_M.gguf --alias gpt-oss-20b-fast -c 32768 -b 2048 --host 127.0.0.1 --port 8200 ...` (host `127.0.0.1` and a port chosen by the proxy, unless the profile sets `--host` or `--port`)
  * Inject `LD_LIBRARY_PATH` (prepends the binary's parent directory) to ensure shared libraries are found.
  * Record `start_time`, assigned `instance_id`, and estimated usage.

* Health checking:

  * Uses the `/health` endpoint on the `llama-server` instance exclusively.
  * The proxy polls `/health` until it returns `200` (ready) or the overall `startup_timeout_seconds` budget elapses. Each individual probe is bounded by its own short request timeout, so a server that accepts the connection but never responds cannot stall the readiness loop past that budget.
  * If startup/readiness fails after a process has spawned:

    * Mark instance as failed, emit error logs.
    * Track consecutive spawn failures per request. After 3 consecutive failures (which covers the cold-start OOM recovery stages plus one additional attempt), the node gives up on local spawning.
    * If the node is part of a cluster, the router attempts to forward the request to a peer that supports the model before returning an error to the client.
  * If the process itself cannot be started (for example, the binary cannot be executed), the spawn is retried on another port unless the profile fixes the port, and the final failure is returned as a `500` error without peer fallback.

* Startup log parsing:

  * The proxy parses `llama-server` startup logs to extract model parameters. At default log verbosity it reads the effective context window (`n_ctx`) and the resolved parallel-slot count (`n_slots`) from the slot-init line, plus the trained context length (`n_ctx_train`) when llama.cpp reports it in a capacity warning, which it does only when the requested context exceeds the trained one; the model-metadata block (`n_layer`, architecture, etc.) is also parsed when present (older builds or raised verbosity). Both the current and the historical spellings of these lines are accepted, so a pinned older `llama.cpp` keeps parsing. These are exposed in `/v1/models` metadata as `parsed_model_params`.

* Idle eviction:

  * Background eviction loop runs every 10 seconds.
  * Each instance tracks `last_activity_time`.
  * If `now - last_activity_time > idle_timeout_seconds` and `in_flight_requests == 0`:

    * Terminate instance gracefully.
  * Fallback timeout of 300 seconds is applied if no profile-specific timeout is set.

* Background monitoring:

  * Background task detects and removes crashed instances.
  * Background task samples memory (VRAM and system memory) every 10 seconds continuously, not just during cold-start.

* Wedged-instance watchdog (`wedge_detector`, opt-in, disabled by default):

  * A request whose `llama-server` accepts it then goes silent (the connection stays open but no response bytes arrive) keeps `in_flight_requests > 0` forever. That instance is never idle-eligible (idle eviction requires `in_flight_requests == 0`) and the held slot keeps `current_requests > 0`, so a graceful drain (`wait_for_drain`) cannot complete until the process is killed by hand. `upstream_read_timeout_ms`, when set (it is 0, disabled, by default), bounds this per request — for every request to a local `llama-server`, and, on the same setting, for the response body of a *streaming* request forwarded to a cluster peer over the Noise transport (each body chunk is read under a per-chunk inactivity timeout), so a peer that goes silent mid-stream cannot pin the forwarding node's slot either. A *non-streaming* peer forward buffers the peer body and retries when an error response cannot be read completely (re-forwarding), so it is intentionally not bounded by this timeout: the serving node's own timeout and watchdog, if enabled there, bound a stalled instance, and TCP keepalive detects a peer that has disappeared (see [Timeouts](#timeouts)). The watchdog is the instance-level complement (local instances only).
  * When enabled, a background task samples each Ready, slot-holding instance's per-process CPU (procfs `utime + stime` delta) and GPU (NVML per-process `sm_util`) every `sample_interval_ms`. An instance that is flat at ~0% CPU **and** ~0% GPU while holding a slot for a request that is waiting on it (see streaming backpressure below) continuously for `window_ms` is judged wedged and stopped — making the stuck upstream call error out so the slot releases through the normal request-cleanup path (the same effect as an operator killing the PID).
  * Unlike a wall-clock timeout, the activity signal distinguishes a slow-but-active generation (CPU or GPU busy) from a true hang (both flat), so it does not abort legitimately long or non-streaming requests. A real GPU-bound decode reports `sm_util > 0` even when CPU is idle and is never flagged. On a GPU node the watchdog only trusts an *absent* per-process GPU reading as "idle" after it has seen per-process utilization report a busy process at least once on that node *and* the current NVML sweep returned a complete picture (no device errored); until then it does not act on idle CPU alone. A node with no NVML GPU is treated as "GPU activity unknown" — so a non-NVIDIA GPU (Metal/ROCm/Vulkan) is never wrongly flagged — unless the operator sets `cpu_only: true` to assert the node has no GPU of any vendor, in which case idle CPU while holding a slot is itself the signal.
  * Kills increment `proxy_wedged_instances_killed_total` and log an `instance_wedged` warning. Killing a wedged process releases *all* its slots, which is correct because a process flat on both CPU and GPU while a request waits on it is not making progress on that request.
  * Streaming backpressure: for a `stream: true` request, the slot is held until the *downstream client* has consumed the body. When a client stops reading, `llama-server` finishes generating into its own buffers and then sits idle with the response undelivered, which would otherwise be indistinguishable from a hang. The proxy therefore tracks each instance's streaming responses that are waiting on their clients: a chunk was handed to the client connection's writer, which has not asked for the next one because it cannot yet send what it holds. Such requests do not count as waiting on the instance, so an instance whose in-flight requests are all blocked on their clients is never flagged, however long the clients pause; a client that stops reading but keeps its connection open holds its slot until it resumes or disconnects. An instance that is idle while any request is still waiting on it is flagged as before, even if other requests on it are blocked on their clients, and stopping it ends those streams as well.

* Eviction tenure (for competing models):

  * When a request needs a model that does not fit without freeing capacity, the router may drain an instance of a *different* model to make room (see the routing score's eviction terms above).
  * `min_eviction_tenure_secs` (default 15) protects a *busy* instance: an instance that still has its own requests queued is not drained for a competing model until it has served at least this long, so a freshly spawned instance with a backlog is not immediately reclaimed. Once an instance goes idle with an empty queue, however, it yields to a waiting competitor immediately regardless of tenure (the drain fires on `tenure_expired || own_queue_empty`). `0` removes the protection entirely.
  * Configured globally in `model_defaults` and overridable per profile in the cookbook. This is independent of idle eviction, which reclaims instances of the *same or any* model once they pass `idle_timeout_seconds` with no in-flight requests.

* Draining:

  * Instances have a `draining` flag. Draining instances do not receive new requests but continue serving in-flight requests until completion.
  * Drains scheduled for competing demand can be cancelled when that demand disappears. Cookbook, binary-update, and recovery drains remain mandatory.
  * Used during binary swap (see Build Manager) and graceful shutdown.

### 6. Streaming & Backpressure

Once an instance is selected and ready:

* Proxy takes the OpenAI-style request, resolves `model` to a backend profile, and forwards it to the corresponding `llama-server` OpenAI endpoint (`/v1/chat/completions`, `/v1/embeddings`, etc.) without changing field names or semantics beyond model/profile mapping and removing `stream` when it is `true` on embedding or rerank requests.
* Hop-by-hop header fields (RFC 9110 §7.6.1) are never relayed, in either direction, on any path (local instance or cluster peer, streaming or not): `Connection` and every field it names, `Keep-Alive`, `Proxy-Authenticate`, `Proxy-Authorization`, `Proxy-Connection`, `TE`, `Trailer`, `Transfer-Encoding`, and `Upgrade`. The client's connection to the proxy and the proxy's connections to instances and peers each manage their own persistence and framing, so, for example, the `Connection: close` that `llama-server` sends when it retires a pooled connection does not close the client's connection. `Host` and `Content-Length` are set for each outbound request.
* For streaming:

  * Establish an HTTP connection to `llama-server` via reqwest.
  * Pipe response body to client using `Body::from_stream` via a streaming pipeline.
  * A `CleanupStream` wrapper parses SSE chunks to count tokens for metrics.
  * A `RequestGuard` RAII pattern ensures metric cleanup on client disconnect.

If the request is proxied cross-node:

* The same streaming behavior applies:

  * Client <-> Node A <-> Node B <-> `llama-server`.
* Each hop runs in backpressure-aware mode.

### 7. Completion & Metrics

* When a request finishes or errors:

  * Update per-instance and per-model metrics:

    * Latency, tokens/sec, token counts, memory usage snapshots.
  * Write relevant info to logs (with `session_id` and `request_id`).

---

## Memory & Resource Guardrails

Before admitting a new instance, the node verifies resources using fresh telemetry. It samples again immediately before every process spawn, including retries; device usage is never cached at proxy startup.

1. Sample VRAM/sysmem attributed to managed processes, including processes removed from the instance map but still stopping.
2. Sample device-wide GPU memory when telemetry is available.
3. Compute non-evictable external VRAM from observed allocations, then add memory promised to pending or loading instances that has not yet been allocated:

   ```text
   external_vram = max(device_used_vram - observed_managed_vram, 0)
   unallocated_commitment = sum(max(startup_estimate - process_observation, 0))
   effective_vram = observed_managed_vram + external_vram + unallocated_vram_commitment
   effective_sysmem = observed_managed_sysmem + unallocated_sysmem_commitment
   ```

   A pending spawn has no observed allocation and reserves its full estimate. Loading processes retain at least that estimate until readiness; afterward, live observations replace it independently for each available memory dimension. Missing process telemetry retains the estimate conservatively, which may overcount allocation already included in device usage. If device telemetry is unavailable, `external_vram` is 0. Commitments are released on confirmed process exit, not merely on removal from the routing map.
4. Estimate additional usage for the candidate using positive learned memory values (keyed by llama-server launch args hash), falling back independently to optional cookbook VRAM/sysmem estimates. Check and reserve under the instances write lock so concurrent admissions see each other's commitments. A pre-exec retry counts its own existing commitment exactly once.
5. If starting instance would exceed `max_vram_mb` or `max_sysmem_mb`:

   * Try to free space by:

     * Stopping least-recently used **idle** instances.
   * Recompute usage.
   * If still cannot start:

     * Queue the request and wait for capacity, subject to queue-length limits (`queue_full`) and the configured queue-wait timeout (`queue_timeout`); there is no configuration switch for immediate `no_capacity` rejection.

External VRAM is never counted as evictable capacity. Eviction simulation subtracts each idle instance's exact contribution from the same accounting snapshot; unmapped stopping processes are not eviction candidates. Admission re-plans if reservations changed before committing an eviction. Peer headroom uses the same commitment-aware accounting.

### Cookbook Estimates

Profiles may define optional `estimated_vram_mb` and `estimated_sysmem_mb` values. These provide startup admission estimates until a completed load supplies positive learned values for the corresponding dimension. A positive RSS sample does not replace an unavailable VRAM estimate with zero. With neither an estimate nor usable learned data, that dimension remains unknown and cannot be reserved in advance.

### Learned Memory

Memory usage is automatically learned at runtime:

* **VRAM**: Sampled via NVIDIA NVML (if available)
* **Device VRAM**: Device-wide NVML memory telemetry is sampled to account for non-llamesh GPU consumers.
* **System memory**: Sampled via `/proc/[pid]/status` (VmRSS)
* **Continuous sampling**: Memory is sampled every 10 seconds. Only ready instances contribute learned values, so a partial load cannot replace a full startup estimate. Reserved memory is never recorded as an actual observation.
* **Peak tracking**: Uses atomic `fetch_max` so values can only grow over the instance lifetime, capturing the true peak usage.

Learned values are persisted in the metrics JSON file (at `metrics_path`) and keyed by a SHA-256 hash of the llama-server launch arguments. This means:

* Changing context size, batch size, or other args creates a new memory estimate.
* The system learns once and remembers across restarts.

### Cold-Start OOM Recovery

On cold start (no learned memory for the launch arguments), only evidence of memory pressure triggers recovery: an allocation error in the server output, `SIGKILL`, or exit code 137. Other startup failures, such as an invalid flag or missing model file, do not trigger eviction. Each argument hash can start one recovery sequence per minute.

1. **Attempt spawn**: Admission uses cookbook memory estimates when available. If both memory estimates are zero, only one such load may proceed on a node until it becomes ready or exits. Estimated loads still use normal capacity checks.
2. **Stage 1 (idle eviction)**: On a suspected OOM, evict all idle instances and retry.
3. **Stage 2 (graceful eviction)**: If there were no idle instances or the retry also indicates OOM, drain remaining instances for up to `shutdown_grace_period_seconds`, evict them, and retry.
4. **Other startup failures**: Back off between retries, bounded by the queue deadline.
5. **Peer fallback**: If `consecutive_spawn_failures >= 3`, forward the request to a cluster peer that supports the model, trying the next one when a peer cannot be reached.
6. **Failure**: If no peer can serve the request (or standalone mode), return `spawn_failures_exhausted` error with `Retry-After: 30`.

Once a cold-start instance successfully starts, its peak memory is sampled and learned for future scheduling.

---

## `llama.cpp` Build & Upgrade Manager

Each node is responsible for its local `llama.cpp`.

### Responsibilities

* Maintain a git clone at `repo_path`.
* Periodically check for updates:

  * Fetch branches and tags, check out the configured ref, attempt `git reset --hard origin/<ref>` for non-tags, and resolve `HEAD` to detect the commit. Tracked local edits in an existing branch checkout can be discarded.
* On update:

  * Configure and build `llama.cpp` with configured `build_args` and `build_command_args`. New build directories are always named `<build_path>-<commit>_<inputs-id>`, including when both lists are empty, where `inputs-id` is the first 8 lowercase hex digits of SHA-256 over the JSON encoding of `[build_args, build_command_args]`. Changing either list selects a different build identity even when the commit is unchanged; reported versions remain the commit alone.
  * Reuse a verified binary for the current commit and inputs in the suffixed directory first. Otherwise, reuse a verified legacy `<build_path>-<commit>` only if its `.llamesh-build-inputs` file contains exactly the current inputs id, or if the stamp is absent and `binary_path` already resolves to its binary. In the latter case, atomically stamp the live legacy build with the current inputs id and assume it matches, without rebuilding, swapping the symlink or draining instances. If neither candidate qualifies, build in the suffixed directory.
  * A build directory that holds no `llama-server` binary when the node first builds into it is left over from an earlier run whose build never finished, and is deleted so the build starts from scratch. A crash or power loss during a build can leave object files truncated, often to zero bytes, but newer than their sources, which the build tool treats as up to date, so reusing the directory would fail every later build of that commit. Retries within the same run reuse the directory and build incrementally.
  * `keep_builds` controls how many previous (non-active) builds are retained for rollback (default 3); the build the live binary currently resolves to is always kept in addition, regardless of this count or age. Only builds that contain `bin/llama-server` count; an inputs stamp alone does not make a build complete. Cleanup, which runs after a new build is activated, removes build directories without a binary, which a build that failed or was interrupted leaves behind, and considers both legacy `<build_path>-<commit>` and current `<build_path>-<commit>_<inputs-id>` directories. Both forms count toward retention; other directories next to them, and any directory that resolving the configured `binary_path` passes through (including one that only holds a symlink along the way), are left alone.
  * Run smoke test:

    * `llama-server --help` must exit successfully. No model is loaded and no prompt is run.
  * If smoke test passes:

    * Atomically swap symlink at `binary_path` to the new binary.

### Non-Disruptive Binary Swap

When a new binary is ready:

* The symlink swap signals `binary_swap_notify`, which triggers instance draining.
* No-op checks are recognized: when the verified binary for the current commit and build inputs
  is already what the symlink resolves to, no swap is performed or signaled,
  so running instances are not drained (build directories are
  immutable, so an identical resolved path implies an identical binary).
* **Version-aware drain**: All existing instances are marked as draining (they stop accepting new requests but continue serving in-flight requests).
* An instance whose spawn began before the swap is drained too, even if it enters the instance map after that drain pass.
* New requests spawn fresh instances using the new binary.
* Drained instances are terminated when their in-flight request count hits 0.

On build failure:

* Log error and keep using old binary.
* Expose status in metrics and admin endpoints.
* Build status (`is_building`, `last_build_error`, `last_build_at`) is exposed in the metrics JSON and admin endpoints.
* The initial build at startup is retried with backoff over roughly the first
  twenty minutes (10s, 30s, 1m, 2m, 5m, 10m) to ride out boot-time network/DNS
  bring-up; the rebuild lock is released between attempts, and the retry loop
  stops early if a concurrent (e.g. manually triggered) rebuild succeeds.
  Scheduled updates retry after 30, 120, and 300 seconds following the initial
  failure. Manual rebuild failures are not retried.

Manual control:

* `/admin/rebuild-llama` endpoint triggers immediate rebuild.
* Returns `409 Conflict` if a rebuild is already in progress.
* Optional config to pin specific commit or version.

---

## Cluster / Mesh Design

### Node Discovery

Peer discovery uses two complementary methods, both additive:

* **mDNS (primary, automatic LAN discovery)**: Enabled by default. Nodes advertise and discover peers on the LAN using the `_llama-mesh._tcp.local` service name. No peer list is required for single-subnet deployments, but discovery does not grant membership: the nodes must still share a cluster token.
* **Explicit peer URLs (secondary)**: For WAN or cross-subnet connections, peers can be listed explicitly in `cluster.peers`. These are merged with mDNS-discovered peers.

Advertisements automatically track interface addresses compatible with the configured listener: IPv4 for `0.0.0.0`, IPv6 for `[::]`, or the specific bound address. Each service uses a distinct SRV hostname so other services on the same host cannot contribute incompatible cached addresses. Self-advertisements are ignored, endpoint updates replace the previous discovered address, and orderly shutdown withdraws the service.

Discovered endpoints prefer IPv4 and otherwise use bracketed IPv6, including unique-local addresses. IPv6 link-local addresses are excluded because the cluster URL transports do not support zone identifiers; use IPv4 or an unscoped IPv6 address for discovery. An IPv6 wildcard listener advertises IPv6 only, without assuming platform-specific IPv4 dual-stack behavior.

When direct gossip advertises a loopback placeholder, the receiver can infer a routing endpoint from the connection's source IP and the advertised listener port and scheme. Locally inferred endpoints follow subsequent direct gossip when those values change; the ephemeral TCP source port is never used. Same-host peers can refresh loopback endpoints, but a loopback source cannot replace an existing non-loopback route. Missing or unusable source information preserves the prior endpoint and its local provenance. A current non-loopback advertisement takes precedence, and previously advertised, configured, or transitively learned non-loopback routes remain protected from source-based replacement. Configured seed matching uses the node ID or an equivalent existing URL without DNS alias inference. Provenance is never serialized or accepted from another node; raw mDNS records remain discovery candidates rather than routing authority. Recovery of stale transitive routes or arbitrary seed aliases requires separate identity-bound endpoint reconciliation.

Received mDNS record TTLs use widened expiration arithmetic so large values cannot overflow intermediate calculations and terminate the discovery worker. The regression suite exercises received packets in an isolated network namespace and verifies subsequent discovery and daemon responsiveness.

First gossip tick fires immediately on startup (no initial delay).

### Gossip Metadata

Every `gossip_interval_seconds`, nodes exchange metadata including:

* `node_id`, `version` (proxy version), `llama_cpp_version` (llama.cpp commit of the binary currently serving, or `unknown` if it cannot be determined), supported models.
* `loaded_models`: Which models are currently loaded and running.
* `model_stats`: Per-model metrics including tokens per second, queue length, and VRAM/sysmem estimates: positive learned values, otherwise cookbook estimates, otherwise 0, independently for each memory dimension.
* `ready` flag: Whether the node is ready to serve (false when draining or binary is unavailable).
* `known_peers`: List of known peers for transitive discovery (peers learn about peers-of-peers).
* Current capacity and resource usage.

Gossip state is ordered per sender. Each process stamps the state it sends with a random `gossip_epoch`, chosen at startup, and a `gossip_seq` that increases with every round. A receiver ignores state from the same process that is not newer than the state it holds, so a delayed message cannot undo a later one, such as a drain announcement. State from a different process of the same node is accepted unless that process started earlier than the one whose state is held; a delayed message from a previous process that started in the same second can be applied once, and is replaced by the current process's next round. Messages from older versions, which lack these fields, are accepted unless the receiver holds current ordered state for that node. Once the stored state is older than `max(3 * gossip_interval_seconds, 15)` seconds, any state is accepted, so a node can always rejoin. A rejected message does not refresh the sender's last-seen time or add the peers it lists.

### Loop Prevention

The proxy attaches a `X-Llama-Mesh-Hops` header to forwarded requests. This is incremented at each hop. If the count exceeds `max_hops` (configurable, default 10), the request is rejected with a 400 Bad Request error.

### Security

**Noise Protocol (Primary)**

The proxy uses the Noise Protocol Framework (`Noise_XX_25519_ChaChaPoly_SHA256`) for encrypted inter-node communication:

* **Automatic node keys**: Noise static X25519 keys are auto-generated on first run.
* **Perfect forward secrecy**: Each session uses ephemeral keys.
* **HMAC-SHA256 cluster token**: Shared secret proves cluster membership during handshake.
* **TOFU (Trust-On-First-Use)**: SSH-style peer trust model. New peer keys are automatically accepted on first connection.
* **Key pinning**: Enterprise deployments can explicitly pin allowed node public keys via `allowed_keys`, effectively disabling TOFU.
* **Single-port multiplexing**: Protocol detection (`protocol_detect.rs`) distinguishes TLS, HTTP/1.1, prior-knowledge cleartext HTTP/2 (h2c), and Noise connections on the same port. Detection runs independently per connection under `http.protocol_detect_timeout_ms`, so a silent client or partial prefix does not block admission of other connections. Shutdown cancels pending detection and prevents dispatch once draining is observed. No separate port is needed for inter-node traffic. h2c connections are served by the HTTP/2 stack; their lifetime is bounded by ping-based keep-alive plus an idle watchdog that gracefully shuts down (GOAWAY) connections with no active streams for `http.idle_timeout_seconds` and drops connections that cannot complete a graceful shutdown (e.g. a stalled handshake). TLS does not advertise ALPN, so TLS clients negotiate HTTP/1.1.

Secrets are stored in `~/.llama-mesh/` with strict permissions (mode 600 for files, mode 700 for directory):
- `cluster_token` — Auto-generated shared secret, must be copied to other nodes.
- `node.key` — Auto-generated Noise static X25519 private key, unique per node.
- `known_peers` — TOFU-managed list of trusted peer public keys.

When enabled, Noise is used for cluster gossip and peer request forwarding. mTLS remains available as the legacy fallback when Noise is disabled.

**Warning:** disabling Noise without enabling cluster mTLS leaves HTTP `/cluster/gossip` unauthenticated, even when API auth is enabled, so anyone who can reach the listener can inject cluster state. Keep Noise enabled or configure cluster mTLS.

**mTLS (Legacy, Deprecated)**

mTLS is still supported but deprecated in favor of Noise Protocol:

* Mutual TLS, over TLS 1.2 or 1.3.
* All inbound TLS handshakes, including public HTTPS, have a fixed 30-second deadline after protocol detection, matching Noise negotiation. Expiry closes the connection; this deadline does not limit established HTTP requests.
* Nodes trust a common CA.
* Node identity is derived from certificate subject (e.g. `CN=node-a`). For inbound HTTP gossip with cluster mTLS enabled, it is strictly enforced against the sender's claimed node ID. Other requests on the shared listener, inference included, do not require a client certificate.
* Accepted TLS gossip carries both the certificate identity and the connection's remote socket address. Peers advertising loopback placeholders can infer and refresh routing endpoints using that source IP and the advertised listener port, subject to the address precedence rules above. Source metadata does not bypass certificate or node ID checks.
* When both `noise` and `cluster_tls` are enabled, Noise is preferred for cluster gossip and peer request forwarding.

---

## Queueing & Concurrency Control

### Per-Instance Concurrency

* Configurable `max_concurrent_requests_per_instance` (required; 0 means unlimited).
* If instance has reached this limit (and the limit is non-zero):

  * Do not send more requests to it.

### Per-Model Queue

* Each model/profile has a FIFO queue.
* Max queue length `max_queue_size_per_model` is configurable (required; 0 means unlimited).
* Per-profile `max_queue_size` in the cookbook overrides the global setting.
* If queue is full:

  * New requests are rejected with 503 `queue_full`.
* Global queue limit `max_total_queue_entries` (default 0, disabled) caps total queued requests across all models.

### Timeouts

* `max_wait_in_queue_ms` per request (global default + per model override). 0 means infinite wait.
* `max_request_duration_ms` per request (default 0, unlimited). 0 means no timeout.

If either timeout is exceeded, proxy returns error and cancels the request; a streamed response that has already started ends early instead. For a request forwarded to a peer, `max_request_duration_ms` bounds each attempt, and an attempt that exceeds it before the response starts is retried like any other transport failure.

By default nothing limits how long a request may wait on a live but silent instance, peer, or upstream: `max_request_duration_ms` and `upstream_read_timeout_ms` are 0 and the wedged-instance watchdog is disabled. The fixed limits below cover only connecting and hosts that disappear. When requests must be bounded, set `max_request_duration_ms` on every node that serves or forwards them.

Outbound peer connections, on both the Noise and the HTTP cluster transports, have these fixed limits regardless of the settings above:

* Establishment (TCP connect plus the Noise handshake and peer verification, or plus TLS) must complete within 30 seconds, matching the inbound handshake deadline. The request has not been sent when this expires, so it is a transport failure that the forwarder retries elsewhere, like a refused connection.
* TCP keepalive probes a connection after 15 seconds of silence, every 15 seconds, and fails it after 3 unanswered probes. On Linux the HTTP transport also sets `TCP_USER_TIMEOUT` to the minute those probes take, which bounds unacknowledged data the same way. A peer host that disappears without closing its connections (power loss, network partition) therefore fails an in-flight forward within about a minute instead of holding the forwarding node's slot indefinitely. A live peer's kernel answers the probes while a long generation sends no response bytes, so slow requests are unaffected.

These do not detect a live peer that has gone silent, such as one whose own `llama-server` instance has stalled. The opt-in safeguards for that are:

* On the node that runs the instance, `upstream_read_timeout_ms` and the wedged-instance watchdog end the stalled request, and the resulting error is returned to the forwarding node.
* On the forwarding node, `upstream_read_timeout_ms` bounds silence within the body of a streaming response, over the Noise transport only.
* `max_request_duration_ms` bounds the attempt as a whole.

Connections to external upstreams have fixed limits of the same kind. Connecting, TLS handshake included, must complete within 10 seconds, and TCP keepalive probes a connection as it does a peer's, so an upstream host that disappears while a request waits for its response fails that request within about a minute. Either failure leaves the request to be served without the upstream. A live upstream can pass its health checks while a request to it hangs. Failing health checks release only a request the upstream has not yet answered, not a streamed response that has started, so `max_request_duration_ms` is the only limit on a silent upstream that stays healthy; `upstream_read_timeout_ms` and the watchdog do not apply.

Configuration tips:

* Set the node-wide default via `model_defaults.max_wait_in_queue_ms` in `config.yaml`.
* Override on a per-profile basis with `max_wait_in_queue_ms` inside the cookbook entry when certain models should wait longer or shorter.

---

## Tuning Guide

### Queue Management

The proxy provides multiple layers of queue control:

| Setting | Location | Default | Description |
|---------|----------|---------|-------------|
| `max_queue_size_per_model` | `config.yaml` (model_defaults) | required (0 = unlimited) | Global per-model queue limit |
| `max_queue_size` | `cookbook.yaml` (per profile) | inherits global | Per-profile queue limit override |
| `max_total_queue_entries` | `config.yaml` | 0 (disabled) | Global limit across all models |
| `max_wait_in_queue_ms` | both | 60000 | Request timeout while queued |

**Tuning tips:**

* Set `max_queue_size` per-profile for models with different request characteristics (e.g., small fast models can handle larger queues).
* Use `max_total_queue_entries` to cap overall memory pressure from queued requests.
* Default of 0 for `max_queue_size_per_model` means unlimited per-model queues (still bounded by `max_total_queue_entries` if set).

### Circuit Breaker

Prevents cascading failures when peers become unhealthy. Only affects cross-node requests.

| Setting | Default | Description |
|---------|---------|-------------|
| `failure_threshold` | 5 | Failures before opening circuit |
| `success_threshold` | 2 | Successes needed to close circuit |
| `open_duration_base_ms` | 5000 | Initial backoff (doubles each time the circuit opens) |
| `open_duration_max_ms` | 60000 | Maximum backoff cap |
| `half_open_probe_interval_ms` | 1000 | Minimum spacing between half-open recovery probes (`0` = no pacing) |

Configuration in `config.yaml`:

```yaml
cluster:
  circuit_breaker:
    failure_threshold: 5
    success_threshold: 2
    open_duration_base_ms: 5000
    open_duration_max_ms: 60000
    half_open_probe_interval_ms: 1000
```

**Behavior:**

* The circuit is **per peer**, keyed by the peer's node id. Both request forwarding *and* gossip to that peer feed the same circuit, so a peer that stays reachable for gossip is continually observed as healthy. Before a peer's node id is known, gossip tracks it under its URL; that URL entry is dropped from `proxy_circuit_breaker_state{peer}` once the peer is tracked by node id or the address is no longer a gossip target.
* In the **closed** state each failure increments a counter and the circuit opens once the counter reaches `failure_threshold`; **any success resets that counter to zero**. Failures therefore have to reach the threshold without an intervening success — which is why the breaker primarily catches a peer that is failing outright (forwarding *and* gossip failing together) rather than one that stays reachable but returns the occasional bad response.
* An **open** circuit blocks dispatches to the peer for an exponential backoff (`open_duration_base_ms`, doubling on each consecutive open, capped at `open_duration_max_ms`). It then enters **half-open** and admits recovery probes paced at most one per `half_open_probe_interval_ms`; `success_threshold` successful probes close the circuit, while a probe failure reopens it with the next (longer) backoff. On an otherwise idle cluster the periodic gossip exchange can serve as a recovery probe.
* Recovery transitions are driven only by *probe* results: a slow failure from a request dispatched before the circuit opened does not re-block a peer that is already recovering.
* **Logging:** the circuit opening is logged at `WARN`. While the peer stays down, every failed probe reopens the circuit, once per backoff interval. Reopens that lengthen the backoff are logged at `WARN`; once the backoff stops growing, a reopen is logged at `WARN` only when `consecutive_opens` is a power of two (2, 4, 8, 16, …) and at `DEBUG` otherwise, so a long outage adds a few warnings rather than one per `open_duration_max_ms`. Reopen entries carry `consecutive_opens`, `backoff_ms`, and `open_for_secs`, the seconds since the circuit opened. The `INFO` entry logged when the circuit closes reports `consecutive_opens` and `open_for_secs` for the whole outage.

**Tuning tips:**

* Lower `failure_threshold` for faster failure detection (trades off more false positives).
* Increase `open_duration_base_ms` if peer recovery is slow.
* Circuit breaker is per-peer; a failing peer doesn't affect routing to healthy peers.

---

## Health, Readiness, and Shutdown

### Health Probes

* `/healthz` (also `/health`):

  * 200 if process up, config parsed, and:

    * At least one model is defined in cookbook, AND
    * `llama.cpp` binary exists.
  * Non-200 (503) otherwise.
  * A forwarding-only node (`cluster.enabled` with an empty cookbook) needs neither and returns 200.

* `/readyz`:

  * 200 only if all of:

    * Not draining or shutting down.
    * `llama.cpp` binary exists.
    * At least one model is defined in cookbook.
  * Response includes `can_spawn` boolean field.
  * Returns 503 if any of these conditions are not met.
  * A forwarding-only node is ready while it is not draining and has a peer it could forward a request to, and reports `can_spawn: false`.

### Version Information

* `/version`:

  * Returns the proxy version, always: `{ "version": "1.16.0" }`. This endpoint is unauthenticated (like `/healthz` and `/readyz`).
  * When the caller is authorized — i.e. API key auth is disabled, or an accepted key is presented — the response also includes the llama.cpp commit the node is currently running: `{ "version": "1.16.0", "llama_cpp_version": "dd4623a74" }`. The commit is an operational build detail otherwise exposed only by the authenticated `/metrics` and `/cluster/nodes` endpoints, so it is omitted for unauthenticated callers rather than widening what auth was configured to hide. Until a build or startup check records the running commit, including while startup builds keep failing and the previous build keeps serving, the commit is read from the build directory that `binary_path` resolves to. `llama_cpp_version` is `"unknown"` when that is not a managed build directory, such as for an unmanaged binary.

### Graceful Shutdown

* On the first SIGTERM or Ctrl-C:

  * Mark node as **draining**:

    * `/readyz` returns non-200.
    * Stop accepting new requests (client and peer). The listening socket is closed, so new connections are refused at once; connections already accepted stay open, and a new request on one of them gets `503` `draining` with the local `error.origin_node_id`. An upgraded forwarding peer immediately reroutes a rejection attributed to this node, excluding it for that request; older or unattributed drain errors keep their pass-through behavior. A cluster peer whose connection is refused treats it as a transport failure and routes the request to another node.
    * Send a gossip round immediately, so peers learn that the node is no longer ready without waiting for the next `gossip_interval_seconds`. Before exiting, the node waits up to 5 seconds, within `shutdown_grace_period_seconds`, for that round to be sent, so that an idle node, whose drain finishes at once, normally does not exit first. The announcement is best effort: if it is not sent in time, peers learn of the shutdown as before, from refused connections and the node's absence.
    * Wake all requests blocked waiting for capacity, including local model queues, so they exit promptly with `503` `draining`, like new requests on a draining node.
  * Wait for in-flight requests and queues to drain up to `shutdown_grace_period_seconds`.

* When the drain completes, or `shutdown_grace_period_seconds` runs out first:

  * Stop all local `llama-server` instances and exit.

* On a second signal (SIGTERM or Ctrl-C):

  * Exit immediately (`process::exit(0)`) without stopping instances. A supervisor that stops the processes remaining when the service exits, such as systemd with `KillMode=mixed` (as in `deploy/llamesh.service`), stops the `llama-server` processes; otherwise they keep running.

* The drain covers requests to local instances only while those instances keep running. A supervisor must therefore deliver the first signal to the proxy alone: systemd's default `KillMode=control-group` also signals every `llama-server` instance, which then stops mid-request, so in-flight local requests are cut off (a stream ends without its final event) instead of draining. Under `KillMode=mixed`, processes other than the proxy, including a llama.cpp build that is running when the service stops, keep running until the proxy exits, and systemd then kills them.

---

## Logging & Tracing

All logs are structured (JSON), one event per line, with UTC timestamps. `RUST_LOG` controls the log filter and defaults to `info` when unset.

With `logging.enabled`, events are also written to `<directory>/<filename>.YYYY-MM-DD`, one file per UTC day, rotated at UTC midnight. With `compression` (the default), a rotated file is gzip-compressed to `<filename>.YYYY-MM-DD.gz`. `max_keep_files` is the number of daily files kept, counting the current day's file: at each rotation the oldest files beyond that number are deleted, so the default `7` keeps the current day's file and the six before it. Set it to at least `1`; `0` also deletes the current day's file at each rotation. If the current day's file was already rotated when the node starts (for example, because the clock was set back), its compressed file is restored and appended to instead of being overwritten at the next rotation.

Log event fields (only `timestamp` and `level` are guaranteed):

* `timestamp`
* `level`
* `node_id`
* `session_id` (if available)
* `request_id` (reused from the incoming header, or generated when absent)
* `event` (short string)

Examples of log events:

* Instance lifecycle:

  * `event="instance_spawn"`, `model`, `profile`, `instance_id`, `port`, `reason` (`"demand"`, `"prewarm"`).
  * `event="instance_ready"`, `model`, `profile`, `instance_id`, `port`, `startup_ms` - The instance passed its readiness check; `startup_ms` is the time since it was started.
  * `event="instance_startup_failed"`, `model`, `profile`, `instance_id`, `error` - The instance exited or timed out before it became ready. `error` ends with the first error messages `llama-server` logged while starting, such as a model file it could not open; for a process that exited without logging an error, its last line stands in. An error message is an error-level log line or the line llama.cpp writes when it aborts, as on a failed `GGML_ASSERT`.
  * `event="instance_exited"`, `model`, `profile`, `instance_id`, `exit_status`, `error` - The process exited, with any status, while the proxy still considered it running, as after a crash or a signal from outside the proxy (including the stop signal a service manager sends to the whole service on shutdown). `exit_status` tells these apart, as in `exit status: 1` or `signal: 6 (SIGABRT) (core dumped)`; only a non-zero exit or a signal other than `SIGTERM` counts in `proxy_instances_crashed_total`. `error` carries the error messages the process wrote after its last other log line (up to the last five), such as the CUDA error or failed assertion it aborted on; it is absent when there are none, as when the server logged an error for a rejected request and carried on.
  * `event="instance_spawn_failed"`, `model`, `profile`, `error` - The process could not be started, or its API key configuration is unusable. `instance_spawn_retry` follows when the start is retried on another port.
  * `event="instance_terminate"`, `instance_id`, `model`, `profile`, `reason` (`"idle"`, `"capacity"`, `"drained"`, `"wedged"`, `"manual"`, `"error"`, `"cold_oom_stage1"`, `"cold_oom_stage2"`), memory stats (`freed_vram_mb`, `freed_sysmem_mb`).
  * `event="cold_oom_evict_stage1"`, `count` - Evicting idle instances for cold-start OOM recovery.
  * `event="cold_oom_evict_stage2_start"`, `count` - Beginning graceful eviction of all instances.
  * `event="cold_oom_evict_stage2_drain_complete"` - All instances drained, proceeding with eviction.

* Requests:

  * `event="request_answered"`, `status`, `elapsed_ms` - An inference request that logged `Received request` produced its response, or the error that replaced it, `elapsed_ms` after `Received request`; `status` is the HTTP status. For a streamed response this marks the response head; the body follows it.
  * `event="request_abandoned"`, `elapsed_ms` - The client went away before the request was answered, whether the server saw its connection close or the request ended with the `client_disconnected` error. Counted in `proxy_requests_abandoned_total`.

  Each inference request that logs `Received request` logs exactly one of the two, in the same `request` span. A request a peer forwarded is logged by each node that received it.

* Routing:

  * `event="route_decision"`, `chosen_node`, and either `candidate_nodes` (prefer-local routing) or `scores` (scored routing).

* External upstreams:

  * `event="upstream_healthy"`, `model`, `url` - A health check passed for an upstream that was unhealthy.
  * `event="upstream_check_failed"`, `model`, `url`, `error`, `failed_checks` - Logged at `INFO` when a health check fails and fewer than `failure_threshold` checks in a row have failed.
  * `event="upstream_unhealthy"`, `model`, `url`, `error`, `failed_checks` - Logged at `WARN`, once, when `failure_threshold` health checks in a row have failed; `error` is the last check's status or failure. Later failed checks of the same outage are logged at `DEBUG`.
  * `event="forward_upstream"`, `url` - A request was sent to an upstream.
  * `event="upstream_request_failed"`, `url`, `error` - Logged at `WARN` when the upstream gave a request no response and the request is served without it.
  * `event="upstream_wait_exceeded"`, `url` - A request waited `fallback_after_ms` for its turn and is served without the upstream.
  * `event="upstream_stream_failed"`, `url`, `error` - Logged at `WARN` when a streamed response broke off after its head had been relayed. The client's response ends early, and the failure counts in `proxy_errors_total`.

* Build manager:

  * `event="llama_build_start"`, `branch`, `commit`.
  * `event="llama_build_success"`, `commit`, `binary_path`.
  * `event="llama_build_failure"`, `error`.

* Queueing:

  * `event="queue_enqueue"`, `model`, `queue_length`.
  * `event="queue_dequeue"`, `model_key`, `token`.
  * `event="queue_drop"`, `reason="full"` or `"timeout"`.

### Querying Error Logs

`scripts/log-tools/errors.sh [local|remote|both] [YYYY-MM-DD] [limit]` prints recent `WARN` and `ERROR` entries from daily log files, including rotated files compressed with `logging.compression` (defaults: both nodes, the current UTC day, 50 entries per node). Entries that carry an `error` field show it after the message. It requires Bash and `jq`, plus SSH for remote queries, and `gzip` on the queried node to read compressed files. Set `LLAMESH_LOCAL_LOG_DIR` to override the repository's `logs` directory. Remote queries require `LLAMESH_REMOTE_HOST`; set `LLAMESH_REMOTE_LOG_DIR` to the remote log directory (default: `./logs`, relative to the SSH login directory).

`scripts/log-tools/instances.sh [local|remote|both] [YYYY-MM-DD] [model]` prints every instance lifecycle event (each event named `instance_*`, including those above) with its reason, model, profile, instance, port, startup time, exit status, and error. The optional model argument is a case-insensitive regular expression matched against the model name. It has the same requirements, defaults, and environment variables as `errors.sh`, and likewise exits nonzero when a log query fails.

The other scripts share those requirements, environment variables, and failure handling: each reports a failed log query (a missing log file, an SSH error, a malformed log line, or `LLAMESH_REMOTE_HOST` unset for a remote query) on stderr and exits nonzero, after querying the other node when both are requested.

* `scripts/log-tools/trace-request.sh <id> [YYYY-MM-DD] [local|remote|both]` prints the entries logged for a request or session ID on each node (default: both), and `(no matches)` on stderr for a node whose log has none. The ID is matched exactly, as data.
* `scripts/log-tools/cluster-health.sh [local|remote|both] [YYYY-MM-DD]` prints gossip, circuit breaker, peer discovery, and Noise events, the last 30 per node for both (the default) or the last 50 for one.
* `scripts/log-tools/recent.sh [local|remote] [lines] [level]` prints the last entries (default: 20) of the current UTC day's log on one node (default: local), optionally only those at a level (`TRACE`, `DEBUG`, `INFO`, `WARN`, or `ERROR`, in any case).
* `scripts/log-tools/fetch-logs.sh [local|remote|both] [YYYY-MM-DD]` prints a node's raw log for a UTC day (default: local, the current day); the other scripts read logs through it. For both nodes it prints each log it can read, and fails if either cannot be read.

A successful query with no matching entries exits zero. Fetch or JSON parsing failures produce stderr diagnostics and a nonzero exit status. In `both` mode, both nodes are queried even if the first fails; failure on either node makes the overall command fail. Output may be partial when a query fails.

---

## Security Model

### Client Authentication

* Optional API key via header (e.g. `x-api-key`). With auth enabled, the node does not start if `auth.required_header` is not a valid header name, or if `auth.allowed_keys` is empty or contains a key that is empty or has leading or trailing whitespace.
* If auth enabled and header missing/invalid -> 401.

### Inter-Node Authentication

See **Cluster / Mesh Design > Security** above for Noise Protocol and mTLS details.

### Configuration Safety

* Backend API keys may be given to an instance in cookbook `llama_server_args` in the forms `llama-server` accepts: `--api-key` (or `--api-key=...`) with one key or a comma-separated list of keys, or `--api-key-file` naming a file with one key per line (blank lines and lines starting with `#` are skipped). The proxy sends one of the instance's keys as Bearer authorization on every request it forwards to the instance: the first key of the last `--api-key` or `--api-key-file` argument that has one or, when no argument does, a key the instance inherits from the proxy's environment through `LLAMA_API_KEY` or `LLAMA_ARG_API_KEY_FILE`. Keys in llama.cpp's own `config.ini` files are not read. A key file is read when the instance starts, as `llama-server` reads it, so a running instance keeps the key it started with. If a key file cannot be read, or the key cannot be sent in an HTTP header, as with a key file saved with Windows line endings (`llama-server` keeps the `\r` as part of the key), the instance is not started and the request fails with `500`.
* The proxy logs each instance's `llama-server` arguments when it starts the instance, with the values of `--api-key` and `--hf-token` (`-hft`) replaced by `<redacted>`. `--api-key-file` keeps keys out of the cookbook and out of the process's command line, which other local users can read.
* A request sent to an external upstream does not carry the API key that admitted it to the node: with API auth enabled, the `auth.required_header` header is removed. An upstream's own `api_key` is kept in the cookbook, so restrict that file's permissions when it holds one.
* Sensitive values provided via:

  * Separate `secrets.yaml` with restricted permissions.
  * Noise token files in `~/.llama-mesh/` with mode 600.

---

## Example Client Usage

Python (OpenAI client pointed to proxy):

```python
import os

from openai import OpenAI

client = OpenAI(
    base_url="https://node-a.example.com/v1",
    # llamesh reads the key from the configured `auth.required_header`
    # (`x-api-key` in the example config), not from `Authorization: Bearer`.
    # The client still requires an `api_key` value, so pass a placeholder.
    api_key="unused",
    default_headers={"x-api-key": os.environ["PROXY_API_KEY"]},
)

resp = client.chat.completions.create(
    model="gpt-oss-20b:fast",
    messages=[
        {"role": "system", "content": "You are a helpful assistant."},
        {"role": "user", "content": "Explain KV cache in llama.cpp."},
    ],
    stream=True,
)

for chunk in resp:
    print(chunk.choices[0].delta.content or "", end="", flush=True)
```

---

## Troubleshooting

### GPT-OSS Models: Empty `content` with Populated `reasoning_content`

**Symptoms:**
When using `gpt-oss` models, responses may have empty `content` fields but populated `reasoning_content` fields.

**Root Cause:**
This is a **known issue in llama.cpp** itself ([GitHub Issue #15789](https://github.com/ggml-org/llama.cpp/issues/15789)), not llamesh. The `gpt-oss` models use the "Harmony" response format ([OpenAI Cookbook](https://cookbook.openai.com/articles/openai-harmony)) which includes multiple channels:

* **`analysis` channel**: Chain-of-thought reasoning (mapped to `reasoning_content`)
* **`final` channel**: User-facing response (mapped to `content`)
* **`commentary` channel**: Function/tool calls

Certain versions of llama.cpp have a bug where the model generates content in the `analysis` channel but fails to produce output in the `final` channel, resulting in empty responses.

**The proxy is not causing this issue.** llamesh:
1. Passes through whatever `llama_server_args` are configured in the cookbook (including `--jinja` and `--reasoning-format auto` if specified)
2. Forwards responses verbatim without any modification
3. Does not filter or transform `content` or `reasoning_content` fields

**Solutions:**

1. **Update llama.cpp**: Build the latest version of llama.cpp, as the bug may be fixed in newer releases.

2. **Downgrade llama.cpp**: If you're on an affected version (e.g., build 6360/`3de0082`), try reverting to an earlier version (e.g., build 6115/`50aa938`).

3. **Verify cookbook configuration**: Ensure your gpt-oss model profiles include these flags:
   ```yaml
   llama_server_args: "--jinja --reasoning-format auto --chat-template-kwargs '{\"reasoning_effort\": \"high\"}'"
   ```

4. **Check llama.cpp logs**: The proxy logs llama-server output. Look for `Chat format: GPT-OSS` to confirm the Harmony format is being recognized correctly.

5. **Monitor upstream**: Track [llama.cpp GitHub issues](https://github.com/ggml-org/llama.cpp/issues) for fixes related to gpt-oss and Harmony format handling.
