use std::path::Path;
use std::time::Duration;
use tokio::time::{sleep, timeout};

#[derive(Debug, serde::Deserialize)]
pub struct Metrics {
    pub current_requests: u64,
    pub requests_abandoned_total: u64,
    pub node_resources: Resources,
}

#[derive(Debug, serde::Deserialize)]
pub struct Resources {
    pub active_instances: u64,
}

pub async fn metrics(client: &reqwest::Client, base_url: &str) -> Metrics {
    let response = client
        .get(format!("{base_url}/metrics/json"))
        .send()
        .await
        .expect("fetch metrics");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    response.json().await.expect("invalid metrics snapshot")
}

pub async fn wait_for_metrics(
    client: &reqwest::Client,
    base_url: &str,
    within: Duration,
    expected: impl Fn(&Metrics) -> bool,
) -> Metrics {
    let mut last = None;
    timeout(within, async {
        loop {
            let snapshot = metrics(client, base_url).await;
            if expected(&snapshot) {
                return snapshot;
            }
            last = Some(snapshot);
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("metrics at {base_url} did not converge in {within:?}: {last:?}"))
}

/// Wait until the backend yields part of the JSON body and stalls. The
/// non-streaming proxy must still be buffering it, not answering the client.
pub async fn wait_for_body_stall(marker: &Path) {
    timeout(Duration::from_secs(10), async {
        while !marker.try_exists().unwrap() {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("mock did not reach the body stall");
}
