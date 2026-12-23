use super::tests::{gpu_snapshot, minimal_node_config};
use super::*;
use crate::errors::AppError;
use axum::{body::Body, extract::State, http::Request, response::IntoResponse};

async fn state(wait_ms: u64, local: bool) -> (Arc<NodeState>, tempfile::TempDir) {
    let cookbook = if local {
        serde_yaml::from_str("models: [{name: queued, profiles: [{id: default, max_instances: 1, max_wait_in_queue_ms: 100, model_path: /tmp/model.gguf, llama_server_args: ''}]}]").unwrap()
    } else {
        Cookbook { models: vec![] }
    };
    state_with_cookbook(wait_ms, cookbook).await
}

// The llama-server binary is never created, so the local node cannot serve.
async fn state_with_cookbook(
    wait_ms: u64,
    cookbook: Cookbook,
) -> (Arc<NodeState>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let mut config = minimal_node_config();
    config.model_defaults.max_wait_in_queue_ms = wait_ms;
    config.metrics_path = dir
        .path()
        .join("metrics.json")
        .to_string_lossy()
        .into_owned();
    config.llama_cpp.binary_path = dir.path().join("server").to_string_lossy().into_owned();
    let build = BuildManager::new(config.llama_cpp.clone());
    let state = Arc::new(NodeState::new(config, cookbook, build).await.unwrap());
    state
        .memory_sampler
        .set_device_vram_override(Some(gpu_snapshot(0, 1024)));
    (state, dir)
}

async fn unavailable_peer(state: &NodeState, stale: bool) {
    let mut peer = state.get_self_peer_state().await;
    peer.node_id = "peer".into();
    peer.supported_models = vec!["queued".into()];
    peer.ready = false;
    if stale {
        peer.last_seen = peer.last_seen.saturating_sub(16);
    }
    state.peers.write().await.insert(peer.node_id.clone(), peer);
}

async fn request(state: Arc<NodeState>) -> Result<axum::response::Response, AppError> {
    request_model(state, "queued").await
}

async fn request_model(
    state: Arc<NodeState>,
    model: &str,
) -> Result<axum::response::Response, AppError> {
    let body = serde_json::json!({"model": model, "messages": []}).to_string();
    let req = Request::post("/v1/chat/completions")
        .body(Body::from(body))
        .unwrap();
    crate::router::route_request(State(state), None, req)
        .await
        .map(IntoResponse::into_response)
}

fn assert_queue_timeout(error: AppError, state: &NodeState) {
    assert_eq!(error.status, axum::http::StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(error.error.type_, "queue_timeout");
    assert_eq!(error.error.message, "Queue timeout");
    assert_eq!(error.headers.unwrap()["retry-after"], "5");
    assert_eq!(state.metrics.queue_drops_timeout.load(Ordering::Relaxed), 1);
    assert_eq!(state.metrics.errors_total.load(Ordering::Relaxed), 1);
    assert_eq!(state.metrics.current_requests.load(Ordering::Relaxed), 0);
}

#[tokio::test(start_paused = true)]
async fn unavailable_peer_capacity_wait_times_out() {
    let capture = crate::test_support::capture_logs(tracing::Level::INFO);
    let (state, _dir) = state(100, false).await;
    unavailable_peer(&state, false).await;
    let start = tokio::time::Instant::now();
    let error = tokio::time::timeout(Duration::from_millis(150), request(state.clone()))
        .await
        .expect("router capacity wait exceeded queue timeout")
        .unwrap_err();
    assert!(start.elapsed() >= Duration::from_millis(100));
    assert_queue_timeout(error, &state);
    let logged = capture.contents();
    let drops: Vec<serde_json::Value> = logged
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .filter(|event: &serde_json::Value| event["fields"]["event"] == "queue_drop")
        .collect();
    assert_eq!(drops.len(), 1, "{logged}");
    assert_eq!(drops[0]["fields"]["reason"], "timeout");
}

#[tokio::test(start_paused = true)]
async fn zero_queue_timeout_keeps_unavailable_peer_wait_pending() {
    let (state, _dir) = state(0, false).await;
    unavailable_peer(&state, false).await;
    assert!(
        tokio::time::timeout(Duration::from_secs(1), request(state.clone()))
            .await
            .is_err()
    );
    assert_eq!(state.metrics.queue_drops_timeout.load(Ordering::Relaxed), 0);
    assert_eq!(state.metrics.current_requests.load(Ordering::Relaxed), 0);
}

#[tokio::test(start_paused = true)]
async fn stale_peer_does_not_advertise_model_for_capacity_wait() {
    let (state, _dir) = state(0, false).await;
    unavailable_peer(&state, true).await;
    let start = tokio::time::Instant::now();
    let error = tokio::time::timeout(Duration::from_millis(10), request(state.clone()))
        .await
        .expect("stale peer kept an unknown model waiting")
        .unwrap_err();
    assert_eq!(error.status, axum::http::StatusCode::NOT_FOUND);
    assert_eq!(error.error.type_, "model_not_found");
    assert!(start.elapsed() < Duration::from_millis(10));
    assert_eq!(state.peers.read().await.len(), 1);
    assert_eq!(state.metrics.queue_drops_timeout.load(Ordering::Relaxed), 0);
}

#[tokio::test(start_paused = true)]
async fn router_and_local_queue_share_one_timeout() {
    // The profile's 100 ms overrides the node's 900 ms default.
    let (state, dir) = state(900, true).await;
    let _blocker = state
        .spawn_reservations
        .reserve("queued:default".into(), (0, 0), None);
    let request = request(state.clone());
    tokio::pin!(request);
    assert!(futures::poll!(&mut request).is_pending());
    assert!(state.queues.read().await.is_empty());
    tokio::time::advance(Duration::from_millis(60)).await;
    // Make the local binary available, while admission remains blocked.
    std::fs::write(dir.path().join("server"), "").unwrap();
    state.build_manager.invalidate_binary_cache();
    state.capacity_notify.notify_waiters();
    tokio::select! {
        result = &mut request => panic!("request ended before local queueing: {result:?}"),
        _ = async {
            while state.total_queue_length().await != 1 {
                tokio::task::yield_now().await;
            }
        } => {}
    }
    let error = tokio::time::timeout(Duration::from_millis(60), &mut request)
        .await
        .expect("local queue restarted the timeout after 60 ms in the router")
        .unwrap_err();
    assert_queue_timeout(error, &state);
    assert!(state.queues.read().await.is_empty());
    assert!(state.pending_tokens.read().await.is_empty());
    let hash = state.get_args_hash_for_key("queued:default").await.unwrap();
    assert_eq!(
        state
            .metrics
            .get_hash_metrics(&hash)
            .await
            .errors_total
            .load(Ordering::Relaxed),
        1
    );
}

#[tokio::test(start_paused = true)]
async fn missing_local_binary_capacity_wait_uses_profile_timeout() {
    let (state, _dir) = state(900, true).await;
    let error = tokio::time::timeout(Duration::from_millis(150), request(state.clone()))
        .await
        .expect("local capacity wait ignored profile timeout")
        .unwrap_err();
    assert_queue_timeout(error, &state);
    let hash = state.get_args_hash_for_key("queued:default").await.unwrap();
    assert_eq!(
        state
            .metrics
            .get_hash_metrics(&hash)
            .await
            .errors_total
            .load(Ordering::Relaxed),
        1
    );
}

// Only a non-default profile exists, so the bare model name resolves to nothing.
const NON_DEFAULT_ONLY: &str = "models: [{name: nodef, profiles: [{id: fast, max_instances: 1, max_wait_in_queue_ms: 100, model_path: /tmp/model.gguf, llama_server_args: ''}]}]";
const DEFAULT_AND_FAST: &str = "models: [{name: withdef, profiles: [{id: default, max_instances: 1, model_path: /tmp/model.gguf, llama_server_args: ''}, {id: fast, max_instances: 1, max_wait_in_queue_ms: 100, model_path: /tmp/model.gguf, llama_server_args: ''}]}]";
const DEFAULT_ONLY: &str = "models: [{name: withdef, profiles: [{id: default, max_instances: 1, model_path: /tmp/model.gguf, llama_server_args: ''}]}]";

async fn assert_waiting_for_capacity<F>(request: std::pin::Pin<&mut F>)
where
    F: std::future::Future<Output = Result<axum::response::Response, AppError>>,
{
    if let std::task::Poll::Ready(result) = futures::poll!(request) {
        panic!("request ended instead of waiting for capacity: {result:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn non_default_profile_capacity_wait_uses_profile_timeout() {
    let (state, _dir) =
        state_with_cookbook(900, serde_yaml::from_str(NON_DEFAULT_ONLY).unwrap()).await;
    let start = tokio::time::Instant::now();
    let error = tokio::time::timeout(
        Duration::from_millis(150),
        request_model(state.clone(), "nodef:fast"),
    )
    .await
    .expect("local capacity wait ignored profile timeout")
    .unwrap_err();
    assert!(
        start.elapsed() >= Duration::from_millis(100),
        "returned {} {} without waiting for capacity: {}",
        error.status,
        error.error.type_,
        error.error.message
    );
    assert_queue_timeout(error, &state);
    let hash = state.get_args_hash_for_key("nodef:fast").await.unwrap();
    assert_eq!(
        state
            .metrics
            .get_hash_metrics(&hash)
            .await
            .errors_total
            .load(Ordering::Relaxed),
        1
    );
}

#[tokio::test(start_paused = true)]
async fn drain_ends_non_default_profile_capacity_wait_with_draining() {
    let (state, _dir) =
        state_with_cookbook(900, serde_yaml::from_str(NON_DEFAULT_ONLY).unwrap()).await;
    let request = request_model(state.clone(), "nodef:fast");
    tokio::pin!(request);
    assert_waiting_for_capacity(request.as_mut()).await;
    state.begin_shutdown_drain().await;
    let error = tokio::time::timeout(Duration::from_millis(10), &mut request)
        .await
        .expect("drain did not end the capacity wait")
        .unwrap_err();
    assert_eq!(error.status, axum::http::StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(error.error.type_, "draining");
    assert_eq!(error.error.origin_node_id.as_deref(), Some("node-local"));
    assert_eq!(state.metrics.queue_drops_timeout.load(Ordering::Relaxed), 0);
    assert_eq!(state.metrics.current_requests.load(Ordering::Relaxed), 0);
}

async fn reload_during_capacity_wait_returns_model_not_found(
    cookbook: &str,
    model: &str,
    reloaded: &str,
) {
    let (state, dir) = state_with_cookbook(900, serde_yaml::from_str(cookbook).unwrap()).await;
    let request = request_model(state.clone(), model);
    tokio::pin!(request);
    assert_waiting_for_capacity(request.as_mut()).await;
    let path = dir.path().join("cookbook.yaml");
    std::fs::write(&path, reloaded).unwrap();
    state.reload_cookbook(&path).await.unwrap();
    let error = tokio::time::timeout(Duration::from_millis(10), &mut request)
        .await
        .expect("removed profile kept waiting for capacity")
        .unwrap_err();
    assert_eq!(error.status, axum::http::StatusCode::NOT_FOUND);
    assert_eq!(error.error.type_, "model_not_found");
    assert_eq!(
        error.error.message,
        format!("Model '{model}' not found in local cookbook or any peer")
    );
    assert_eq!(state.metrics.queue_drops_timeout.load(Ordering::Relaxed), 0);
    assert_eq!(state.metrics.errors_total.load(Ordering::Relaxed), 1);
    assert_eq!(state.metrics.current_requests.load(Ordering::Relaxed), 0);
}

#[tokio::test(start_paused = true)]
async fn reload_removing_model_without_default_profile_ends_capacity_wait() {
    reload_during_capacity_wait_returns_model_not_found(
        NON_DEFAULT_ONLY,
        "nodef:fast",
        "models: []",
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn reload_removing_requested_profile_ends_capacity_wait_despite_default_profile() {
    // The bare model name still resolves to `default` after this reload.
    reload_during_capacity_wait_returns_model_not_found(
        DEFAULT_AND_FAST,
        "withdef:fast",
        DEFAULT_ONLY,
    )
    .await;
}

const KEY: &str = "queued:default";

/// A running instance of the cookbook's only profile, which allows one
/// instance with one request at a time.
async fn ready_instance(state: &NodeState, in_flight: usize) -> Arc<RwLock<Instance>> {
    let hash = state.get_args_hash_for_key(KEY).await.unwrap();
    let mut instance = Instance::new(
        "ready".into(),
        "queued".into(),
        "default".into(),
        "127.0.0.1".into(),
        0,
        hash,
        false,
    );
    *instance.status.lock() = InstanceStatus::Ready;
    instance.in_flight_requests = in_flight;
    super::tests::attach_live_test_child(&instance);
    let instance = Arc::new(RwLock::new(instance));
    state
        .instances
        .write()
        .await
        .insert("ready".into(), instance.clone());
    instance
}

async fn acquire(state: Arc<NodeState>, wait_ms: u64) -> Result<Arc<RwLock<Instance>>, NodeError> {
    let (_, mut profile) = state.resolve_model(KEY).await.unwrap();
    profile.max_wait_in_queue_ms = Some(wait_ms);
    profile.max_queue_size = Some(0);
    let version = state.cookbook_version.load(Ordering::SeqCst);
    state
        .get_instance_for_model("queued", &profile, true, version, None)
        .await
}

/// The maintenance tick does not run in these tests, so a lost wake never ends.
async fn assert_acquires(
    request: impl std::future::Future<Output = Result<Arc<RwLock<Instance>>, NodeError>>,
) {
    tokio::time::timeout(Duration::from_secs(1), request)
        .await
        .expect("queued request was stranded beside a free slot")
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn dropped_wake_passes_to_the_next_waiter() {
    let (state, _dir) = state(0, true).await;
    let instance = ready_instance(&state, 1).await;
    let mut cancelled = Box::pin(acquire(state.clone(), 0));
    assert!(futures::poll!(&mut cancelled).is_pending());
    let mut survivor = Box::pin(acquire(state.clone(), 0));
    assert!(futures::poll!(&mut survivor).is_pending());
    assert_eq!(state.total_queue_length().await, 2);

    // The slot frees and wakes the first request, whose client then leaves.
    instance.write().await.in_flight_requests = 0;
    assert!(state.notify_queue("queued", "default").await);
    drop(cancelled);
    assert_acquires(survivor).await;
    assert!(state.pending_tokens.read().await.is_empty());
}

#[tokio::test(start_paused = true)]
async fn wake_that_arrives_at_the_deadline_passes_to_the_next_waiter() {
    let (state, _dir) = state(0, true).await;
    let instance = ready_instance(&state, 1).await;
    let mut expiring = Box::pin(acquire(state.clone(), 50));
    assert!(futures::poll!(&mut expiring).is_pending());
    let mut survivor = Box::pin(acquire(state.clone(), 0));
    assert!(futures::poll!(&mut survivor).is_pending());

    instance.write().await.in_flight_requests = 0;
    assert!(state.notify_queue("queued", "default").await);
    tokio::time::advance(Duration::from_millis(60)).await;
    assert!(matches!(expiring.await, Err(NodeError::QueueTimeout)));
    assert_acquires(survivor).await;
    assert!(state.pending_tokens.read().await.is_empty());
}

/// The waiter ahead leaves after a request decided to yield to it and before
/// that request is in the queue, so its wake finds the queue empty.
async fn waiter_ahead_leaves_before_enqueue(yield_under_lock: bool) {
    let (state, _dir) = state(0, true).await;
    let _instance = ready_instance(&state, 0).await;
    let (mut entered, release) = guardrail_tests::install_pause(&state.test_hooks.before_enqueue);
    let mut request = Box::pin(acquire(state.clone(), 0));
    let ahead = if yield_under_lock {
        // Past the fairness check, the request waits for the instance map.
        let instances = state.instances.read().await;
        assert!(futures::poll!(&mut request).is_pending());
        let ahead = state.promote_pending_token(KEY.into(), 100).await;
        drop(instances);
        ahead
    } else {
        state.promote_pending_token(KEY.into(), 100).await
    };
    assert!(futures::poll!(&mut request).is_pending());
    entered.try_recv().expect("request did not yield");
    ahead.hand_off().await;
    release.send(()).unwrap();
    assert_acquires(request).await;
}

#[tokio::test(start_paused = true)]
async fn fairness_enqueue_rechecks_capacity() {
    waiter_ahead_leaves_before_enqueue(false).await;
}

#[tokio::test(start_paused = true)]
async fn yield_enqueue_rechecks_capacity() {
    waiter_ahead_leaves_before_enqueue(true).await;
}

#[tokio::test]
async fn binary_update_frees_instance_limits_without_a_maintenance_tick() {
    for in_flight in [0, 1] {
        let (state, _dir) = state(0, true).await;
        let instance = ready_instance(&state, in_flight).await;
        let (tx, woken) = oneshot::channel();
        state
            .queues
            .write()
            .await
            .insert(KEY.into(), VecDeque::from([QueueEntry { token: 1, tx }]));
        // The queued request can start a replacement only once this one is gone.
        if in_flight == 1 {
            state.drain_instances_for_binary_update().await;
            assert_eq!(state.instances.read().await.len(), 1);
            // Requeue the waiter woken by the update itself.
            let mut early = woken.await.unwrap();
            early.release().await;
            let (tx, woken) = oneshot::channel();
            state
                .queues
                .write()
                .await
                .insert(KEY.into(), VecDeque::from([QueueEntry { token: 2, tx }]));
            drop(SlotReleaseGuard::new(state.clone(), instance));
            let _permit = tokio::time::timeout(Duration::from_secs(5), woken)
                .await
                .expect("finishing the last request did not wake the queue")
                .unwrap();
        } else {
            state.drain_instances_for_binary_update().await;
            let _permit = woken.await.unwrap();
        }
        assert!(state.instances.read().await.is_empty());
    }
}

#[tokio::test]
async fn draining_instance_is_not_advertised_as_loaded() {
    let (state, _dir) = state(0, true).await;
    let instance = ready_instance(&state, 1).await;
    assert_eq!(state.get_self_peer_state().await.loaded_models, [KEY]);
    instance
        .read()
        .await
        .draining
        .store(true, Ordering::Relaxed);
    let peer = state.get_self_peer_state().await;
    assert!(peer.loaded_models.is_empty());
    assert_eq!(peer.active_instances, 1);
}

#[tokio::test]
async fn full_local_queue_falls_back_to_a_peer_unless_already_forwarded() {
    let hits = Arc::new(AtomicUsize::new(0));
    let served = hits.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new().fallback(move || {
        served.fetch_add(1, Ordering::Relaxed);
        async { axum::Json(serde_json::json!({"choices": []})) }
    });
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    // Without a per-profile timeout: real sockets need real time.
    let cookbook = serde_yaml::from_str("models: [{name: queued, profiles: [{id: default, max_instances: 1, model_path: /tmp/model.gguf, llama_server_args: ''}]}]").unwrap();
    let (mut state, dir) = state_with_cookbook(0, cookbook).await;
    // The peer below speaks plain HTTP.
    Arc::get_mut(&mut state).unwrap().noise_context = None;
    std::fs::write(dir.path().join("server"), "").unwrap();
    state.build_manager.invalidate_binary_cache();
    // Busier than this node, so routing picks this node first.
    let mut peer = state.get_self_peer_state().await;
    peer.node_id = "peer".into();
    peer.address = address;
    peer.total_queue_length = 100;
    state.peers.write().await.insert("peer".into(), peer);
    let _instance = ready_instance(&state, 1).await;
    let (tx, _queued) = oneshot::channel();
    state
        .queues
        .write()
        .await
        .insert(KEY.into(), VecDeque::from([QueueEntry { token: 1, tx }]));

    for (hops, expected_hits) in [("0", 1), ("1", 1)] {
        let req = Request::post("/v1/chat/completions")
            .header("x-llama-mesh-hops", hops)
            .body(Body::from(r#"{"model": "queued", "messages": []}"#))
            .unwrap();
        let result = crate::router::route_request(State(state.clone()), None, req)
            .await
            .map(IntoResponse::into_response);
        if hops == "0" {
            assert_eq!(result.unwrap().status(), axum::http::StatusCode::OK);
            assert_eq!(state.metrics.errors_total.load(Ordering::Relaxed), 0);
        } else {
            assert_eq!(result.unwrap_err().error.type_, "queue_full");
        }
        assert_eq!(hits.load(Ordering::Relaxed), expected_hits);
    }
    server.abort();
}
