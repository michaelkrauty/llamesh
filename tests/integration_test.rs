use reqwest::StatusCode;
use std::time::Duration;
use tokio::time::sleep;

mod common;
use common::{
    cleanup_by_port_range_pattern, cleanup_procs, graceful_stop, llamesh_binary, setup_mock_script,
    wait_for_ready,
};

#[tokio::test]
async fn stale_listener_cannot_make_an_exited_proxy_ready() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let bindable = common::wait_for_bindable(&addr);
    tokio::pin!(bindable);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut bindable)
            .await
            .is_err()
    );

    let server = tokio::spawn(async move {
        let app = axum::Router::new().route("/healthz", axum::routing::get(|| async { "ok" }));
        axum::serve(listener, app).await.unwrap();
    });
    let mut child = tokio::process::Command::new("true").spawn().unwrap();
    child.wait().await.unwrap();
    assert!(!wait_for_ready(&mut child, &format!("http://{addr}")).await);
    server.abort();
    bindable.await;
}

#[tokio::test]
async fn test_standalone_proxy() {
    cleanup_procs("mock_server_standalone.sh").await;
    cleanup_procs("config_standalone.yaml").await;
    cleanup_by_port_range_pattern("1300[0-9]").await;
    let root = std::env::current_dir().unwrap();
    let mock_script = setup_mock_script(&root, "standalone").await;
    let config_path = root.join("tests/config_standalone.yaml");
    common::reset_metrics_file(&root, "standalone").await;
    let cookbook_path = root.join("tests/cookbook_standalone.yaml");
    let proxy_bin = llamesh_binary(&root);

    let config_content = format!(
        r#"
node_id: "test-node"
listen_addr: "127.0.0.1:9190"
metrics_path: "./tests/metrics_standalone.json"
max_vram_mb: 1048576
max_sysmem_mb: 1024
default_model: "mock-model:default"
model_defaults:
  max_concurrent_requests_per_instance: 2
  max_queue_size_per_model: 10
  max_instances_per_model: 2
  max_wait_in_queue_ms: 5000
llama_cpp_ports:
  ranges:
    - start: 13000
      end: 13009
llama_cpp:
  repo_url: ""
  repo_path: "."
  build_path: "."
  binary_path: "{}"
  branch: "master"
  build_args: []
  build_command_args: []
  auto_update_interval_seconds: 0
  enabled: false
cluster:
  enabled: false
  peers: []
  gossip_interval_seconds: 5
http:
  request_body_limit_bytes: 1048576
  idle_timeout_seconds: 60
"#,
        mock_script.display()
    );

    tokio::fs::write(&config_path, config_content)
        .await
        .unwrap();

    let cookbook_content = r#"
models:
  - name: "mock-model"
    description: "Mock model for testing"
    profiles:
      - id: "default"
        model_path: "./models/mock.gguf"
        idle_timeout_seconds: 5
        max_instances: 1
        llama_server_args: ""
  - name: "vendor/slashed-model"
    description: "Model whose id contains a slash"
    profiles:
      - id: "default"
        model_path: "./models/mock.gguf"
        idle_timeout_seconds: 5
        max_instances: 1
        llama_server_args: ""
"#;
    tokio::fs::write(&cookbook_path, cookbook_content)
        .await
        .unwrap();

    common::wait_for_bindable("127.0.0.1:9190").await;
    let mut proxy_process = tokio::process::Command::new(&proxy_bin)
        .arg("--config")
        .arg(&config_path)
        .arg("--cookbook")
        .arg(&cookbook_path)
        .kill_on_drop(true)
        .spawn()
        .expect("Failed to start proxy");

    assert!(
        wait_for_ready(&mut proxy_process, "http://127.0.0.1:9190").await,
        "Proxy failed to become ready"
    );

    let client = reqwest::Client::new();
    // The cookbook finishes loading shortly after the liveness probe passes, so
    // poll the listing until the model is advertised before exercising retrieve.
    let mut listed = false;
    for _ in 0..40 {
        let resp = client
            .get("http://127.0.0.1:9190/v1/models")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value = resp.json().await.unwrap();
        if body["data"]
            .as_array()
            .is_some_and(|d| d.iter().any(|m| m["id"] == "mock-model"))
        {
            listed = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(listed, "mock-model never appeared in /v1/models");

    // Retrieve a single model (OpenAI `GET /v1/models/{id}`): the default
    // profile is advertised under the bare model name.
    let resp = client
        .get("http://127.0.0.1:9190/v1/models/mock-model")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let model: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(model["id"], "mock-model");
    assert_eq!(model["object"], "model");

    // An unknown model id returns 404 with the OpenAI error envelope.
    let resp = client
        .get("http://127.0.0.1:9190/v1/models/no-such-model")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let err: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(err["error"]["type"], "model_not_found");

    // A model id containing '/' must retrieve via the catch-all route, matching
    // exactly what the listing advertises.
    let resp = client
        .get("http://127.0.0.1:9190/v1/models/vendor/slashed-model")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let model: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(model["id"], "vendor/slashed-model");

    // `created` must be a stable per-model timestamp (OpenAI semantics): the
    // same model reports the same value across requests, even ones more than a
    // second apart, instead of the wall clock at request time. Read it, wait
    // past a one-second boundary, and read again.
    let model_created = |models: &serde_json::Value| -> serde_json::Value {
        models["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == "mock-model")
            .unwrap()["created"]
            .clone()
    };
    let list1: serde_json::Value = client
        .get("http://127.0.0.1:9190/v1/models")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let created1 = model_created(&list1);
    assert!(
        created1.as_u64().is_some_and(|c| c > 0),
        "created should be a positive unix timestamp"
    );
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let list2: serde_json::Value = client
        .get("http://127.0.0.1:9190/v1/models")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        created1,
        model_created(&list2),
        "model `created` must be stable across requests, not the request-time clock"
    );
    // Retrieve must report the same `created` as the listing.
    let retrieved: serde_json::Value = client
        .get("http://127.0.0.1:9190/v1/models/mock-model")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        retrieved["created"], created1,
        "retrieve `created` must match the listing"
    );

    let body = serde_json::json!({
        "model": "mock-model:default",
        "messages": [{"role": "user", "content": "Hello"}],
        "stream": false
    });
    let resp = client
        .post("http://127.0.0.1:9190/v1/chat/completions")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    graceful_stop(&mut proxy_process).await;
    cleanup_procs("mock_server_standalone.sh").await;
    let _ = tokio::fs::remove_file(mock_script).await;
    let _ = tokio::fs::remove_file(config_path).await;
    let _ = tokio::fs::remove_file(cookbook_path).await;
}

#[tokio::test]
async fn test_cluster_proxy() {
    cleanup_procs("mock_server_cluster.sh").await;
    cleanup_procs("config_node_a.yaml").await;
    cleanup_procs("config_node_b.yaml").await;
    cleanup_by_port_range_pattern("130[12][0-9]").await;
    let root = std::env::current_dir().unwrap();
    let mock_script = setup_mock_script(&root, "cluster").await;
    let proxy_bin = llamesh_binary(&root);

    let config_a_path = root.join("tests/config_node_a.yaml");
    common::reset_metrics_file(&root, "node_a").await;
    let cookbook_a_path = root.join("tests/cookbook_node_a.yaml");
    let config_b_path = root.join("tests/config_node_b.yaml");
    common::reset_metrics_file(&root, "node_b").await;
    let cookbook_b_path = root.join("tests/cookbook_node_b.yaml");

    // Node A (9192) knows about Node B (9193)
    let config_a_content = format!(
        r#"
node_id: "node-a"
listen_addr: "127.0.0.1:9192"
metrics_path: "./tests/metrics_node_a.json"
public_url: "http://127.0.0.1:9192"
max_vram_mb: 1048576
max_sysmem_mb: 1024
default_model: "model-a:default"
model_defaults:
  max_concurrent_requests_per_instance: 2
  max_queue_size_per_model: 10
  max_instances_per_model: 2
  max_wait_in_queue_ms: 5000
llama_cpp_ports:
  ranges:
    - start: 13010
      end: 13019
llama_cpp:
  repo_url: ""
  repo_path: "."
  build_path: "."
  binary_path: "{}"
  branch: "master"
  build_args: []
  build_command_args: []
  auto_update_interval_seconds: 0
  enabled: false
cluster:
  enabled: true
  discovery:
    mdns: false
  peers: ["http://127.0.0.1:9193"]
  gossip_interval_seconds: 2
http:
  request_body_limit_bytes: 1048576
  idle_timeout_seconds: 60
"#,
        mock_script.display()
    );
    tokio::fs::write(&config_a_path, config_a_content)
        .await
        .unwrap();

    let cookbook_a_content = r#"
models:
  - name: "model-a"
    profiles:
      - id: "default"
        model_path: "./models/mock-a.gguf"
        idle_timeout_seconds: 5
        max_instances: 1
        llama_server_args: ""
  - name: "model-b"
    profiles:
      - id: "default"
        model_path: "./models/mock-b.gguf"
        idle_timeout_seconds: 5
        max_instances: 0 # Do not run locally
        llama_server_args: ""
"#;
    tokio::fs::write(&cookbook_a_path, cookbook_a_content)
        .await
        .unwrap();

    // Node B (9193) knows about Node A (9192)
    let config_b_content = format!(
        r#"
node_id: "node-b"
listen_addr: "127.0.0.1:9193"
metrics_path: "./tests/metrics_node_b.json"
public_url: "http://127.0.0.1:9193"
max_vram_mb: 1048576
max_sysmem_mb: 1024
default_model: "model-b:default"
model_defaults:
  max_concurrent_requests_per_instance: 2
  max_queue_size_per_model: 10
  max_instances_per_model: 2
  max_wait_in_queue_ms: 5000
llama_cpp_ports:
  ranges:
    - start: 13020
      end: 13029
llama_cpp:
  repo_url: ""
  repo_path: "."
  build_path: "."
  binary_path: "{}"
  branch: "master"
  build_args: []
  build_command_args: []
  auto_update_interval_seconds: 0
  enabled: false
cluster:
  enabled: true
  discovery:
    mdns: false
  peers: ["http://127.0.0.1:9192"]
  gossip_interval_seconds: 2
http:
  request_body_limit_bytes: 1048576
  idle_timeout_seconds: 60
"#,
        mock_script.display()
    );
    tokio::fs::write(&config_b_path, config_b_content)
        .await
        .unwrap();

    let cookbook_b_content = r#"
models:
  - name: "model-b"
    profiles:
      - id: "default"
        model_path: "./models/mock-b.gguf"
        idle_timeout_seconds: 5
        max_instances: 1
        llama_server_args: ""
"#;
    tokio::fs::write(&cookbook_b_path, cookbook_b_content)
        .await
        .unwrap();

    // Start Node A
    common::wait_for_bindable("127.0.0.1:9192").await;
    let mut process_a = tokio::process::Command::new(&proxy_bin)
        .arg("--config")
        .arg(&config_a_path)
        .arg("--cookbook")
        .arg(&cookbook_a_path)
        .kill_on_drop(true)
        .spawn()
        .expect("Failed to start proxy A");

    // Start Node B
    common::wait_for_bindable("127.0.0.1:9193").await;
    let mut process_b = tokio::process::Command::new(&proxy_bin)
        .arg("--config")
        .arg(&config_b_path)
        .arg("--cookbook")
        .arg(&cookbook_b_path)
        .kill_on_drop(true)
        .spawn()
        .expect("Failed to start proxy B");

    assert!(
        wait_for_ready(&mut process_a, "http://127.0.0.1:9192").await,
        "Node A failed to ready"
    );
    assert!(
        wait_for_ready(&mut process_b, "http://127.0.0.1:9193").await,
        "Node B failed to ready"
    );

    // Wait for gossip exchange (a few seconds)
    sleep(Duration::from_secs(5)).await;

    let client = reqwest::Client::new();

    // Test: Request model-b from Node A (should proxy to Node B)
    let body = serde_json::json!({
        "model": "model-b:default",
        "messages": [{"role": "user", "content": "Hello"}],
        "stream": false
    });
    let resp = client
        .post("http://127.0.0.1:9192/v1/chat/completions")
        .json(&body)
        .send()
        .await
        .unwrap();

    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "Failed to proxy request for model-b via node-a"
    );
    let json: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(json["model"], "model-b:default");

    // Cleanup
    graceful_stop(&mut process_a).await;
    graceful_stop(&mut process_b).await;
    cleanup_procs("mock_server_cluster.sh").await;
    let _ = tokio::fs::remove_file(mock_script).await;
    let _ = tokio::fs::remove_file(config_a_path).await;
    let _ = tokio::fs::remove_file(cookbook_a_path).await;
    let _ = tokio::fs::remove_file(config_b_path).await;
    let _ = tokio::fs::remove_file(cookbook_b_path).await;
}

#[tokio::test]
async fn test_disabled_model() {
    cleanup_procs("mock_server_disabled.sh").await;
    cleanup_procs("config_disabled.yaml").await;
    cleanup_by_port_range_pattern("1303[0-9]").await;
    let root = std::env::current_dir().unwrap();
    let mock_script = setup_mock_script(&root, "disabled").await;
    let config_path = root.join("tests/config_disabled.yaml");
    common::reset_metrics_file(&root, "disabled").await;
    let cookbook_path = root.join("tests/cookbook_disabled.yaml");
    let proxy_bin = llamesh_binary(&root);

    let config_content = format!(
        r#"
node_id: "test-node"
listen_addr: "127.0.0.1:9094"
metrics_path: "./tests/metrics_disabled.json"
max_vram_mb: 1048576
max_sysmem_mb: 1024
default_model: "enabled-model:default"
model_defaults:
  max_concurrent_requests_per_instance: 2
  max_queue_size_per_model: 10
  max_instances_per_model: 2
  max_wait_in_queue_ms: 5000
llama_cpp_ports:
  ranges:
    - start: 13030
      end: 13039
llama_cpp:
  repo_url: ""
  repo_path: "."
  build_path: "."
  binary_path: "{}"
  branch: "master"
  build_args: []
  build_command_args: []
  auto_update_interval_seconds: 0
  enabled: false
cluster:
  enabled: false
  peers: []
  gossip_interval_seconds: 5
http:
  request_body_limit_bytes: 1048576
  idle_timeout_seconds: 60
"#,
        mock_script.display()
    );

    tokio::fs::write(&config_path, config_content)
        .await
        .unwrap();

    let cookbook_content = r#"
models:
  - name: "enabled-model"
    profiles:
      - id: "default"
        model_path: "./models/mock.gguf"
        idle_timeout_seconds: 5
        max_instances: 1
        llama_server_args: ""
      - id: "disabled-profile"
        enabled: false
        model_path: "./models/mock-disabled-profile.gguf"
        idle_timeout_seconds: 5
        max_instances: 1
        llama_server_args: ""
  - name: "disabled-model"
    enabled: false
    profiles:
      - id: "default"
        model_path: "./models/mock-disabled.gguf"
        idle_timeout_seconds: 5
        max_instances: 1
        llama_server_args: ""
"#;
    tokio::fs::write(&cookbook_path, cookbook_content)
        .await
        .unwrap();

    common::wait_for_bindable("127.0.0.1:9094").await;
    let mut proxy_process = tokio::process::Command::new(&proxy_bin)
        .arg("--config")
        .arg(&config_path)
        .arg("--cookbook")
        .arg(&cookbook_path)
        .kill_on_drop(true)
        .spawn()
        .expect("Failed to start proxy");

    assert!(
        wait_for_ready(&mut proxy_process, "http://127.0.0.1:9094").await,
        "Proxy failed to become ready"
    );

    let client = reqwest::Client::new();

    // 1. Check models listing - disabled model should NOT be present
    let resp = client
        .get("http://127.0.0.1:9094/v1/models")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let json: serde_json::Value = resp.json().await.unwrap();

    let data = json["data"].as_array().unwrap();

    // Default profiles are listed with bare model name (not "model:default")
    assert!(data.iter().any(|m| m["id"] == "enabled-model"));
    assert!(!data
        .iter()
        .any(|m| m["id"] == "enabled-model:disabled-profile"));
    assert!(!data.iter().any(|m| m["id"] == "disabled-model"));

    // 2. Try to invoke disabled profile - should fail
    let body = serde_json::json!({
        "model": "enabled-model:disabled-profile",
        "messages": [{"role": "user", "content": "Hello"}],
        "stream": false
    });
    let resp = client
        .post("http://127.0.0.1:9094/v1/chat/completions")
        .json(&body)
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // 3. Try to prewarm disabled profile - should fail
    let body = serde_json::json!({
        "model": "enabled-model:disabled-profile"
    });
    let resp = client
        .post("http://127.0.0.1:9094/admin/prewarm")
        .json(&body)
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // 4. Try to invoke disabled model - should fail
    let body = serde_json::json!({
        "model": "disabled-model:default",
        "messages": [{"role": "user", "content": "Hello"}],
        "stream": false
    });
    let resp = client
        .post("http://127.0.0.1:9094/v1/chat/completions")
        .json(&body)
        .send()
        .await
        .unwrap();

    // Should be 404 Model Not Found
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    graceful_stop(&mut proxy_process).await;
    cleanup_procs("mock_server_disabled.sh").await;
    let _ = tokio::fs::remove_file(mock_script).await;
    let _ = tokio::fs::remove_file(config_path).await;
    let _ = tokio::fs::remove_file(cookbook_path).await;
}

#[tokio::test]
async fn test_token_counting() {
    cleanup_procs("mock_server_tokens.sh").await;
    cleanup_procs("config_tokens.yaml").await;
    cleanup_by_port_range_pattern("1304[0-9]").await;
    let root = std::env::current_dir().unwrap();
    let mock_script = setup_mock_script(&root, "tokens").await;
    let config_path = root.join("tests/config_tokens.yaml");
    common::reset_metrics_file(&root, "tokens").await;
    let cookbook_path = root.join("tests/cookbook_tokens.yaml");
    let proxy_bin = llamesh_binary(&root);

    let config_content = format!(
        r#"
node_id: "test-node"
listen_addr: "127.0.0.1:9195"
metrics_path: "./tests/metrics_tokens.json"
max_vram_mb: 1048576
max_sysmem_mb: 1024
default_model: "mock-model:default"
model_defaults:
  max_concurrent_requests_per_instance: 2
  max_queue_size_per_model: 10
  max_instances_per_model: 2
  max_wait_in_queue_ms: 5000
llama_cpp_ports:
  ranges:
    - start: 13040
      end: 13049
llama_cpp:
  repo_url: ""
  repo_path: "."
  build_path: "."
  binary_path: "{}"
  branch: "master"
  build_args: []
  build_command_args: []
  auto_update_interval_seconds: 0
  enabled: false
cluster:
  enabled: false
  peers: []
  gossip_interval_seconds: 5
http:
  request_body_limit_bytes: 1048576
  idle_timeout_seconds: 60
"#,
        mock_script.display()
    );

    tokio::fs::write(&config_path, config_content)
        .await
        .unwrap();

    let cookbook_content = r#"
models:
  - name: "mock-model"
    profiles:
      - id: "default"
        model_path: "./models/mock.gguf"
        idle_timeout_seconds: 5
        max_instances: 1
        llama_server_args: ""
"#;
    tokio::fs::write(&cookbook_path, cookbook_content)
        .await
        .unwrap();

    common::wait_for_bindable("127.0.0.1:9195").await;
    let mut proxy_process = tokio::process::Command::new(&proxy_bin)
        .arg("--config")
        .arg(&config_path)
        .arg("--cookbook")
        .arg(&cookbook_path)
        .kill_on_drop(true)
        .spawn()
        .expect("Failed to start proxy");

    assert!(
        wait_for_ready(&mut proxy_process, "http://127.0.0.1:9195").await,
        "Proxy failed to become ready"
    );

    let client = reqwest::Client::new();

    // 1. Non-streamed request
    let body = serde_json::json!({
        "model": "mock-model:default",
        "messages": [{"role": "user", "content": "Hello"}],
        "stream": false
    });
    let resp = client
        .post("http://127.0.0.1:9195/v1/chat/completions")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Wait for background cleanup/metrics update
    sleep(Duration::from_millis(200)).await;

    // Check metrics - expect 10 tokens (mock server hardcoded)
    let metrics_resp = client
        .get("http://127.0.0.1:9195/metrics/json")
        .send()
        .await
        .unwrap();
    let metrics_json: serde_json::Value = metrics_resp.json().await.unwrap();
    // Find hash entry with mock-model:default in display_names
    let hashes = metrics_json["hashes"].as_object().unwrap();
    let hash_entry = hashes
        .values()
        .find(|v| {
            v["display_names"]
                .as_array()
                .map(|arr| arr.iter().any(|n| n.as_str() == Some("mock-model:default")))
                .unwrap_or(false)
        })
        .expect("Should find hash entry for mock-model:default");
    let tokens = hash_entry["tokens_generated_total"].as_u64().unwrap();
    assert_eq!(tokens, 10, "Expected 10 tokens from non-streamed request");

    // 2. Streamed request
    let body = serde_json::json!({
        "model": "mock-model:default",
        "messages": [{"role": "user", "content": "Hello"}],
        "stream": true
    });
    let resp = client
        .post("http://127.0.0.1:9195/v1/chat/completions")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Consume stream
    let _ = resp.bytes().await.unwrap();

    // Check metrics - expect 10 + 9 = 19 tokens (mock server streams 9 words)
    // Wait a bit for background metrics update/cleanup
    sleep(Duration::from_millis(100)).await;

    let metrics_resp = client
        .get("http://127.0.0.1:9195/metrics/json")
        .send()
        .await
        .unwrap();
    let metrics_json: serde_json::Value = metrics_resp.json().await.unwrap();
    // Find hash entry with mock-model:default in display_names
    let hashes = metrics_json["hashes"].as_object().unwrap();
    let hash_entry = hashes
        .values()
        .find(|v| {
            v["display_names"]
                .as_array()
                .map(|arr| arr.iter().any(|n| n.as_str() == Some("mock-model:default")))
                .unwrap_or(false)
        })
        .expect("Should find hash entry for mock-model:default");
    let tokens = hash_entry["tokens_generated_total"].as_u64().unwrap();

    // Mock server streams: "This is a mock response from the dummy server." (9 words)
    // PLUS we now support reading the 'usage' chunk which says 10 tokens.
    assert_eq!(
        tokens, 20,
        "Expected 20 tokens (10 non-stream + 10 stream usage)"
    );

    graceful_stop(&mut proxy_process).await;
    cleanup_procs("mock_server_tokens.sh").await;
    let _ = tokio::fs::remove_file(mock_script).await;
    let _ = tokio::fs::remove_file(config_path).await;
    let _ = tokio::fs::remove_file(cookbook_path).await;
}

#[tokio::test]
async fn test_instance_auth() {
    cleanup_procs("mock_server_auth.sh").await;
    cleanup_procs("config_auth.yaml").await;
    cleanup_by_port_range_pattern("1310[0-9]").await;
    let root = std::env::current_dir().unwrap();
    let mock_script = setup_mock_script(&root, "auth").await;
    let config_path = root.join("tests/config_auth.yaml");
    common::reset_metrics_file(&root, "auth").await;
    let cookbook_path = root.join("tests/cookbook_auth.yaml");
    let proxy_bin = llamesh_binary(&root);

    let config_content = format!(
        r#"
node_id: "test-node"
listen_addr: "127.0.0.1:9197"
metrics_path: "./tests/metrics_auth.json"
max_vram_mb: 1048576
max_sysmem_mb: 1024
default_model: "auth-model:default"
model_defaults:
  max_concurrent_requests_per_instance: 2
  max_queue_size_per_model: 10
  max_instances_per_model: 2
  max_wait_in_queue_ms: 5000
llama_cpp_ports:
  ranges:
    - start: 13100
      end: 13109
llama_cpp:
  repo_url: ""
  repo_path: "."
  build_path: "."
  binary_path: "{}"
  branch: "master"
  build_args: []
  build_command_args: []
  auto_update_interval_seconds: 0
  enabled: false
cluster:
  enabled: false
  peers: []
  gossip_interval_seconds: 5
http:
  request_body_limit_bytes: 1048576
  idle_timeout_seconds: 60
"#,
        mock_script.display()
    );

    tokio::fs::write(&config_path, config_content)
        .await
        .unwrap();

    // `llama-server` also takes a comma-separated list of keys, and keys from
    // a file, one per line, with blank lines and `#` comments skipped.
    let key_dir = tempfile::tempdir().unwrap();
    let key_file = key_dir.path().join("api-keys");
    tokio::fs::write(&key_file, "# instance keys\n\nfilekey1\nfilekey2\n")
        .await
        .unwrap();
    let cookbook_content = format!(
        r#"
models:
  - name: "auth-model"
    profiles:
      - id: "default"
        model_path: "./models/mock.gguf"
        idle_timeout_seconds: 5
        startup_timeout_seconds: 5
        max_instances: 1
        llama_server_args: "--api-key mysecretkey"
  - name: "auth-list-model"
    profiles:
      - id: "default"
        model_path: "./models/mock.gguf"
        idle_timeout_seconds: 5
        startup_timeout_seconds: 5
        max_instances: 1
        llama_server_args: "--kv-unified --api-key ,listkey1,listkey2"
  - name: "auth-file-model"
    profiles:
      - id: "default"
        model_path: "./models/mock.gguf"
        idle_timeout_seconds: 5
        startup_timeout_seconds: 5
        max_instances: 1
        llama_server_args: "--kv-unified --api-key-file '{}'"
  - name: "auth-missing-file-model"
    profiles:
      - id: "default"
        model_path: "./models/mock.gguf"
        idle_timeout_seconds: 5
        startup_timeout_seconds: 5
        max_instances: 1
        llama_server_args: "--api-key-file '{}'"
"#,
        key_file.display(),
        key_dir.path().join("missing").display()
    );
    tokio::fs::write(&cookbook_path, cookbook_content)
        .await
        .unwrap();

    common::wait_for_bindable("127.0.0.1:9197").await;
    let mut proxy_process = tokio::process::Command::new(&proxy_bin)
        .arg("--config")
        .arg(&config_path)
        .arg("--cookbook")
        .arg(&cookbook_path)
        .kill_on_drop(true)
        .spawn()
        .expect("Failed to start proxy");

    // Wait for ready - this triggers instance startup which runs health check
    // If auth fix works, this should succeed. If not, it will timeout/fail.
    assert!(
        wait_for_ready(&mut proxy_process, "http://127.0.0.1:9197").await,
        "Proxy failed to become ready (likely auth issue)"
    );

    let client = reqwest::Client::new();
    for model in ["auth-model", "auth-list-model", "auth-file-model"] {
        let body = serde_json::json!({
            "model": format!("{model}:default"),
            "messages": [{"role": "user", "content": "Hello"}],
            "stream": false
        });

        let resp = client
            .post("http://127.0.0.1:9197/v1/chat/completions")
            .json(&body)
            .send()
            .await
            .unwrap();

        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        assert_eq!(status, StatusCode::OK, "{model}: {text}");
    }

    // A key file that cannot be read fails the request at once, without
    // starting an instance that could not be authenticated to.
    let started = std::time::Instant::now();
    let resp = client
        .post("http://127.0.0.1:9197/v1/chat/completions")
        .json(&serde_json::json!({
            "model": "auth-missing-file-model",
            "messages": [{"role": "user", "content": "Hello"}],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let text = resp.text().await.unwrap_or_default();
    assert!(text.contains("Invalid API key configuration"), "{text}");
    assert!(
        !text.contains("missing"),
        "the path must not reach the client: {text}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );

    // Clean up
    graceful_stop(&mut proxy_process).await;
    cleanup_procs("mock_server_auth.sh").await;
    let _ = tokio::fs::remove_file(mock_script).await;
    let _ = tokio::fs::remove_file(config_path).await;
    let _ = tokio::fs::remove_file(cookbook_path).await;
}

#[tokio::test]
async fn test_crash_recovery() {
    cleanup_procs("mock_server_crash.sh").await;
    cleanup_procs("config_crash.yaml").await;
    cleanup_by_port_range_pattern("1305[0-9]").await;
    let root = std::env::current_dir().unwrap();
    let mock_script = setup_mock_script(&root, "crash").await;
    let config_path = root.join("tests/config_crash.yaml");
    common::reset_metrics_file(&root, "crash").await;
    let cookbook_path = root.join("tests/cookbook_crash.yaml");
    let proxy_bin = llamesh_binary(&root);

    let config_content = format!(
        r#"
node_id: "test-node"
listen_addr: "127.0.0.1:9198"
metrics_path: "./tests/metrics_crash.json"
max_vram_mb: 1048576
max_sysmem_mb: 1024
default_model: "crash-model:default"
model_defaults:
  max_concurrent_requests_per_instance: 1
  max_queue_size_per_model: 10
  max_instances_per_model: 1
  max_wait_in_queue_ms: 10000
llama_cpp_ports:
  ranges:
    - start: 13050
      end: 13050
llama_cpp:
  repo_url: ""
  repo_path: "."
  build_path: "."
  binary_path: "{}"
  branch: "master"
  build_args: []
  build_command_args: []
  auto_update_interval_seconds: 0
  enabled: false
cluster:
  enabled: false
  peers: []
  gossip_interval_seconds: 5
http:
  request_body_limit_bytes: 1048576
  idle_timeout_seconds: 60
"#,
        mock_script.display()
    );

    tokio::fs::write(&config_path, config_content)
        .await
        .unwrap();

    let cookbook_content = r#"
models:
  - name: "crash-model"
    profiles:
      - id: "default"
        model_path: "./models/mock.gguf"
        idle_timeout_seconds: 60
        max_instances: 1
        llama_server_args: ""
"#;
    tokio::fs::write(&cookbook_path, cookbook_content)
        .await
        .unwrap();

    common::wait_for_bindable("127.0.0.1:9198").await;
    let mut proxy_process = tokio::process::Command::new(&proxy_bin)
        .arg("--config")
        .arg(&config_path)
        .arg("--cookbook")
        .arg(&cookbook_path)
        .kill_on_drop(true)
        .spawn()
        .expect("Failed to start proxy");

    assert!(
        wait_for_ready(&mut proxy_process, "http://127.0.0.1:9198").await,
        "Proxy failed to become ready"
    );

    let client = reqwest::Client::new();

    // 1. Send first request to spawn the instance
    let body = serde_json::json!({
        "model": "crash-model:default",
        "messages": [{"role": "user", "content": "Hello"}],
        "stream": false
    });
    let resp = client
        .post("http://127.0.0.1:9198/v1/chat/completions")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Instance should be running on 13050.
    // 2. Kill the instance backend
    cleanup_by_port_range_pattern("13050").await;

    // 3. Send another request - should fail or trigger recovery (depending on timing)
    // If logic works, it might fail this request if it tries to reuse the dead connection/instance
    // OR it might detect it's dead and spawn new one.
    // The proxy checks is_alive() before reuse. But is_alive() might be stale (non-blocking wait).
    // Let's see if it fails.

    // Give a tiny bit of time for OS to register process death if needed?
    sleep(Duration::from_millis(100)).await;

    let resp = client
        .post("http://127.0.0.1:9198/v1/chat/completions")
        .json(&body)
        .send()
        .await
        .unwrap();

    // Ideally, the proxy should detect the crash and restart.
    // However, if is_alive() returns true (zombie/not reaped yet or race), request might be forwarded and fail with Bad Gateway.
    // If it fails with 502/500, we retry.

    if resp.status() != StatusCode::OK {
        println!(
            "Request failed as expected (or unexpected), status: {}",
            resp.status()
        );
        // Retry immediately - proxy should have marked it as crashed now
        let resp2 = client
            .post("http://127.0.0.1:9198/v1/chat/completions")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp2.status(), StatusCode::OK, "Recovery request failed");
    } else {
        println!("Request succeeded immediately (recovery was fast/transparent)");
    }

    graceful_stop(&mut proxy_process).await;
    cleanup_procs("mock_server_crash.sh").await;
    let _ = tokio::fs::remove_file(mock_script).await;
    let _ = tokio::fs::remove_file(config_path).await;
    let _ = tokio::fs::remove_file(cookbook_path).await;
}

#[tokio::test]
async fn test_queueing() {
    cleanup_procs("mock_server_queue.sh").await;
    cleanup_procs("config_queue.yaml").await;
    cleanup_by_port_range_pattern("1306[0-9]").await;
    let root = std::env::current_dir().unwrap();
    let mock_script = setup_mock_script(&root, "queue").await;
    let config_path = root.join("tests/config_queue.yaml");
    common::reset_metrics_file(&root, "queue").await;
    let cookbook_path = root.join("tests/cookbook_queue.yaml");
    let proxy_bin = llamesh_binary(&root);

    let config_content = format!(
        r#"
node_id: "test-node"
listen_addr: "127.0.0.1:9199"
metrics_path: "./tests/metrics_queue.json"
max_vram_mb: 1048576
max_sysmem_mb: 1024
default_model: "queue-model:default"
model_defaults:
  max_concurrent_requests_per_instance: 1
  max_queue_size_per_model: 10
  max_instances_per_model: 1
  max_wait_in_queue_ms: 10000
llama_cpp_ports:
  ranges:
    - start: 13060
      end: 13060
llama_cpp:
  repo_url: ""
  repo_path: "."
  build_path: "."
  binary_path: "{}"
  branch: "master"
  build_args: []
  build_command_args: []
  auto_update_interval_seconds: 0
  enabled: false
cluster:
  enabled: false
  peers: []
  gossip_interval_seconds: 5
http:
  request_body_limit_bytes: 1048576
  idle_timeout_seconds: 60
"#,
        mock_script.display()
    );

    tokio::fs::write(&config_path, config_content)
        .await
        .unwrap();

    let cookbook_content = r#"
models:
  - name: "queue-model"
    profiles:
      - id: "default"
        model_path: "./models/mock.gguf"
        idle_timeout_seconds: 60
        max_instances: 1
        llama_server_args: ""
"#;
    tokio::fs::write(&cookbook_path, cookbook_content)
        .await
        .unwrap();

    common::wait_for_bindable("127.0.0.1:9199").await;
    let mut proxy_process = tokio::process::Command::new(&proxy_bin)
        .arg("--config")
        .arg(&config_path)
        .arg("--cookbook")
        .arg(&cookbook_path)
        .kill_on_drop(true)
        .spawn()
        .expect("Failed to start proxy");

    assert!(
        wait_for_ready(&mut proxy_process, "http://127.0.0.1:9199").await,
        "Proxy failed to become ready"
    );

    let client = reqwest::Client::new();
    let body = serde_json::json!({
        "model": "queue-model:default",
        "messages": [{"role": "user", "content": "Hello"}],
        "stream": false
    });

    // We need simultaneous requests.
    // Since mock server processes in serial (1 slot) and we configured max_concurrent_requests_per_instance: 1,
    // the second request must wait.

    let client1 = client.clone();
    let body1 = body.clone();
    let task1 = tokio::spawn(async move {
        let start = std::time::Instant::now();
        let resp = client1
            .post("http://127.0.0.1:9199/v1/chat/completions")
            .json(&body1)
            .send()
            .await
            .unwrap();
        (start.elapsed(), resp.status())
    });

    // Slight delay to ensure order
    sleep(Duration::from_millis(50)).await;

    let client2 = client.clone();
    let body2 = body.clone();
    let task2 = tokio::spawn(async move {
        let start = std::time::Instant::now();
        let resp = client2
            .post("http://127.0.0.1:9199/v1/chat/completions")
            .json(&body2)
            .send()
            .await
            .unwrap();
        (start.elapsed(), resp.status())
    });

    let (res1, res2) = tokio::join!(task1, task2);
    let (dur1, status1) = res1.unwrap();
    let (dur2, status2) = res2.unwrap();

    assert_eq!(status1, StatusCode::OK);
    assert_eq!(status2, StatusCode::OK);

    println!("Req 1 duration: {dur1:?}");
    println!("Req 2 duration: {dur2:?}");

    // Mock server delays ~100-500ms + 500-2000ms.
    // Req 2 should be roughly 2x Req 1 duration if queued, or at least significantly longer than Req 1 if they were parallel (but they aren't parallel).
    // Actually, if they were parallel on server side, they would take similar time.
    // If queued, Req 2 starts after Req 1 finishes.
    // So Dur 2 >= Dur 1 (approx).
    // The key is that Req 2 didn't fail with "No Capacity".

    assert!(
        dur2 > Duration::from_millis(500),
        "Request 2 should take some time"
    );

    graceful_stop(&mut proxy_process).await;
    cleanup_procs("mock_server_queue.sh").await;
    let _ = tokio::fs::remove_file(mock_script).await;
    let _ = tokio::fs::remove_file(config_path).await;
    let _ = tokio::fs::remove_file(cookbook_path).await;
}

/// Tests that the hop counter validation rejects malformed headers
#[tokio::test]
async fn test_hop_counter_validation() {
    cleanup_procs("mock_server_hops.sh").await;
    cleanup_procs("config_hops.yaml").await;
    cleanup_by_port_range_pattern("1311[0-9]").await;
    let root = std::env::current_dir().unwrap();
    let mock_script = setup_mock_script(&root, "hops").await;
    let config_path = root.join("tests/config_hops.yaml");
    common::reset_metrics_file(&root, "hops").await;
    let cookbook_path = root.join("tests/cookbook_hops.yaml");
    let proxy_bin = llamesh_binary(&root);

    let config_content = format!(
        r#"
node_id: "test-node-hops"
listen_addr: "127.0.0.1:9201"
metrics_path: "./tests/metrics_hops.json"
max_vram_mb: 1048576
max_sysmem_mb: 1024
default_model: "mock-model:default"
max_hops: 5
model_defaults:
  max_concurrent_requests_per_instance: 2
  max_queue_size_per_model: 10
  max_instances_per_model: 2
  max_wait_in_queue_ms: 5000
llama_cpp_ports:
  ranges:
    - start: 13110
      end: 13119
llama_cpp:
  repo_url: ""
  repo_path: "."
  build_path: "."
  binary_path: "{}"
  branch: "master"
  build_args: []
  build_command_args: []
  auto_update_interval_seconds: 0
  enabled: false
cluster:
  enabled: false
  peers: []
  gossip_interval_seconds: 5
http:
  request_body_limit_bytes: 1048576
  idle_timeout_seconds: 60
"#,
        mock_script.display()
    );

    tokio::fs::write(&config_path, config_content)
        .await
        .unwrap();

    let cookbook_content = r#"
models:
  - name: "mock-model"
    description: "Mock model for testing"
    profiles:
      - id: "default"
        model_path: "./models/mock.gguf"
        idle_timeout_seconds: 5
        max_instances: 1
        llama_server_args: ""
"#;
    tokio::fs::write(&cookbook_path, cookbook_content)
        .await
        .unwrap();

    common::wait_for_bindable("127.0.0.1:9201").await;
    let mut proxy_process = tokio::process::Command::new(&proxy_bin)
        .arg("--config")
        .arg(&config_path)
        .arg("--cookbook")
        .arg(&cookbook_path)
        .kill_on_drop(true)
        .spawn()
        .expect("Failed to start proxy");

    assert!(
        wait_for_ready(&mut proxy_process, "http://127.0.0.1:9201").await,
        "Proxy failed to become ready"
    );

    let client = reqwest::Client::new();

    // Test 1: Malformed hop header (non-integer) should return 400
    let body = serde_json::json!({
        "model": "mock-model:default",
        "messages": [{"role": "user", "content": "Hi"}]
    });
    let resp = client
        .post("http://127.0.0.1:9201/v1/chat/completions")
        .header("x-llama-mesh-hops", "invalid")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::BAD_REQUEST,
        "Malformed hop header should return 400"
    );

    // Test 2: Hop count exceeding max_hops should return 400
    let resp = client
        .post("http://127.0.0.1:9201/v1/chat/completions")
        .header("x-llama-mesh-hops", "10")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::BAD_REQUEST,
        "Hop count exceeding max_hops should return 400"
    );

    // Test 3: Valid hop count (0) should work
    let resp = client
        .post("http://127.0.0.1:9201/v1/chat/completions")
        .header("x-llama-mesh-hops", "0")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "Valid hop count should return 200"
    );

    // Test 4: No hop header should work (defaults to 0)
    let resp = client
        .post("http://127.0.0.1:9201/v1/chat/completions")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "No hop header should work (defaults to 0)"
    );

    graceful_stop(&mut proxy_process).await;
    cleanup_procs("mock_server_hops.sh").await;
    let _ = tokio::fs::remove_file(mock_script).await;
    let _ = tokio::fs::remove_file(config_path).await;
    let _ = tokio::fs::remove_file(cookbook_path).await;
}
