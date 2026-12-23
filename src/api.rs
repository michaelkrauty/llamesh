use crate::cluster;
use crate::config::NodeConfig;
use crate::connection::ConnectionHandle;
use crate::health;
use crate::metrics;
use crate::node_state::{NodeState, PeerState};
use crate::protocol_detect::{self, DetectedProtocol};
use crate::router;
use crate::security::{self, PeerIdentity};
use axum::body::Body;
use axum::http::HeaderName;
use axum::http::Request;
use axum::{
    extract::{ConnectInfo, DefaultBodyLimit, FromRequest, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, post},
    Extension, Json, Router,
};
use http_body_util::BodyExt;
use hyper_util::rt::{TokioExecutor, TokioTimer};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::os::unix::io::AsRawFd;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::signal;
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tower::Service;
use tracing::{Instrument, Span};

// ... [Handlers remain unchanged, skipped for brevity] ...
async fn metrics_handler(
    State(state): State<Arc<NodeState>>,
    headers: HeaderMap,
) -> Result<String, (StatusCode, Json<serde_json::Value>)> {
    check_auth(&state, &headers)?;
    let _ = state.calculate_resource_snapshot().await;
    state
        .metrics
        .set_queue_length(state.total_queue_length().await);
    let llama_cpp_version = state.build_manager.get_version().await;
    let mut rendered = metrics::render_prometheus_with_circuit_breaker(
        &state.metrics,
        Some(&state.circuit_breaker),
        &llama_cpp_version,
        state.started_at_unix,
    )
    .await;
    rendered.push_str(&state.upstreams.render_prometheus());
    Ok(rendered)
}

/// Build the `/version` response body. The proxy `version` is always present;
/// `llama_cpp_version` (the commit the node is running) is included only when
/// the caller is authorized — it is omitted otherwise. When present it is
/// `"unknown"` until the startup build records the running commit (the same
/// value reported by the `proxy_build_info` metric and `/cluster/nodes`).
fn version_payload(proxy_version: &str, llama_cpp_version: Option<&str>) -> serde_json::Value {
    let mut payload = serde_json::json!({ "version": proxy_version });
    if let Some(version) = llama_cpp_version {
        payload["llama_cpp_version"] = serde_json::Value::String(version.to_string());
    }
    payload
}

async fn version_handler(
    State(state): State<Arc<NodeState>>,
    headers: HeaderMap,
) -> Json<serde_json::Value> {
    // The proxy version is always public — this endpoint is unauthenticated,
    // like /healthz and /readyz. The llama.cpp commit is an operational build
    // detail otherwise exposed only by the authenticated /metrics and
    // /cluster/nodes endpoints, so include it only when the caller is
    // authorized, rather than widening what auth was configured to hide. With
    // auth disabled, check_api_key_auth returns Ok and the field is included.
    let authorized = security::check_api_key_auth(state.config.auth.as_ref(), &headers).is_ok();
    let llama_cpp_version = if authorized {
        Some(state.build_manager.get_version().await)
    } else {
        None
    };
    Json(version_payload(
        env!("CARGO_PKG_VERSION"),
        llama_cpp_version.as_deref(),
    ))
}

fn check_auth(
    state: &NodeState,
    headers: &HeaderMap,
) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    security::check_api_key_auth(state.config.auth.as_ref(), headers).map_err(|_| {
        (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({
                "error": {
                    "message": "Unauthorized",
                    "type": "authentication_error",
                    "param": null,
                    "code": null
                }
            })),
        )
    })
}

/// JSON extraction with the configured body-read deadline, separate from any
/// subsequent handler work (such as loading a model during prewarm).
pub(crate) struct TimedJson<T>(pub T);

#[axum::async_trait]
impl<T: serde::de::DeserializeOwned> FromRequest<Arc<NodeState>> for TimedJson<T> {
    type Rejection = axum::response::Response;

    async fn from_request(
        req: Request<Body>,
        state: &Arc<NodeState>,
    ) -> Result<Self, Self::Rejection> {
        match timeout(
            Duration::from_millis(state.config.http.body_read_timeout_ms),
            Json::<T>::from_request(req, state),
        )
        .await
        {
            Ok(result) => result
                .map(|Json(value)| Self(value))
                .map_err(IntoResponse::into_response),
            Err(_) => Err(
                crate::errors::AppError::request_timeout("Request body read timed out")
                    .into_response(),
            ),
        }
    }
}

/// Waits for SIGINT/SIGTERM, sets draining=true, notifies waiters, then returns.
#[cfg(unix)]
async fn wait_for_shutdown_signal(state: Arc<NodeState>) -> Option<signal::unix::Signal> {
    let terminate_stream = match signal::unix::signal(signal::unix::SignalKind::terminate()) {
        Ok(mut stream) => {
            tokio::select! {
                _ = signal::ctrl_c() => {},
                _ = stream.recv() => {},
            }
            Some(stream)
        }
        Err(e) => {
            tracing::warn!(
                "Failed to install SIGTERM handler: {}, using ctrl_c only",
                e
            );
            let _ = signal::ctrl_c().await;
            None
        }
    };

    tracing::info!("Signal received, starting graceful shutdown");
    state.begin_shutdown_drain().await;
    // Gossip now, so peers learn this node is no longer ready and stop
    // routing to it, rather than at the next periodic round.
    state.gossip_trigger.notify_one();
    terminate_stream
}

#[cfg(not(unix))]
async fn wait_for_shutdown_signal(state: Arc<NodeState>) {
    if let Err(e) = signal::ctrl_c().await {
        tracing::error!("Failed to install Ctrl+C handler: {}", e);
        // Fall through - shutdown will happen via other means
    }

    tracing::info!("Signal received, starting graceful shutdown");
    state.begin_shutdown_drain().await;
    // Gossip now, so peers learn this node is no longer ready and stop
    // routing to it, rather than at the next periodic round.
    state.gossip_trigger.notify_one();
}

/// Spawns a background task that force-kills child instances and exits non-zero
/// on a second shutdown signal.
fn spawn_force_exit_listener(
    state: Arc<NodeState>,
    #[cfg(unix)] terminate_stream: Option<signal::unix::Signal>,
) {
    let span = Span::current();
    tokio::spawn(
        async move {
            let exit_code = {
                #[cfg(unix)]
                {
                    let stream = match terminate_stream {
                        Some(stream) => Some(stream),
                        None => match signal::unix::signal(signal::unix::SignalKind::terminate()) {
                            Ok(stream) => Some(stream),
                            Err(e) => {
                                tracing::warn!(
                                    "Failed to install SIGTERM handler for force-exit: {}",
                                    e
                                );
                                None
                            }
                        },
                    };
                    match stream {
                        Some(mut terminate_stream) => {
                            tokio::select! {
                                res = signal::ctrl_c() => {
                                    if let Err(e) = res {
                                        tracing::error!(
                                            "Failed to install Ctrl+C handler for force-exit: {}",
                                            e
                                        );
                                        return;
                                    }
                                    130
                                }
                                res = terminate_stream.recv() => {
                                    if res.is_none() {
                                        return;
                                    }
                                    143
                                }
                            }
                        }
                        None => {
                            if let Err(e) = signal::ctrl_c().await {
                                tracing::error!(
                                    "Failed to install Ctrl+C handler for force-exit: {}",
                                    e
                                );
                                return;
                            }
                            130
                        }
                    }
                }

                #[cfg(not(unix))]
                {
                    if let Err(e) = signal::ctrl_c().await {
                        tracing::error!("Failed to install Ctrl+C handler for force-exit: {}", e);
                        return;
                    }
                    130
                }
            };

            tracing::warn!(
                exit_code,
                "Second signal received, force-killing instances and exiting"
            );
            // Publish forced exit before sending SIGKILL so normal shutdown in
            // main() cannot win the race and return exit code 0 after children die.
            state
                .forced_exit_code
                .store(exit_code, std::sync::atomic::Ordering::Release);
            let _ = tokio::time::timeout(Duration::from_secs(2), state.force_kill_all_instances())
                .await;
            std::process::exit(exit_code);
        }
        .instrument(span),
    );
}

async fn metrics_json_handler(
    State(state): State<Arc<NodeState>>,
    headers: HeaderMap,
) -> Result<Json<metrics::MetricsSnapshot>, (StatusCode, Json<serde_json::Value>)> {
    check_auth(&state, &headers)?;
    let _ = state.calculate_resource_snapshot().await;
    state
        .metrics
        .set_queue_length(state.total_queue_length().await);
    let version = state.build_manager.get_version().await;
    let build_status = state.build_manager.build_status();
    Ok(Json(
        state
            .metrics
            .snapshot(
                state.config.node_id.clone(),
                version,
                Some(build_status),
                state.started_at_unix,
            )
            .await,
    ))
}

async fn cluster_nodes_handler(
    State(state): State<Arc<NodeState>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    check_auth(&state, &headers)?;

    let peers = state.peers.read().await;
    let mut nodes: HashMap<String, PeerState> = peers
        .iter()
        .map(|(node_id, peer)| (node_id.clone(), peer.clone()))
        .collect();

    // Add self
    let self_node = state.get_self_peer_state().await;
    nodes.insert(self_node.node_id.clone(), self_node);

    Ok(Json(serde_json::json!({
        "nodes": nodes
    })))
}

async fn rebuild_llama_handler(
    State(state): State<Arc<NodeState>>,
    headers: HeaderMap,
) -> impl axum::response::IntoResponse {
    if let Err(e) = check_auth(&state, &headers) {
        return e.into_response();
    }
    if state.draining.load(std::sync::atomic::Ordering::Relaxed) {
        return crate::errors::AppError::node_draining(&state.config.node_id).into_response();
    }

    let build_status = state.build_manager.build_status();

    // Trigger rebuild in background if lock available
    if let Ok(permit) = state.rebuild_lock.clone().try_lock_owned() {
        tokio::spawn(async move {
            let _permit = permit;
            match state.build_manager.update_and_build().await {
                Ok(_) => tracing::info!("Manual rebuild completed successfully"),
                Err(e) => {
                    tracing::error!(event = "llama_build_failure", error = %e, "Manual rebuild failed")
                }
            }
        });

        (
            axum::http::StatusCode::ACCEPTED,
            Json(serde_json::json!({
                "status": "accepted",
                "message": "Rebuild triggered in background",
                "build_status": build_status
            })),
        )
            .into_response()
    } else {
        (
            axum::http::StatusCode::CONFLICT,
            Json(serde_json::json!({
                "status": "error",
                "message": "Rebuild already in progress",
                "build_status": build_status
            })),
        )
            .into_response()
    }
}

async fn prewarm_handler(
    State(state): State<Arc<NodeState>>,
    request: Request<Body>,
) -> impl axum::response::IntoResponse {
    if let Err(e) = check_auth(&state, request.headers()) {
        return e.into_response();
    }
    if state.draining.load(std::sync::atomic::Ordering::Relaxed) {
        return crate::errors::AppError::node_draining(&state.config.node_id).into_response();
    }
    let TimedJson(body) = match TimedJson::<serde_json::Value>::from_request(request, &state).await
    {
        Ok(body) => body,
        Err(response) => return response,
    };
    // Shutdown may begin while an admitted request is still sending its body.
    if state.draining.load(std::sync::atomic::Ordering::Relaxed) {
        return crate::errors::AppError::node_draining(&state.config.node_id).into_response();
    }

    let model_req = body.get("model").and_then(|v| v.as_str());

    if let Some(model_str) = model_req {
        let resolved_cookbook_version = state
            .cookbook_version
            .load(std::sync::atomic::Ordering::SeqCst);
        if let Some((model_name, profile)) = state.resolve_model(model_str).await {
            if profile.is_upstream_only() {
                return (
                    axum::http::StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({"status": "error", "message": "Model is served by an external upstream only; there is no instance to prewarm"})),
                )
                    .into_response();
            }
            match state
                .get_instance_for_model(
                    &model_name,
                    &profile,
                    false,
                    resolved_cookbook_version,
                    None,
                )
                .await
            {
                Ok(_) => {
                    return (
                        axum::http::StatusCode::OK,
                        Json(serde_json::json!({"status": "ok", "message": "Model prewarmed"})),
                    )
                        .into_response()
                }
                Err(e) => {
                    return (
                        axum::http::StatusCode::SERVICE_UNAVAILABLE,
                        Json(serde_json::json!({"status": "error", "message": e.to_string()})),
                    )
                        .into_response()
                }
            }
        }
        return (
            axum::http::StatusCode::NOT_FOUND,
            Json(serde_json::json!({"status": "error", "message": "Model not found"})),
        )
            .into_response();
    }
    (
        axum::http::StatusCode::BAD_REQUEST,
        Json(serde_json::json!({"status": "error", "message": "Missing model field"})),
    )
        .into_response()
}

struct TlsStreamWrapper {
    stream: tokio_rustls::server::TlsStream<tokio::net::TcpStream>,
    identity: PeerIdentity,
    remote_addr: std::net::SocketAddr,
}

impl axum::extract::connect_info::Connected<&TlsStreamWrapper> for PeerIdentity {
    fn connect_info(target: &TlsStreamWrapper) -> PeerIdentity {
        target.identity.clone()
    }
}

impl axum::extract::connect_info::Connected<&TlsStreamWrapper> for std::net::SocketAddr {
    fn connect_info(target: &TlsStreamWrapper) -> std::net::SocketAddr {
        target.remote_addr
    }
}

impl AsyncRead for TlsStreamWrapper {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for TlsStreamWrapper {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

pub async fn start_server(config: NodeConfig, node_state: NodeState) -> anyhow::Result<()> {
    let state = Arc::new(node_state);
    let addr_str = config.listen_addr.clone();
    let parent_span = Span::current();

    let app = Router::new()
        .route("/healthz", get(health::healthz))
        .route("/health", get(health::healthz)) // Alias for llama-server compatibility
        .route("/readyz", get(health::readyz))
        .route("/version", get(version_handler))
        .route("/metrics", get(metrics_handler))
        .route("/metrics/json", get(metrics_json_handler))
        .route("/cluster/nodes", get(cluster_nodes_handler))
        .route("/admin/rebuild-llama", post(rebuild_llama_handler))
        .route("/admin/prewarm", post(prewarm_handler))
        .route("/v1/chat/completions", post(router::route_request))
        .route("/v1/completions", post(router::route_request))
        .route("/v1/embeddings", post(router::route_request))
        .route("/v1/rerank", post(router::route_request))
        .route("/v1/reranking", post(router::route_request)) // Alias
        .route("/rerank", post(router::route_request)) // Alias
        .route("/v1/models", get(router::list_models))
        // Catch-all (`*model`) rather than a single segment so model ids that
        // contain `/` — which the cookbook permits — are retrievable, matching
        // exactly what `/v1/models` advertises.
        .route("/v1/models/*model", get(router::get_model))
        .route("/cluster/gossip", post(cluster::handle_gossip))
        .layer(DefaultBodyLimit::max(config.http.request_body_limit_bytes))
        .with_state(state.clone());

    let addr: SocketAddr = addr_str.parse()?;
    tracing::info!("Listening on {}", addr);

    // Prepare optional TLS acceptor
    let tls_acceptor =
        if let Some(tls_config) = config.server_tls.as_ref().filter(|tls| tls.enabled) {
            tracing::info!("TLS enabled for API connections");
            let rustls_config =
                security::load_server_config(tls_config, config.cluster_tls.as_ref()).await?;
            Some(TlsAcceptor::from(Arc::new(rustls_config)))
        } else {
            None
        };

    // Check if noise is enabled for cluster traffic
    let noise_enabled = config.cluster.enabled && config.cluster.noise.enabled;
    if noise_enabled {
        tracing::info!("Noise Protocol enabled for cluster connections (single-port multiplexing)");
    }

    let listener = tokio::net::TcpListener::bind(addr).await?;
    spawn_signal_listener(state.clone());

    // Unified accept loop with protocol detection
    loop {
        let accept_fut = listener.accept();
        let shutdown_fut = state.shutdown_notify.notified();
        // Subscribe before checking the persistent flag so shutdown cannot be
        // lost between loop iterations (notify_waiters does not retain a permit).
        if state.draining.load(std::sync::atomic::Ordering::Relaxed) {
            break;
        }

        let (tcp_stream, remote_addr) = tokio::select! {
            res = accept_fut => {
                match res {
                    Ok(v) => v,
                    Err(e) => {
                        tracing::warn!("Accept failed: {}", e);
                        // Back off briefly so persistent accept errors (e.g. EMFILE)
                        // cannot spin CPU and flood logs.
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                }
            }
            _ = shutdown_fut => {
                tracing::info!("Shutdown signal received in accept loop");
                break;
            }
        };

        if state.draining.load(std::sync::atomic::Ordering::Relaxed) {
            break;
        }

        let state = state.clone();
        let app = app.clone();
        let tls_acceptor = tls_acceptor.clone();
        let http_config = config.http.clone();
        let span = parent_span.clone();

        tokio::spawn(
            async move {
                // A silent or incomplete prefix must only delay this connection.
                let shutdown_fut = state.shutdown_notify.notified();
                if state.draining.load(std::sync::atomic::Ordering::Relaxed) {
                    return;
                }
                let detect_timeout = Duration::from_millis(http_config.protocol_detect_timeout_ms);
                let detection = tokio::select! {
                    result = timeout(detect_timeout, protocol_detect::detect(&tcp_stream)) => result,
                    _ = shutdown_fut => return,
                };
                let protocol = match detection {
                    Ok(Ok(p)) => p,
                    Ok(Err(e)) => {
                        tracing::debug!("Protocol detection failed: {}", e);
                        return;
                    }
                    Err(_) => {
                        tracing::debug!(
                            remote_addr = %remote_addr,
                            "Protocol detection timed out, closing connection"
                        );
                        return;
                    }
                };
                if state.draining.load(std::sync::atomic::Ordering::Relaxed) {
                    return;
                }
                match protocol {
                    DetectedProtocol::Tls => {
                        // TLS connection - do TLS handshake then HTTP
                        if let Some(acceptor) = tls_acceptor {
                            handle_tls_connection(
                                tcp_stream,
                                remote_addr,
                                acceptor,
                                app,
                                http_config,
                            )
                            .await;
                        } else {
                            tracing::warn!("TLS connection received but TLS not configured");
                        }
                    }
                    DetectedProtocol::Http | DetectedProtocol::Http2 => {
                        // Plain HTTP connection. An `Http2` detection means the
                        // client sent the HTTP/2 connection preface (`PRI `),
                        // i.e. prior-knowledge cleartext HTTP/2 (h2c), and must
                        // be served by the HTTP/2 stack.
                        let use_http2 = matches!(protocol, DetectedProtocol::Http2);
                        handle_http_connection(
                            tcp_stream,
                            remote_addr,
                            app,
                            http_config,
                            use_http2,
                        )
                        .await;
                    }
                    DetectedProtocol::Noise => {
                        // Noise Protocol - cluster traffic
                        handle_noise_connection(tcp_stream, remote_addr, state).await;
                    }
                }
            }
            .instrument(span),
        );
    }

    tracing::info!("Shutdown signal received, stopping accept loop");
    // Close the listening socket before draining. Left open, the kernel keeps
    // completing handshakes into the accept backlog that no one accepts, so
    // clients and peers wait out their own timeouts instead of being refused
    // and failing over. Accepted connections are unaffected.
    drop(listener);
    let shutdown_deadline =
        std::time::Instant::now() + Duration::from_secs(state.config.shutdown_grace_period_seconds);
    wait_for_drain(&state).await;
    wait_for_drain_gossip(&state, shutdown_deadline).await;
    Ok(())
}

/// Handle a TLS connection (API traffic)
async fn handle_tls_connection(
    tcp_stream: tokio::net::TcpStream,
    remote_addr: SocketAddr,
    acceptor: TlsAcceptor,
    app: Router<()>,
    http_config: crate::config::HttpConfig,
) {
    // Grab raw fd before TLS consumes the stream (fd survives the TLS wrapper)
    let conn_handle = ConnectionHandle::new(tcp_stream.as_raw_fd());

    // Bound negotiation separately from protocol detection and HTTP serving,
    // matching the Noise handshake deadline without limiting request duration.
    let tls_stream = match timeout(Duration::from_secs(30), acceptor.accept(tcp_stream)).await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            tracing::debug!("TLS handshake failed: {}", e);
            return;
        }
        Err(_) => {
            tracing::debug!(%remote_addr, "TLS handshake timed out after 30s");
            return;
        }
    };

    let certs = tls_stream
        .get_ref()
        .1
        .peer_certificates()
        .map(|c| c.to_vec())
        .unwrap_or_default();
    let identity = security::extract_peer_identity(&certs);

    let wrapper = TlsStreamWrapper {
        stream: tls_stream,
        identity,
        remote_addr,
    };

    // Gossip needs the accepted socket address as well as the certificate
    // identity; the make-service below supplies only the latter.
    let app = app
        .layer(Extension(conn_handle))
        .layer(Extension(ConnectInfo(remote_addr)));

    let mut make_service = app.into_make_service_with_connect_info::<PeerIdentity>();
    let service = match make_service.call(&wrapper).await {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("Failed to create service: {}", e);
            return;
        }
    };

    // No ALPN protocols are advertised, so TLS clients negotiate HTTP/1.1.
    serve_http_connection(
        hyper_util::rt::TokioIo::new(wrapper),
        service,
        http_config,
        false,
    )
    .await;
}

/// Handle a plain HTTP connection (API traffic)
async fn handle_http_connection(
    tcp_stream: tokio::net::TcpStream,
    remote_addr: SocketAddr,
    app: Router<()>,
    http_config: crate::config::HttpConfig,
    use_http2: bool,
) {
    let conn_handle = ConnectionHandle::new(tcp_stream.as_raw_fd());
    let app = app.layer(Extension(conn_handle));

    let mut make_service = app.into_make_service_with_connect_info::<SocketAddr>();
    let service = match make_service.call(remote_addr).await {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("Failed to create service: {}", e);
            return;
        }
    };

    serve_http_connection(
        hyper_util::rt::TokioIo::new(tcp_stream),
        service,
        http_config,
        use_http2,
    )
    .await;
}

/// Serve HTTP over any IO type.
///
/// `use_http2` selects the HTTP/2 connection stack for prior-knowledge
/// cleartext HTTP/2 (h2c) connections; otherwise the connection is served as
/// HTTP/1.1.
async fn serve_http_connection<I, S>(
    io: I,
    service: S,
    http_config: crate::config::HttpConfig,
    use_http2: bool,
) where
    I: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
    S: tower::Service<
            axum::http::Request<axum::body::Body>,
            Response = axum::response::Response,
            Error = std::convert::Infallible,
        > + Clone
        + Send
        + 'static,
    S::Future: Send,
{
    let idle_secs = http_config.idle_timeout_seconds.max(30);

    if use_http2 {
        serve_h2c_connection(io, service, idle_secs).await;
        return;
    }

    let hyper_service =
        hyper::service::service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
            let mut service = service.clone();
            async move {
                let (parts, body) = req.into_parts();
                let req = Request::from_parts(parts, axum::body::Body::new(body));
                service.call(req).await
            }
        });

    let mut builder = hyper::server::conn::http1::Builder::new();
    builder.timer(TokioTimer::new());
    builder.header_read_timeout(Duration::from_secs(idle_secs));

    if let Err(err) = builder.serve_connection(io, hyper_service).await {
        tracing::debug!("Connection error: {}", err);
    }
}

/// How often the h2c idle watchdog wakes to inspect connection activity.
const H2C_WATCHDOG_TICK: Duration = Duration::from_secs(5);

/// How long after the watchdog requests a graceful shutdown before the
/// connection is dropped outright. This is what bounds connections whose
/// HTTP/2 handshake never completes (e.g. a client that sent the preface
/// prefix and then stalled): hyper only records a pending shutdown while
/// handshaking, so such a connection never finishes on its own.
const H2C_SHUTDOWN_GRACE: Duration = Duration::from_secs(20);

/// Per-connection activity tracking for h2c connections, driving the idle
/// watchdog in [`serve_h2c_connection`].
struct H2cActivity {
    /// Streams whose request is in flight or whose response body is still
    /// being sent. Counted from request arrival until the response body
    /// completes (or the stream is cancelled and hyper drops it).
    active_streams: std::sync::atomic::AtomicUsize,
    /// Milliseconds since `created` of the most recent activity.
    last_activity_ms: std::sync::atomic::AtomicU64,
    created: std::time::Instant,
}

impl H2cActivity {
    fn new() -> Self {
        Self {
            active_streams: std::sync::atomic::AtomicUsize::new(0),
            last_activity_ms: std::sync::atomic::AtomicU64::new(0),
            created: std::time::Instant::now(),
        }
    }

    fn touch(&self) {
        self.last_activity_ms.store(
            self.created.elapsed().as_millis() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    fn active_streams(&self) -> usize {
        self.active_streams
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    fn idle_for(&self) -> Duration {
        let now_ms = self.created.elapsed().as_millis() as u64;
        let last_ms = self
            .last_activity_ms
            .load(std::sync::atomic::Ordering::Relaxed);
        Duration::from_millis(now_ms.saturating_sub(last_ms))
    }
}

/// RAII guard counting one active stream on an h2c connection. Dropping it
/// (response body complete, or stream cancelled and dropped by hyper) restarts
/// the connection's idle countdown.
struct H2cStreamGuard(Arc<H2cActivity>);

impl H2cStreamGuard {
    fn new(activity: Arc<H2cActivity>) -> Self {
        activity
            .active_streams
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self(activity)
    }
}

impl Drop for H2cStreamGuard {
    fn drop(&mut self) {
        self.0
            .active_streams
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        self.0.touch();
    }
}

/// Response body wrapper that holds the stream's activity guard until the body
/// completes (or is dropped on cancellation) and refreshes the connection's
/// activity stamp on every frame, so long-lived streams (e.g. SSE) are never
/// considered idle.
struct H2cTrackedBody {
    inner: Body,
    guard: H2cStreamGuard,
}

impl http_body::Body for H2cTrackedBody {
    type Data = bytes::Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        let result = http_body::Body::poll_frame(Pin::new(&mut self.inner), cx);
        if matches!(result, Poll::Ready(Some(Ok(_)))) {
            self.guard.0.touch();
        }
        result
    }

    fn is_end_stream(&self) -> bool {
        http_body::Body::is_end_stream(&self.inner)
    }

    fn size_hint(&self) -> http_body::SizeHint {
        http_body::Body::size_hint(&self.inner)
    }
}

/// Serve a prior-knowledge cleartext HTTP/2 (h2c) connection.
///
/// HTTP/2 has no equivalent of the HTTP/1 header read timeout, so connection
/// lifetime is bounded by two mechanisms:
///
/// - Ping-based keep-alive (a PING after `idle_secs` without frames, closed on
///   hyper's default 20s ack timeout) reaps dead peers, including ones with
///   active streams.
/// - An idle watchdog: once the connection has no active streams and has been
///   idle for `idle_secs`, it is shut down gracefully (GOAWAY; in-flight
///   streams, had any just started, still complete). A connection that cannot
///   finish a graceful shutdown — notably one whose handshake never completed
///   because the client stalled mid-preface — is dropped outright after
///   [`H2C_SHUTDOWN_GRACE`].
async fn serve_h2c_connection<I, S>(io: I, service: S, idle_secs: u64)
where
    I: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
    S: tower::Service<
            axum::http::Request<axum::body::Body>,
            Response = axum::response::Response,
            Error = std::convert::Infallible,
        > + Clone
        + Send
        + 'static,
    S::Future: Send,
{
    let activity = Arc::new(H2cActivity::new());

    let svc_activity = activity.clone();
    let hyper_service =
        hyper::service::service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
            let mut service = service.clone();
            let activity = svc_activity.clone();
            async move {
                activity.touch();
                let guard = H2cStreamGuard::new(activity);
                let (parts, body) = req.into_parts();
                let req = Request::from_parts(parts, axum::body::Body::new(body));
                let response = service.call(req).await?;
                Ok::<_, std::convert::Infallible>(
                    response.map(|body| H2cTrackedBody { inner: body, guard }),
                )
            }
        });

    let mut builder = hyper::server::conn::http2::Builder::new(TokioExecutor::new());
    builder.timer(TokioTimer::new());
    builder.keep_alive_interval(Some(Duration::from_secs(idle_secs)));

    let conn = builder.serve_connection(io, hyper_service);
    tokio::pin!(conn);

    let idle = Duration::from_secs(idle_secs);
    let mut shutdown_requested_at: Option<std::time::Instant> = None;
    loop {
        tokio::select! {
            result = conn.as_mut() => {
                if let Err(err) = result {
                    tracing::debug!("Connection error: {}", err);
                }
                break;
            }
            _ = tokio::time::sleep(H2C_WATCHDOG_TICK) => {
                if activity.active_streams() > 0 {
                    continue;
                }
                match shutdown_requested_at {
                    None if activity.idle_for() >= idle => {
                        conn.as_mut().graceful_shutdown();
                        shutdown_requested_at = Some(std::time::Instant::now());
                    }
                    Some(at) if at.elapsed() >= H2C_SHUTDOWN_GRACE => {
                        tracing::debug!(
                            "Dropping h2c connection that did not complete graceful shutdown"
                        );
                        break;
                    }
                    _ => {}
                }
            }
        }
    }
}

/// Handle a Noise Protocol connection (cluster traffic)
async fn handle_noise_connection(
    tcp_stream: tokio::net::TcpStream,
    remote_addr: SocketAddr,
    state: Arc<NodeState>,
) {
    // Check if noise is configured
    let noise_context = match &state.noise_context {
        Some(ctx) => ctx.clone(),
        None => {
            tracing::warn!(
                remote_addr = %remote_addr,
                "Noise connection received but noise not configured"
            );
            return;
        }
    };

    if let Err(e) = cluster::set_peer_tcp_keepalive(&tcp_stream) {
        tracing::debug!(
            remote_addr = %remote_addr,
            error = %e,
            "Failed to enable TCP keepalive on Noise connection"
        );
    }

    // Perform noise handshake with timeout to prevent stalled connections
    // from holding a Tokio task indefinitely
    let mut tcp_stream = tcp_stream;
    let session = match tokio::time::timeout(
        std::time::Duration::from_secs(30),
        crate::noise::handshake::respond(
            &mut tcp_stream,
            &noise_context.keypair,
            &noise_context.cluster_token,
            &state.config.node_id,
        ),
    )
    .await
    {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            tracing::debug!(
                remote_addr = %remote_addr,
                error = %e,
                "Noise handshake failed"
            );
            return;
        }
        Err(_) => {
            tracing::warn!(
                remote_addr = %remote_addr,
                "Noise handshake timed out after 30s"
            );
            return;
        }
    };

    // Verify peer identity via TOFU/allowed_keys
    let peer_pubkey_display = format!(
        "noise25519:{}",
        base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            session.peer_public_key()
        )
    );

    let peer_node_id = session.peer_node_id().unwrap_or("unknown").to_string();

    if let Err(e) = crate::noise::known_peers::verify_peer(
        &noise_context.known_peers,
        &peer_node_id,
        &peer_pubkey_display,
        &noise_context.config,
    ) {
        tracing::warn!(
            remote_addr = %remote_addr,
            peer_node_id = %peer_node_id,
            error = %e,
            "Peer verification failed"
        );
        return;
    }

    tracing::debug!(
        remote_addr = %remote_addr,
        peer_node_id = %peer_node_id,
        "Noise connection established"
    );

    // Handle requests over the encrypted channel
    let mut session = session;
    let mut tcp_stream = tcp_stream;
    let conn_handle = ConnectionHandle::new(tcp_stream.as_raw_fd());

    loop {
        // Read encrypted HTTP request
        let request =
            match crate::noise::transport::recv_request(&mut session, &mut tcp_stream).await {
                Ok(req) => req,
                Err(e) => {
                    // Connection closed or error
                    tracing::debug!(
                        remote_addr = %remote_addr,
                        peer_node_id = %peer_node_id,
                        error = %e,
                        "Noise connection ended"
                    );
                    break;
                }
            };

        tracing::debug!(
            remote_addr = %remote_addr,
            peer_node_id = %peer_node_id,
            method = %request.method,
            path = %request.path,
            "Received request over Noise"
        );

        let response = match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/cluster/gossip") => {
                handle_noise_gossip(&state, request.body.as_ref(), &peer_node_id, remote_addr).await
            }
            _ => {
                // Give the forwarded request a handle to this per-request Noise
                // TCP connection. The Noise transport opens one connection per
                // request, so its liveness tracks the forwarding peer: when the
                // peer closes it (because the original client disconnected and
                // the peer aborted its forward), the router detects the close
                // and abandons the request instead of queueing/generating for a
                // client that is already gone.
                handle_noise_http_request(state.clone(), conn_handle.clone(), request).await
            }
        };

        if let Err(e) = send_noise_response_until_disconnect(
            &mut session,
            &mut tcp_stream,
            &conn_handle,
            crate::connection::DISCONNECT_POLL_INTERVAL,
            response,
        )
        .await
        {
            tracing::debug!(
                remote_addr = %remote_addr,
                peer_node_id = %peer_node_id,
                error = %e,
                "Failed to send Noise response"
            );
            break;
        }
    }
}

async fn handle_noise_gossip(
    state: &Arc<NodeState>,
    body: &[u8],
    peer_node_id: &str,
    remote_addr: SocketAddr,
) -> axum::response::Response {
    if !state.config.cluster.enabled {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error": "Cluster mode is disabled"})),
        )
            .into_response();
    }
    match serde_json::from_slice::<cluster::GossipMessage>(body) {
        Ok(msg) => {
            if msg.origin.node_id != peer_node_id {
                return (
                    StatusCode::FORBIDDEN,
                    Json(serde_json::json!({"error": "Peer node_id mismatch"})),
                )
                    .into_response();
            }

            cluster::process_gossip_message(state, msg, Some(remote_addr)).await;
            Json(serde_json::json!({"status": "ok"})).into_response()
        }
        Err(e) => {
            tracing::warn!(error = %e, "Failed to parse gossip message over Noise");
            (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": format!("Invalid JSON: {}", e)})),
            )
                .into_response()
        }
    }
}

/// Rebuild an Axum request `HeaderMap` from a Noise request's parsed
/// `(name, value)` header list. Uses `append` so a header the client sent more
/// than once (e.g. multiple `Cookie` lines, which the Noise transport carries as
/// separate lines) keeps every value; `insert` would drop all but the last,
/// re-collapsing the duplicates the sender preserved.
fn build_noise_request_headers(raw: &[(String, String)]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (name, value) in raw {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            axum::http::HeaderValue::from_str(value),
        ) {
            headers.append(name, value);
        }
    }
    headers
}

async fn handle_noise_http_request(
    state: Arc<NodeState>,
    conn_handle: ConnectionHandle,
    request: crate::noise::transport::NoiseRequest,
) -> axum::response::Response {
    let mut builder = Request::builder()
        .method(request.method.as_str())
        .uri(request.path.as_str());

    if let Some(headers) = builder.headers_mut() {
        *headers = build_noise_request_headers(&request.headers);
    }

    let req = match builder.body(Body::from(request.body)) {
        Ok(req) => req,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": format!("Invalid request: {}", e)})),
            )
                .into_response()
        }
    };

    match router::route_request(State(state), Some(Extension(conn_handle)), req).await {
        Ok(resp) => resp.into_response(),
        Err(err) => err.into_response(),
    }
}

async fn send_noise_response(
    session: &mut crate::noise::handshake::NoiseSession,
    stream: &mut tokio::net::TcpStream,
    response: axum::response::Response,
) -> crate::noise::Result<()> {
    let status = response.status();
    let status_text = status.canonical_reason().unwrap_or("");
    let (parts, mut body) = response.into_parts();

    crate::noise::transport::send_response_head(
        session,
        stream,
        status.as_u16(),
        status_text,
        &parts.headers,
    )
    .await?;

    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|e| crate::noise::NoiseError::Transport(e.to_string()))?;
        if let Some(data) = frame.data_ref() {
            if !data.is_empty() {
                crate::noise::transport::send_body_chunk(session, stream, data).await?;
            }
        }
    }

    crate::noise::transport::send_body_end(session, stream).await
}

/// Send a Noise response while racing the whole send against one persistent
/// disconnect watcher on the peer's TCP socket. If the forwarding peer closes
/// the connection mid-stream (for example, while the backend is silent between
/// chunks), this cancels `send_noise_response` and drops the streaming body
/// promptly so the serving node releases its slot. Callers must break out of
/// the Noise connection loop on any `Err` without reusing the session.
async fn send_noise_response_until_disconnect(
    session: &mut crate::noise::handshake::NoiseSession,
    stream: &mut tokio::net::TcpStream,
    conn_handle: &ConnectionHandle,
    poll_interval: Duration,
    response: axum::response::Response,
) -> crate::noise::Result<()> {
    if conn_handle.is_client_gone() {
        tracing::info!(
            event = "client_disconnected",
            stage = "noise_response",
            "Forwarding peer disconnected before sending Noise response"
        );
        return Err(crate::noise::NoiseError::Transport(
            "Peer disconnected before sending Noise response".into(),
        ));
    }

    tokio::select! {
        biased;
        res = send_noise_response(session, stream, response) => res,
        _ = crate::connection::poll_client_disconnect(conn_handle, poll_interval) => {
            tracing::info!(
                event = "client_disconnected",
                stage = "noise_response",
                "Forwarding peer disconnected while sending Noise response"
            );
            Err(crate::noise::NoiseError::Transport(
                "Peer disconnected while sending Noise response".into(),
            ))
        }
    }
}

async fn wait_for_drain(state: &NodeState) {
    let grace = state.config.shutdown_grace_period_seconds;
    let start = std::time::Instant::now();
    let grace_duration = Duration::from_secs(grace);

    loop {
        if state.is_idle().await {
            tracing::info!("Node is idle (no requests/queues), finish shutdown");
            break;
        }
        if start.elapsed() >= grace_duration {
            tracing::warn!("Shutdown grace period exceeded, forcing shutdown");
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// How long shutdown waits for the gossip round that tells peers this node
/// is draining. A peer that cannot be reached in that time learns of the
/// shutdown from its failed requests instead.
const DRAIN_GOSSIP_WAIT: Duration = Duration::from_secs(5);

/// Wait for the gossip round sent when draining began. An idle node finishes
/// draining at once and could otherwise exit before that round runs. The
/// wait ends by the shutdown grace period's deadline, so it never extends
/// shutdown past it.
async fn wait_for_drain_gossip(state: &NodeState, deadline: std::time::Instant) {
    if !state.config.cluster.enabled {
        return;
    }
    let wait = DRAIN_GOSSIP_WAIT.min(deadline.saturating_duration_since(std::time::Instant::now()));
    if tokio::time::timeout(wait, state.drain_gossip_sent.notified())
        .await
        .is_err()
    {
        tracing::info!(
            "Gossip round announcing the drain did not finish in time; finishing shutdown"
        );
    }
}

fn spawn_signal_listener(state: Arc<NodeState>) {
    let span = Span::current();
    tokio::spawn(
        async move {
            #[cfg(unix)]
            let terminate_stream = wait_for_shutdown_signal(state.clone()).await;
            #[cfg(not(unix))]
            wait_for_shutdown_signal(state.clone()).await;

            #[cfg(unix)]
            spawn_force_exit_listener(state, terminate_stream);
            #[cfg(not(unix))]
            spawn_force_exit_listener(state);
        }
        .instrument(span),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn prewarm_rechecks_draining_after_body_read() {
        let dir = tempfile::tempdir().unwrap();
        let config: crate::config::NodeConfig = serde_json::from_value(serde_json::json!({
            "node_id": "body-drain-test", "listen_addr": "127.0.0.1:0",
            "max_vram_mb": 1, "max_sysmem_mb": 1, "default_model": "unused",
            "metrics_path": dir.path().join("metrics.json"),
            "model_defaults": {"max_instances_per_model": 1,
                "max_concurrent_requests_per_instance": 1,
                "max_queue_size_per_model": 1, "max_wait_in_queue_ms": 1000},
            "llama_cpp": {"enabled": false, "repo_url": "",
                "repo_path": dir.path(), "build_path": dir.path(),
                "binary_path": dir.path().join("unused"), "branch": "master",
                "build_args": [], "build_command_args": [], "auto_update_interval_seconds": 0},
            "cluster": {"enabled": false, "peers": [], "gossip_interval_seconds": 5,
                "discovery": {"mdns": false}, "noise": {"enabled": false}},
            "http": {"request_body_limit_bytes": 1024, "idle_timeout_seconds": 60},
            "auth": {"enabled": true, "required_header": "x-api-key", "allowed_keys": ["secret"]}
        }))
        .unwrap();
        let manager = crate::build_manager::BuildManager::new(config.llama_cpp.clone());
        let state = Arc::new(
            NodeState::new(config, crate::config::Cookbook { models: vec![] }, manager)
                .await
                .unwrap(),
        );
        let draining = state.draining.clone();
        let body = Body::from_stream(futures::stream::once(async move {
            // The initial guards have run; shutdown starts during extraction.
            assert!(!draining.swap(true, std::sync::atomic::Ordering::Relaxed));
            Ok::<_, std::convert::Infallible>(bytes::Bytes::from_static(br#"{"model":"unused"}"#))
        }));
        let request = Request::builder()
            .method("POST")
            .uri("/admin/prewarm")
            .header("content-type", "application/json")
            .header("x-api-key", "secret")
            .body(body)
            .unwrap();
        let response = prewarm_handler(State(state.clone()), request)
            .await
            .into_response();
        assert!(state.draining.load(std::sync::atomic::Ordering::Relaxed));
        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", "secret".parse().unwrap());
        let rebuild = rebuild_llama_handler(State(state.clone()), headers)
            .await
            .into_response();
        let request = Request::builder()
            .header("x-api-key", "secret")
            .body(Body::empty())
            .unwrap();
        let prewarm = prewarm_handler(State(state), request).await.into_response();
        // Cover all three admin drain emitters, including the post-body check.
        for response in [response, rebuild, prewarm] {
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(response.headers()["retry-after"], "5");
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["error"]["type"], "draining");
            assert_eq!(body["error"]["origin_node_id"], "body-drain-test");
        }
    }

    #[test]
    fn version_payload_includes_llama_cpp_version_when_authorized() {
        let payload = version_payload("1.2.3", Some("abc1234"));
        assert_eq!(payload["version"], "1.2.3");
        assert_eq!(payload["llama_cpp_version"], "abc1234");
    }

    #[test]
    fn build_noise_request_headers_preserves_repeated_cookie() {
        use axum::http::header::{AUTHORIZATION, COOKIE};

        // A Noise-forwarded request carries headers as separate (name, value)
        // pairs (the sender preserves each repeated value as its own line).
        // Rebuilding the Axum request with insert would re-collapse them;
        // append keeps every value so the downstream handler sees them all.
        let raw = vec![
            ("Cookie".to_string(), "a=1".to_string()),
            ("Authorization".to_string(), "Bearer x".to_string()),
            ("Cookie".to_string(), "b=2".to_string()),
        ];

        let headers = build_noise_request_headers(&raw);

        let cookies: Vec<&str> = headers
            .get_all(COOKIE)
            .iter()
            .map(|v| v.to_str().unwrap())
            .collect();
        assert_eq!(cookies, vec!["a=1", "b=2"]);
        assert_eq!(headers.get(AUTHORIZATION).unwrap(), "Bearer x");
    }

    #[test]
    fn version_payload_omits_llama_cpp_version_when_unauthorized() {
        // An unauthorized caller still gets the always-public proxy version,
        // but the llama.cpp build detail is left out entirely.
        let payload = version_payload("1.2.3", None);
        assert_eq!(payload["version"], "1.2.3");
        assert!(payload.get("llama_cpp_version").is_none());
    }

    #[test]
    fn version_payload_passes_through_unknown_llama_cpp_version() {
        // When the live binary's commit cannot be determined, get_version()
        // returns "unknown"; the endpoint surfaces that verbatim.
        let payload = version_payload("1.2.3", Some("unknown"));
        assert_eq!(payload["llama_cpp_version"], "unknown");
    }

    #[tokio::test]
    async fn send_noise_response_until_disconnect_drops_stalled_body_on_peer_close() {
        use crate::noise::{handshake, keypair::NodeKeypair, token, transport};
        use bytes::Bytes;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct DropGuard(Arc<AtomicBool>);
        impl Drop for DropGuard {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let server_keypair = NodeKeypair::generate();
        let client_keypair = NodeKeypair::generate();
        let cluster_token = token::generate();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server_kp = server_keypair.clone();
        let server_tok = cluster_token.clone();
        let server_handshake = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let session = handshake::respond(&mut stream, &server_kp, &server_tok, "server")
                .await
                .unwrap();
            (session, stream)
        });

        let mut client_stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut client_session = handshake::initiate(
            &mut client_stream,
            &client_keypair,
            &cluster_token,
            "client",
        )
        .await
        .unwrap();
        let (mut server_session, mut server_stream) = server_handshake.await.unwrap();
        let conn_handle = ConnectionHandle::new(server_stream.as_raw_fd());

        let body_dropped = Arc::new(AtomicBool::new(false));
        let guard = DropGuard(body_dropped.clone());
        let stalled_stream = futures::stream::unfold((false, guard), |(sent, guard)| async move {
            if !sent {
                Some((
                    Ok::<_, std::io::Error>(Bytes::from_static(b"chunk-1")),
                    (true, guard),
                ))
            } else {
                let _keep_alive = guard;
                std::future::pending().await
            }
        });
        let response = axum::response::Response::builder()
            .status(StatusCode::OK)
            .body(Body::from_stream(stalled_stream))
            .unwrap();

        let send_task = tokio::spawn(async move {
            send_noise_response_until_disconnect(
                &mut server_session,
                &mut server_stream,
                &conn_handle,
                Duration::from_millis(50),
                response,
            )
            .await
        });

        let head = transport::recv_response_head(&mut client_session, &mut client_stream)
            .await
            .unwrap();
        assert_eq!(head.status, 200);
        let first_chunk = if !head.first_body.is_empty() {
            head.first_body.to_vec()
        } else {
            transport::recv_data(
                &mut client_session,
                &mut client_stream,
                Some(Duration::from_secs(2)),
            )
            .await
            .unwrap()
        };
        assert_eq!(first_chunk, b"chunk-1");
        assert!(
            !body_dropped.load(Ordering::SeqCst),
            "stalled body should still be alive while peer is connected"
        );

        // Peer vanishes mid-stream while the backend stays silent.
        drop(client_stream);
        drop(client_session);

        let send_res = tokio::time::timeout(Duration::from_secs(2), send_task)
            .await
            .expect("send_noise_response_until_disconnect should abort promptly on peer close")
            .unwrap();
        assert!(
            send_res.is_err(),
            "stalled Noise response send should return Err on peer disconnect"
        );
        assert!(
            body_dropped.load(Ordering::SeqCst),
            "aborting the Noise response send must drop the streaming body"
        );
    }
}
