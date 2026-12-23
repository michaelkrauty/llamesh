# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.24.10] - 2026-12-22

### Changed

- Bind the `README.md` quickstart, `config.example.yaml`, and `SPEC.md` sample configurations to `127.0.0.1` by default, comment out the sample `auth` block instead of shipping active placeholder keys, and note that non-loopback bindings should enable authentication and transport protection.
- Document in `config.example.yaml`, `SPEC.md`, and `SECURITY.md` that disabling both Noise and cluster mTLS leaves HTTP `/cluster/gossip` unauthenticated even when API authentication is enabled, and clarify that mTLS node-ID enforcement applies to inbound HTTP gossip.
- Correct `SPEC.md` inaccuracies covering `secrets.yaml` precedence over `LLAMESH_*` environment overrides, internal-only `peer_forward_failed` errors, default-off application hang timeouts vs transport safeguards, embeddings and rerank example model profiles, the shared cluster token prerequisite for mDNS discovery, and `--help`-only build verification.

## [1.24.9] - 2026-12-22

### Fixed

- Replace vacuous assertions in the local and peer-forward cancellation integration tests so they verify mid-flight entry, actual client abort, abandonment counters, and slot release before the backend stall ends, and remove the mislabeled duplicate body-buffer test.
- Harden integration-test startup helpers with bounded port-availability checks, child-alive readiness polling (preventing stale listeners from masking failed proxy starts), and isolated test port ranges.

## [1.24.8] - 2026-12-22

### Fixed

- Add a 100 ms backoff on TCP listener `accept()` errors so descriptor exhaustion (`EMFILE`) cannot busy-loop and flood logs.
- Enable TCP keepalive on accepted Noise connections and watch the forwarding peer connection during Noise response streaming so a disconnected peer breaks a stalled stream and releases the serving node's slot instead of pinning it indefinitely.
- Stop managed instances concurrently during shutdown instead of serially, and force-kill active or tearing-down child instances (exiting non-zero) on a second shutdown signal instead of calling `process::exit(0)` and orphaning children.
- Log cookbook watcher creation and `watch()` errors via `tracing::error!` instead of `eprintln!`, and log `"Started cookbook file watcher"` only after `watch()` succeeds.
- Strip URL credentials (`user:pass@`) from `llama.cpp` `git clone` log lines and build error strings (`last_build_error`).

## [1.24.7] - 2026-12-22

### Fixed

- Relay queue wakeups when a notified waiter exits without acquiring a slot (disconnect, deadline, spawn error, or full queue) or when a notifier is cancelled, recheck capacity after enqueueing on fairness/`YieldToWaiters` paths, and stop binary-swap-drained instances immediately once idle instead of waiting for the 10-second sweep. Previously, lost or dropped queue wakes could stall waiting requests for up to 10 seconds on an idle GPU.
- Stop treating VRAM held by non-llamesh processes as evictable when scoring peer cold-start capacity, and omit draining instances from gossip `loaded_models`.
- Fall back to an available peer when a local queue is full (`local_queue_full_peer_fallback`), unless the request was already forwarded to this node.

## [1.24.6] - 2026-12-22

### Fixed

- Bound each peer-forwarding retry round to try every candidate at most once before waiting, subscribe to capacity notifications before each round's attempts so wakeups are not missed, and clear per-round peer exclusions (including previously draining peers) after waiting. Previously, multiple recovering peers with busy probe slots could alternate without waiting, and failed or saturated peers were retried before trying other candidates.
- Treat an interrupted non-5xx peer response body as terminal (`502 upstream_error`) rather than retrying a potentially completed generation, and continue spawn-failure peer fallback to the next candidate when a peer is unreachable or its probe slot is taken.
- Inject the resolved `default_model` into forwarded requests that omitted `model` so peers do not substitute their own default, and drop the parsed JSON body before waiting or forwarding.
- Track circuit-breaker half-open recovery probes by opening epoch instead of a plain boolean so a slow result from an earlier probe cannot close a freshly reopened circuit or escalate backoff twice, and stop clearing a closed circuit's failure count on streaming response headers alone.

## [1.24.5] - 2026-12-22

### Fixed

- Reject inbound HTTP and Noise gossip with `403 Forbidden` when `cluster.enabled` is false. Previously, `/cluster/gossip` remained open even on standalone nodes, allowing peer injection when Noise and cluster mTLS were both disabled.
- Ignore self-origin gossip snapshots (`origin.node_id == self`) and filter self out of peer selectors so a node cannot insert itself into its peer map and forward requests to itself.
- Canonicalize bare `host:port` cluster seed targets consistently across HTTP gossip, Noise gossip, self-skip checks, and circuit-breaker keys so seeds neither fail HTTP gossip nor send duplicate gossip.
- Prune peers that remain unreachable past the retention window, evict version-incompatible peers, and exclude stale or version-rejected peers from `/v1/models`.
- Reject invalid peer `node_id` values (empty, `#`-prefixed, whitespace, or control characters) in `KnownPeers` and in `NodeConfig::validate` when cluster Noise is enabled, preventing line injection or corrupted entries in the `known_peers` file.

## [1.24.4] - 2026-12-22

### Fixed

- Track instance idle time from readiness and request completion instead of only creation and dispatch, and skip non-ready (`Loading`) instances during idle eviction. Previously, slow prewarm loads exceeding `idle_timeout_seconds` could be evicted mid-load, and instances could be evicted immediately after finishing a long request.
- Read `llama-server` stdout and stderr with bounded `read_until` and lossy UTF-8 decoding instead of `BufReader::lines()`. Previously, a single non-UTF-8 byte terminated the reader task, dropping subsequent logs and risking `SIGPIPE` on the child process.
- Return HTTP `503` (`no_capacity`) instead of `500` on `NoAvailablePorts` and `PortInUse`, and release allocated ports only after the retiring child process has stopped rather than before.

## [1.24.3] - 2026-12-22

### Fixed

- Limit cold-start emergency eviction to startup failures with out-of-memory evidence (allocation error markers, `SIGKILL`, or exit code 137) and rate-limit repeated eviction attempts per launch-argument hash. Previously, any failed first start of a profile—such as a bad path, invalid flag, or port conflict—evicted every other instance on the node on every request.
- Log `cold_oom_evict_stage2_drain_complete` only when all draining instances finish before the grace deadline, instead of logging completion after a drain timeout.
- Serialize concurrent first-time spawns for profiles that have neither learned memory measurements nor configured memory estimates. Previously, concurrent unestimated spawns were admitted as requiring 0 MB and could bypass VRAM and system-memory guardrails together.

## [1.24.2] - 2026-12-22

### Fixed

- Reject unknown fields in `secrets.yaml`, `cookbook.yaml`, and every nested section of `config.yaml`. Previously, a misspelled section name such as `auht` in `secrets.yaml` was silently ignored and left authentication or TLS disabled, and misspelled cookbook profile options quietly fell back to defaults. Top-level `NodeConfig` continues to ignore unknown keys so `LLAMESH_*` environment variables used by external tooling do not prevent startup.
- Reject empty or whitespace-padded entries in `auth.allowed_keys` and invalid HTTP header names in `auth.required_header` when `auth.enabled` is true. Previously, an empty key entry authenticated any request carrying an empty key header, while padded keys and invalid header names failed closed silently.

## [1.24.1] - 2026-12-22

### Fixed

- Update `serde_json` to 1.0.157, past RUSTSEC-2026-0650. A crafted JSON request body of a few kilobytes could overflow the stack while it was parsed and crash the proxy. The body is parsed after the API key is checked, so with `auth` enabled only a client with a valid key could do this. Such a body now gets a `400`. The update also covers RUSTSEC-2026-0649 and RUSTSEC-2026-0659.
- Update `h2` to 0.4.21, past RUSTSEC-2026-0258. The previous version queued empty HTTP/2 DATA frames without limit, so a peer could make memory use grow without bound, or cause a panic, on a stream that was not being read. The proxy accepts HTTP/2 on its listen port, so it used the affected code.
- Update `snow`, which implements the Noise transport between nodes, to 0.9.7, past RUSTSEC-2026-0626. A tampered handshake message could leave a handshake unable to recover.
- Update the TLS dependencies: `rustls` to 0.23.49 (RUSTSEC-2026-0285, RUSTSEC-2026-0346, RUSTSEC-2026-0348, RUSTSEC-2026-0349), and `rustls-webpki` to 0.103.17 and `webpki-roots` to 1.0.12, which no longer trust the emSign intermediate certificates whose private keys are publicly known (RUSTSEC-2026-0381, RUSTSEC-2026-0382).

### Changed

- Update other locked dependencies that have advisories: `anyhow` to 1.0.105 (RUSTSEC-2026-0190), `quinn-proto` to 0.11.19 (RUSTSEC-2026-0185), `quinn-udp` to 0.5.16 (RUSTSEC-2026-0538), `rustix` to 1.1.6 (RUSTSEC-2026-0486), `tokio` to 1.51.7 (RUSTSEC-2026-0386), and `url` to 2.5.9 (RUSTSEC-2026-0592).
- Update `pin-project-lite` to 0.2.19 and `spin` to 0.9.9. The versions locked before had been yanked from crates.io.
- Remove the dependencies `dashmap`, `hex`, `tower-http`, and `mockall`, which nothing used.

## [1.24.0] - 2026-11-29

### Added

- Log how each inference request ends. A request logged `Received request` and the route it took, but not its outcome: a request whose client gave up, while it waited in a queue or for a turn at an external upstream or after it had been sent on, left no trace, and abandonments could only be inferred from the difference between counters. Each request that logs `Received request` now also logs, in the same span, either `request_answered`, with the HTTP status and the time since it was received, once its response or the error that replaced it is ready (for a streamed response, its head), or `request_abandoned`, with the elapsed time, when its client went away first. `proxy_requests_abandoned_total` (`requests_abandoned_total` in `/metrics/json`) counts the abandoned requests; like the other per-process counters, it resets on restart.

## [1.23.2] - 2026-11-29

### Fixed

- Correct SPEC.md's description of request body rejections. It gave every prewarm `400` the `{"status": "error", ...}` body of the handler's own errors, but prewarm and HTTP gossip reject a body that is malformed, too large, or not sent as `application/json`, and gossip one that is not a gossip message, with Axum's plain-text rejection. It also left an inference request body over `request_body_limit_bytes` out of the `400` conditions, and listed neither the `415` nor the `422` response. The responses themselves are unchanged. New integration tests cover the limit on all six inference routes below, at, and just over it, with and without a declared length, over HTTP/1.1 and h2c, and check that an oversized prewarm or gossip body gets a plain-text `413`.

## [1.23.1] - 2026-11-23

### Fixed

- Serve a request without its external upstream when the upstream's connection times out. When an upstream's connection went silent while a request waited for its response, the kernel timed the connection out and the client got `502` `upstream_error`, as though the request had run for its own `max_request_duration_ms`, even with no such limit set; nothing was logged as `upstream_request_failed` and `proxy_upstream_failures_total` did not move. The request is now served by the profile's own model or a peer, like any other request the upstream gives no response to, and `upstream_error` is returned only when the request has run for its `max_request_duration_ms`.
- Fail a silent connection to an external upstream, or to a peer over the HTTP cluster transport, after three unanswered keepalive probes, as documented. The HTTP client library sets `TCP_USER_TIMEOUT` to 30 seconds by default, and with that set the kernel fails a silent connection after 30 seconds whatever the probe count, which with probes 15 seconds apart is after a single unanswered probe. One lost probe, or one lost acknowledgement, could therefore fail a request that waited longer than 30 seconds for its response, although the other end was alive and working on it. The user timeout is now the minute that three probes take. Connections over the Noise transport were not affected.

### Changed

- Log a failed upstream health check that does not reach `failure_threshold` as `upstream_check_failed` at `INFO`, with the check's error and the count of failed checks in a row. Such a check was logged only at `DEBUG`, so a flapping upstream left no trace at the default log level until it was marked unhealthy.

## [1.23.0] - 2026-11-23

### Added

- Serve a profile from an external upstream. A cookbook profile can name an `upstream`: an OpenAI-compatible endpoint that the proxy does not start, such as an inference server on another machine or a hosted API. While the upstream passes its health check (`GET` on a configurable path, at a configurable interval, with a failure threshold) it serves every request for the profile, and the node starts no instance of it. Requests beyond `max_concurrent_requests` wait their turn in arrival order rather than going to a local instance, unless `fallback_after_ms` bounds that wait. Any response is relayed as it is, with `x-llamesh-backend: upstream` added, and a client that disconnects has its upstream request cancelled. While the upstream is unhealthy, and for a request it gives no response to, the profile's own model or a peer serves instead; a profile may also have an upstream and no model of its own. `model` and `api_key` set the model name and the bearer key the upstream is sent, and the header carrying the node's own API key is never forwarded. `/v1/models` shows each upstream's URL and health, `/metrics` has `proxy_upstream_healthy`, `proxy_upstream_requests_total`, and `proxy_upstream_failures_total`, and health changes are logged as `upstream_healthy` and `upstream_unhealthy`. An upstream belongs to the node whose cookbook names it and is not advertised to peers. SPEC.md describes the settings and the behavior under **External Upstreams**.

### Changed

- `llama_server_args` may be omitted from a profile, which is the same as an empty string. It was a required field, so a cookbook without it failed to load.
- Requests a node holds for external upstreams do not count as its load when it scores itself against its peers for routing, as requests it forwards to peers already do not.

## [1.22.7] - 2026-11-16

### Fixed

- Name the reason in `instance_exited`. When a running instance crashed, the event's `exit_status` read like `ExitStatus(unix_wait_status(134))`, and the cause, such as a CUDA error or a failed `GGML_ASSERT`, could be found only among the instance's raw output lines. `exit_status` now reads like `signal: 6 (SIGABRT) (core dumped)` or `exit status: 1`, and a new `error` field carries the error messages `llama-server` wrote after its last other log line (up to five), so `errors.sh` and `instances.sh` show the cause; as for a failed startup, the report waits briefly for output still in transit when the exit is noticed. The line llama.cpp writes when it aborts, which has no log level, now counts as an error message, here and in `instance_startup_failed`.
- Stop collecting a ready instance's output. The buffer that holds an instance's startup output, for parsing its model parameters, was emptied when the instance became ready but went on collecting its output, up to 10,000 lines that nothing read. It is no longer filled once the startup has ended.

## [1.22.6] - 2026-11-01

### Fixed

- Name the reason in `instance_startup_failed`. When an instance exited before it became ready, the event said only `Instance process exited unexpectedly while waiting for readiness`, and the cause, such as a model file that cannot be opened or a Hugging Face repository without GGUF files, could be found only among the instance's raw output lines. The `error` field now also carries the first error-level messages `llama-server` logged while starting, or, for a process that exited without logging an error, its last line, so `errors.sh` and `instances.sh` show the cause. The report waits briefly for the output of a process that exited, which can still be in transit when the exit is noticed.

## [1.22.5] - 2026-11-01

### Fixed

- Set `KillMode=mixed` in the systemd unit `deploy/llamesh.service`, so that stopping or restarting the service lets in-flight requests to local instances finish. With systemd's default `KillMode=control-group`, the stop signal went to every process of the service at once: the `llama-server` instances shut down while the proxy was still draining, so a streaming response was cut off without its final event and a non-streaming request stalled until the client gave up. Now only the proxy receives the signal; it drains, then stops its instances itself, and systemd kills any process left when the proxy exits, including after a second signal and a llama.cpp build that was running when the service stopped. Existing installations pick this up by rerunning `deploy/install.sh` and reloading systemd. SPEC.md describes the requirement.

## [1.22.4] - 2026-11-01

### Fixed

- Report a log that cannot be read from `scripts/log-tools/fetch-logs.sh both`. It noted a missing log file, an SSH failure, or an unset `LLAMESH_REMOTE_HOST` on stderr but exited `0`, unlike its `local` and `remote` modes and the other log scripts. It still prints the log it can read, then exits nonzero.

## [1.22.3] - 2026-11-01

### Fixed

- Warn when a profile's `model_path`, `hf_repo`, or `hf_file` is ignored because its `llama_server_args` set the model source with `-m`/`--model` or `-hf`/`-hfr`/`--hf-repo`. The arguments take precedence, and the fields were dropped without notice: an `hf_file` next to `-hf` in the arguments, for example, had no effect, so `llama-server` loaded the repository's default file instead. Loading or reloading the cookbook now logs a warning naming the ignored fields of each enabled profile, and SPEC.md states the precedence.

## [1.22.2] - 2026-11-01

### Fixed

- Log the warnings that validating the configuration and the cookbook emits at startup. Startup validated both before it initialized logging, and an event logged while no subscriber is installed is discarded, so these warnings never appeared at startup: the notice that `cluster_tls` is deprecated while Noise is enabled was never shown at all, and cookbook warnings, such as the one for an `hf_file` that is ignored, appeared only when a cookbook reload validated again. Startup now validates the configuration and the cookbook again once logging is initialized, so their warnings are recorded. Validation still runs first, so an invalid configuration exits before logging prepares the log directory and files.

## [1.22.1] - 2026-11-01

### Fixed

- Report failed log queries in `scripts/log-tools/trace-request.sh`, `cluster-health.sh`, and `recent.sh`, as `errors.sh` and `instances.sh` already do. They discarded the error from fetching a log, so a missing log file, an SSH failure, a malformed log line, or an unset `LLAMESH_REMOTE_HOST` produced misleading output: `trace-request.sh` printed `(no matches)`, which it printed only on such failures and never when a log simply had no entry for the ID; `cluster-health.sh` printed `(none)` and exited `0`; and `recent.sh` printed nothing. Each now writes the failure to stderr and exits nonzero, after querying the other node when both are requested. `trace-request.sh` prints `(no matches)` on stderr when a node's log has no entry for the ID, and takes an optional node argument (`local`, `remote`, or `both`, the default).
- Pass the request or session ID in `trace-request.sh` and the level in `recent.sh` to `jq` as data. Both were spliced into the filter program, so a caller-supplied request ID containing a quote broke the query. `recent.sh` now matches the level in any case. It also rejects a node other than `local` or `remote`: `both` printed the end of the two logs run together, and could not report that one of them was missing.
- Include Noise handshake events in `cluster-health.sh`, and show the `error` field there and in `trace-request.sh`'s output, as `errors.sh` does.

## [1.22.0] - 2026-11-01

### Added

- Log `instance_ready`, with the instance's load time in `startup_ms`, when an instance passes its readiness check. A ready instance was not logged at all, so neither when an instance became ready nor how long it took to load could be read from the logs. The failed-startup and unexpected-exit log lines now carry the events `instance_startup_failed` and `instance_exited`, with the instance, model, and profile; `instance_spawn_failed` and `instance_spawn_retry` now name the model and profile, and `instance_spawn_failed` includes the error's cause; and `instance_spawn` now has a message.

### Fixed

- `scripts/log-tools/instances.sh` showed each spawn twice and missed most other lifecycle events: it looked for `instance_ready`, `instance_evicted`, and `instance_killed` events that the proxy never logged, listed capacity evictions only because their message contains "evict", without the reason, and missed idle stops, crashed-instance removals, wedge kills, spawn failures, and unexpected exits. It now lists every `instance_*` event with its reason, profile, port, startup time, exit status, and error. Like `errors.sh`, it now reports a failed log query, such as a missing log file or an SSH error, on stderr with a nonzero exit status instead of printing `(none)`, and it passes the model filter to `jq` as data instead of splicing it into the filter program.

## [1.21.54] - 2026-11-01

### Fixed

- Report a forwarding-only node, a cluster member with an empty cookbook as the example configuration describes, as healthy and ready. `/healthz` and `/readyz` required at least one local model and a `llama-server` binary, so such a node always answered `503`, and a load balancer or orchestrator probing it would keep it out of rotation or restart it, although it routes every request to its peers and never starts an instance. `/healthz` now passes without models or a binary. `/readyz` passes, reporting `can_spawn: false`, while the node is not draining and has a peer it could forward a request to: one that is not stale, is ready, is not blocked by its circuit breaker, and advertises at least one model. A standalone node with an empty cookbook still fails both.

## [1.21.53] - 2026-11-01

### Fixed

- Forward a request for a model's `default` profile spelled in another case, such as `model:DEFAULT`, to a peer that serves the model. Local model resolution ignores case, and so does matching a request against the models and profiles peers advertise, except that a peer advertises a `default` profile by the bare model name, and that match compared the profile name exactly. On a node without the model in its own cookbook, the request failed with `404` `model_not_found`.

## [1.21.52] - 2026-11-01

### Security

- Leave secret values out of the `Spawning instance` log line, which records an instance's full `llama-server` arguments at `info` level, so a backend API key or Hugging Face access token given in a profile's `llama_server_args` was written to the proxy's logs. The values of `--api-key` and `--hf-token` (`-hft`) are now logged as `<redacted>`.

## [1.21.51] - 2026-11-01

### Fixed

- Send a key that `llama-server` accepts when a profile gives an instance a comma-separated list of keys (`--api-key key1,key2`) or a key file (`--api-key-file`), both of which `llama-server` supports. The proxy sent the whole list as a single key, and no key at all for a key file, so the instance answered every forwarded request with `401`. It now sends the first key, reading a key file the way `llama-server` does (one key per line, skipping blank lines and lines that start with `#`) when the instance starts. When the arguments give no key, it also uses one the instance inherits from the proxy's environment through `LLAMA_API_KEY` or `LLAMA_ARG_API_KEY_FILE`. A key file that cannot be read, or a key that cannot be sent in an HTTP header, such as one from a file with Windows line endings, now fails the request with `500` without starting the instance.

## [1.21.50] - 2026-10-29

### Documentation

- Describe the errors for a rerank request precisely: a profile without `--rerank`/`--reranking` returns `404` `model_not_found`, and an error from a reranking instance is relayed unchanged.
- Fix the Python client example in SPEC.md, which sent its key as `Authorization: Bearer` while the example configuration reads it from `x-api-key`.
- Correct `logging.max_keep_files`: it counts the current day's file, so the default `7` keeps that file and the six before it, and `0` also deletes the current day's file.
- Correct `max_instances: 0` on a profile, which was documented as disabling it: the node never runs the profile and routes its requests to peers, but still lists and accepts it. `enabled: false` removes a profile.

## [1.21.49] - 2026-10-29

### Fixed

- Accept `llama-server`'s `-hf` alias of `-hfr`/`--hf-repo` as a profile's model source. A profile whose only model source was `-hf` failed validation, so the whole cookbook was rejected at startup or reload. Such profiles now load, and like other Hugging Face sources they use `download_timeout_seconds` for startup.
- Honor `llama-server`'s `-fit` alias of `--fit`. The proxy did not recognize it and appended its default `--fit off` after a profile's `-fit on`, and `llama-server` applies the last value, so the profile's setting was ignored.

## [1.21.48] - 2026-10-29

### Fixed

- Wait for capacity, instead of returning `404` `model_not_found` at once, when a request names a profile of a model that has no `default` profile and no node can serve it yet, for example while a node builds llama.cpp for the first time. When no node was available, the router checked that the requested model still existed by resolving its bare name, which means its `default` profile, so such a request failed immediately with a message naming only the model. The router now checks the requested profile: the request waits until `max_wait_in_queue_ms` like any other, a drain that starts meanwhile answers it with `503` `draining`, and a request whose profile a cookbook reload removed returns `404` even when the model's `default` profile remains.

## [1.21.47] - 2026-10-29

### Fixed

- Remove old llama.cpp builds when `llama_cpp.build_path` is a bare name such as `build`. Cleanup listed the parent directory of `build_path`, which for a bare name is the empty path and cannot be read, so it failed after every build with "Failed to cleanup old builds: No such file or directory", `keep_builds` was never applied, and every llama.cpp update left another build directory behind. Such a `build_path` is now treated like `./build`.

## [1.21.46] - 2026-10-29

### Fixed

- Reach a local instance whose profile sets `--host` to an IPv6 address or to the unspecified address `::`. The proxy built an instance's readiness check and request URLs by joining its host and port, which gives an invalid URL for an IPv6 address such as `::1`, so such an instance never passed its readiness check and was stopped at its startup timeout. With `--host ::` the readiness check used `127.0.0.1` and passed, but every request to the instance failed. IPv6 addresses are now enclosed in brackets, and an instance listening on the unspecified address of either family (`0.0.0.0` or `::`) is reached through that family's loopback address (`127.0.0.1` or `::1`).

## [1.21.45] - 2026-10-29

### Fixed

- Stop logging an `insufficient_resources` warning every 10 seconds while a request waits for memory. A queued request's profile is rechecked against current memory after it is enqueued and on every maintenance tick, and each recheck that still found too little memory logged the same warning as a spawn attempt, so a request waiting for memory held by another process repeated it until it was served or timed out, indefinitely with `max_wait_in_queue_ms: 0`. The warning is now logged by the blocked spawn attempt only, and the rechecks log the same entry at `DEBUG`.

## [1.21.44] - 2026-10-28

### Fixed

- Route a request to another node when the peer it was forwarded to answers that it is shutting down. A peer that had started draining rejected requests that reached it over a connection opened before the drain with `503` `draining`, and the forwarding node returned that error to its client instead of serving the request elsewhere. A node's own draining error now names it in a new optional `origin_node_id` field, and when the peer a request was sent to returns one naming itself, the forwarding node excludes that peer for this request and selects again at once, including when it falls back to a peer after its own spawn attempts failed. A draining error relayed from another node, or from a node on an earlier version without the field, is still returned unchanged, and draining errors no longer count against the peer's circuit breaker.

### Added

- `origin_node_id` in the error body of `503` `draining` responses, naming the node that is shutting down.

## [1.21.43] - 2026-10-28

### Fixed

- Bound waits for cluster capacity by `max_wait_in_queue_ms`. When no node could take a request, the router waited for a capacity change with no deadline, and the local queue's timeout started only once the request reached it, so a connected client could wait past the configured limit, indefinitely for a model whose only peer had left the cluster. One deadline, taken from the profile or the node default when the model is not in the local cookbook, now covers the router's waits, the local queue, and the waits inside local instance acquisition, and the request fails with `503` `queue_timeout` when it passes. A timeout of `0` still waits indefinitely.
- Return `404` `model_not_found` for a model that is not in the local cookbook when only peers that are no longer heard from advertise it, instead of waiting for them. Peers that are briefly unavailable, draining, or behind an open circuit still count, so requests wait (now bounded) through a peer's restart.

## [1.21.42] - 2026-10-28

### Fixed

- Order gossip state per sender, so a delayed older message can no longer replace newer state. Gossip messages carried no ordering, and a receiver applied whichever arrived last: a message held up on a slow connection could, for example, mark a node that had just announced its drain as ready again, and peers routed to it until its next round. Each process now stamps its state with a random epoch and an increasing sequence number, and receivers ignore state from the same process that is not newer than what they hold, and state from a process that started before the one they last heard from. Nodes on earlier versions, which send no ordering, keep working with nodes on this version.

## [1.21.41] - 2026-10-28

### Fixed

- Keep each launch option paired with its value in the args hash. The hash sorted individual arguments, so argument lists that differed only in which value went with which option, such as `-c 4096 -b 2048` and `-c 2048 -b 4096`, hashed the same: a cookbook reload with such an edit left the running instance on the old arguments, and the two configurations shared learned memory and parsed model parameters. Options are now hashed as groups with their values; reordering independent options still does not change the hash.

### Changed

- Args hashes change with this version. Learned data in the metrics snapshot is moved to each profile's new hash at startup and on cookbook reload, so no profile starts cold, but `proxy_hash_*` series are exported under new `hash` label values.

## [1.21.40] - 2026-10-28

### Fixed

- Apply `max_request_duration_ms` to the response body of a request forwarded to a peer over Noise. The limit covered the connection and the response head but not the body, which was bounded only by the per-read inactivity timeout, so a peer that kept sending, such as a long streamed completion, held the request open past its configured duration. Forwarding over HTTP or TLS, and local requests, already applied it to the whole request.

## [1.21.39] - 2026-10-28

### Fixed

- Use the reloaded cookbook for requests that were waiting in a local queue when the cookbook changed. Such a request spawned the profile as it was before the reload: if the profile had been removed or disabled, it still started an instance of it, and if its arguments had changed, the new instance ran the old ones and kept serving later requests under steady traffic. A waiting request now picks up the current definition, and one whose profile was removed or disabled gets `404` `model_not_found`. An instance whose spawn began before a reload that changed or removed its profile is marked draining when it starts, so it serves only the request that started it.
- Send a local instance the API key it was started with. After a cookbook reload changed a profile's `--api-key`, requests served by an instance started before the reload sent the new key and were rejected by `llama-server`.

## [1.21.38] - 2026-10-28

### Fixed

- Rebuild llama.cpp when `llama_cpp.build_args` or `build_command_args` change, even if the llama.cpp commit has not. Builds were stored per commit, so a node kept reusing the existing build of its commit, for example after enabling CUDA with `branch` pinned to a tag, until the commit changed or the build directory was deleted by hand. Changing the build arguments now produces a new build, which replaces the running one like an update does.

### Changed

- Build directories are named `<build_path>-<commit>_<id>`, where `<id>` identifies the build arguments. A node upgrading to this version keeps the build it is running, which earlier versions named `<build_path>-<commit>`, and stamps it with the current build arguments instead of rebuilding. Change build arguments in a later restart, not in the one that upgrades to this version, or the running build is assumed to match them; to recover from that, empty the `.llamesh-build-inputs` file in that build directory and restart or call `POST /admin/rebuild-llama`.

## [1.21.37] - 2026-10-28

### Fixed

- Drain an instance whose spawn began before a llama.cpp build swap and completed after the swap had drained the running instances. The instance ran the old build without being marked draining, and under steady traffic it never went idle, so the node kept serving the old build while `/version` and gossip reported the new commit. It now serves the request that started it and then drains like the others.

## [1.21.36] - 2026-10-28

### Fixed

- Return a port to the pool when a spawn is cancelled after taking it and before its instance is registered, for example because the client disconnected. The port stayed marked as in use until the process restarted, so on a node whose `llama_cpp_ports` lists few ports, later spawns could fail with `No available ports`.

## [1.21.35] - 2026-10-28

### Fixed

- Remove a request's entry from its model queue when the request is cancelled while it waits, for example because its client disconnected. The entry stayed in the queue, counted as a waiting request, until another request for the same model was queued or the queue was woken, which on a node that cannot currently admit the model may not happen for a long time. Meanwhile it was included in the `proxy_queue_length` gauge and `/cluster/nodes`, in the queue length gossiped to peers, which route away from nodes with longer queues, and in the `max_total_queue_entries` limit, and it could lead the drain scheduler to mark another model's instance draining to make room for a request that was no longer waiting.

## [1.21.34] - 2026-10-28

### Fixed

- Let a node shut down promptly while requests wait in a local model queue. Shutdown woke requests waiting for cluster capacity, but not requests queued for a local instance, and it waits for queues to empty, so with `max_wait_in_queue_ms: 0` a single queued request kept the node from exiting until `shutdown_grace_period_seconds` ran out, after which its connection was dropped; with a queue timeout it held shutdown until the request timed out. Queued requests are now woken when shutdown begins and fail with `503` `draining`, with `Retry-After`, as new requests on a draining node do; a request that joins a queue just after the wake does too. A queued request that reached the shutdown check before, when it was woken for another reason, failed with `500`.

## [1.21.33] - 2026-10-28

### Documentation

- Correct SPEC on how requests are handled: a model missing from the local cookbook is offered to cluster peers before a `404` is returned; responses, including streamed ones, are passed through unchanged; `stream: true` is removed from embedding and rerank requests; peer errors that report a temporary capacity shortage are retried rather than relayed; the proxy itself validates only the body and `model`; `Retry-After` is sent on inference and draining `503` responses, not on prewarm failures or the health probes; requests that lack resources always queue; forwarded requests can be forwarded on within the hop limit; the peer staleness window is at least 15 seconds; peers for a model not in the local cookbook are chosen by whether they have it loaded and then by queue length; a failed Noise attempt is never retried over plain HTTP or TLS; a process that cannot be executed ends in a `500` without peer fallback; and a cold start can evict idle instances when the cookbook gives memory estimates. `POST /admin/prewarm` now has its request and responses documented.
- Correct SPEC on configuration, builds, metrics, and logs: list fields such as `cluster.peers` cannot be set from environment variables; `-m`/`--model` and `-hfr`/`--hf-repo` in `llama_server_args` select the startup or download timeout like `model_path` and `hf_repo`; update checks check out the configured ref and reset a branch to its remote; scheduled updates retry after 30, 120, and 300 seconds; memory values are MiB; the request counters cover requests admitted to routing; the per-hash latency series is `proxy_hash_p95_latency_ms`, labeled `hash` and `names`; `proxy_node_llamesh_sysmem_mb` is listed; gossiped memory values fall back to cookbook estimates; an `--api-key` in the cookbook is used as the instance's key; `RUST_LOG` sets the log filter; and the log event fields are described as they are emitted.
- Note in the README that every node needs the same cluster token, also with mDNS discovery; in SECURITY that API keys are required when `auth.enabled` is true and that the health probes and `/version` stay public; in `config.example.yaml` that `max_instances_per_model: 0` is treated as 1 and that drain announcements bypass `max_concurrent_gossip`; and fix the usage text of `fetch-logs.sh` and `trace-request.sh`. Doc comments in `src/config.rs` are corrected to match.

## [1.21.32] - 2026-10-28

### Fixed

- Stop exporting circuit-breaker state for peer addresses that gossip no longer uses. Gossip tracks a peer it has not heard from yet, such as a configured seed that is down when the node starts, under the peer's URL, and switches to the peer's node id once it learns it; the URL's entry then received no further results, so `proxy_circuit_breaker_state{peer="<url>"}` reported its last state, often open (`1`) or half-open (`2`), until the node restarted, while the peer was healthy. The same happened to an address that stopped being a gossip target, such as one discovered over mDNS that went away. Such entries are now removed from the next gossip round on. Routing, which tracks peers by node id, is unaffected.

## [1.21.31] - 2026-10-28

### Fixed

- Keep `keep_builds` usable previous builds after a llama.cpp build fails. Cleanup, which runs after a new build is activated, counted every build directory toward `keep_builds`, including directories left by a build that failed or was interrupted, which hold no `llama-server` binary and cannot be rolled back to. Such a directory took one of the kept slots, so a usable older build was removed in its place, and it stayed on disk, as large as a build tree, until newer builds pushed it out. Only complete builds now count, and directories without a binary are removed.
- Stop build cleanup from removing directories it did not create. Every directory whose name started with the build directory's name and a hyphen was treated as a previous build, so a directory such as `build-current` holding the configured `binary_path` link, or any other directory named that way, was removed once it fell outside `keep_builds`. Cleanup now considers only the per-commit `<build_path>-<commit>` directories that builds create, and never removes a directory that resolving the configured `binary_path` passes through.

## [1.21.30] - 2026-10-28

### Fixed

- Refuse to start when the default `secrets.yaml` cannot be loaded. Without `--secrets`, the proxy loads `secrets.yaml` from its working directory if the file exists, but a file it could not read or parse was skipped without an error or a log line, so a syntax error or a wrongly typed field started the node without the `auth`, `server_tls`, or `cluster_tls` settings it held; with no `auth` block in `config.yaml`, the API and admin endpoints then accepted requests without an API key. Such a file, including a `secrets.yaml` symlink whose target is missing, is now a startup error that names it, as a file passed with `--secrets` already was. A missing `secrets.yaml` is still optional.

## [1.21.29] - 2026-10-19

### Fixed

- Report the llama.cpp commit a node is running while its startup build keeps failing. The node keeps serving the build its `binary_path` symlink already points to, but `/version`, `/metrics`, `/metrics/json`, and its gossip, and so its peers' `/cluster/nodes`, reported `llama_cpp_version` as `unknown` until a later build succeeded, which can take until the next scheduled update. Until a build records the running commit, the version is now read from the build directory the live binary resolves to, as spawned instances already were. This also replaces the brief `unknown` right after a restart. `unknown` remains for a binary that is not a managed build.

## [1.21.28] - 2026-10-19

### Documentation

- Make the README's Quick Start configuration load. It left out fields that have no default (`default_model`, `model_defaults`, `llama_cpp.branch`, `llama_cpp.auto_update_interval_seconds`, `cluster`, and `http`), so the proxy refused to start with it. The cluster snippets in README and SPEC now include the required `gossip_interval_seconds`.
- Set `default_model` in `config.example.yaml` to `gpt-oss-20b:fast`. A bare model name selects its `default` profile, which the example cookbook does not define for that model, so requests without a `model` failed with `404` when the two examples were used together.
- Mark `cluster.noise.session_ttl_seconds` and `cluster.noise.previous_key_path` as having no effect; they are reserved for session caching and key rotation, which are not implemented. Clarify in `cookbook.example.yaml` that `startup_timeout_seconds` applies to local models and `download_timeout_seconds` to Hugging Face models (`hf_repo` or `-hfr`).
- Correct SPEC where it disagreed with the code: `version_mismatch_action` compares llamesh versions, not llama.cpp versions; a cookbook reload drains instances whose launch arguments, as compared by the args hash, changed, or whose model or profile was removed or disabled; the error envelope covers errors the proxy generates, while error responses from instances and peers are relayed as they are, and the administrative endpoints' own results and the health probes use `{"status": ..., "message": ...}`, with no `conflict` error type; the proxy never returns `peer_unavailable_retry`; after the shutdown grace period the node stops its instances and exits normally, and only a second signal (SIGTERM or Ctrl-C) exits at once, without stopping them; rerank responses are passed through unchanged; `/v1/models` reports the bare model name as `root`; mutual TLS accepts TLS 1.2 and 1.3; and default file paths are relative to the working directory, with the log directory set by `logging.directory`. The module layout, the list of test files, the key type in `noise/keypair.rs` (X25519), and the note on `--host` are updated as well.

## [1.21.27] - 2026-10-19

### Fixed

- Recover from a llama.cpp build that a crash or power loss interrupted. Object files being written when the machine went down can be left truncated, often to zero bytes, yet newer than their sources, so the build tool treated them as up to date and every later build of that commit failed to link, with errors such as `undefined reference`, until upstream moved to a new commit. The node kept running its previous build in the meantime. When the node first builds a commit in a run, it now deletes that commit's build directory if the directory holds no `llama-server` binary, since it is left over from a build that never finished, and builds from scratch. Retries within the same run still build incrementally.

## [1.21.26] - 2026-10-19

### Fixed

- Fail over promptly from a node that is shutting down. When a node started draining, its peers kept sending it new requests until its next periodic gossip round, up to `gossip_interval_seconds` later, and some of those requests stalled or failed instead of going elsewhere:
  - The node now sends a gossip round as soon as it starts draining, so its peers learn at once that it is no longer ready. Before exiting, it waits up to five seconds, within the shutdown grace period, for that round to be sent, so an idle node, whose drain finishes immediately, normally does not exit before its peers are told.
  - The node now closes its listening socket when it starts draining, so new connections are refused immediately. The socket used to stay open until the drain finished, and the kernel kept accepting connections that the node never answered, so a client or peer that connected in that window waited for its own timeout (30 seconds for a peer's encrypted connection) instead of failing over. Requests in flight, and connections already accepted, are unaffected.
- Let a draining node finish while a forwarded request is waiting for cluster capacity. A request that waits for capacity after a peer failed or was saturated checked whether its own node was draining only after the wait, but a drain wakes such waits once, when it begins, so a wait that started later could hold the drain open until the client gave up or the grace period ran out. It now fails with `503` `draining` instead, as requests waiting for local capacity already did.

## [1.21.25] - 2026-10-19

### Fixed

- Keep a node responsive while one of its instances loads. A request for a model whose instance was still loading joined that instance while holding the lock on the node's instance list, then waited for the instance's own lock, which the readiness check held for the entire load. Requests for every model, the `/readyz`, `/v1/models`, `/metrics`, and `/cluster/nodes` endpoints, and the node's gossip to its peers all waited behind it until the load finished, which can take up to the startup timeout (an hour by default for a Hugging Face download); only `/healthz` kept answering. A request cancelled while its instance was loading caused the same stall. The readiness check now holds the instance's lock only while it reads the instance's state, not while it waits for the instance to answer.
- Fix a race in which a request waiting for its instance to finish loading could miss the ready signal and wait until its client disconnected. The request checked that the instance was still loading and only then subscribed to the signal, so a load that completed in between went unnoticed. It now subscribes first.

## [1.21.24] - 2026-10-19

### Fixed

- Stop logging a `WARN` for every failed recovery probe while a peer stays down. Each failed probe reopens the peer's circuit, once per backoff interval, so an unreachable peer added a warning every `open_duration_max_ms` (by default, every minute) for as long as it was down: a peer powered off overnight left hundreds of identical warnings that pushed every other entry out of `scripts/log-tools/errors.sh`. The circuit opening and the reopens that lengthen the backoff are still logged at `WARN`; once the backoff stops growing, only the reopens whose `consecutive_opens` is a power of two are, and the rest are logged at `DEBUG`. Reopen entries now carry `open_for_secs`, the seconds since the circuit opened, and the entry logged when the circuit closes reports `consecutive_opens` and `open_for_secs` for the whole outage.

### Added

- Tests in `tests/log_tools_test.py` for reading compressed log files (locally and through the remote command, including under a login shell that does not accept `sh` syntax), preferring the uncompressed file when both exist, printing the `error` field, and defaulting to the current UTC day.

## [1.21.23] - 2026-10-14

### Fixed

- Fix intermittent failures of the unit tests that assert on log output. They captured logs with a thread-scoped subscriber, and while that subscriber was the only registered dispatcher, tracing-core cached a callsite that a parallel test first hit on another thread as uninteresting, so the capturing test missed the event; `open_log_reports_effective_backoff` failed in about one full unit-test run in ten. A shared test helper now keeps a second dispatcher registered while it captures. No runtime behavior change.

## [1.21.22] - 2026-10-14

### Fixed

- Read compressed log files in `scripts/log-tools`. With `logging.compression` enabled, the default, a log file is gzip-compressed when it rotates and the uncompressed file is removed, but `fetch-logs.sh` only read uncompressed files, so `errors.sh`, `trace-request.sh`, `instances.sh`, and `cluster-health.sh` reported the log file as missing for any day except the current one. `fetch-logs.sh` now falls back to the `.gz` file, locally and over SSH.

## [1.21.21] - 2026-10-14

### Fixed

- Rotate log files at UTC midnight and name them by UTC date, matching the UTC timestamps of the entries they hold. Rotation followed the host's local time zone, so on a host west of UTC a file named for one day held entries stamped on the next, cluster nodes in different time zones split days at different instants, and on hosts that observe daylight saving time rotation drifted by an hour after each transition until the next restart, because the local offset was captured once at startup. The `scripts/log-tools` scripts now default to the current UTC day. Files written before the upgrade keep their local-day boundaries, except on a host east of UTC upgraded between local and UTC midnight: there, the entries the previous version had already written to the next day's file are moved to the current day's file, so the next day's file is not started with them.
- Keep a day's earlier log entries when its file is reopened after it was already rotated and compressed, as happens when a node starts with its clock set back, or once when upgrading on a host east of UTC. The next rotation overwrote the compressed file; the node now restores it at startup and appends to it.

## [1.21.20] - 2026-10-14

### Fixed

- Report why requests to local `llama-server` instances and cluster peers fail. Error logs and 502 responses carried only reqwest's description of the step that failed, such as `error sending request for url (...)`, which reads the same whether the connection was refused, reset, closed before the response arrived, or timed out. They now append the error's chain of causes, for example `error sending request for url (...): client error (SendRequest): connection closed before message completed`. A streaming response body that fails mid-stream, previously logged without the error, now records it in an `error` field, and the `scripts/log-tools` scripts print that field. Debug-level gossip failure logs include the causes as well.
- Correct the `upstream_error` description in SPEC.md: it is returned when a request to a local instance fails before its response is complete, not when the instance returns an error response, which is relayed with its own status.

## [1.21.19] - 2026-10-13

### Fixed

- Stop reusing connections to local `llama-server` instances after streamed responses. `llama-server` closes its connection right after every streamed response without announcing it (the response even advertises keep-alive), so the proxy returned the connection to its pool. A request dispatched at that moment, as a queued request is when a finished stream releases its slot, could be written to the closing connection and fail with an upstream error before reaching the instance. Under bursts of concurrent streaming requests, about one request in 200 failed this way. Streamed requests now ask for `Connection: close`, so their connections are never pooled; non-streaming requests still reuse connections.

## [1.21.18] - 2026-10-13

### Fixed

- Stop relaying hop-by-hop header fields (RFC 9110 §7.6.1) between clients, local `llama-server` instances, and cluster peers. Responses passed `llama-server`'s keep-alive policy (`Keep-Alive: timeout=5, max=100`) to clients as if it were the proxy's own, and the `Connection: close` that `llama-server` sends when it retires a connection made the proxy close the client's connection as well, disconnecting persistent clients whenever an upstream connection reached its request limit. In the other direction, a client's `Connection: close` was forwarded to local instances, which then closed the pooled upstream connection after each such request. `Connection` and the fields it names, `Keep-Alive`, `Proxy-Authenticate`, `Proxy-Authorization`, `Proxy-Connection`, `TE`, `Trailer`, `Transfer-Encoding`, and `Upgrade` are now removed from requests and responses on every relay path.

## [1.21.17] - 2026-10-13

### Fixed

- The wedged-instance watchdog no longer stops an instance that is idle only because its streaming clients stopped reading. `llama-server` finishes generating into its own buffers when a client stalls and then sits idle with the response undelivered, which the watchdog treated as a hang once `window_ms` elapsed. The proxy now tracks, per instance, streaming responses waiting on their clients, and the watchdog counts only requests still waiting on the instance itself. A genuinely hung instance is still stopped, including when other requests on it are blocked on their clients.

## [1.21.16] - 2026-10-13

### Fixed

- Detect cluster peers that disappear mid-request. Outbound Noise connections now enable TCP keepalive (probe after 15 seconds of silence, every 15 seconds, fail after 3 unanswered probes), matching the HTTP cluster client, whose keepalive is now configured explicitly. A peer host lost to power failure or a network partition previously left a forwarded request, and the forwarding node's slot, waiting indefinitely; the forward now fails within about a minute as a retryable transport error. A live peer answers keepalive probes while it generates, so long requests are unaffected.
- Bound outbound peer connection establishment to 30 seconds on both cluster transports, matching the inbound handshake deadline: TCP connect plus the Noise handshake and peer verification, or TCP connect plus TLS. A peer that accepted connections but never completed a handshake could previously hold a forward before the request was sent.

## [1.21.15] - 2026-10-13

### Fixed

- Retire idle pooled connections to local `llama-server` instances after 2 seconds instead of reqwest's default 90 seconds. `llama-server` closes keep-alive connections after 5 seconds without a request, so a request dispatched on a pooled connection near that boundary could be written to a closing socket and fail with an upstream error before reaching the instance. Back-to-back requests still reuse connections.

## [1.21.14] - 2026-09-26

### Fixed

- Reject new administrative prewarm and manual rebuild requests while the node is draining, including requests on connections accepted before shutdown. Authentication and drain admission precede prewarm body extraction, so stalled or invalid bodies cannot delay rejection. Authorized requests receive the existing structured 503 `draining` response with `Retry-After`; authentication failures receive 401.

## [1.21.13] - 2026-09-26

### Fixed

- Sort shared model/profile names in per-hash Prometheus labels so restoring metrics after a restart preserves series identity for unchanged name sets and persisted counters. Previously unsorted label values transition once to the canonical order on upgrade; historical series are not merged.

## [1.21.12] - 2026-09-26

### Fixed

- Apply `http.request_body_limit_bytes` to administrative prewarm and HTTP gossip JSON bodies instead of Axum's fixed 2 MiB default. Both smaller and larger configured limits now take effect, including for streamed bodies without a declared length; oversized JSON requests receive 413 before handler processing.

## [1.21.11] - 2026-09-26

### Fixed

- Enforce `http.body_read_timeout_ms` when reading JSON for administrative prewarm and HTTP gossip requests. Incomplete bodies now receive a structured 408 response instead of waiting indefinitely; model loading and gossip processing remain outside the body-read deadline.

## [1.21.10] - 2026-09-26

### Fixed

- Close inbound TLS connections that do not finish negotiation within 30 seconds, preventing stalled handshakes from retaining sockets and tasks indefinitely. The deadline covers only the handshake, leaving established HTTPS requests unaffected.

## [1.21.9] - 2026-09-23

### Fixed

- Detect each connection's protocol independently so silent clients and incomplete protocol prefixes cannot block other HTTP, h2c, TLS, or Noise connections. Preserve detection deadlines and protocol dispatch, cancel pending detection during shutdown, and check persistent draining state before waiting for another connection.

## [1.21.8] - 2026-09-23

### Fixed

- Preserve the accepted socket address alongside the certificate identity on TLS connections, allowing authenticated gossip to infer and refresh peer routing endpoints without bypassing certificate or node ID validation.
- Select an explicit Rustls crypto provider for TLS server configuration and client-certificate verification, preventing startup panics when both compiled-in providers are enabled.

## [1.21.7] - 2026-09-19

### Fixed

- Refresh locally source-derived peer routing addresses when subsequent direct gossip reports a changed source IP, listener port, or scheme, including same-host loopback peers. Preserve advertised, configured, and transitively learned non-loopback routes; retain existing inferred endpoints when source information is unavailable or unusable. Address provenance stays local and cannot be supplied over gossip.

## [1.21.6] - 2026-09-19

### Fixed

- Populate mDNS advertisements with listener-compatible interface addresses so nodes can discover each other without configured peers. Ignore self-advertisements, replace stale discovered endpoints, and withdraw services on shutdown.
- Format discovered IPv6 endpoints and source-derived gossip URLs correctly, and pass bare IPv6 hosts to the Noise connector. Prefer IPv4 when available; IPv6 discovery supports unscoped addresses, including unique-local addresses, but excludes link-local addresses requiring unsupported URL zone identifiers.

## [1.21.5] - 2026-09-19

### Fixed

- Large received mDNS record TTLs no longer overflow expiration arithmetic, which could panic the discovery worker in debug builds or calculate incorrect expiration times in release builds. Upgrade the discovery dependency to include the upstream fix and verify continued discovery with isolated large-TTL packet regressions.

## [1.21.4] - 2026-09-18

### Fixed

- Reserve estimated VRAM and system memory for concurrent model loads, retaining commitments through startup and process teardown. Admission and peer headroom now include pending loads and external GPU usage, with fresh telemetry checked on every spawn attempt and retry.
- Recheck queued requests after capacity changes and during periodic maintenance, including requests that can proceed after idle eviction. Partial startup samples and unavailable telemetry no longer erase startup estimates for later spawns.
- Complete eviction cleanup and wake queued requests after processes actually release their memory, even if the requesting client disconnects. Cancel unnecessary competitor drains without cancelling mandatory lifecycle drains.

## [1.21.3] - 2026-09-18

### Fixed

- The `errors.sh` log helper now preserves fetch and JSON parsing diagnostics and exits nonzero when a log query fails. In `both` mode it still queries both nodes, but no longer reports missing or unreadable logs as `(no errors)` with a successful exit status.

## [1.21.2] - 2026-07-24

### Fixed

- Model parameters are parsed from `llama-server` startup logs again. Recent
  `llama.cpp` consolidated slot initialisation onto a single log line —
  `initializing, n_slots = <N>, n_ctx_slot = <M>, ...` — renaming the line the
  slot count was read from and demoting the per-slot `new slot, n_ctx = <N>`
  line to trace level, where it is invisible at default verbosity. Neither
  pattern matched any longer, so every instance startup logged `Failed to parse
  model params from startup log` and `/v1/models` reported
  `parsed_model_params: null` for every profile. The parser now reads both
  values from the consolidated line, and additionally accepts the trained
  context length from the server's own capping warning (`the slot context (<x>)
  exceeds the training context of the model (<N>)`), which is emitted as a
  warning and so is visible at default verbosity. The previous spellings are
  still accepted, so a pinned older `llama.cpp` keeps parsing.
- `n_ctx_train` remains `null` at default verbosity unless the requested context
  exceeds the trained one. `llama.cpp` still emits its `n_ctx_seq (<x>) <
  n_ctx_train (<N>)` message in the opposite case, but at library INFO level,
  behind the same verbosity gate that hides the `print_info:` block. This is
  documented rather than worked around: raising verbosity still populates it,
  along with the rest of the model-metadata block.
- The mock `llama-server` used by the integration tests emitted the superseded
  startup-log format, which is why the drift above went unnoticed: the suite
  kept passing against a format production no longer produced. It now emits what
  current `llama.cpp` emits, and an integration test asserts the parsed values
  reach `/v1/models`, so a future format change fails the suite instead of
  silently nulling the field.

## [1.21.1] - 2026-07-08

### Fixed

- Client disconnects now propagate across the cluster, so an abandoned request
  stops consuming resources instead of running to completion. A request
  forwarded to a peer over the encrypted cluster (Noise) transport previously
  reached the router without a connection handle, which left the existing
  client-disconnect detection inert for all cross-node traffic: when the
  originating client went away, the serving node kept the request queued while
  waiting for capacity and then generated a full upstream response that no one
  would read — for however long the request would otherwise take (many minutes
  of queue wait under memory contention). Peer-forwarded requests now carry a
  handle to their per-request transport connection, and the router's upstream
  waits — acquiring a local instance (including time spent queued for capacity),
  forwarding to a peer, and the local generation request — are abandoned with
  `499 Client Closed Request` when that connection closes, which in turn closes
  the next hop's connection so the cancellation propagates down the chain.
  Direct (non-forwarded) API requests were already covered by the HTTP server
  cancelling the handler on disconnect; this brings cross-node forwarding to
  parity.

## [1.21.0] - 2026-07-04

### Added

- New `proxy_instances_crashed_total` metric counting local `llama-server`
  instances that exited abnormally. Instance crashes were previously visible
  only as an `Instance exited unexpectedly` log line, so their rate could not be
  scraped or alerted on; in practice they arrive in intermittent bursts (a bad
  model/profile dying repeatedly), which is exactly the pattern a counter
  surfaces better than logs. The counter increments in the liveness check
  (`Instance::is_alive`), the single authoritative crash observer: it nulls the
  child handle on the first poll that sees an exit, so each crash is counted
  exactly once. Deliberate stops are excluded — the proxy's own `stop()` takes
  the handle first, and an exit on a plain `SIGTERM` (how systemd's
  whole-control-group `systemctl restart` and operators ask a process to stop)
  is treated as a graceful shutdown rather than a crash, so a routine restart
  does not inflate the counter even while a background sweep observes the exit.
  Fault signals (SIGSEGV/SIGABRT/SIGKILL/…) and non-zero exit codes are counted.
  Exposed on both `/metrics` and `/metrics/json`; process-global and resets on
  restart, like the other static-sourced counters.

## [1.20.2] - 2026-06-23

### Fixed

- Startup config validation now rejects three more classes of configuration that
  loaded cleanly but were silently broken at runtime (continuing the fail-fast
  pattern already applied to ports, gossip, the circuit breaker, and the instance
  cap):
  - `auth.enabled: true` with an empty `allowed_keys` (or an empty
    `required_header`) — every request would be rejected as `Unauthorized`, so the
    proxy came up healthy but served nothing with no signal beyond 401s (easy to
    hit when the keys live in a secrets file that was not merged). Validation is
    skipped when auth is absent or disabled.
  - A `:` in a cookbook model name or profile id — `:` is the reserved
    `model:profile` request separator, so an embedded colon made the entry
    permanently unaddressable (a silent 404 at request time).
  - An unknown `cluster.version_mismatch_action` — only `warn`, `reject_major`,
    and `reject_any` are honored; any other value silently degraded to accepting
    all peers, inverting the operator's intended rejection policy during a rolling
    upgrade. Checked only in cluster mode.

## [1.20.1] - 2026-06-21

### Documentation

- Added a metrics reference to `SPEC.md`: the `### Metrics` section previously
  named only the `/metrics` and `/metrics/json` endpoints without listing what
  they expose. It now groups the key `proxy_*` series (request handling,
  queueing, node resources, cluster health/recovery, streaming, per-model:profile
  `proxy_hash_*`, and build info) with one-line descriptions, so operators do not
  have to read the source to know what is scraped. No code change.

## [1.20.0] - 2026-06-21

### Added

- New `proxy_peer_stream_body_aborts_total` metric counting streaming responses
  forwarded from a cluster peer whose body aborted mid-stream (a connection
  reset, or — with `upstream_read_timeout_ms` enabled — an inactivity timeout).
  This failure mode was previously invisible: the peer's `2xx` response head is
  surfaced to the client and recorded as a circuit-breaker success before the
  body streams, so a later body abort is neither a local body-read failure
  (`proxy_errors_total`) nor a circuit-breaker signal. The counter increments
  once per aborted forwarded stream and a `peer_stream_body_aborted` event is
  logged. Process-global and resets on restart, like the other stream counters.

## [1.19.4] - 2026-06-21

### Documentation

- Documented the circuit breaker's runtime behavior in `SPEC.md` (only its
  configuration was described before): the per-peer circuit is keyed by the peer
  node id and shared by both request forwarding and gossip; any success in the
  closed state resets the failure counter to zero, so the breaker primarily
  catches a peer failing outright rather than one that stays reachable but
  returns occasional bad responses; and recovery admits paced half-open probes
  (one per `half_open_probe_interval_ms`) with exponential backoff, closing only
  after `success_threshold` successful probes and driven only by probe results.
  No code change.

## [1.19.3] - 2026-06-21

### Changed

- Cleared the remaining `cargo clippy --all-targets` warnings so the full-target
  lint is a clean gate (previously only `--bin llamesh` was clean): a test
  helper's complex boxed-future return type is now a named type alias, and the
  non-empty `SCHEDULED_UPDATE_RETRY_DELAYS` invariant is enforced by a
  compile-time assertion next to the constant (stronger than the former runtime
  test, which clippy flagged as an always-true `const` check). No runtime
  behavior change.

## [1.19.2] - 2026-06-20

### Fixed

- `upstream_read_timeout_ms` now also bounds the response body of a *streaming*
  request forwarded to a cluster peer over the Noise transport, extending the
  in-flight-slot-leak protection it already provides for local instances
  (addresses #138). A node that streams a forwarded request from a peer which
  then goes silent mid-response previously held its in-flight slot forever (the
  peer body read had no inactivity bound), which could hang a graceful drain
  just like the original local-stall bug. When `upstream_read_timeout_ms > 0`,
  the Noise peer response-body read is now bounded by the inactivity timeout,
  applied per read and reset on every byte received, so it bounds connection
  silence (a slow-but-active stream, even within one large frame, is never
  aborted); a stalled peer aborts the stream and releases the slot through the
  normal cleanup path. The gossip Noise body drain is likewise bounded by the
  existing gossip timeout, and a gossip 2xx response whose body cannot be
  drained is now recorded as a failed exchange rather than a success. Scoped to
  streaming forwards: a non-streaming peer
  forward buffers the body and retries on read failure, so an inactivity abort
  there would re-forward rather than release the slot; bounding that path (and
  the reqwest cluster transport) is left to a follow-up. Disabled by default
  (`0`), so behavior is unchanged unless the timeout is enabled.

## [1.19.1] - 2026-06-20

### Fixed

- Local upstream body-read failures are now counted in the error metrics
  (`proxy_errors_total` and the per-hash `errors_total`), for both the
  non-streaming and streaming paths. Previously only `send()` failures were
  counted on the local path: a body-read failure — a connection reset mid-body,
  or (with `upstream_read_timeout_ms` enabled, or when the wedge-detector stops a
  hung instance) a read-inactivity error — returned a 502 / aborted the client
  stream without incrementing any error counter, so it was invisible to
  `proxy_errors_total` and per-hash error metrics. The count fires exactly once
  per failed request (guarded against per-chunk double counting on the streaming
  path) and only on the local path; the cluster peer-forward paths already
  account for their failures separately and are unchanged.

## [1.19.0] - 2026-06-20

### Added

- New opt-in `wedge_detector` watchdog that stops a local `llama-server`
  instance which holds a request slot while flat at ~0% CPU and ~0% GPU. A
  request whose instance accepts it and then goes silent keeps
  `in_flight_requests > 0` forever: the instance is never idle-evictable
  (eviction requires no in-flight requests) and the held slot keeps
  `current_requests > 0`, so a graceful drain hangs until the process is killed
  by hand. When enabled, a background task samples each Ready, slot-holding
  instance's per-process CPU (procfs) and GPU (NVML `sm_util`) every
  `sample_interval_ms`; an instance flat on both while holding a slot
  continuously for `window_ms` (default 10 minutes) is stopped, which makes the
  stuck upstream call error out and releases the slot through the normal
  request-cleanup path — the same effect as an operator killing the PID.
  Unlike a wall-clock timeout, the activity signal distinguishes a slow-but-
  active generation (CPU or GPU busy) from a true hang (both flat), so it never
  aborts a legitimately long or non-streaming request; a GPU-bound decode
  reports `sm_util > 0` and is never flagged. A streaming response stays active
  as long as its client keeps consuming (each chunk drives more generation);
  only a stream whose client consumes nothing for the full window is treated as
  wedged. On a GPU node an absent
  per-process GPU reading is trusted as "idle" only after per-process
  utilization has been observed working on that node at least once and the
  current NVML sweep is not degraded; a node with no NVML GPU is treated as
  "GPU activity unknown" (so a non-NVIDIA GPU is never wrongly flagged) unless
  `wedge_detector.cpu_only` is set to assert the node has no GPU. Disabled by
  default — the per-process GPU signal is hardware-dependent — and complements
  `upstream_read_timeout_ms` rather than replacing it. Kills are counted by the
  new `proxy_wedged_instances_killed_total` metric and logged as
  `instance_wedged`.

## [1.18.7] - 2026-06-20

### Added

- New `upstream_read_timeout_ms` option: an inactivity (read) timeout for
  outbound requests to a local `llama-server`. A stalled upstream — one that
  accepts a request and then goes silent (connection held open, no further
  bytes) — otherwise holds its in-flight slot forever, so `current_requests`
  never returns to zero and a graceful drain can hang until the process is
  killed by hand. With this set, the request is aborted after the configured
  silence and the slot is released. It is a per-chunk timer (reqwest resets it
  on every response chunk), so an actively-streaming generation is unaffected.
  Disabled by default (`0`): the timer also covers the wait for the first body
  bytes, and a `stream: false` response only arrives once generation finishes,
  so a non-zero value shorter than a request's full generation time would abort
  a legitimate request — enable it only for deployments whose requests stream
  tokens regularly. The cluster peer-forward paths share the exposure and are
  tracked separately.

## [1.18.6] - 2026-06-19

### Fixed

- Noise HTTP frame parsing now locates the header/body boundary on the raw
  bytes instead of a UTF-8-lossy view. `parse_http_request` and
  `parse_http_response_head` found the `\r\n\r\n` boundary in a
  `String::from_utf8_lossy(data)` and then applied that offset to slice the body
  out of the original `data`. The two offset spaces diverge if any byte before
  the boundary is invalid UTF-8 — `from_utf8_lossy` expands each to a 3-byte
  U+FFFD — so a non-ASCII header byte would shift the body slice and corrupt the
  forwarded request/response body. The peers that build these frames only emit
  ASCII headers, so this was not reachable in practice, but the parser is now
  robust to its byte input regardless. Parsing of valid ASCII headers is
  unchanged.

## [1.18.5] - 2026-06-19

### Documentation

- Corrected two reference values in the example config and `SPEC.md` that did
  not match the code. Under "Local paths (defaults shown)", `llama_cpp.binary_path`
  carried a stray `build/` segment (`./llama.cpp/build/bin/llama-server`) where
  the actual default is `./llama.cpp/bin/llama-server`; the sibling `repo_path`
  and `build_path` already matched their defaults, so deleting the line yielded a
  different path than the comment promised. And the idle-eviction "fallback
  timeout" prose in `SPEC.md` said 600 seconds where the default is 300 (the same
  document's example config already noted "default 300"). The
  example-validation test now asserts the documented local paths equal their
  `default_*()` functions, so they cannot silently drift again.

## [1.18.4] - 2026-06-19

### Fixed

- Repeated headers are no longer dropped when relaying between clients and
  cluster peers. Several places rebuilt a `HeaderMap` from a header list (or
  another map) with `HeaderMap::insert` while iterating; because `iter` yields a
  separate entry per value and `insert` replaces all prior values for a name, a
  header sent more than once lost every value but the last. This affected the
  outgoing request copy (`build_forward_headers`), the encrypted-peer request
  receiver that rebuilds the Axum request, and the encrypted-peer response relay,
  so a request with several `Cookie` lines — or a response with several
  `Set-Cookie` lines — was silently collapsed to a single value end to end. All
  three now use `append`, which preserves every value; the proxy-set
  `x-llama-mesh-hops` and `x-request-id` request headers stay single-valued and
  authoritative. The reqwest forward path already cloned the upstream map and was
  unaffected. Single-valued headers (the common case, including `Authorization`)
  are unchanged.

## [1.18.3] - 2026-06-19

### Fixed

- Config validation now rejects a zero `max_instances_per_node` at startup. The
  field caps how many `llama-server` instances a node will spawn locally, and a
  zero cap means it can never spawn one — fatal in any mode. A standalone node
  can then serve nothing; a clustered node still self-routes a request for a
  model in its own cookbook (local selection is gated on whether the node can
  serve locally, not on the cap, and the zero-capacity skip only applies to
  peers) and times out on the unsatisfiable cap instead of forwarding to a peer.
  It deserialized cleanly (the field has a default), degrading the node silently
  at runtime, so it is now caught at startup with a clear message, like the
  existing gossip, port, circuit-breaker, and HTTP-limit checks. A
  forwarding-only node instead keeps an empty local cookbook (so it never
  self-routes) and a non-zero cap that is never reached.

## [1.18.2] - 2026-06-15

### Fixed

- Config validation now rejects degenerate per-peer circuit breaker settings at
  startup (when cluster mode and the breaker are both enabled). A zero
  `failure_threshold` or `success_threshold` would open or close a peer's
  circuit without the intended number of failures or recovery probes; a zero
  `open_duration_base_ms` or `open_duration_max_ms` collapses the open-state
  backoff to nothing, so a failing peer is re-probed on every request with no
  spacing; and a base backoff greater than the max is immediately capped, so the
  exponential backoff never grows. Each deserialized cleanly but degraded peer
  failure handling at runtime, so they are now caught with a clear message, like
  the existing gossip, port, and HTTP-limit checks. `half_open_probe_interval_ms`
  is exempt, since `0` is a documented value that disables probe gating. As
  defense in depth, the backoff multiplication is now saturating, so a large
  (but valid) base can no longer overflow and wrap to a near-zero backoff.

## [1.18.1] - 2026-06-15

### Fixed

- Upstream and peer response-body read failures now return the standard OpenAI
  error envelope instead of a bare plaintext body. When a local `llama-server`
  or a cluster peer accepted a non-streaming request and sent `200` headers but
  then failed to deliver the full body (e.g. the backend process was killed
  mid-response, or the connection reset before the body finished), the proxy
  replied with `502` and a raw string (`"Failed to read upstream response"` /
  `"Failed to read peer response"`) carrying no `Content-Type: application/json`
  and no `error` object. OpenAI-compatible clients deserialize the body as JSON,
  so they saw a parse error instead of the real failure. Both paths now return
  `{"error":{"message","type":"upstream_error","param","code"}}` like every
  other error, unified behind a single `AppError::upstream_error()` constructor
  (which the existing local upstream-error path now also uses).

## [1.18.0] - 2026-06-15

### Fixed

- Per-hash total latency is now persisted directly in the metrics snapshot
  instead of being reconstructed from the rounded `avg_latency_ms` on restart.
  It was the only counter in the snapshot stored as a derived value: on load the
  proxy rebuilt it as `avg_latency_ms * requests_total`, and because that product
  is not exact in floating point, the `proxy_hash_total_latency_ms` counter could
  shift by a millisecond across a restart — and with it `tokens_per_second()`,
  which feeds `estimated_tokens_per_second` on `/v1/models`. The snapshot now
  stores the raw counter, so it survives a restart exactly; `avg_latency_ms` is
  retained as a read-only convenience derived from it.

### Added

- The `/metrics/json` per-hash entries now include `total_latency_ms`, the raw
  latency counter behind `avg_latency_ms` and the Prometheus
  `proxy_hash_total_latency_ms` series. Snapshots written by older versions that
  lack the field still load — the value is reconstructed from `avg_latency_ms`
  for backward compatibility.

## [1.17.0] - 2026-06-15

### Added

- Process start time is now exposed for uptime and restart detection. The
  `/metrics` endpoint emits the canonical, un-prefixed Prometheus gauge
  `process_start_time_seconds` (the Unix timestamp when the process started),
  which standard tooling queries by exact name — Grafana uptime panels and
  alerting rules compute `time() - process_start_time_seconds`, and a change in
  its value flags a restart. It deliberately keeps the conventional unprefixed
  name rather than the `proxy_` prefix used by this proxy's own metrics, so
  existing dashboards work unmodified. The `/metrics/json` snapshot carries the
  same value as `started_at_unix`, matching the field already reported by
  `/cluster/nodes`. The new snapshot field is `#[serde(default)]`, so an
  in-place upgrade from an older `node-metrics.json` keeps loading.

## [1.16.4] - 2026-06-14

### Fixed

- `503` responses returned while a node is draining for shutdown now carry a
  `Retry-After` header, like the other retryable `503`s (queue full/timeout, no
  capacity, spawn failures). Previously a draining node rejected new requests
  with a bare `503`, giving OpenAI-compatible clients no backoff hint during a
  rolling restart. Draining is transient — the node is restarting and should
  accept requests again shortly — so it now returns `Retry-After: 5`, matching
  the transient-condition tier. The four draining rejection sites are unified
  behind a single `AppError::node_draining()` constructor, so they share one
  message, type, and retry hint instead of drifting (two had previously diverged
  to "Node is shutting down" versus "Node is draining"). The error-model section
  of the spec now documents the per-condition `Retry-After` values.

## [1.16.3] - 2026-06-14

### Fixed

- Bound the two outbound HTTP requests that lacked a timeout, so an
  unresponsive endpoint that accepts a connection but never replies can no
  longer stall the proxy. The instance readiness health probe now applies a
  per-request timeout: previously a `llama-server` that accepted the connection
  but never answered `/health` could block the readiness loop indefinitely, past
  the overall startup deadline, holding the spawn slot. The plaintext (non-Noise)
  cluster gossip request now carries the same 10-second timeout the Noise gossip
  path already used, so a hung peer cannot tie up a gossip task and its
  concurrency permit. The Noise gossip path and both peer-forwarding paths were
  already bounded; these were the only unbounded outbound calls.

## [1.16.2] - 2026-06-14

### Fixed

- Per-model latency is no longer double-counted for locally-served requests.
  The local serving path added each request's duration to `total_latency_ms`
  twice — once directly and once inside `observe_latency` — so the counter grew
  at twice the true rate. This halved the derived `estimated_tokens_per_second`
  reported in `/v1/models` metadata and `/cluster/nodes` model stats, and
  inflated the `proxy_hash_total_latency_ms` Prometheus counter. Because the
  same throughput estimate feeds the cluster scheduler's performance bonus
  (`min(tps, 200) * 5`), the understated value also subtly skewed node
  selection, weighting throughput about half as much as intended and turning
  the 200 tok/s bonus clamp into an effective 400 tok/s clamp. Latency now
  accumulates exactly once on every path. Forwarded (proxied-to-peer) requests
  continue to accumulate `total_latency_ms` without feeding the local p95
  sample window, since their wall-clock time includes the peer round-trip and
  the peer's own queueing and generation. The bug had been present since the
  first release.

## [1.16.1] - 2026-06-14

### Fixed

- Config validation now rejects zero values for the `http` server limits and
  timeouts (`request_body_limit_bytes`, `idle_timeout_seconds`,
  `body_read_timeout_ms`, `protocol_detect_timeout_ms`) at startup, with a clear
  message for each. Previously a zero deserialized cleanly but broke request
  handling at runtime: a `request_body_limit_bytes` of 0 rejects every request
  carrying a body, a zero millisecond timeout elapses immediately (so body reads
  and protocol detection always time out — tokio treats a zero timeout as
  already expired, not disabled), and a zero `idle_timeout_seconds` tears down
  connections the moment they go idle. This matches the existing startup
  validation for zero gossip and port settings.

## [1.16.0] - 2026-06-14

### Added

- The `GET /version` endpoint now reports the llama.cpp commit the node is
  running alongside the proxy version:
  `{ "version": "1.16.0", "llama_cpp_version": "dd4623a74" }`. Previously the
  llama.cpp version was only available via the `proxy_build_info` Prometheus
  metric and `/cluster/nodes`; surfacing it on `/version` makes the obvious
  endpoint answer the obvious question, which matters because the llama.cpp
  version changes as the node auto-updates. Because that commit is an
  operational build detail otherwise exposed only by those authenticated
  endpoints, `llama_cpp_version` is included only when the caller is authorized
  (API key auth disabled, or an accepted key presented) and is omitted for
  unauthenticated callers; the always-public `version` field is unchanged.
  When present, `llama_cpp_version` is `"unknown"` until the startup build
  records the running commit.

## [1.15.6] - 2026-06-14

### Fixed

- A request whose `model` field is present but is not a non-empty string (for
  example `null`, a number, boolean, object, or empty string) is now rejected
  with a 400 `invalid_request_error` instead of silently falling back to
  `default_model`. Previously only an *omitted* `model` was meant to substitute
  the default, but any present-but-non-string value resolved to `None` through
  the same path and was served the default model — masking a client mistake by
  routing to a different model than was named. Only an omitted `model`
  substitutes `default_model`, as documented.

## [1.15.5] - 2026-06-14

### Fixed

- Scheduled (periodic) llama.cpp update checks now retry transient failures
  with backoff instead of giving up after a single attempt. A momentary
  `git fetch` network or DNS blip during the check previously skipped the whole
  cycle — waiting a full `auto_update_interval_seconds` (commonly a day) before
  trying again — and logged it at ERROR as a `llama_build_failure` event. The
  check now retries within the cycle, re-acquiring the rebuild lock per attempt
  (never held across a backoff sleep, so the manual rebuild endpoint stays
  responsive), and only escalates to an ERROR-level `llama_build_failure` event
  once the retry budget is exhausted. This brings the scheduled update path in
  line with the resilience the initial build already had.

## [1.15.4] - 2026-06-14

### Changed

- Circuit-breaker "now blocking" warnings now report the effective backoff
  duration (`backoff_ms`) and a uniform `consecutive_opens` count across all
  three open/reopen transitions (open after consecutive failures, reopen from
  half-open, reopen after a failed recovery probe). Previously the logs carried
  only the open count, so operators had to recompute the exponential backoff
  schedule by hand to know how long a peer would stay blocked before the next
  recovery probe. This is a logging-only change; circuit-breaker behavior is
  unchanged.

## [1.15.3] - 2026-06-14

### Fixed

- Streaming token counting now counts `reasoning_content` and `tool_calls`
  deltas in addition to `content`. Previously only visible `content` deltas were
  counted, so `tokens_generated` (and the derived `estimated_tokens_per_second`
  reported in `/v1/models`) undercounted responses from reasoning ("thinking")
  and tool-calling models whenever the upstream stream omitted the authoritative
  `usage` chunk. A `usage` chunk, when present, remains authoritative.

## [1.15.2] - 2026-06-14

### Fixed

- The llama.cpp build cleanup no longer deletes the build the live binary is
  currently using. Cleanup previously removed the oldest build directories by
  timestamp until only `keep_builds` remained, so a small value (`keep_builds:
  0` in particular) or an out-of-order build timestamp could delete the active
  build directory out from under the running server. The active build is now
  always retained, and `keep_builds` counts the previous (non-active) builds
  kept for rollback alongside it, so protecting the active build never reduces
  rollback capacity.

## [1.15.1] - 2026-06-14

### Fixed

- `/v1/models` and `/v1/models/{model}` now report a stable `created` timestamp
  for each model instead of the wall-clock time at request time, which changed
  on every call. OpenAI clients treat `created` as a fixed per-model creation
  timestamp, so the previous behavior could confuse tools that cache or compare
  it. Locally served models report this node's start time; models advertised by
  cluster peers report the owning peer's start time (propagated via gossip), so
  a peer-owned model's `created` is consistent across every front-end node that
  serves it. A peer running an older version that does not advertise its start
  time falls back to the querying node's start time.

## [1.15.0] - 2026-06-13

### Added

- `GET /v1/models/{model}` retrieves a single model by id, completing the
  OpenAI "retrieve model" endpoint (used by SDK calls such as
  `client.models.retrieve(...)`). It returns the same object shape as one entry
  of `GET /v1/models` — including models advertised only by cluster peers — and
  responds with `404 Not Found` and the standard error envelope (`type`
  `model_not_found`) when no local profile or peer advertises the id. The
  default profile is addressed by the bare model name, other profiles as
  `model:profile`.

## [1.14.0] - 2026-06-13

### Added

- The JSON metrics snapshot (`/metrics/json` and the persisted
  `node-metrics.json`) now mirrors five counters that were previously exposed
  only by the Prometheus `/metrics` endpoint: `queue_pending_tokens`,
  `queue_wait_total_ms`, `queue_wait_count`, `token_counting_disabled_total`,
  and `skipped_stream_cleanups_total`. Tooling and dashboards that read the
  JSON endpoint can now observe queue-wait latency (mean wait =
  `queue_wait_total_ms / queue_wait_count`), pending slot reservations, and the
  two operational health counters without scraping Prometheus. The values are
  mirrored for observability and — like `queue_length` and their Prometheus
  counterparts — start fresh on restart rather than being restored on load, so
  `/metrics/json` reports the same values as `/metrics` at every moment. Each
  new field is `#[serde(default)]`, so older snapshots remain loadable and the
  durable counters (`requests_total`, `errors_total`, `queue_drops_*`) are
  unaffected.

## [1.13.3] - 2026-06-13

### Documentation

- Documented configuration fields that existed in code but were missing from
  the annotated examples: `max_total_queue_entries`,
  `model_defaults.min_eviction_tenure_secs`,
  `cluster.version_mismatch_action`, and `http.body_read_timeout_ms` /
  `http.protocol_detect_timeout_ms` in `config.example.yaml`, the per-profile
  `min_eviction_tenure_secs` override in `cookbook.example.yaml`, and
  `min_eviction_tenure_secs` (config and eviction-tenure behavior) in
  `SPEC.md`, which previously described it nowhere. A new test loads both
  example files through the real loaders and validates them, so the examples
  cannot silently drift from the config structs again.

## [1.13.2] - 2026-06-13

### Fixed

- The Prometheus `/metrics` endpoint now emits each per-hash metric family
  (`proxy_hash_requests_total`, `proxy_hash_errors_total`, …) as one
  contiguous block. The per-hash section previously interleaved the seven
  families — printing all samples for one hash, then all for the next — which
  violates the exposition format's grouping requirement: strict parsers
  (OpenMetrics, `promtool check metrics`) split each family into one-sample
  fragments. Prometheus's own lenient parser was unaffected, so scraping
  continued to work. (#89)

## [1.13.1] - 2026-06-12

### Fixed

- Every integration-test node now writes its metrics snapshot to a dedicated
  `tests/metrics_<name>.json` file (removed before each run) instead of
  inheriting the default `./node-metrics.json`. Test nodes were persisting
  over each other's snapshots, over previous runs' state, and over the
  metrics file of any production node running from the same checkout —
  and loading that node's counters at startup. (#87)

## [1.13.0] - 2026-06-12

### Added

- `/v1/models` now reports `parsed_model_params` (effective context window,
  trained context length, slot count, architecture, …) even when no instance
  is running. The params are captured when an instance becomes ready and
  persisted per `args_hash` in the metrics snapshot — written immediately
  when captured, so the values survive instance eviction and proxy restarts
  — with a running instance's values taking precedence. The llama.cpp
  version, derived from the resolved managed-build path of the binary each
  instance was actually spawned from, is recorded alongside; params observed
  under a different binary than the one currently live are withheld (the
  same launch args can resolve to different effective values on another
  build). Previously the metadata reverted to `null` the moment
  an instance was evicted, which with short idle timeouts meant it was
  almost never visible. The persisted entry also appears in `/metrics/json`
  hash entries. (#85)

### Changed

- The mock llama-server used by integration tests now emits llama-server
  style startup log lines (`initializing slots, n_slots = …`,
  `new slot, n_ctx = …`), so tests exercise the real startup-log parsing
  path.

## [1.12.0] - 2026-06-12

### Added

- Cleartext HTTP/2 (h2c) support: connections beginning with the HTTP/2
  prior-knowledge preface are now served by the HTTP/2 stack. The protocol
  detector already classified them as HTTP/2, but the accept loop handed them
  to the HTTP/1 connection handler, so every h2c client failed with a framing
  error. In place of HTTP/1's header read timeout, h2c connection lifetime is
  bounded by ping-based keep-alive (reaps dead peers) plus an idle watchdog:
  a connection with no active streams for `http.idle_timeout_seconds` is shut
  down gracefully (GOAWAY), and one that cannot complete a graceful shutdown —
  such as a client that stalls mid-preface and never finishes the HTTP/2
  handshake — is dropped outright shortly after. HTTP/1.1, TLS, and Noise
  handling are unchanged. (#83)

## [1.11.2] - 2026-06-12

### Documentation

- Added `SECURITY.md` (security model summary, private vulnerability
  reporting via GitHub, supported versions, scope) and `CONTRIBUTING.md`
  (build and test instructions, quality gates, pull request and versioning
  conventions, persistence-compatibility rules). README links both.
  Private vulnerability reporting is enabled on the repository. (#81)

## [1.11.1] - 2026-06-12

### Fixed

- The circuit breaker now recovers — and keeps blocking — through the code
  paths production actually exercises. Its recovery transitions lived only in
  an async entry point that no request path calls; the real gate is the
  synchronous peer-candidate check, which never transitions state. As a
  result an opened circuit stopped blocking permanently once its first
  backoff window elapsed (failures while open never restarted the window or
  escalated the backoff, so a still-down peer was retried by every request),
  and never closed again either (successes while open were discarded, leaving
  the circuit reported as open in metrics indefinitely and the backoff
  escalation counter never reset). "Open with backoff elapsed" is now treated
  as the recovery probe phase: candidate filtering stays a read-only
  eligibility check, the probe slot is claimed at the dispatch commit point
  (at most one probe per `cluster.circuit_breaker.half_open_probe_interval_ms`,
  default 1000ms, 0 admits every dispatch — this also implements the
  previously unenforced "limited probes" half-open contract, without letting
  candidate scans burn the probe slot of peers they never dispatch to), and
  only results attributed to a claimed probe drive recovery: a probe success
  advances the circuit toward half-open/closed and a probe failure restarts
  the block window with escalated backoff, while late responses from
  requests sent before the circuit opened leave the state unchanged whether
  they arrive during or after the backoff window. Gossip claims the probe
  slot when available, so an idle cluster recovers a returned peer within a
  gossip round even with no client traffic, and recovery transitions wake
  routing waiters parked on capacity notifications so already-queued
  requests retry immediately. (#79)

## [1.11.0] - 2026-06-12

### Added

- Queue observability on the metrics surface. `proxy_queue_length` reports
  the current number of requests waiting across all model queues (the same
  value as `total_queue_length` in `/cluster/nodes`, previously not
  scrapeable), refreshed at scrape time. `proxy_queue_drops_total{reason}`
  counts requests dropped from queues by reason — `full` (per-model
  `max_queue_size_per_model` reached), `timeout` (queue wait exceeded its
  limit), and `global_limit` (node-wide `max_total_queue_entries` reached) —
  mirroring the existing `queue_drop` log events, which previously were the
  only record of client-visible queue rejections. The drop counters are
  cumulative and persist across restarts; both metrics also appear in
  `/metrics/json`. (#77)

## [1.10.9] - 2026-06-12

### Fixed

- Protocol detection no longer misclassifies connections whose first TCP
  segment carries fewer bytes than the protocol signature needs. Detection
  peeked the socket once and classified whatever had arrived: a fragmented
  TLS ClientHello delivering only its first byte (`0x16`) was classified as
  a Noise handshake, and a lone `P` was classified as HTTP/1.x even when it
  began an HTTP/2 connection preface (`PRI `). Detection now waits for more
  bytes whenever the peeked prefix is a proper prefix of more than one
  signature, still bounded by the existing `protocol_detect_timeout_ms`
  (clients that stall mid-prefix are closed at the timeout, as before).
  Unambiguous prefixes are still classified immediately from the first
  byte. (#75)

### Documentation

- README endpoint table: added `GET /version` and the `/health`,
  `/v1/reranking`, and `/rerank` aliases.

## [1.10.8] - 2026-06-12

### Changed

- Cleared the codebase's standing static-analysis debt; `cargo fmt --check`
  and `cargo clippy` now pass with no findings. `attempt_peer_forward` takes
  the `PeerRequest` it previously assembled internally instead of nine loose
  parameters (the repository's only clippy warning), and a stale formatting
  drift in the connection module was reformatted. No behavior change. (#73)

## [1.10.7] - 2026-06-12

### Fixed

- Concurrent requests can no longer waste a llama-server spawn racing for the
  same capacity slot. The capacity checks (per-profile `max_instances` and
  node-wide `max_instances_per_node`) were enforced again only *after* a new
  process had been spawned, because the instances lock is released during the
  slow spawn itself; two concurrent requests for the same profile could both
  pass the checks, both spawn, and the loser killed its just-spawned process
  at insertion time (`spawn_profile_race_detected`), wasting a process exec
  and partial model load. Spawns now take an in-flight capacity reservation
  while still holding the instances lock, making check-and-reserve atomic:
  the second contender observes the reservation and queues immediately —
  before spawning — and is served by the winner's instance as before.
  Reservations are RAII-released on every failure path (including request
  cancellation) and handed off when the instance is inserted into the map.
  Because queued contenders now depend on the in-flight spawn resolving,
  every resolution wakes them: an abandoned reservation (spawn failure or
  cancellation) notifies all queues, since capacity freed without any
  instance reaching the map and no later event would do it; an instance
  becoming ready wakes queued waiters for its model and profile up to its
  spare concurrency slots; and a failed startup triggers an immediate
  eviction pass (which removes the dead instance and notifies all queues)
  instead of leaving waiters to the next periodic eviction tick; and a
  request that enqueues after being gated by a reservation re-checks the
  gate once it is visible in the queue, closing the window where an abandon
  notification fires before the loser has enqueued. The spawning request's
  own concurrency slot is also now claimed before the instance is shared,
  closing a window where a concurrently attaching request's increment could
  be overwritten and the instance permanently undercounted. The post-spawn
  race detection remains as defense in depth, but is no longer expected to
  fire. (#71)

## [1.10.6] - 2026-06-12

### Fixed

- A rebuild check that finds nothing to change no longer drains running
  instances. When `update_and_build` verified an already-built binary for the
  current commit, it unconditionally re-pointed the symlink and signaled a
  binary swap — even when the symlink already pointed at exactly that binary.
  Since every swap signal drains all running instances (they stop accepting
  new requests and are recycled onto the "new" binary), the scheduled update
  check evicted warm instances on every interval where upstream had no new
  commits, forcing pointless model reloads. The swap (and its drain) is now
  skipped when the live symlink already resolves to the verified binary.
  Builds land in immutable per-commit directories, so an identical resolved
  path means running instances already use exactly that binary; the
  rebuild-after-failed-verification path is unaffected and still signals a
  swap, since it replaces the binary content in place. (#69)

## [1.10.5] - 2026-06-12

### Fixed

- The initial llama.cpp build at startup is now retried with backoff on
  failure. Previously the startup build was attempted exactly once; when a
  node booted before its network or DNS was fully up, a transient `git fetch`
  failure left the node reporting an `unknown` llama.cpp version — and running
  without any update check — until the next scheduled update check, which with
  the common daily interval could be a whole day away. The build is now
  retried over roughly the first twenty minutes after startup (delays of 10s,
  30s, 1m, 2m, 5m, and 10m), which comfortably covers boot-time network
  bring-up. The rebuild lock is released between attempts so the manual
  rebuild endpoint remains usable, and the retry loop stops early if a
  concurrent rebuild (for example one triggered via the API) succeeds in the
  meantime, since redundantly re-running the build would re-signal a binary
  swap and needlessly drain freshly spawned instances. (#67)

## [1.10.4] - 2026-06-11

### Fixed

- Build command failures now include the failure reason. When a command in the
  llama.cpp build pipeline failed (`git clone`/`fetch`/`checkout`, `cmake`
  configure, `cmake --build`), the error logged with the `llama_build_failure`
  event — and surfaced as `last_build_error` in the build status API — contained
  only the command line, with no exit status and none of the process output. The
  actual cause (for example a CMake configure error or a transient `git fetch`
  network failure) was visible only in the parent process's raw stdout/stderr
  stream, requiring manual correlation with supervisor logs to diagnose.
  `run_command` now captures the child's stdout and stderr, streams each line
  through to the parent's stdout/stderr as before, and retains a bounded tail
  (40 lines, long lines truncated) that is included in the error along with the
  exit status. Successful builds behave exactly as before. (#65)

## [1.10.3] - 2026-05-31

### Fixed

- mDNS peer removal no longer evicts the wrong peer. When a peer's mDNS service
  departed, the `ServiceRemoved` handler removed peers with
  `fullname.contains(node_id)` — a **substring** test against the departing
  service's full name (`<node_id>.<service_type>`, e.g.
  `node1._llama-mesh._tcp.local.`). Because the match was a substring rather
  than the exact instance label, a single departure could drop unrelated,
  still-alive peers: a node whose id is a substring of the departing node's id
  (e.g. `node` when `node1` leaves), or — worse — a node whose id appears inside
  the service type carried by **every** full name (e.g. a node named `tcp` or
  `local`), which would then be evicted on every departure. The handler now
  recovers the departing instance's `node_id` by stripping the service-type
  suffix and matches peers exactly (a full-name match is also accepted, covering
  peers discovered without a `node_id` TXT record). Only the peer whose service
  actually departed is removed. This affects clusters using mDNS discovery
  (enabled by default); explicit configured peers were never matched by this
  path and are unaffected.

## [1.10.2] - 2026-05-31

### Security

- API key authentication now compares the presented key against the configured
  keys in **constant time**, matching how the cluster handshake token is already
  verified (`noise::handshake::verify_token`). The previous check used
  `Vec::contains` — a short-circuiting `==` on `String` — whose running time
  depends on how many leading bytes of the candidate match a configured key.
  Comparing a bearer secret this way is a timing side channel (low severity in
  practice, since exploiting it requires measuring response timing remotely,
  across TLS) and was inconsistent with the constant-time token comparison used
  for inter-node authentication. The comparison now runs over every configured
  key without short-circuiting and uses a byte-wise constant-time equality, so a
  partial match is not distinguishable from a full mismatch by response timing.
  No behavior or configuration change: valid keys authorize and invalid keys are
  rejected exactly as before, and no new dependency is introduced.

## [1.10.1] - 2026-05-31

### Fixed

- A request that fails to start an instance locally but is then **successfully**
  served by a peer (the spawn-failure peer-fallback path) is no longer counted as
  an error. When local `get_instance_for_model` returned `SpawnFailuresExhausted`,
  the error counters — the global `proxy_errors_total` and the per-model
  `proxy_hash_errors_total` — were incremented eagerly, *before* the peer fallback
  was attempted. If a peer then served the request and the client received a
  successful response, the request was still recorded as an error. The counters
  are now incremented only when the client ultimately receives an error: a request
  served successfully by a peer is no longer counted, while a peer response with
  an error status (e.g. a `503`), and every error-return path where no peer served
  the request, are still counted — exactly once each. This prevents inflated error
  rates — and the false-positive error-rate alerts they cause — on a node whose
  local spawns are failing while peers continue to serve the model.

## [1.10.0] - 2026-05-30

### Added

- `GET /metrics` now exposes `proxy_node_max_vram_mb` and
  `proxy_node_max_sysmem_mb`, gauges reporting this node's configured VRAM and
  system-memory admission guardrails (`max_vram_mb` / `max_sysmem_mb`). Admission
  spawns a new instance only while `effective + required <= max_*`, so the
  configured maximum is the denominator for any "how close am I to the
  guardrail" calculation. Previously `/metrics` exposed the numerator
  (`proxy_node_effective_vram_mb` / `proxy_node_effective_sysmem_mb`) but not the
  limit, so operators could not compute guardrail utilization
  (`proxy_node_effective_vram_mb / proxy_node_max_vram_mb`) or headroom in PromQL
  without hard-coding the configured value into every query and alert. The limit
  is also distinct from `proxy_node_device_vram_total_mb` (physical device VRAM):
  the guardrail is typically set below physical capacity to leave headroom, so
  the device total cannot substitute for it. These limits were already surfaced
  per node in `/cluster/nodes` (`max_vram`, `max_sysmem`); this adds them to the
  Prometheus scrape surface. The same two values are added to the
  `node_resources` object in the `/metrics/json` snapshot. The gauges are
  refreshed from node config on every scrape (the metrics handler recomputes the
  resource snapshot before rendering). This is additive and
  backward-compatible: the new `node_resources.max_vram_mb` /
  `node_resources.max_sysmem_mb` snapshot fields are `#[serde(default)]`, so
  metrics snapshots written by older versions still load and historical counters
  are preserved across the upgrade.

## [1.9.0] - 2026-05-30

### Added

- `GET /metrics` now exposes `proxy_node_active_instances`, a gauge reporting the
  number of llama-server instances this node is currently managing (spawned and
  not yet evicted). It matches the `active_instances` field already shown per
  node in `/cluster/nodes`, but as a scrapeable Prometheus time series it lets
  operators dashboard and alert on instance count and churn directly — for
  example, catching a node that is backing up requests while running zero
  instances (`proxy_queue_pending_tokens > 0` with `proxy_node_active_instances
  == 0`), or watching spawn/evict thrash. The same count is added to the
  `node_resources` object in the `/metrics/json` snapshot. The gauge is
  recomputed from live instance state on every scrape (the metrics handler
  refreshes the node resource snapshot before rendering), so it does not go
  stale. This is additive and backward-compatible: the new
  `node_resources.active_instances` snapshot field is `#[serde(default)]`, so
  metrics snapshots written by older versions still load and historical counters
  are preserved across the upgrade.

## [1.8.3] - 2026-05-30

### Fixed

- Cluster gossip settings are now validated at startup when cluster mode is
  enabled. `gossip_interval_seconds` (a required field with no default) and
  `max_concurrent_gossip` previously deserialized cleanly even when set to `0`,
  but both break the gossip loop at runtime: a `0` interval makes
  `tokio::time::interval` panic (`"interval period must be non-zero"`), killing
  the gossip task so the node silently never advertises itself or polls peers;
  a `0` `max_concurrent_gossip` leaves the gossip semaphore with no permits, so
  every outbound gossip attempt times out and is skipped. `NodeConfig::validate()`
  now rejects either value being `0` while `cluster.enabled` is true, failing
  fast with a message that names the offending setting, instead of surfacing the
  misconfiguration as a runtime panic or a silent mesh dropout. The checks are
  gated on `cluster.enabled` because the gossip loop — and these fields — are
  unused when cluster mode is off. Startup-only, consistent with the other node
  config validations (node config is not hot-reloaded).

## [1.8.2] - 2026-05-30

### Fixed

- `llama_cpp_ports` is now validated at startup. A configured-but-unusable port
  set — a range with `start > end` (an empty `RangeInclusive`), or a
  `llama_cpp_ports` block with no `ports` and no `ranges` — previously loaded
  cleanly but left the port pool empty, so every instance spawn failed at
  runtime with `No available ports` and no indication that the port
  configuration was the cause. `NodeConfig::validate()` now rejects an inverted
  range and a port set that yields no usable ports, failing fast with a clear
  message that identifies the offending setting. Omitting `llama_cpp_ports`
  entirely (OS-assigned ephemeral ports) remains valid.

## [1.8.1] - 2026-05-30

### Fixed

- The cookbook now rejects duplicate `model:profile` identifiers at load time
  instead of silently shadowing one of them. `build_model_index` keys the model
  index by a case-insensitive `"<model>:<profile>"` string in a `HashMap`, so two
  entries that resolve to the same key — a repeated profile `id` within a model,
  or a model `name` reused with an overlapping profile id (matching is
  case-insensitive) — would overwrite each other, leaving one configuration
  unreachable with no error or warning at startup or on hot-reload.
  `Cookbook::validate()` now detects this collision among the enabled
  `(model, profile)` pairs that the index actually builds and fails with an error
  naming both conflicting identifiers. Because hot-reload validates before
  swapping the index, a live edit that introduces a duplicate is rejected and the
  previously loaded cookbook keeps serving.

## [1.8.0] - 2026-05-30

### Added

- The `parsed_model_params` reported per profile by `GET /v1/models` now includes
  `n_slots` — the number of parallel decode slots the running instance
  initialized, i.e. the number of requests it can serve concurrently. This is
  parsed from llama-server's `initializing slots, n_slots = <N>` startup line,
  which (like the `new slot, n_ctx = <N>` line added in 1.7.0) is present at the
  default log verbosity. When a profile does not pin `--parallel`/`-np`,
  llama-server resolves the slot count automatically, so the running instance's
  real concurrency can differ from the proxy's configured
  `max_concurrent_requests_per_instance`; surfacing `n_slots` makes that
  divergence observable through the API. This is observability only — admission
  and slot-aware scheduling are unchanged, and the field is an additive,
  backward-compatible addition to the JSON response (absent as `null` until an
  instance is running).

## [1.7.0] - 2026-05-30

### Added

- The `parsed_model_params` reported per profile by `GET /v1/models` now includes
  `n_ctx` — the effective per-request context window the running instance is
  serving (parsed from llama-server's `new slot, n_ctx = <N>` line). This is the
  context length a client can actually use, which may be smaller than the model's
  trained maximum (`n_ctx_train`) when an instance is launched with a reduced
  context.

### Fixed

- Restore model-parameter parsing against current `llama-server` builds. Recent
  llama.cpp releases (build ~9425) raised the verbosity of the `print_info:`
  model-metadata block above the default log threshold, so it no longer appears
  in a default-verbosity startup log. The startup-log parser recognized only that
  block, so on current builds it extracted nothing and logged `Failed to parse
  model params from startup log` on essentially every instance spawn, while
  `parsed_model_params` in `/v1/models` was always null. The parser now also reads
  the fields that remain available at default verbosity — the effective context
  window (`new slot, n_ctx = <N>`) and the trained context length (from the
  `n_ctx_seq (<x>) < n_ctx_train (<N>)` capacity warning) — so model params are
  observable again without raising llama-server verbosity. Existing `print_info:`
  parsing is retained (its regex already tolerates the new timestamp/severity log
  prefix), so older builds and instances launched with raised verbosity continue
  to yield the full metadata set. Because `n_ctx` is present in every healthy
  startup log regardless of verbosity, the "failed to parse" warning is now
  emitted only when a startup log is genuinely unparseable rather than on every
  spawn.

## [1.6.1] - 2026-05-29

### Fixed

- Peer version-mismatch logging is now edge-triggered instead of repeating on
  every gossip round. `process_gossip_message` runs once per inbound gossip
  (every `gossip_interval_seconds` per peer), and previously emitted a `WARN`
  whenever a peer's version differed from the local node's — so a single
  version-skewed peer produced one identical warning per gossip interval for the
  entire duration of the skew (for example, throughout a rolling upgrade). The
  node now logs a peer's version skew only when that peer's version is first seen
  or changes, and clears the record once the peer's version matches again so a
  later mismatch is reported afresh. Both the `warn` and `reject_*`
  `version_mismatch_action` paths are deduplicated. The dedup state is tracked
  locally and is not part of the gossip wire format, so peer metadata exchanged
  between nodes is unchanged.

## [1.6.0] - 2026-05-29

### Added

- The cluster view (`GET /cluster/nodes`) now reports each node's
  `llama_cpp_version` — the llama.cpp commit of the binary currently serving on
  that node, or `"unknown"` if no build has been recorded. The value rides the
  existing gossip channel, so any single node's `/cluster/nodes` response carries
  the llama.cpp commit for every reachable peer. This makes llama.cpp version
  skew observable cluster-wide from one endpoint, without scraping each node's
  `/metrics` individually. The field mirrors the commit already exposed by the
  `proxy_build_info` metric and the `/metrics/json` snapshot, and it reflects the
  running binary live after an auto-rebuild swaps it. The gossip field is
  additive and deserializes with a default, so a rolling upgrade interoperates:
  peers that predate the field are recorded as `"unknown"`, and older nodes
  ignore the field sent by upgraded peers.

### Fixed

- `/cluster/nodes` now actually surfaces `llama_cpp_version`. The 1.5.0 changelog
  described the llama.cpp commit as "surfaced in ... `/cluster/nodes`", but the
  field was never present on the cluster/gossip node representation — the view
  exposed only the proxy `version`. Every node entry now includes the commit.

## [1.5.0] - 2026-05-29

### Added

- Add the `llama_cpp_version` label to the `proxy_build_info` Prometheus metric,
  bringing the scrape surface to parity with the `/metrics/json` snapshot (which
  already carries both `version` and `llama_cpp_version`). The gauge now renders
  as `proxy_build_info{version="x.y.z",llama_cpp_version="<commit>"} 1`, so
  monitoring can track llama.cpp version skew across a cluster (e.g.
  `count by (llama_cpp_version) (proxy_build_info)`) — previously the llama.cpp
  commit was only observable via `/cluster/nodes` or the JSON snapshot, not the
  scrape layer. The label reflects the running binary and updates live after an
  auto-rebuild swaps it. The value is run through the label-value escaper for
  safety; the existing `version` label is unchanged, so queries such as
  `count by (version) (proxy_build_info)` keep working.

### Fixed

- `llama_cpp_version` (surfaced in `/metrics`, `/metrics/json`, and
  `/cluster/nodes`) now reflects the llama.cpp binary that is actually running.
  The reported commit was previously recorded at git-checkout time — before the
  build and binary swap — so during an auto-rebuild it briefly advertised the
  new commit while the old binary was still serving, and a failed build left it
  pinned to a commit that never ran. The version is now recorded only after the
  binary swap succeeds.

## [1.4.0] - 2026-05-29

### Added

- Expose the llamesh proxy version through the metrics surface. The Prometheus
  endpoint now renders a `proxy_build_info{version="x.y.z"} 1` constant gauge
  (the conventional `*_build_info` pattern), and the JSON metrics snapshot
  (`/metrics/json`) gains a top-level `version` field alongside the existing
  `llama_cpp_version`. This lets monitoring track proxy version rollout and skew
  across a cluster (e.g. `count by (version) (proxy_build_info)`) — previously a
  node could report its peers' versions via `/cluster/nodes` but not surface its
  own to the scrape layer. The new snapshot field is `#[serde(default)]`, so
  metrics files written by older versions still load.

## [1.3.6] - 2026-05-04

### Fixed

- Prevent CLOSE-WAIT socket leak that exhausts file descriptors. Request
  handlers waiting for cluster capacity (`capacity_notify`) now detect client
  disconnect by polling the TCP socket state via `getsockopt(TCP_INFO)` every
  5 seconds. When the socket enters CLOSE-WAIT (client sent FIN), the handler
  exits and all resources are released through existing Drop guards. Also
  unconditionally set hyper's timer and `header_read_timeout` on HTTP
  connections. No timeouts are imposed — requests still wait indefinitely when
  `max_request_duration_ms=0`, as long as the client remains connected.

## [1.3.5] - 2026-05-01

### Fixed

- Plug a slot leak in `get_instance_for_model` that could prevent an instance
  from ever completing its drain. `try_get_or_spawn` increments
  `in_flight_requests` synchronously when it returns Ok, but the caller then
  awaits readiness on the instance through several `.await` points (token
  release, status reads, `ready_signal.notified()`). A future cancelled at
  any of those awaits would leak the slot, leaving `in_flight_requests > 0`
  with no request actively running. Drain blocks on `in_flight_requests == 0`,
  so a leaked slot would pin the instance's VRAM forever. Fix: wrap the slot
  in a new `SlotReleaseGuard` RAII type. Drop spawns the decrement and queue
  notifications; the existing happy-path `Ok(inst)` returns now go through
  `slot_guard.detach()` to transfer responsibility to the router's
  `RequestGuard` / `cleanup_fut` chain. Removes the manual decrements that
  previously only handled the explicit `Failed` paths.

## [1.3.4] - 2026-04-29

### Fixed

- Mesh forwarding now waits for cluster capacity instead of surfacing peer
  queue saturation to clients. When a peer responds with a healable 503
  (`queue_timeout`, `queue_full`, `no_capacity`, `insufficient_resources`,
  `peer_unavailable_retry`, `spawn_failures_exhausted`), the forwarder drops
  the buffered response, awaits a capacity-changed signal, re-selects the best
  peer, and retries. Transport errors against a peer follow the same patient
  retry path. Both the unknown-model forward and the cookbook-known
  remote-routing forward share the new behaviour, and `forward_heal_wait` /
  `forward_transport_retry` events surface in the log each time the loop
  iterates.

## [1.3.3] - 2026-04-28

### Fixed

- Queue priority tokens are now owned by cancellation-safe permits after a
  waiter is dequeued. If the waiting request is cancelled before it acquires
  capacity or requeues, the pending token is removed automatically so stale
  fairness state cannot permanently block fresh dispatch.
- Local response cleanup now releases request and instance accounting before
  awaiting drain or queue state. This preserves graceful drain scheduling while
  avoiding a lock-order inversion that could leave an idle backend appearing
  full after cancelled or completed non-streaming work.
- Non-streaming Noise peer responses now install cleanup before buffering the
  peer body, so client cancellation after peer headers arrive cannot leak node
  request accounting or peer-forward slots.
- Drain cancellation checks no longer hold individual instance locks while
  awaiting queue state.

## [1.3.2] - 2026-04-27

### Fixed

- Treat `stream: true` as a streaming response only on text-generation
  endpoints. Embedding and rerank requests now use non-streaming cleanup and
  strip the unsupported `stream` flag before forwarding, preventing stuck
  request accounting from keeping an idle embedding instance alive.
- Request queues now prune abandoned waiters and wake queued requests when an
  existing ready instance has available capacity before rejecting a fresh
  request as `queue_full`.

## [1.3.1] - 2026-04-24

### Fixed

- Enforce profile `max_instances` after concurrent spawn races so simultaneous
  requests cannot exceed the configured per-profile instance cap.

## [1.3.0] - 2026-04-24

### Added

- Peer forwarding now supports the Noise transport, including streamed response
  bodies, so inter-node request routing uses the same encrypted channel as
  cluster gossip.
- The repository now declares Rust 1.88 as its minimum supported Rust version.

### Changed

- Noise identity keys now use X25519 key material with `noise25519:` public key
  identifiers. Existing `ed25519:` known-peer entries are normalized for
  compatibility.
- Dependency set was refreshed to remove vulnerable or obsolete transitive
  dependencies, including the legacy Hyper 0.14 stack.

### Fixed

- `/cluster/gossip` rejects plain HTTP when Noise is enabled and cluster mTLS
  is not configured, preventing accidental unencrypted peer metadata exchange.
- Peer circuit breakers now distinguish successful and failed peer responses,
  including failures returned through Noise transport.
- Request queue cancellation and timeout paths now remove abandoned waiters and
  pending queue tokens instead of leaving stale queue state behind.
- Auth checks now consistently protect `/v1/models`, `/metrics`, and
  `/metrics/json` when API-key auth is enabled.
- Release-mode port-pool tests no longer depend on ports in the kernel's
  ephemeral range.
- Integration tests now prefer Cargo-provided binaries instead of stale
  `target/release` artifacts.

## [1.2.0] - 2026-04-24

### Added

- Cookbook profiles now support `enabled: false` independently from their
  parent model, allowing one profile to be hidden, unroutable, and omitted
  from cluster advertisements while sibling profiles remain available.
- Optional per-profile `estimated_vram_mb` and `estimated_sysmem_mb` cookbook
  fields provide cold-start admission hints until runtime memory sampling learns
  measured peaks for a launch-args hash.
- Node resource metrics now expose llamesh-tracked VRAM/sysmem, device-wide VRAM,
  external VRAM, effective admission-control usage, and GPU telemetry
  availability in Prometheus and JSON metrics.

### Fixed

- VRAM admission now accounts for device-wide GPU memory usage reported by NVML,
  including memory used by processes outside llamesh. External VRAM is treated
  as non-evictable usage, so spawn and eviction decisions no longer assume the
  configured `max_vram_mb` budget is entirely available to llamesh-managed
  `llama-server` instances.
- Cluster gossip now advertises VRAM availability after external GPU consumers
  are included, preventing peers from routing cold starts to nodes whose real
  GPU headroom is already consumed.

## [1.1.3] - 2026-04-21

### Fixed

- Cluster load balancing no longer oscillates between nodes on a ~gossip-period
  cycle. Concurrent bursts for a model enabled on multiple nodes were all
  piling onto a single node until gossip caught up, then all piling onto the
  other — leaving one GPU idle while the other was saturated. Root cause: the
  routing score in `select_best_node` consumed `peer.current_requests` from
  the last gossip snapshot (stale by up to `gossip_interval_seconds`), so
  every decision inside a burst saw the same "idle peer" view and committed
  en masse to the same node. Additionally, `self.current_requests` is an
  edge counter that includes requests this node has forwarded away (which
  don't use local GPU), causing self to look busier than it really is.

  Fix: added a local per-peer `pending_forwards` counter that increments
  instantly when a request is forwarded and decrements when it completes (via
  `PeerForwardGuard`'s `Drop` so cancellation/error paths are covered). The
  scoring function now consumes an `effective_current_requests` that is
  `peer.current_requests + pending_forwards_to_peer` for peers, and
  `self.current_requests - total_pending_forwards` for self. Bursts now
  diversify across nodes within a single dispatch, and self is scored by
  actual local processing rather than edge traffic.

## [1.1.2] - 2026-04-19

### Fixed

- Cookbook hot-reload now drains instances that no longer match the cookbook.
  Previously, disabling a model (or removing a profile, or changing its
  `llama_server_args`) left the running `llama-server` process alive
  indefinitely, continuing to hold VRAM/sysmem even though the local node no
  longer advertised the model. Reload now marks such instances `draining`
  (graceful: in-flight requests finish, no new dispatches) and the standard
  eviction path terminates them as soon as they go idle. Emits a new
  `instance_orphaned_by_reload` event with `reason` field
  (`model_or_profile_missing_or_disabled` | `args_changed`). As
  defense-in-depth, the idle-eviction loop now also drains immediately when
  a profile no longer resolves or its args_hash has drifted, replacing the
  previous 600-second fallback timeout.
- Cookbook watcher now survives rename-based edits. `sed -i`, most editors'
  save-atomic, and IDE autosave all replace the file via `rename(tmp,
  cookbook.yaml)`, which silently invalidated the inotify watch because the
  watch was bound to the original file's inode. A single rename-based save
  would fire one final event, then the watcher stopped receiving anything —
  subsequent cookbook changes required a restart. The watcher now watches
  the parent directory and filters events by the cookbook's filename, so
  both in-place and rename-based writes keep firing reload events
  indefinitely.

## [1.1.1] - 2026-04-16

### Fixed

- `in_flight_requests` no longer leaks when a non-streaming request is
  cancelled mid body-read (e.g. client disconnect, client timeout). The
  cleanup future passed into `handle_non_streaming_response` is now wrapped
  in an `AutoCleanup` guard whose `Drop` spawns it unconditionally, mirroring
  the semantics `CleanupStream` already provides for streaming responses.
  Previously, cancellation during `resp.bytes().await` dropped the cleanup
  future unrun, leaving the instance's counter stuck above zero — the
  instance would then never satisfy `in_flight_requests == 0` and would
  refuse to idle-evict, holding VRAM and sysmem indefinitely under any
  workload that experiences cancellations.
- `current_requests` no longer leaks in the forward-to-peer path when the
  local node has no entry for the requested model. The `inc_requests()` call
  at the top of the path had no matching `RequestGuard`, so a cancellation
  between there and the success-path `dec_current_requests()` leaked the
  gauge monotonically. A `RequestGuard` now covers the path; on cancellation
  its `Drop` decrements. On the success path, the decrement is deferred via
  `CleanupStream` until the response body fully streams to the client (or is
  dropped on client disconnect), closing a second window where headers had
  arrived but the body was still in flight.

## [1.1.0] - 2026-03-31

### Added

- **Drain scheduling for GPU time-sharing.** When a request arrives for a model
  that needs VRAM held by another model, the incumbent is now drained (stops
  accepting new requests) and evicted once its in-flight requests complete.
  Previously, the incumbent held the GPU indefinitely as long as it had any
  demand, causing starvation for competing models.

  - New `min_eviction_tenure_secs` config option (default: 15) controls the
    minimum time a model must serve before it can be forcibly drained by a
    competitor. Configurable globally in `model_defaults` or per-profile.
  - Running requests are never interrupted. The drain only prevents new
    dispatches; in-flight requests complete naturally, however long they take.
  - Drains are reversible: if the competing requests are handled elsewhere
    (e.g., by a peer node or timeout), the drain is cancelled and the
    incumbent resumes serving.

- **Instant gossip.** Significant state changes (instance ready, instance
  stopped, cookbook reload) now trigger an immediate gossip round to peers,
  complementing the periodic gossip interval. Peers learn about capacity
  changes within milliseconds instead of waiting for the next gossip tick.

## [1.0.2] - 2026-03-31

### Fixed

- Cookbook hot-reload now wakes queued requests. Previously, when a model's
  resource estimate exceeded `max_vram_mb`, the request was queued with
  `insufficient_resources` and subsequent requests piled up behind it for
  fairness. If a cookbook reload reduced the resource requirements (e.g. by
  lowering context length), the queued requests were never re-evaluated,
  permanently jamming the queue until restart.

## [1.0.1] - 2026-03-26

### Fixed

- Nodes no longer stop serving requests during llama.cpp rebuilds. Builds use
  isolated per-commit directories; the existing binary symlink remains valid
  throughout, so `can_serve()` now depends only on binary existence, not the
  build flag.

## [1.0.0] - 2026-03-19

Initial public release.

### Added

- **OpenAI-compatible API** — `/v1/chat/completions`, `/v1/completions`, `/v1/embeddings`, `/v1/models` endpoints
- **Automatic instance management** — on-demand `llama-server` spawn, health monitoring, and idle eviction
- **Multi-node mesh clustering** — zero-config LAN discovery via mDNS or explicit WAN peer configuration
- **Noise Protocol encryption** — authenticated, encrypted inter-node communication
- **Model profiles** — multiple profiles per model with different `llama-server` args (e.g. `fast` vs `quality`)
- **Resource guardrails** — VRAM and system memory tracking to prevent OOM
- **Hot-reload cookbook** — add or modify models without restarting the proxy
- **Auto-build llama.cpp** — clones, builds, smoke tests, and atomically swaps binaries
- **Hugging Face integration** — automatic model downloads via `hf_repo`/`hf_file`
- **SSE streaming** — streaming with backpressure, forwarded verbatim from llama-server
- **Circuit breaker** — automatic peer failure detection and recovery
- **Slot-aware routing** — routes requests to the instance with the most available slots
- **Request queueing** — queues requests when all slots are busy, with configurable timeouts
- **TLS/mTLS support** — optional TLS termination and mutual TLS for clients
- **API key authentication** — configurable API key validation for client requests
- **Prometheus metrics** — `/metrics` endpoint plus JSON snapshots at `/metrics/json`
- **Health probes** — `/healthz` and `/readyz` for load balancer and orchestrator integration
- **Log analysis tooling** — scripts for error triage, request tracing, instance lifecycle, and cluster health
- **Systemd deployment** — install script and service template
