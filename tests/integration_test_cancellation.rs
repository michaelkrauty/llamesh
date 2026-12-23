//! A client disconnect while the proxy buffers a local response must release
//! both the node's request slot and the instance's idle-eviction guard.

use reqwest::StatusCode;
use std::path::Path;
use std::time::Duration;

mod common;
use common::cancellation::{metrics, wait_for_body_stall, wait_for_metrics};
use common::{
    cleanup_by_port_range_pattern, cleanup_procs, graceful_stop, llamesh_binary, wait_for_ready,
};

const LISTEN_ADDR: &str = "127.0.0.1:9220";
const BASE_URL: &str = "http://127.0.0.1:9220";
const NODE_ID: &str = "test-cancellation";

fn config_yaml(mock_script: &Path) -> String {
    format!(
        r#"
node_id: "{NODE_ID}"
listen_addr: "{LISTEN_ADDR}"
metrics_path: "./tests/metrics_cancellation.json"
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
    - start: 13150
      end: 13159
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
    )
}

const COOKBOOK: &str = r#"
models:
  - name: "mock-model"
    enabled: true
    profiles:
      - id: "default"
        model_path: "./models/mock.gguf"
        idle_timeout_seconds: 2
        max_instances: 1
        llama_server_args: ""
"#;

#[tokio::test]
async fn cancelled_request_does_not_leak_in_flight_counter() {
    cleanup_procs("mock_server_cancellation.sh").await;
    cleanup_procs("config_cancellation.yaml").await;
    cleanup_by_port_range_pattern("1315[0-9]").await;

    let root = std::env::current_dir().unwrap();
    let marker_dir = tempfile::tempdir().unwrap();
    let marker = marker_dir.path().join("body-stalled");
    let mock_script = common::setup_mock_script_with_env(
        &root,
        "cancellation",
        &[("MOCK_SLOW_BODY_MS", "60000")],
    )
    .await;
    let config_path = root.join("tests/config_cancellation.yaml");
    common::reset_metrics_file(&root, "cancellation").await;
    let cookbook_path = root.join("tests/cookbook_cancellation.yaml");
    let proxy_bin = llamesh_binary(&root);

    tokio::fs::write(&config_path, config_yaml(&mock_script))
        .await
        .unwrap();
    tokio::fs::write(&cookbook_path, COOKBOOK).await.unwrap();

    common::wait_for_bindable(LISTEN_ADDR).await;
    let mut proxy_process = tokio::process::Command::new(&proxy_bin)
        .arg("--config")
        .arg(&config_path)
        .arg("--cookbook")
        .arg(&cookbook_path)
        .env("MOCK_SLOW_BODY_MARKER", &marker)
        .kill_on_drop(true)
        .spawn()
        .expect("failed to start proxy");

    assert!(
        wait_for_ready(&mut proxy_process, BASE_URL).await,
        "proxy failed to become ready"
    );

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap();

    // Only non-streaming requests stall, so warm up with a complete stream.
    let mut body = serde_json::json!({
        "model": "mock-model:default",
        "stream": true,
        "messages": [{"role": "user", "content": "hi"}],
    });
    let resp = client
        .post(format!("{BASE_URL}/v1/chat/completions"))
        .json(&body)
        .send()
        .await
        .expect("warmup request failed");
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "warmup request should succeed"
    );
    assert!(resp.text().await.unwrap().contains("[DONE]"));
    let before = wait_for_metrics(&client, BASE_URL, Duration::from_secs(5), |m| {
        m.current_requests == 0 && m.node_resources.active_instances == 1
    })
    .await;

    body["stream"] = false.into();
    let request = tokio::spawn(
        client
            .post(format!("{BASE_URL}/v1/chat/completions"))
            .json(&body)
            .send(),
    );
    wait_for_body_stall(&marker).await;
    assert_eq!(metrics(&client, BASE_URL).await.current_requests, 1);
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());

    // The mock cannot finish naturally for 60s. Check cancellation separately
    // from idle eviction, which also depends on the instance-level counter.
    wait_for_metrics(&client, BASE_URL, Duration::from_secs(8), |m| {
        m.requests_abandoned_total == before.requests_abandoned_total + 1 && m.current_requests == 0
    })
    .await;
    wait_for_metrics(&client, BASE_URL, Duration::from_secs(25), |m| {
        m.node_resources.active_instances == 0
    })
    .await;

    graceful_stop(&mut proxy_process).await;
    cleanup_procs("mock_server_cancellation.sh").await;
    cleanup_by_port_range_pattern("1315[0-9]").await;
    let _ = tokio::fs::remove_file(mock_script).await;
    let _ = tokio::fs::remove_file(config_path).await;
    let _ = tokio::fs::remove_file(cookbook_path).await;
}
