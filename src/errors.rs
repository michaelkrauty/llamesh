use axum::{
    http::{header::RETRY_AFTER, HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Debug, Serialize, Deserialize)]
pub struct ApiError {
    pub message: String,
    #[serde(rename = "type")]
    pub type_: String,
    pub param: Option<String>,
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_node_id: Option<String>,
}

#[derive(Debug)]
pub struct AppError {
    pub status: StatusCode,
    pub error: ApiError,
    pub headers: Option<HeaderMap>,
}

impl AppError {
    pub fn new(status: StatusCode, message: impl Into<String>, type_: impl Into<String>) -> Self {
        Self {
            status,
            error: ApiError {
                message: message.into(),
                type_: type_.into(),
                param: None,
                code: None,
                origin_node_id: None,
            },
            headers: None,
        }
    }

    pub fn with_param(mut self, param: impl Into<String>) -> Self {
        self.error.param = Some(param.into());
        self
    }

    #[allow(dead_code)]
    pub fn with_code(mut self, code: impl Into<String>) -> Self {
        self.error.code = Some(code.into());
        self
    }

    pub fn with_header(mut self, name: HeaderName, value: HeaderValue) -> Self {
        let headers = self.headers.get_or_insert_with(HeaderMap::new);
        headers.insert(name, value);
        self
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let body = Json(json!({
            "error": self.error
        }));

        let mut response = (self.status, body).into_response();

        if let Some(headers) = self.headers {
            response.headers_mut().extend(headers);
        }

        response
    }
}

// Helper constructors for common errors
impl AppError {
    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message, "invalid_request_error")
    }

    pub fn authentication_error(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, message, "authentication_error")
    }

    pub fn model_not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, message, "model_not_found")
    }

    pub fn service_unavailable(message: impl Into<String>, type_: impl Into<String>) -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, message, type_)
    }

    pub fn internal_server_error(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, message, "internal_error")
    }

    /// `502` returned when an upstream `llama-server` or a cluster peer accepted
    /// the request but then failed to deliver a complete response — for example
    /// the backend process was killed mid-body, or the connection reset before
    /// the body finished transferring. Surfaced as the standard OpenAI error
    /// envelope like every other error, so SDK clients that parse the response
    /// body as JSON receive a structured error instead of a parse failure.
    /// Centralizing it keeps the upstream-failure rejections identical in type
    /// across the router's local-serving and peer-forwarding paths.
    pub fn upstream_error(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_GATEWAY, message, "upstream_error")
    }

    /// `503` for a profile that only an external upstream serves, while that
    /// upstream is unavailable and no peer serves the profile either.
    pub fn upstream_unavailable(model: &str) -> Self {
        Self::service_unavailable(
            format!("The upstream that serves model '{model}' is unavailable"),
            "upstream_unavailable",
        )
        .with_header(RETRY_AFTER, HeaderValue::from_static("10"))
    }

    pub fn request_timeout(message: impl Into<String>) -> Self {
        Self::new(StatusCode::REQUEST_TIMEOUT, message, "request_timeout")
    }

    pub fn client_disconnected() -> Self {
        Self::new(
            StatusCode::from_u16(499).unwrap_or(StatusCode::BAD_REQUEST),
            "Client closed connection",
            "client_disconnected",
        )
    }

    /// Whether this is the [`AppError::client_disconnected`] error: the client
    /// went away before the request was answered.
    pub fn is_client_disconnected(&self) -> bool {
        self.error.type_ == "client_disconnected"
    }

    /// 503 returned while this node is draining for shutdown and no longer
    /// accepting new work. The condition is transient — the node is restarting
    /// and should accept requests again shortly — so the response carries a
    /// short `Retry-After` hint, matching the other retryable 503s the router
    /// returns (queue full/timeout). Centralizing it here keeps every draining
    /// rejection identical in message, type, and retry hint.
    pub fn node_draining(origin_node_id: &str) -> Self {
        let mut error = Self::service_unavailable("Node is draining for shutdown", "draining")
            .with_header(RETRY_AFTER, HeaderValue::from_static("5"));
        error.error.origin_node_id = Some(origin_node_id.to_owned());
        error
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn local_drain_response_includes_origin() {
        let response = AppError::node_draining("local-node").into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()[RETRY_AFTER], "5");
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"]["origin_node_id"], "local-node");
        assert_eq!(body["error"]["message"], "Node is draining for shutdown");
        assert_eq!(body["error"]["type"], "draining");
        assert!(body["error"]["param"].is_null());
        assert!(body["error"]["code"].is_null());
    }

    #[tokio::test]
    async fn ordinary_error_response_omits_origin() {
        let response = AppError::invalid_request("bad input").into_response();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"]["type"], "invalid_request_error");
        assert!(body["error"].get("origin_node_id").is_none());
        assert!(body["error"].get("param").unwrap().is_null());
        assert!(body["error"].get("code").unwrap().is_null());
    }

    #[test]
    fn legacy_drain_error_deserializes_without_origin() {
        let legacy = r#"{"message":"Node is draining for shutdown","type":"draining","param":null,"code":null}"#;
        let error: ApiError = serde_json::from_str(legacy).unwrap();
        assert_eq!(error.type_, "draining");
        assert!(error.origin_node_id.is_none());
        assert_eq!(
            serde_json::to_value(error).unwrap(),
            serde_json::from_str::<serde_json::Value>(legacy).unwrap()
        );
    }

    #[test]
    fn test_app_error_new() {
        let err = AppError::new(StatusCode::BAD_REQUEST, "test message", "test_type");
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        assert_eq!(err.error.message, "test message");
        assert_eq!(err.error.type_, "test_type");
        assert!(err.error.param.is_none());
        assert!(err.error.code.is_none());
        assert!(err.headers.is_none());
    }

    #[test]
    fn test_with_param() {
        let err = AppError::new(StatusCode::BAD_REQUEST, "msg", "type").with_param("model");
        assert_eq!(err.error.param, Some("model".to_string()));
    }

    #[test]
    fn test_with_code() {
        let err = AppError::new(StatusCode::BAD_REQUEST, "msg", "type").with_code("ERR001");
        assert_eq!(err.error.code, Some("ERR001".to_string()));
    }

    #[test]
    fn test_with_header() {
        let err = AppError::new(StatusCode::TOO_MANY_REQUESTS, "msg", "type").with_header(
            HeaderName::from_static("retry-after"),
            HeaderValue::from_static("60"),
        );
        assert!(err.headers.is_some());
        let headers = err.headers.unwrap();
        assert_eq!(headers.get("retry-after").unwrap(), "60");
    }

    #[test]
    fn test_invalid_request() {
        let err = AppError::invalid_request("bad input");
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        assert_eq!(err.error.type_, "invalid_request_error");
    }

    #[test]
    fn test_authentication_error() {
        let err = AppError::authentication_error("invalid key");
        assert_eq!(err.status, StatusCode::UNAUTHORIZED);
        assert_eq!(err.error.type_, "authentication_error");
    }

    #[test]
    fn test_model_not_found() {
        let err = AppError::model_not_found("unknown model");
        assert_eq!(err.status, StatusCode::NOT_FOUND);
        assert_eq!(err.error.type_, "model_not_found");
    }

    #[test]
    fn test_service_unavailable() {
        let err = AppError::service_unavailable("overloaded", "rate_limit_error");
        assert_eq!(err.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(err.error.type_, "rate_limit_error");
    }

    #[test]
    fn test_internal_server_error() {
        let err = AppError::internal_server_error("oops");
        assert_eq!(err.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(err.error.type_, "internal_error");
    }

    #[test]
    fn test_upstream_error() {
        // A failed upstream/peer body read must surface as the OpenAI error
        // envelope (502, type "upstream_error"), not a bare string body.
        let err = AppError::upstream_error("backend closed the connection mid-body");
        assert_eq!(err.status, StatusCode::BAD_GATEWAY);
        assert_eq!(err.error.type_, "upstream_error");
        assert_eq!(
            AppError::upstream_error("x").into_response().status(),
            StatusCode::BAD_GATEWAY
        );
    }

    #[test]
    fn test_node_draining_sets_retry_after() {
        let err = AppError::node_draining("local-node");
        assert_eq!(err.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(err.error.type_, "draining");
        // Draining is retryable, so the response must hint when to retry.
        let headers = err
            .headers
            .expect("draining 503 must carry a Retry-After header");
        assert_eq!(headers.get(RETRY_AFTER).unwrap(), "5");
    }

    #[test]
    fn test_into_response_status() {
        let err = AppError::invalid_request("test error").with_param("model");
        let response = err.into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn test_into_response_with_headers() {
        let err = AppError::new(StatusCode::TOO_MANY_REQUESTS, "slow down", "rate_limit")
            .with_header(
                HeaderName::from_static("retry-after"),
                HeaderValue::from_static("30"),
            );
        let response = err.into_response();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers().get("retry-after").unwrap(), "30");
    }

    #[test]
    fn test_api_error_serialization() {
        let api_error = ApiError {
            message: "test".to_string(),
            type_: "error_type".to_string(),
            param: Some("param".to_string()),
            code: Some("code".to_string()),
            origin_node_id: None,
        };
        let json = serde_json::to_string(&api_error).unwrap();
        assert!(json.contains("\"message\":\"test\""));
        assert!(json.contains("\"type\":\"error_type\""));
    }

    #[test]
    fn test_api_error_deserialization() {
        let json = r#"{"message":"err","type":"t","param":null,"code":null}"#;
        let api_error: ApiError = serde_json::from_str(json).unwrap();
        assert_eq!(api_error.message, "err");
        assert_eq!(api_error.type_, "t");
        assert!(api_error.param.is_none());
        assert!(api_error.origin_node_id.is_none());
    }

    #[test]
    fn test_builder_chain() {
        let err = AppError::new(StatusCode::BAD_REQUEST, "msg", "type")
            .with_param("p")
            .with_code("c")
            .with_header(
                HeaderName::from_static("x-custom"),
                HeaderValue::from_static("val"),
            );
        assert_eq!(err.error.param, Some("p".to_string()));
        assert_eq!(err.error.code, Some("c".to_string()));
        assert!(err.headers.is_some());
    }
}
