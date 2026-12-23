#![allow(dead_code)]

pub mod cancellation;

use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::time::sleep;

pub fn llamesh_binary(root: &Path) -> PathBuf {
    if let Some(path) = std::env::var_os("CARGO_BIN_EXE_llamesh") {
        return PathBuf::from(path);
    }

    let debug_bin = root.join("target/debug/llamesh");
    if debug_bin.exists() {
        debug_bin
    } else {
        root.join("target/release/llamesh")
    }
}

pub async fn setup_mock_script(root: &Path, suffix: &str) -> PathBuf {
    setup_mock_script_with_env(root, suffix, &[]).await
}

/// Like [`setup_mock_script`], with the given environment variables (the mock
/// server's `MOCK_*` test hooks) exported to the mock server.
pub async fn setup_mock_script_with_env(
    root: &Path,
    suffix: &str,
    env: &[(&str, &str)],
) -> PathBuf {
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
    let exports: String = env
        .iter()
        .map(|(name, value)| format!("export {name}={value}\n"))
        .collect();
    let script_content = format!(
        r#"#!/bin/bash
{exports}BIN="{}"
"$BIN" "$@" &
PID=$!
trap "kill $PID" EXIT TERM INT
wait $PID
"#,
        mock_bin.display()
    );
    tokio::fs::write(&mock_script, script_content)
        .await
        .unwrap();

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

pub async fn cleanup_procs(pattern: &str) {
    let output = tokio::process::Command::new("pkill")
        .arg("-f")
        .arg(pattern)
        .output()
        .await
        .expect("failed to run pkill");
    // Exit 1 with no diagnostics is the normal case: no stale process.
    assert!(
        output.status.success() || (output.status.code() == Some(1) && output.stderr.is_empty()),
        "pkill {pattern}: {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

pub async fn cleanup_by_port_range_pattern(port_pattern: &str) {
    // Kill mock_llama_server processes that match the port pattern
    // e.g. port_pattern = "1300[0-9]"
    // match "--port 1300[0-9]"
    let full_pattern = format!("mock_llama_server.*--port {port_pattern}");
    cleanup_procs(&full_pattern).await;
}

pub async fn graceful_stop(child: &mut tokio::process::Child) {
    if let Some(pid) = child.id() {
        let _ = tokio::process::Command::new("kill")
            .arg(pid.to_string())
            .output()
            .await;

        // Wait for it to exit
        if (tokio::time::timeout(Duration::from_secs(5), child.wait()).await).is_err() {
            let _ = child.kill().await;
        }
    }
}

/// Dedicated per-node metrics file for a test, with leftovers from previous
/// runs removed so persisted counters can't leak into metric assertions.
/// Each spawned node's config must point `metrics_path` at the returned path
/// (`./tests/metrics_<suffix>.json`): a unique file per node keeps test nodes
/// from overwriting each other's snapshots — or the snapshot of a production
/// node running from the same checkout, which is what the default
/// `./node-metrics.json` would hit.
pub async fn reset_metrics_file(root: &Path, suffix: &str) -> PathBuf {
    let path = root.join(format!("tests/metrics_{suffix}.json"));
    let _ = tokio::fs::remove_file(&path).await;
    let _ = tokio::fs::remove_file(path.with_extension("tmp")).await;
    path
}

/// Sending a termination signal does not mean the old listener has closed.
pub async fn wait_for_bindable(addr: &str) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match tokio::net::TcpListener::bind(addr).await {
                Ok(_) => return,
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                    sleep(Duration::from_millis(50)).await;
                }
                Err(e) => panic!("cannot bind {addr}: {e}"),
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("test address {addr} still occupied after cleanup"));
}

pub async fn wait_for_ready(child: &mut tokio::process::Child, base_url: &str) -> bool {
    let mut running = || match child.try_wait().expect("check proxy status") {
        Some(status) => {
            eprintln!("proxy for {base_url} exited during startup: {status}");
            false
        }
        None => true,
    };
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(1))
        .build()
        .unwrap();

    for _ in 0..60 {
        if !running() {
            return false;
        }
        if let Ok(resp) = client.get(format!("{base_url}/healthz")).send().await {
            if resp.status().is_success() {
                return running();
            }
        }
        sleep(Duration::from_millis(500)).await;
    }
    false
}

// =============================================================================
// Test fixtures helpers
// =============================================================================

/// Configuration parameters for test config generation
pub struct TestConfigParams<'a> {
    pub node_id: &'a str,
    pub listen_addr: &'a str,
    pub port_start: u16,
    pub port_end: u16,
    pub mock_binary: &'a Path,
    pub default_model: &'a str,
}

/// Load config template and substitute placeholders
#[allow(dead_code)]
pub async fn load_config_from_template(params: &TestConfigParams<'_>) -> String {
    let template = tokio::fs::read_to_string("tests/fixtures/config_template.yaml")
        .await
        .expect("Failed to read config template");

    template
        .replace("{{NODE_ID}}", params.node_id)
        .replace("{{LISTEN_ADDR}}", params.listen_addr)
        .replace("{{PORT_START}}", &params.port_start.to_string())
        .replace("{{PORT_END}}", &params.port_end.to_string())
        .replace("{{MOCK_BINARY}}", &params.mock_binary.display().to_string())
        .replace("{{DEFAULT_MODEL}}", params.default_model)
}

/// Load a cookbook fixture by name (without .yaml extension)
#[allow(dead_code)]
pub async fn load_cookbook_fixture(name: &str) -> String {
    tokio::fs::read_to_string(format!("tests/fixtures/{name}.yaml"))
        .await
        .unwrap_or_else(|_| panic!("Failed to read cookbook fixture: {name}"))
}

/// Find an available port in the given range
#[allow(dead_code)]
pub async fn find_available_port(start: u16, end: u16) -> Option<u16> {
    for port in start..=end {
        if tokio::net::TcpListener::bind(("127.0.0.1", port))
            .await
            .is_ok()
        {
            return Some(port);
        }
    }
    None
}
