//! Milky 协议 HTTP 客户端。
//!
//! Milky 的协议端是一个 HTTP 服务器，NyaNyaBot 作为客户端调用
//! `POST {endpoint}/api/{action}`。请求体是**裸参数 JSON**（不包 `params`），
//! 响应固定为 `{"status","retcode","data","message"}`。
//!
//! 两个必须牢记的语义差异：
//!
//! 1. **业务失败也是 HTTP 200**。判断成败必须看 `retcode`（`0` 成功、`-400`
//!    参数错误、`-403` 未登录，其余由协议端自定义）；HTTP 401/404/415 才属于
//!    协议层错误。
//! 2. **无参数也必须传 `{}`**，空 body 会被协议端拒绝。
//!
//! `http://` 与 `https://` 都支持：本机/内网走明文，公网或反代后走 TLS。
//! TLS 由 `hyper-rustls` + webpki 根证书提供，无需额外配置 CA。

use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::header::{AUTHORIZATION, CONTENT_TYPE};
use hyper::{Method, Request};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use serde_json::Value;

use crate::onebot::ob11::ApiResponse;

/// 单次 API 调用超时。Milky 的 API 都是本地 HTTP，正常在毫秒级返回。
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

type HttpClient = Client<HttpsConnector<HttpConnector>, Full<Bytes>>;

/// 连接器：`http://` 直连，`https://` 走 rustls（webpki 根证书，无需自备 CA）。
fn build_https_connector() -> HttpsConnector<HttpConnector> {
    HttpsConnectorBuilder::new()
        .with_webpki_roots()
        .https_or_http()
        .enable_http1()
        .build()
}

/// Milky HTTP API 客户端，一个实例对应一个协议端。
pub struct MilkyApi {
    endpoint: String,
    token: String,
    // Client 内含连接池，构造后复用；`OnceLock` 让「首次调用时再建」成为可能，
    // 这样在 tokio runtime 之外构造 `MilkyApi` 也是安全的。
    client: OnceLock<HttpClient>,
}

impl MilkyApi {
    pub fn new(endpoint: impl Into<String>, token: impl Into<String>) -> Self {
        Self {
            endpoint: endpoint.into().trim_end_matches('/').to_string(),
            token: token.into(),
            client: OnceLock::new(),
        }
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    /// 调用 `POST {endpoint}/api/{action}`，并把 Milky 响应归一化成 OneBot 的
    /// [`ApiResponse`]。
    ///
    /// 只有传输层故障（连接失败、超时、读 body 失败）才返回 `Err`；业务失败与
    /// HTTP 错误码都以 `status="failed"` + 非零 `retcode` 表达，这样插件侧的
    /// 判断逻辑在 OneBot / Milky 下完全一致。
    pub async fn post(&self, action: &str, body: Value) -> Result<ApiResponse> {
        self.check_endpoint()?;

        let url = format!("{}/api/{action}", self.endpoint);
        let payload = serde_json::to_vec(&body)
            .with_context(|| format!("serialize milky '{action}' request body"))?;

        let mut builder = Request::builder()
            .method(Method::POST)
            .uri(&url)
            .header(CONTENT_TYPE, "application/json");
        if !self.token.is_empty() {
            builder = builder.header(AUTHORIZATION, format!("Bearer {}", self.token));
        }
        let request = builder
            .body(Full::new(Bytes::from(payload)))
            .with_context(|| format!("build milky '{action}' request"))?;

        let client = self.client()?;
        let response = tokio::time::timeout(REQUEST_TIMEOUT, client.request(request))
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "milky '{action}' request to {url} timed out after {}s",
                    REQUEST_TIMEOUT.as_secs()
                )
            })?
            .with_context(|| format!("milky '{action}' request to {url} failed"))?;

        let status = response.status().as_u16();
        let raw = response
            .into_body()
            .collect()
            .await
            .with_context(|| format!("read milky '{action}' response body"))?
            .to_bytes();

        Ok(normalize_response(status, action, &raw))
    }

    /// 校验 endpoint 形态。`http://` 与 `https://` 都接受；其它 scheme 属于配置
    /// 错误而不是运行期问题，所以尽早给出明确错误。
    fn check_endpoint(&self) -> Result<()> {
        if self.endpoint.is_empty() {
            bail!("milky endpoint is empty");
        }
        if !self.endpoint.starts_with("http://") && !self.endpoint.starts_with("https://") {
            bail!(
                "milky endpoint '{}' must start with http:// or https://",
                self.endpoint
            );
        }
        Ok(())
    }

    fn client(&self) -> Result<HttpClient> {
        if let Some(client) = self.client.get() {
            return Ok(client.clone());
        }
        let client: HttpClient =
            Client::builder(TokioExecutor::new()).build(build_https_connector());
        // 并发首次调用时可能有人抢先 set，忽略失败并复用已存值。
        let _ = self.client.set(client);
        self.client
            .get()
            .cloned()
            .context("milky http client is not initialized")
    }
}

/// 把 Milky 的响应（或 HTTP 错误）归一化成 OneBot v11 的 [`ApiResponse`]。
fn normalize_response(http_status: u16, action: &str, raw: &[u8]) -> ApiResponse {
    if http_status != 200 {
        return ApiResponse {
            status: "failed".to_string(),
            // Milky 业务码恒为负数，HTTP 层错误也用负数保留可区分性。
            retcode: -i64::from(http_status),
            msg: format!("milky '{action}' returned HTTP {http_status}"),
            wording: http_status_hint(http_status).to_string(),
            ..Default::default()
        };
    }

    let Ok(parsed) = serde_json::from_slice::<Value>(raw) else {
        return ApiResponse {
            status: "failed".to_string(),
            retcode: -1,
            msg: format!("milky '{action}' returned a non-JSON body"),
            ..Default::default()
        };
    };

    let retcode = parsed.get("retcode").and_then(as_i64).unwrap_or(0);
    // 正常情况协议端一定给 `status`，缺省时按 retcode 推断作为兜底。
    let status = parsed
        .get("status")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| {
            if retcode == 0 {
                "ok".to_string()
            } else {
                "failed".to_string()
            }
        });
    // Milky 用 `message` 承载错误描述；个别实现同时给 `wording`。
    let msg = parsed
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| parsed.get("wording").and_then(Value::as_str))
        .unwrap_or_default()
        .to_string();

    ApiResponse {
        status,
        retcode,
        msg,
        data: parsed.get("data").cloned().unwrap_or(Value::Null),
        ..Default::default()
    }
}

/// HTTP 层错误码的排查提示。协议层只有这三类错误，其余都是实现自定义。
fn http_status_hint(status: u16) -> &'static str {
    match status {
        401 => "unauthorized: access token is missing or wrong",
        404 => "not found: endpoint path or api action does not exist",
        415 => "unsupported media type: request body must be a JSON object",
        _ => "",
    }
}

fn as_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ok_response_normalized() {
        let raw = br#"{"status":"ok","retcode":0,"data":{"message_seq":42},"message":""}"#;
        let resp = normalize_response(200, "send_group_message", raw);
        assert_eq!(resp.status, "ok");
        assert_eq!(resp.retcode, 0);
        assert_eq!(resp.data["message_seq"], json!(42));
        assert!(resp.msg.is_empty());
    }

    #[test]
    fn business_failure_is_not_an_http_error() {
        // 业务失败也发 HTTP 200，必须靠 retcode 分辨。
        let raw = br#"{"status":"failed","retcode":-400,"message":"bad group_id"}"#;
        let resp = normalize_response(200, "send_group_message", raw);
        assert_eq!(resp.status, "failed");
        assert_eq!(resp.retcode, -400);
        assert_eq!(resp.msg, "bad group_id");
        assert_eq!(resp.data, Value::Null);
    }

    #[test]
    fn http_error_becomes_failed_response() {
        let resp = normalize_response(401, "get_login_info", b"");
        assert_eq!(resp.status, "failed");
        assert_eq!(resp.retcode, -401);
        assert!(resp.wording.contains("access token"));

        let resp = normalize_response(404, "get_login_info", b"");
        assert_eq!(resp.retcode, -404);
        let resp = normalize_response(415, "get_login_info", b"");
        assert_eq!(resp.retcode, -415);
    }

    #[test]
    fn non_json_body_becomes_failed_response() {
        let resp = normalize_response(200, "get_login_info", b"<html>oops</html>");
        assert_eq!(resp.status, "failed");
        assert_eq!(resp.retcode, -1);
        assert!(resp.msg.contains("non-JSON"));
    }

    #[test]
    fn missing_status_is_inferred_from_retcode() {
        let resp = normalize_response(200, "x", br#"{"retcode":0,"data":1}"#);
        assert_eq!(resp.status, "ok");
        let resp = normalize_response(200, "x", br#"{"retcode":-403}"#);
        assert_eq!(resp.status, "failed");
    }

    #[test]
    fn endpoint_validation() {
        let ok = MilkyApi::new("http://127.0.0.1:8080/", "t");
        assert_eq!(ok.endpoint(), "http://127.0.0.1:8080");
        assert!(ok.check_endpoint().is_ok());

        // https 也是合法配置：内网穿透 / 反代场景会用到 TLS。
        let tls = MilkyApi::new("https://127.0.0.1:8443", "t");
        assert!(tls.check_endpoint().is_ok());

        let empty = MilkyApi::new("", "");
        assert!(empty.check_endpoint().is_err());

        let junk = MilkyApi::new("127.0.0.1:8080", "");
        assert!(junk.check_endpoint().is_err());
    }
}
