//! Verify that a forwarding node releases its request slot on client
//! cancellation before the peer response head, and on stream inactivity.

use reqwest::StatusCode;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::time::sleep;

mod common;
use common::cancellation::{metrics, wait_for_body_stall, wait_for_metrics};
use common::{
    cleanup_by_port_range_pattern, cleanup_procs, graceful_stop, llamesh_binary, wait_for_ready,
};

const NODE_A_ADDR: &str = "127.0.0.1:9230";
const NODE_B_ADDR: &str = "127.0.0.1:9231";
const NODE_A_URL: &str = "http://127.0.0.1:9230";
const NODE_B_URL: &str = "http://127.0.0.1:9231";
const NODE_A_INACT_ADDR: &str = "127.0.0.1:9234";
const NODE_B_INACT_ADDR: &str = "127.0.0.1:9235";
const NODE_A_INACT_URL: &str = "http://127.0.0.1:9234";
const NODE_B_INACT_URL: &str = "http://127.0.0.1:9235";

fn config_node(
    node_id: &str,
    listen: &str,
    peer: &str,
    port_start: u16,
    port_end: u16,
    mock_script: &Path,
) -> String {
    format!(
        r#"
node_id: "{node_id}"
listen_addr: "{listen}"
metrics_path: "./tests/metrics_{node_id}.json"
public_url: "http://{listen}"
max_vram_mb: 1048576
max_sysmem_mb: 1024
default_model: "peer-model:default"
model_defaults:
  max_concurrent_requests_per_instance: 2
  max_queue_size_per_model: 10
  max_instances_per_model: 2
  max_wait_in_queue_ms: 5000
llama_cpp_ports:
  ranges:
    - start: {port_start}
      end: {port_end}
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
  peers: ["{peer}"]
  gossip_interval_seconds: 1
http:
  request_body_limit_bytes: 1048576
  idle_timeout_seconds: 60
"#,
        mock_script.display(),
    )
}

const COOKBOOK_A: &str = r#"
models:
  - name: "peer-model"
    enabled: true
    profiles:
      - id: "default"
        model_path: "./models/mock.gguf"
        idle_timeout_seconds: 60
        max_instances: 1
        llama_server_args: ""
"#;

// Node B does not know about peer-model; B must forward to A.
const COOKBOOK_B: &str = r#"
models:
  - name: "other-model"
    enabled: true
    profiles:
      - id: "default"
        model_path: "./models/other.gguf"
        idle_timeout_seconds: 60
        max_instances: 1
        llama_server_args: ""
"#;

/// Mock-server wrapper that streams the first SSE chunk promptly, then pauses
/// `stream_delay_ms` before the rest — stalling a *streaming* response so a
/// forwarding node's per-chunk inactivity bound can fire mid-stream.
async fn setup_slow_stream_mock_script(root: &Path, suffix: &str, stream_delay_ms: u64) -> PathBuf {
    let mock_script = root.join(format!("tests/mock_server_{suffix}.sh"));
    let mock_bin = std::env::var_os("CARGO_BIN_EXE_mock_llama_server")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let debug_bin = root.join("target/debug/mock_llama_server");
            if debug_bin.exists() {
                debug_bin
            } else {
                root.join("target/release/mock_llama_server")
            }
        });
    let script = format!(
        r#"#!/bin/bash
export MOCK_SLOW_STREAM_MS={stream_delay_ms}
BIN="{}"
"$BIN" "$@" &
PID=$!
trap "kill $PID" EXIT TERM INT
wait $PID
"#,
        mock_bin.display()
    );
    tokio::fs::write(&mock_script, script).await.unwrap();
    use std::os::unix::fs::PermissionsExt;
    let mut perms = tokio::fs::metadata(&mock_script)
        .await
        .unwrap()
        .permissions();
    perms.set_mode(0o755);
    tokio::fs::set_permissions(&mock_script, perms)
        .await
        .unwrap();
    mock_script
}

async fn current_requests(client: &reqwest::Client, base_url: &str) -> u64 {
    metrics(client, base_url).await.current_requests
}

async fn wait_for_current_requests(
    client: &reqwest::Client,
    base_url: &str,
    expected: u64,
    timeout: Duration,
) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if current_requests(client, base_url).await == expected {
            return true;
        }
        sleep(Duration::from_millis(100)).await;
    }
    false
}

async fn wait_for_peer_discovery(
    client: &reqwest::Client,
    base_url: &str,
    peer_node_id: &str,
    timeout: Duration,
) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if let Ok(resp) = client.get(format!("{base_url}/cluster/nodes")).send().await {
            if let Ok(json) = resp.json::<serde_json::Value>().await {
                if json["nodes"][peer_node_id]["ready"]
                    .as_bool()
                    .unwrap_or(false)
                {
                    return true;
                }
            }
        }
        sleep(Duration::from_millis(200)).await;
    }
    false
}

#[tokio::test]
async fn cancelled_peer_forward_before_response_head_releases_slots() {
    cleanup_procs("mock_server_peer_fwd_cancel.sh").await;
    cleanup_procs("config_peer_fwd_cancel").await;
    cleanup_by_port_range_pattern("1312[0-9]").await;

    let root = std::env::current_dir().unwrap();
    let marker_dir = tempfile::tempdir().unwrap();
    let marker = marker_dir.path().join("body-stalled");
    let mock_script = common::setup_mock_script_with_env(
        &root,
        "peer_fwd_cancel",
        &[("MOCK_SLOW_BODY_MS", "60000")],
    )
    .await;

    let config_a_path = root.join("tests/config_peer_fwd_cancel_a.yaml");
    common::reset_metrics_file(&root, "node-a-cancel").await;
    common::reset_metrics_file(&root, "node-b-cancel").await;
    let cookbook_a_path = root.join("tests/cookbook_peer_fwd_cancel_a.yaml");
    let config_b_path = root.join("tests/config_peer_fwd_cancel_b.yaml");
    let cookbook_b_path = root.join("tests/cookbook_peer_fwd_cancel_b.yaml");

    let proxy_bin = llamesh_binary(&root);

    tokio::fs::write(
        &config_a_path,
        config_node(
            "node-a-cancel",
            NODE_A_ADDR,
            NODE_B_URL,
            13120,
            13124,
            &mock_script,
        ),
    )
    .await
    .unwrap();
    tokio::fs::write(&cookbook_a_path, COOKBOOK_A)
        .await
        .unwrap();
    tokio::fs::write(
        &config_b_path,
        config_node(
            "node-b-cancel",
            NODE_B_ADDR,
            NODE_A_URL,
            13125,
            13129,
            &mock_script,
        ),
    )
    .await
    .unwrap();
    tokio::fs::write(&cookbook_b_path, COOKBOOK_B)
        .await
        .unwrap();

    common::wait_for_bindable(NODE_A_ADDR).await;
    let mut proxy_a = tokio::process::Command::new(&proxy_bin)
        .arg("--config")
        .arg(&config_a_path)
        .arg("--cookbook")
        .arg(&cookbook_a_path)
        .env("MOCK_SLOW_BODY_MARKER", &marker)
        .kill_on_drop(true)
        .spawn()
        .expect("failed to start proxy A");
    common::wait_for_bindable(NODE_B_ADDR).await;
    let mut proxy_b = tokio::process::Command::new(&proxy_bin)
        .arg("--config")
        .arg(&config_b_path)
        .arg("--cookbook")
        .arg(&cookbook_b_path)
        .kill_on_drop(true)
        .spawn()
        .expect("failed to start proxy B");

    assert!(
        wait_for_ready(&mut proxy_a, NODE_A_URL).await,
        "node A failed to ready"
    );
    assert!(
        wait_for_ready(&mut proxy_b, NODE_B_URL).await,
        "node B failed to ready"
    );

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap();

    // Wait for gossip to propagate A's identity to B.
    assert!(
        wait_for_peer_discovery(
            &client,
            NODE_B_URL,
            "node-a-cancel",
            Duration::from_secs(15)
        )
        .await,
        "node B should discover node A within 15s"
    );

    let before_a = metrics(&client, NODE_A_URL).await;
    let before_b = metrics(&client, NODE_B_URL).await;
    assert_eq!(before_a.current_requests, 0);
    assert_eq!(before_b.current_requests, 0);

    // A buffers the entire non-streaming backend body before sending its
    // response head to B. Keep A stalled for 60s, well beyond both deadlines.
    let body = serde_json::json!({
        "model": "peer-model:default",
        "messages": [{"role": "user", "content": "hi"}],
    });
    let request = tokio::spawn(
        client
            .post(format!("{NODE_B_URL}/v1/chat/completions"))
            .json(&body)
            .send(),
    );
    wait_for_body_stall(&marker).await;
    assert_eq!(current_requests(&client, NODE_A_URL).await, 1);
    assert_eq!(current_requests(&client, NODE_B_URL).await, 1);
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());

    // Allow a separate disconnect poll on A once B drops the peer connection.
    for (url, before) in [(NODE_B_URL, before_b), (NODE_A_URL, before_a)] {
        wait_for_metrics(&client, url, Duration::from_secs(8), |m| {
            m.requests_abandoned_total == before.requests_abandoned_total + 1
                && m.current_requests == 0
        })
        .await;
    }

    graceful_stop(&mut proxy_a).await;
    graceful_stop(&mut proxy_b).await;
    cleanup_procs("mock_server_peer_fwd_cancel.sh").await;
    cleanup_by_port_range_pattern("1312[0-9]").await;
    let _ = tokio::fs::remove_file(mock_script).await;
    let _ = tokio::fs::remove_file(config_a_path).await;
    let _ = tokio::fs::remove_file(cookbook_a_path).await;
    let _ = tokio::fs::remove_file(config_b_path).await;
    let _ = tokio::fs::remove_file(cookbook_b_path).await;
}

/// A peer that goes silent mid-stream while serving a forwarded `stream: true`
/// request must not pin either node's in-flight slot forever. With
/// `upstream_read_timeout_ms` set on Node B, each Noise peer-response body
/// chunk is read under a per-chunk inactivity timeout, so a peer (Node A) that
/// stalls partway through the streamed body is aborted and B's slot is
/// released without the client cancelling. Once B closes the Noise connection,
/// A's persistent disconnect watcher on the Noise response stream detects the
/// closed socket and drops the streaming body, releasing A's slot as well —
/// well before the stall would otherwise end.
#[tokio::test]
async fn streaming_peer_forward_body_inactivity_timeout_releases_slot() {
    cleanup_procs("mock_server_peer_fwd_body_inact.sh").await;
    cleanup_procs("config_peer_fwd_body_inact").await;
    cleanup_by_port_range_pattern("1314[0-9]").await;

    let root = std::env::current_dir().unwrap();
    // Node A's mock streams the first SSE chunk promptly, then stalls for 15s
    // before the rest. B's 1500ms inactivity bound must fire in that gap, far
    // short of the 15s stall, and A's Noise disconnect watcher (5s poll) must
    // release A's slot well before the 15s stall finishes too.
    let mock_script = setup_slow_stream_mock_script(&root, "peer_fwd_body_inact", 15000).await;

    let config_a_path = root.join("tests/config_peer_fwd_body_inact_a.yaml");
    common::reset_metrics_file(&root, "node-a-inact").await;
    common::reset_metrics_file(&root, "node-b-inact").await;
    let cookbook_a_path = root.join("tests/cookbook_peer_fwd_body_inact_a.yaml");
    let config_b_path = root.join("tests/config_peer_fwd_body_inact_b.yaml");
    let cookbook_b_path = root.join("tests/cookbook_peer_fwd_body_inact_b.yaml");

    let proxy_bin = llamesh_binary(&root);

    tokio::fs::write(
        &config_a_path,
        config_node(
            "node-a-inact",
            NODE_A_INACT_ADDR,
            NODE_B_INACT_URL,
            13140,
            13144,
            &mock_script,
        ),
    )
    .await
    .unwrap();
    tokio::fs::write(&cookbook_a_path, COOKBOOK_A)
        .await
        .unwrap();
    // Node B bounds peer-response inactivity at 1500ms (default is 0/disabled).
    tokio::fs::write(
        &config_b_path,
        format!(
            "{}\nupstream_read_timeout_ms: 1500\n",
            config_node(
                "node-b-inact",
                NODE_B_INACT_ADDR,
                NODE_A_INACT_URL,
                13145,
                13149,
                &mock_script,
            ),
        ),
    )
    .await
    .unwrap();
    tokio::fs::write(&cookbook_b_path, COOKBOOK_B)
        .await
        .unwrap();

    common::wait_for_bindable(NODE_A_INACT_ADDR).await;
    let mut proxy_a = tokio::process::Command::new(&proxy_bin)
        .arg("--config")
        .arg(&config_a_path)
        .arg("--cookbook")
        .arg(&cookbook_a_path)
        .kill_on_drop(true)
        .spawn()
        .expect("failed to start proxy A");
    common::wait_for_bindable(NODE_B_INACT_ADDR).await;
    let mut proxy_b = tokio::process::Command::new(&proxy_bin)
        .arg("--config")
        .arg(&config_b_path)
        .arg("--cookbook")
        .arg(&cookbook_b_path)
        .kill_on_drop(true)
        .spawn()
        .expect("failed to start proxy B");

    assert!(
        wait_for_ready(&mut proxy_a, NODE_A_INACT_URL).await,
        "node A failed to ready"
    );
    assert!(
        wait_for_ready(&mut proxy_b, NODE_B_INACT_URL).await,
        "node B failed to ready"
    );

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap();

    assert!(
        wait_for_peer_discovery(
            &client,
            NODE_B_INACT_URL,
            "node-a-inact",
            Duration::from_secs(15)
        )
        .await,
        "node B should discover node A within 15s"
    );

    // `stream: true` so B surfaces the response and streams the peer body to
    // the client (the path the inactivity bound covers) rather than buffering.
    let body = serde_json::json!({
        "model": "peer-model:default",
        "messages": [{"role": "user", "content": "hi"}],
        "stream": true,
    });

    // Long client timeout (30s): the client never cancels, so only B's own
    // inactivity bound can release the slot. B forwards to A and streams the
    // head + first body chunk to the client, then A stalls 15s. B must abort the
    // stalled body read at ~1.5s, ending the client stream, rather than holding
    // the stream open until the mock resumes at 15s.
    let mut resp = client
        .post(format!("{NODE_B_INACT_URL}/v1/chat/completions"))
        .json(&body)
        .send()
        .await
        .expect("forwarding request should return response headers");
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "streaming request should succeed with 200 OK before stalling"
    );
    let first_chunk = resp
        .chunk()
        .await
        .expect("first streamed chunk should arrive cleanly")
        .expect("stream should yield at least one chunk before stalling");
    assert!(
        !first_chunk.is_empty(),
        "first streamed chunk should contain data"
    );

    // The mock has now entered its 15s stall after emitting the first chunk.
    let stall_started = std::time::Instant::now();
    let read_result = loop {
        match resp.chunk().await {
            Ok(Some(_)) => continue,
            Ok(None) => break Ok(()),
            Err(e) => break Err(e),
        }
    };
    let elapsed = stall_started.elapsed();

    assert!(
        elapsed < Duration::from_secs(6),
        "B should abort the stalled peer stream well before the 15s stall ends; took {elapsed:?}"
    );
    assert!(
        read_result.is_err(),
        "the streamed body should be aborted by B's inactivity bound, not completed"
    );

    // Both nodes must release their slots under a shared deadline well before
    // the 15s stall would end (~1.5s for B's inactivity timeout + <=5s for A's
    // Noise disconnect poll, leaving comfortable margin under 11s).
    let shared_deadline = stall_started + Duration::from_secs(11);
    let remaining_for_b = shared_deadline.saturating_duration_since(std::time::Instant::now());
    assert!(
        wait_for_current_requests(&client, NODE_B_INACT_URL, 0, remaining_for_b).await,
        "node B's current_requests should return to 0 before the 15s stall ends; \
         observed {}",
        current_requests(&client, NODE_B_INACT_URL).await
    );
    let remaining_for_a = shared_deadline.saturating_duration_since(std::time::Instant::now());
    assert!(
        wait_for_current_requests(&client, NODE_A_INACT_URL, 0, remaining_for_a).await,
        "node A's current_requests should return to 0 before the 15s stall ends after B disconnects; \
         observed {}",
        current_requests(&client, NODE_A_INACT_URL).await
    );

    graceful_stop(&mut proxy_a).await;
    graceful_stop(&mut proxy_b).await;
    cleanup_procs("mock_server_peer_fwd_body_inact.sh").await;
    cleanup_by_port_range_pattern("1314[0-9]").await;
    let _ = tokio::fs::remove_file(mock_script).await;
    let _ = tokio::fs::remove_file(config_a_path).await;
    let _ = tokio::fs::remove_file(cookbook_a_path).await;
    let _ = tokio::fs::remove_file(config_b_path).await;
    let _ = tokio::fs::remove_file(cookbook_b_path).await;
}
