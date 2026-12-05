//! HTTP Webhook 传输：协议端把事件 POST 给我们。
//!
//! # 只入站
//!
//! 这是四种传输里**唯一不能主动发起 action** 的一种。`OneBotTransport::call`
//! 直接返回错误，`TransportKind::can_call()` 也返回 `false` —— 路由层会在调用前
//! 就拦下，这里再兜一层防止绕过。
//!
//! # 鉴权
//!
//! OneBot v11 实现通常用两种方式之一携带 token，这里都接受：
//! 1. `Authorization: Bearer <secret>`
//! 2. `?access_token=<secret>` 查询参数
//!
//! `secret` 为空表示不校验（仅建议在内网使用）。校验用**恒定时间比较**，
//! 避免通过响应时间逐字节猜测 token。

use std::sync::{Arc, Mutex};

use anyhow::{Result, bail};
use async_trait::async_trait;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde::Deserialize;
use serde_json::Value;
use tracing::{info, warn};

use super::ob11::ApiResponse;
use super::transport::{OneBotTransport, TransportKind};
use crate::config::HttpWebhookConfig;
use crate::protocol::EventSink;

/// 共享状态。
struct WebhookState {
    secret: String,
    sink: EventSink,
    /// 从事件里收集到的 self_id 集合。
    self_ids: Arc<Mutex<Vec<i64>>>,
}

/// HTTP Webhook 传输。
pub struct HttpWebhook {
    settings: HttpWebhookConfig,
    self_ids: Arc<Mutex<Vec<i64>>>,
}

impl HttpWebhook {
    pub fn new(settings: &HttpWebhookConfig) -> Self {
        Self {
            settings: settings.clone(),
            self_ids: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// 启动 HTTP 服务端。句柄不 await。
    pub fn spawn(self: Arc<Self>, sink: EventSink) -> Result<tokio::task::JoinHandle<()>> {
        let addr: std::net::SocketAddr = self
            .settings
            .listen_addr
            .parse()
            .map_err(|e| anyhow::anyhow!("http_webhook: invalid listen_addr: {e}"))?;

        let path = if self.settings.path.trim().is_empty() {
            "/".to_string()
        } else {
            self.settings.path.clone()
        };

        let state = Arc::new(WebhookState {
            secret: self.settings.secret.clone(),
            sink,
            self_ids: self.self_ids.clone(),
        });

        let app = Router::new().route(&path, post(receive)).with_state(state);

        Ok(tokio::spawn(async move {
            let listener = match tokio::net::TcpListener::bind(addr).await {
                Ok(l) => l,
                Err(err) => {
                    warn!(%addr, error = %err, "http_webhook: bind failed");
                    return;
                }
            };
            info!(%addr, path = %path, "http_webhook: listening");
            if let Err(err) = axum::serve(listener, app).await {
                warn!(error = %err, "http_webhook: serve ended");
            }
        }))
    }
}

/// 查询参数里的 token。
#[derive(Deserialize)]
struct TokenQuery {
    access_token: Option<String>,
}

/// 接收一条事件。
async fn receive(
    State(state): State<Arc<WebhookState>>,
    Query(query): Query<TokenQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(reason) = check_token(&state.secret, &headers, query.access_token.as_deref()) {
        warn!(reason = %reason, "http_webhook: rejected");
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }

    let Ok(event) = serde_json::from_slice::<Value>(&body) else {
        return (StatusCode::BAD_REQUEST, "invalid json").into_response();
    };

    // 记录 self_id，供自机过滤与 bot 列表使用
    if let Some(id) = event.get("self_id").and_then(|v| v.as_i64()) {
        let mut guard = state.self_ids.lock().expect("self_ids mutex");
        if !guard.contains(&id) {
            guard.push(id);
            guard.sort_unstable();
        }
    }

    (state.sink)(event);
    StatusCode::NO_CONTENT.into_response()
}

/// 校验 token。`expected` 为空表示不校验。
fn check_token(expected: &str, headers: &HeaderMap, query: Option<&str>) -> Result<(), String> {
    if expected.is_empty() {
        return Ok(());
    }

    // Authorization: Bearer <token>
    if let Some(raw) = headers.get("authorization").and_then(|v| v.to_str().ok())
        && let Some(token) = raw.strip_prefix("Bearer ").or_else(|| raw.strip_prefix("bearer "))
        && constant_time_eq(token, expected)
    {
        return Ok(());
    }

    // ?access_token=<token>
    if let Some(token) = query
        && constant_time_eq(token, expected)
    {
        return Ok(());
    }

    Err("invalid access token".to_string())
}

/// 恒定时间字符串比较，避免通过响应时间逐字节猜测 token。
fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[async_trait]
impl OneBotTransport for HttpWebhook {
    fn kind(&self) -> TransportKind {
        TransportKind::HttpWebhook
    }

    fn bot_ids(&self) -> Vec<i64> {
        self.self_ids.lock().expect("self_ids mutex").clone()
    }

    async fn call(&self, _self_id: i64, _action: &str, _params: Value) -> Result<ApiResponse> {
        // 仅入站：协议端不会通过 webhook 接收我们的请求
        bail!("http_webhook: inbound-only transport cannot call")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers_with(value: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert("authorization", value.parse().expect("header"));
        h
    }

    #[test]
    fn empty_secret_skips_check() {
        assert!(check_token("", &HeaderMap::new(), None).is_ok());
    }

    #[test]
    fn bearer_header_is_accepted() {
        let h = headers_with("Bearer s3cret");
        assert!(check_token("s3cret", &h, None).is_ok());
    }

    #[test]
    fn lowercase_bearer_is_accepted() {
        // 大小写不敏感，避免实现差异导致鉴权莫名失败
        let h = headers_with("bearer s3cret");
        assert!(check_token("s3cret", &h, None).is_ok());
    }

    #[test]
    fn query_token_is_accepted() {
        assert!(check_token("s3cret", &HeaderMap::new(), Some("s3cret")).is_ok());
    }

    #[test]
    fn wrong_token_is_rejected() {
        let h = headers_with("Bearer wrong");
        assert!(check_token("s3cret", &h, None).is_err());
        assert!(check_token("s3cret", &HeaderMap::new(), Some("wrong")).is_err());
        assert!(check_token("s3cret", &HeaderMap::new(), None).is_err());
    }

    #[test]
    fn constant_time_eq_matches_string_equality() {
        assert!(constant_time_eq("abc", "abc"));
        assert!(!constant_time_eq("abc", "abd"));
        assert!(!constant_time_eq("abc", "ab"));
        assert!(constant_time_eq("", ""));
    }

    #[test]
    fn webhook_is_inbound_only() {
        let t = HttpWebhook::new(&HttpWebhookConfig::default());
        assert_eq!(t.kind(), TransportKind::HttpWebhook);
        assert!(!t.kind().can_call());
        assert!(t.bot_ids().is_empty());
    }

    #[tokio::test]
    async fn call_is_refused() {
        let t = HttpWebhook::new(&HttpWebhookConfig::default());
        let err = t
            .call(0, "send_msg", Value::Null)
            .await
            .expect_err("inbound-only must refuse call");
        assert!(err.to_string().contains("inbound-only"), "{err}");
    }

    #[test]
    fn invalid_listen_addr_is_rejected() {
        let t = Arc::new(HttpWebhook::new(&HttpWebhookConfig {
            listen_addr: "not-an-addr".into(),
            ..Default::default()
        }));
        let sink: EventSink = Arc::new(|_| {});
        assert!(t.spawn(sink).is_err());
    }
}