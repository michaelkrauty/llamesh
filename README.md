# llamesh

An OpenAI-compatible mesh proxy for [llama.cpp](https://github.com/ggml-org/llama.cpp). It manages `llama-server` instances across one or more machines, handling spawn/evict lifecycle, load balancing, and cluster routing — while exposing a standard OpenAI API to clients.

Point any OpenAI-compatible client at llamesh and it handles the rest: spinning up the right model, routing to the best available instance, and tearing it down when idle.

## Features

- **OpenAI-compatible API** — `/v1/chat/completions`, `/v1/completions`, `/v1/embeddings`, `/v1/models`, over HTTP/1.1 or cleartext HTTP/2 (h2c)
- **Automatic instance management** — on-demand spawn, idle eviction, health monitoring
- **Multi-node mesh** — automatic LAN discovery (mDNS) or explicit WAN peers, encrypted with Noise Protocol
- **Model profiles** — configure multiple profiles per model (e.g. `fast` vs `quality`) with different llama-server args
- **Resource guardrails** — device-wide VRAM telemetry and system memory tracking guard against OOM
- **Hot-reload cookbook** — add/modify models without restarting
- **Auto-build llama.cpp** — clones, builds, smoke tests, and atomically swaps binaries
- **Hugging Face integration** — download models automatically via `hf_repo`/`hf_file`
- **External upstreams** — serve a model from any OpenAI-compatible endpoint, with health checks and fallback to a local instance
- **Streaming** — SSE streaming with backpressure, forwarded verbatim
- **Metrics & health** — Prometheus metrics, JSON snapshots, `/healthz` and `/readyz` probes
- **Security** — TLS, API key auth, Noise Protocol encryption for inter-node traffic

## Quick Start

### Build

```bash
git clone https://github.com/michaelkrauty/llamesh.git
cd llamesh
cargo build --release
```

**Requirements:** Rust 1.88+, CMake, C/C++ compiler, git

### Configure

Create a minimal `config.yaml`:

```yaml
node_id: "my-node"
listen_addr: "127.0.0.1:8080"
max_vram_mb: 24000
max_sysmem_mb: 64000
default_model: "my-model"  # used when a request omits `model`

model_defaults:
  max_concurrent_requests_per_instance: 8
  max_queue_size_per_model: 64
  max_instances_per_model: 1

llama_cpp:
  repo_url: "https://github.com/ggml-org/llama.cpp.git"
  branch: "master"
  build_args:
    - "-DGGML_CUDA=ON"
  auto_update_interval_seconds: 86400  # check for llama.cpp updates daily; 0 disables
  enabled: true

cluster:
  enabled: false
  gossip_interval_seconds: 5

http:
  request_body_limit_bytes: 1048576
  idle_timeout_seconds: 120
```

Every field shown is required except `llama_cpp.build_args` and `llama_cpp.enabled`. See [config.example.yaml](config.example.yaml) for the rest, with their defaults.

This configuration listens on the local machine only. Authentication is off by default, and anyone who can reach the listener can use the API and the admin endpoints. Before binding to another address, such as `0.0.0.0:8080`, enable `auth` with your own random keys, and use TLS (`server_tls` or a reverse proxy) on networks you do not trust.

When NVIDIA NVML is available, llamesh counts device-wide VRAM usage against
`max_vram_mb`, including GPU memory used by processes it does not manage.

Create a `cookbook.yaml` with your models:

```yaml
models:
  - name: "my-model"
    profiles:
      - id: "default"
        model_path: "./models/my-model.gguf"
        llama_server_args: "-c 32768 -fa on"
```

### Run

```bash
./target/release/llamesh --config ./config.yaml --cookbook ./cookbook.yaml
```

### Use

```bash
curl http://localhost:8080/v1/chat/completions \
  -H "Content-Type: application/json" \
  -d '{
    "model": "my-model",
    "messages": [{"role": "user", "content": "Hello!"}],
    "stream": true
  }'
```

Or with the OpenAI Python client:

```python
from openai import OpenAI

client = OpenAI(base_url="http://localhost:8080/v1", api_key="unused")

response = client.chat.completions.create(
    model="my-model",
    messages=[{"role": "user", "content": "Hello!"}],
    stream=True,
)

for chunk in response:
    print(chunk.choices[0].delta.content or "", end="", flush=True)
```

## Multi-Node Mesh

Enable clustering to spread load across machines. Nodes discover each other and route requests to wherever capacity is available. Each node's `listen_addr` must be an address the other nodes can reach, not the loopback address from the quick start; see the note there about protecting it.

**LAN discovery** — enable clustering to discover peers automatically via mDNS:

```yaml
cluster:
  enabled: true
  gossip_interval_seconds: 5
```

**Explicit WAN peers:**

```yaml
cluster:
  enabled: true
  gossip_interval_seconds: 5
  peers: ["other-node.example.com:8080"]
```

Inter-node traffic is encrypted with Noise Protocol (keys auto-generated, Trust-On-First-Use by default). All nodes must share the same cluster token: copy the `cluster_token` file a node generates on first start to the other nodes, or set the same `CLUSTER_TOKEN` environment variable on each. mDNS only removes the need for a peer list.

## Model Profiles

Request a specific profile with `model:profile` syntax:

```json
{ "model": "my-model:fast", ... }
```

Define profiles in the cookbook to trade off speed vs quality, context size, quantization, etc. — each profile maps to a distinct set of `llama-server` args.

Profiles default to enabled. Set `enabled: false` on a profile to keep it in
the cookbook without listing, routing, prewarming, or advertising that profile:

```yaml
models:
  - name: "my-model"
    enabled: true
    profiles:
      - id: "default"
        model_path: "./models/my-model.gguf"
        llama_server_args: "-c 32768 -fa on"
      - id: "experimental"
        enabled: false
        model_path: "./models/my-model.gguf"
        llama_server_args: "-c 65536 -fa on"
```

## Hugging Face Models

Download models automatically instead of managing files manually:

```yaml
models:
  - name: "qwen2.5-0.5b"
    profiles:
      - id: "default"
        hf_repo: "ggml-org/Qwen2.5-0.5B-Instruct-GGUF"
        hf_file: "qwen2.5-0.5b-instruct-q4_k_m.gguf"
        llama_server_args: "-c 32768 -fa on"
```

## External Upstreams

A profile can be served by an OpenAI-compatible endpoint that llamesh does not start, such as an inference server on another machine or a hosted API:

```yaml
models:
  - name: "embedder"
    profiles:
      - id: "default"
        model_path: "./models/embedder.Q8_0.gguf"  # optional: the local fallback
        llama_server_args: "--embedding"
        upstream:
          url: "http://embedder.example:8081"
          max_concurrent_requests: 1
          health_check:
            path: "/health"
```

While the upstream's health check passes, it serves every request for the profile and no local instance is started; requests beyond its concurrency limit wait their turn. While it is unhealthy or cannot be reached, the profile's own model, or a peer, serves the requests instead. A response from an upstream carries the header `x-llamesh-backend: upstream`. See [SPEC.md](SPEC.md) for the settings and the exact behavior.

## Environment Variable Overrides

Config values can be overridden with environment variables using the `LLAMESH_` prefix:

```bash
LLAMESH_NODE_ID=my-node LLAMESH_MAX_VRAM_MB=48000 ./target/release/llamesh --config ./config.yaml --cookbook ./cookbook.yaml
```

Use `__` (double underscore) for nested fields: `LLAMESH_CLUSTER__ENABLED=true`.

## API Endpoints

| Endpoint | Description |
|---|---|
| `POST /v1/chat/completions` | Chat completions (streaming supported) |
| `POST /v1/completions` | Text completions (streaming supported) |
| `POST /v1/embeddings` | Embeddings (requires `--embedding` profile) |
| `POST /v1/rerank` | Reranking (requires `--reranking` profile; aliases: `/v1/reranking`, `/rerank`) |
| `GET /v1/models` | List available models |
| `GET /v1/models/{model}` | Retrieve a single model |
| `GET /healthz` | Health check (alias: `/health`) |
| `GET /readyz` | Readiness check |
| `GET /version` | Proxy version (and llama.cpp version when authorized) |
| `GET /metrics` | Prometheus metrics |
| `GET /metrics/json` | JSON metrics snapshot |
| `GET /cluster/nodes` | Cluster state |
| `POST /admin/prewarm` | Pre-warm a model/profile |
| `POST /admin/rebuild-llama` | Trigger llama.cpp rebuild |

## Documentation

- **[SPEC.md](SPEC.md)** — Full technical specification: configuration reference, request lifecycle, routing algorithms, resource management, cluster design, security model, and implementation details.
- **[config.example.yaml](config.example.yaml)** — Annotated example configuration.
- **[cookbook.example.yaml](cookbook.example.yaml)** — Annotated example cookbook with model definitions.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for build instructions, quality gates, and pull request conventions.

## Security

See [SECURITY.md](SECURITY.md) for the security model and how to report vulnerabilities privately.

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
