//! HTTP API 传输：我们主动向协议端 POST 一次 action。
//!
//! # 与 WS 传输的关键差别
//!
//! **无状态**：每次 `call` 独立建一次请求，不存在连接、重连、在途请求的概念。
//! 因此实现比 [super::forwardws] 简单得多，但也**没有服务端主动推事件**的能力 ——
//! 事件必须靠反向 WS 或 webhook 进来。
//!
//! # OneBot v11 HTTP API 约定
//!
//! ```text
//! POST {base_url}/{action}
//! body = params 对象（无参数时传 {}）
//! ← {"status":"ok","retcode":0,"data":{...}}
//! ```
//!
//! # 错误码归一化
//!
//! 两个层次要分开：
//! - **HTTP 层失败**（404/500/超时）→ 传输错误，`failed` + 负 retcode
//! - **业务失败**（HTTP 200 但 `retcode != 0`）→ 正常响应，交给调用方判断
//!
//! 混为一谈会让插件无法区分「协议端没起来」和「参数错了」。

use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::header::{AUTHORIZATION, CONTENT_TYPE};
use hyper::{Method, Request};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use serde_json::Value;

use super::ob11::ApiResponse;
use super::transport::{OneBotTransport, TransportKind};
use crate::config::HttpApiConfig;

type HttpClient = Client<HttpsConnector<HttpConnector>, Full<Bytes>>;

/// 连接器：`http://` 直连，`https://` 走 rustls（webpki 根证书）。
fn build_https_connector() -> HttpsConnector<HttpConnector> {
    HttpsConnectorBuilder::new()
        .with_webpki_roots()
        .https_or_http()
        .enable_http1()
        .build()
}

/// HTTP API 传输。
pub struct HttpApi {
    settings: HttpApiConfig,
    client: OnceLock<HttpClient>,
    timeout: Duration,
    /// 已识别提供者：首次成功调用后惰性探测。
    provider: std::sync::Arc<std::sync::Mutex<Option<nyanyabot_connect::platform::ImProvider>>>,
    /// 防并发重复探测。
    detecting: tokio::sync::Mutex<()>,
}

impl HttpApi {
    pub fn new(settings: &HttpApiConfig) -> Self {
        Self {
            settings: settings.clone(),
            client: OnceLock::new(),
            timeout: Duration::from_secs(settings.timeout_secs.max(1)),
            provider: std::sync::Arc::new(std::sync::Mutex::new(None)),
            detecting: tokio::sync::Mutex::new(()),
        }
    }

    fn client(&self) -> HttpClient {
        self.client
            .get_or_init(|| Client::builder(TokioExecutor::new()).build(build_https_connector()))
            .clone()
    }

    /// `POST {base_url}/{action}`。
    async fn post(&self, action: &str, params: Value) -> Result<ApiResponse> {
        if self.settings.base_url.trim().is_empty() {
            bail!("http_api: base_url is not configured");
        }
        let base = self.settings.base_url.trim_end_matches('/');
        let url = format!("{base}/{action}");

        // OneBot v11：无参数时仍要传 `{}`，空 body 会被部分实现拒绝
        let body = if params.is_null() {
            Value::Object(Default::default())
        } else {
            params
        };
        let payload = serde_json::to_vec(&body).context("http_api: serialize params")?;

        let mut builder = Request::builder()
            .method(Method::POST)
            .uri(&url)
            .header(CONTENT_TYPE, "application/json");
        if !self.settings.access_token.is_empty() {
            builder = builder.header(
                AUTHORIZATION,
                format!("Bearer {}", self.settings.access_token),
            );
        }
        let request = builder
            .body(Full::new(Bytes::from(payload)))
            .with_context(|| format!("http_api: build request for '{action}'"))?;

        let response = tokio::time::timeout(self.timeout, self.client().request(request))
            .await
            .map_err(|_| anyhow::anyhow!("http_api: '{action}' timed out"))?
            .with_context(|| format!("http_api: send '{action}'"))?;

        let status = response.status().as_u16();
        let raw = response
            .into_body()
            .collect()
            .await
            .context("http_api: read body")?
            .to_bytes();

        Ok(normalize_response(status, action, &raw))
    }
}

impl HttpApi {
    /// 惰性探测提供者：只在第一次有效调用时执行一次。
    async fn ensure_provider_detected(&self) {
        if self.provider.lock().expect("provider mutex").is_some() {
            return;
        }
        let _guard = self.detecting.lock().await;
        if self.provider.lock().expect("provider mutex").is_some() {
            return;
        }

        if let Ok(resp) = self.post("get_version_info", serde_json::Value::Null).await {
            let detected = nyanyabot_connect::platform::provider_from_version_info(&resp.data);
            tracing::info!(provider = detected.name(), "http_api: provider identified");
            let quirks = nyanyabot_connect::platform::ProviderQuirks::of(&detected);
            if let Some(note) = quirks.stability_note() {
                tracing::warn!(note, "http_api: provider stability note");
            }
            *self.provider.lock().expect("provider mutex") = Some(detected);
        }
    }
}

#[async_trait]
impl OneBotTransport for HttpApi {
    fn kind(&self) -> TransportKind {
        TransportKind::HttpApi
    }

    fn bot_ids(&self) -> Vec<i64> {
        // HTTP API 是无状态出站通道：不持有会话，也就无从得知有哪些 bot。
        // 返回空表示「不声明拥有任何 bot」，路由时会退回 `self_id` 指定的传输
        // 或单传输推断，不会被误判为「覆盖了某只 bot」。
        Vec::new()
    }

    async fn call(&self, _self_id: i64, action: &str, params: Value) -> Result<ApiResponse> {
        // ── 平台差异拦截（与 Connect 共用同一份表）──
        self.ensure_provider_detected().await;
        {
            let guard = self.provider.lock().expect("provider mutex");
            if let Some(detected) = guard.as_ref()
                && !nyanyabot_connect::platform::ProviderQuirks::of(detected).supports(action)
            {
                let name = detected.name().to_string();
                drop(guard);
                return Ok(ApiResponse {
                    status: "failed".to_string(),
                    retcode: crate::protocol::UNSUPPORTED_ACTION_RETCODE,
                    msg: format!("action '{}' is not supported by {name}", action),
                    ..Default::default()
                });
            }
        }

        self.post(action, params).await
    }
}

/// 把 HTTP 响应归一化成 OneBot v11 的 [`ApiResponse`]。
///
/// 关键区分见模块文档：HTTP 层失败与业务失败不能混。
fn normalize_response(http_status: u16, action: &str, raw: &[u8]) -> ApiResponse {
    if http_status != 200 {
        return ApiResponse {
            status: "failed".to_string(),
            // 负值保留可区分性，且不与业务 retcode 的正负约定冲突
            retcode: -i64::from(http_status),
            msg: format!("http_api '{action}' returned HTTP {http_status}"),
            ..Default::default()
        };
    }

    let Ok(parsed) = serde_json::from_slice::<Value>(raw) else {
        return ApiResponse {
            status: "failed".to_string(),
            retcode: -1,
            msg: format!("http_api '{action}' returned a non-JSON body"),
            ..Default::default()
        };
    };

    let retcode = parsed.get("retcode").and_then(Value::as_i64).unwrap_or(0);
    // 协议端一定给 status；缺省时按 retcode 推断作为兜底
    let status = parsed
        .get("status")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| {
            if retcode == 0 {
                "ok".into()
            } else {
                "failed".into()
            }
        });

    ApiResponse {
        status,
        retcode,
        msg: parsed
            .get("msg")
            .or_else(|| parsed.get("message"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        wording: parsed
            .get("wording")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        data: parsed.get("data").cloned().unwrap_or(Value::Null),
        echo: parsed
            .get("echo")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_error_becomes_failed_response() {
        let resp = normalize_response(404, "send_msg", b"");
        assert_eq!(resp.status, "failed");
        assert_eq!(resp.retcode, -404);
        assert!(resp.msg.contains("HTTP 404"));
    }

    #[test]
    fn non_json_body_becomes_failed_response() {
        let resp = normalize_response(200, "send_msg", b"not json");
        assert_eq!(resp.status, "failed");
        assert_eq!(resp.retcode, -1);
        assert!(resp.msg.contains("non-JSON"));
    }

    #[test]
    fn business_success_is_ok() {
        let resp = normalize_response(
            200,
            "send_msg",
            br#"{"status":"ok","retcode":0,"data":{"message_id":42}}"#,
        );
        assert_eq!(resp.status, "ok");
        assert_eq!(resp.retcode, 0);
        assert_eq!(resp.data["message_id"], serde_json::json!(42));
    }

    #[test]
    fn business_failure_is_reported_not_swallowed() {
        // HTTP 200 + retcode=-403：业务失败，必须原样透出而不是当成功
        let resp = normalize_response(
            200,
            "send_msg",
            br#"{"status":"failed","retcode":-403,"msg":"not logged in"}"#,
        );
        assert_eq!(resp.status, "failed");
        assert_eq!(resp.retcode, -403);
        assert_eq!(resp.msg, "not logged in");
    }

    #[test]
    fn status_falls_back_to_retcode_when_missing() {
        let ok = normalize_response(200, "x", br#"{"retcode":0,"data":null}"#);
        assert_eq!(ok.status, "ok");
        let bad = normalize_response(200, "x", br#"{"retcode":100}"#);
        assert_eq!(bad.status, "failed");
    }

    #[test]
    fn message_field_alias_is_accepted() {
        // 部分实现用 `message` 而不是 `msg`
        let resp = normalize_response(200, "x", br#"{"retcode":0,"message":"done"}"#);
        assert_eq!(resp.msg, "done");
    }

    #[test]
    fn transport_does_not_claim_any_bot() {
        // 无状态出站通道不应声称覆盖某只 bot，否则会抢占路由
        let t = HttpApi::new(&HttpApiConfig::default());
        assert!(t.bot_ids().is_empty());
        assert_eq!(t.kind(), TransportKind::HttpApi);
        assert!(t.kind().can_call());
    }

    #[tokio::test]
    async fn empty_base_url_errors() {
        let t = HttpApi::new(&HttpApiConfig::default());
        let err = t
            .call(0, "send_msg", Value::Null)
            .await
            .expect_err("empty base_url must fail");
        assert!(err.to_string().contains("base_url"), "{err}");
    }
}
