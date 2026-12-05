//! Satori HTTP API 客户端。
//!
//! 传输约定（`@satorijs/protocol@1.7.0`）：
//!
//! - `POST {http_endpoint}/v1/{method}`，body 即方法参数 JSON，响应体即 `data`
//! - 鉴权头 `Authorization: Bearer {token}`
//! - HTTP 场景额外需要 `X-Platform` 与 `X-Self-ID`
//!
//! 本模块**不支持 TLS**（workspace 的 hyper 只开了 http1 客户端，没有 TLS 连接器）。
//! `https://` / `wss://` 会在建连前被明确拒绝，而不是给出难以定位的握手错误。
//!
//! 错误归一化规则与 [`crate::protocol::ProtocolAdapter::call`] 的约定一致：
//! 网络故障返回 `Err`，HTTP 4xx/5xx 返回 `status="failed"` 的 [`ApiResponse`]。

use anyhow::{Context, Result, anyhow, bail};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::Request;
use hyper::header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use serde_json::Value;
use tracing::debug;

use crate::onebot::ob11::ApiResponse;

/// HTTP 连接器：`http://` 直连，`https://` 走 rustls（webpki 根证书，无需自备 CA）。
fn build_https_connector() -> HttpsConnector<HttpConnector> {
    HttpsConnectorBuilder::new()
        .with_webpki_roots()
        .https_or_http()
        .enable_http1()
        .build()
}

/// Satori HTTP API 客户端。
#[derive(Debug, Clone)]
pub struct SatoriApi {
    /// 配置里的 endpoint，可写 `http://host:port` 或 `ws://host:port`（含 `/v1` 后缀亦可）。
    pub endpoint: String,
    /// 访问令牌，空字符串表示不带 `Authorization`。
    pub token: String,
    /// `X-Platform`，Satori 里通常就是适配器平台名（`qq` / `discord` …）。
    pub platform: String,
    /// `X-Self-ID`，Satori 的 self_id 是字符串。
    pub self_id: String,
}

impl SatoriApi {
    pub fn new(
        endpoint: impl Into<String>,
        token: impl Into<String>,
        platform: impl Into<String>,
        self_id: impl Into<String>,
    ) -> Self {
        Self {
            endpoint: endpoint.into(),
            token: token.into(),
            platform: platform.into(),
            self_id: self_id.into(),
        }
    }

    /// 调用一个 Satori API 方法。
    ///
    /// - 2xx：`ApiResponse { status: "ok", retcode: 0, data: <响应体> }`
    /// - 4xx/5xx：`ApiResponse { status: "failed", retcode: <状态码>, msg: <响应体文本> }`
    /// - 连接失败/超时/URL 非法：`Err`
    pub async fn call(&self, method: &str, body: Value) -> Result<ApiResponse> {
        let url = self.method_url(method)?;
        let payload = serde_json::to_vec(&body).context("satori: encode request body")?;

        let mut builder = Request::builder()
            .method(hyper::Method::POST)
            .uri(&url)
            .header(CONTENT_TYPE, "application/json")
            .header("X-Platform", self.platform.as_str())
            .header("X-Self-ID", self.self_id.as_str());
        if !self.token.is_empty() {
            let header = HeaderValue::from_str(&format!("Bearer {}", self.token))
                .context("satori: invalid access_token (not a valid header value)")?;
            builder = builder.header(AUTHORIZATION, header);
        }
        let request = builder
            .body(Full::new(Bytes::from(payload)))
            .context("satori: build request")?;

        let client: Client<HttpsConnector<HttpConnector>, Full<Bytes>> =
            Client::builder(TokioExecutor::new()).build(build_https_connector());
        debug!(method, url = %url, "satori api call");
        let response = client
            .request(request)
            .await
            .with_context(|| format!("satori: POST {url} failed"))?;

        let status = response.status().as_u16();
        let bytes = response
            .into_body()
            .collect()
            .await
            .context("satori: read response body")?
            .to_bytes();
        Ok(normalize_response(status, &bytes))
    }

    /// `POST` 目标 URL：`{http_base}/v1/{method}`。
    pub fn method_url(&self, method: &str) -> Result<String> {
        Ok(format!(
            "{}/v1/{}",
            self.http_base()?,
            method.trim_start_matches('/')
        ))
    }

    /// 事件流 URL：`{ws_base}/v1/events`。
    pub fn events_url(&self) -> Result<String> {
        Ok(format!("{}/v1/events", self.ws_base()?))
    }

    /// 把 endpoint 归一化成纯 http 基址（无尾斜杠、无 `/v1` 后缀）。
    pub fn http_base(&self) -> Result<String> {
        let (scheme, host) = split_endpoint(&self.endpoint)?;
        match scheme.as_str() {
            // ws / http 都表示同一台 HTTP 服务；wss / https 走 TLS。
            "http" | "ws" => Ok(format!("http://{host}")),
            "https" | "wss" => Ok(format!("https://{host}")),
            other => bail!("satori: unsupported endpoint scheme '{other}'"),
        }
    }

    /// 把 endpoint 归一化成纯 ws 基址。
    pub fn ws_base(&self) -> Result<String> {
        let (scheme, host) = split_endpoint(&self.endpoint)?;
        match scheme.as_str() {
            "http" | "ws" => Ok(format!("ws://{host}")),
            "https" | "wss" => Ok(format!("wss://{host}")),
            other => bail!("satori: unsupported endpoint scheme '{other}'"),
        }
    }
}

/// 拆分 `scheme://host[:port][/v1][/]`，返回小写 scheme 与去掉后缀的 host 部分。
fn split_endpoint(endpoint: &str) -> Result<(String, String)> {
    let endpoint = endpoint.trim();
    if endpoint.is_empty() {
        bail!("satori: endpoint is empty");
    }
    let (scheme, rest) = endpoint.split_once("://").ok_or_else(|| {
        anyhow!("satori: endpoint must start with a scheme (http:// or ws://), got '{endpoint}'")
    })?;
    let scheme = scheme.trim().to_ascii_lowercase();
    let mut host = rest.trim_end_matches('/');
    if let Some(stripped) = host.strip_suffix("/v1") {
        host = stripped.trim_end_matches('/');
    }
    if host.is_empty() {
        bail!("satori: endpoint '{endpoint}' has no host");
    }
    Ok((scheme, host.to_string()))
}

/// HTTP 响应归一化（纯函数，便于单测）。
fn normalize_response(status: u16, body: &[u8]) -> ApiResponse {
    let text = String::from_utf8_lossy(body).to_string();
    if (200..300).contains(&status) {
        // Satori 的 2xx 响应体直接就是 `data`；空体视为 null。
        let data = if text.trim().is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&text).unwrap_or_else(|_| Value::String(text.clone()))
        };
        ApiResponse {
            status: "ok".to_string(),
            retcode: 0,
            data,
            ..Default::default()
        }
    } else {
        ApiResponse {
            status: "failed".to_string(),
            retcode: i64::from(status),
            msg: text,
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::http::HeaderMap;
    use axum::response::IntoResponse;
    use axum::routing::post;
    use serde_json::json;

    fn api(endpoint: &str) -> SatoriApi {
        SatoriApi::new(endpoint, "tok", "qq", "10001")
    }

    #[test]
    fn base_url_normalization() {
        for raw in [
            "http://127.0.0.1:5140",
            "http://127.0.0.1:5140/",
            "http://127.0.0.1:5140/v1",
            "http://127.0.0.1:5140/v1/",
            "ws://127.0.0.1:5140",
        ] {
            assert_eq!(api(raw).http_base().unwrap(), "http://127.0.0.1:5140");
            assert_eq!(api(raw).ws_base().unwrap(), "ws://127.0.0.1:5140");
        }
        assert_eq!(
            api("http://127.0.0.1:5140")
                .method_url("message.create")
                .unwrap(),
            "http://127.0.0.1:5140/v1/message.create"
        );
        assert_eq!(
            api("http://127.0.0.1:5140").events_url().unwrap(),
            "ws://127.0.0.1:5140/v1/events"
        );
    }

    #[test]
    fn tls_endpoints_are_supported() {
        // https / wss 现在都受支持，且会归一化成对应的 TLS 基址。
        assert_eq!(
            api("https://example.com").http_base().unwrap(),
            "https://example.com"
        );
        assert_eq!(
            api("wss://example.com").http_base().unwrap(),
            "https://example.com"
        );
        assert_eq!(
            api("https://example.com").ws_base().unwrap(),
            "wss://example.com"
        );
        assert_eq!(
            api("wss://example.com").ws_base().unwrap(),
            "wss://example.com"
        );

        // 缺 scheme / 空串仍然要报错。
        assert!(api("127.0.0.1:5140").http_base().is_err());
        assert!(api("  ").http_base().is_err());
    }

    #[test]
    fn http_error_normalization() {
        let ok = normalize_response(200, br#"{"id":"abc"}"#);
        assert_eq!(ok.status, "ok");
        assert_eq!(ok.retcode, 0);
        assert_eq!(ok.data["id"], "abc");

        let empty = normalize_response(204, b"");
        assert_eq!(empty.status, "ok");
        assert_eq!(empty.data, Value::Null);

        let bad = normalize_response(400, b"invalid channel");
        assert_eq!(bad.status, "failed");
        assert_eq!(bad.retcode, 400);
        assert_eq!(bad.msg, "invalid channel");
        assert_eq!(bad.data, Value::Null);

        let gated = normalize_response(401, b"unauthorized");
        assert_eq!(gated.retcode, 401);
        let broken = normalize_response(500, b"<html>boom</html>");
        assert_eq!(broken.retcode, 500);
        assert_eq!(broken.status, "failed");
    }

    async fn echo_headers(headers: HeaderMap, body: String) -> impl IntoResponse {
        let header = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string()
        };
        let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        axum::Json(json!({
            "platform": header("x-platform"),
            "self_id": header("x-self-id"),
            "authorization": header("authorization"),
            "body": parsed,
        }))
    }

    async fn reject() -> impl IntoResponse {
        (axum::http::StatusCode::BAD_REQUEST, "bad method")
    }

    async fn serve(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn posts_v1_method_with_satori_headers() {
        let app = Router::new()
            .route("/v1/message.create", post(echo_headers))
            .route("/v1/message.delete", post(reject));
        let base = serve(app).await;
        let client = SatoriApi::new(base, "secret", "qq", "10001");

        let resp = client
            .call("message.create", json!({"channel_id":"9","content":"hi"}))
            .await
            .expect("call");
        assert_eq!(resp.status, "ok");
        assert_eq!(resp.retcode, 0);
        assert_eq!(resp.data["platform"], "qq");
        assert_eq!(resp.data["self_id"], "10001");
        assert_eq!(resp.data["authorization"], "Bearer secret");
        assert_eq!(resp.data["body"]["content"], "hi");

        let resp = client
            .call("message.delete", json!({"message_id":"1"}))
            .await
            .expect("call");
        assert_eq!(resp.status, "failed");
        assert_eq!(resp.retcode, 400);
        assert_eq!(resp.msg, "bad method");
    }

    #[tokio::test]
    async fn connection_failure_is_err() {
        // 端口 1 上没有服务 → 传输层故障必须返回 Err 而不是 API 失败。
        let client = SatoriApi::new("http://127.0.0.1:1", "", "qq", "1");
        assert!(client.call("login.get", json!({})).await.is_err());
    }
}
