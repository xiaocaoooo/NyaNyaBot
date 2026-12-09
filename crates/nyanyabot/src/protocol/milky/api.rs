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

    // ---- http_status_hint ----

    #[test]
    fn http_status_hint_covers_exactly_the_three_protocol_errors() {
        // 协议文档只定义了这三个 HTTP 层错误；其余一律给空提示，
        // 免得把一个 500 说成「token 不对」把排查方向带偏。
        assert!(http_status_hint(401).contains("access token"));
        assert!(http_status_hint(404).contains("does not exist"));
        assert!(http_status_hint(415).contains("JSON object"));
        for other in [200u16, 204, 400, 403, 429, 500, 502, 503] {
            assert_eq!(http_status_hint(other), "", "{other} 不该被瞎猜原因");
        }
    }

    // ---- normalize_response ----

    #[test]
    fn http_error_wins_over_a_healthy_looking_body() {
        // 反代/网关出错时经常回一个 JSON 错误页，甚至旧的 ok 体。
        // 只要 HTTP 状态不是 200，就必须是 failed，不能被 body 洗白。
        let body = br#"{"status":"ok","retcode":0,"data":{"message_seq":1}}"#;
        let resp = normalize_response(500, "send_group_message", body);
        assert_eq!(resp.status, "failed");
        assert_eq!(resp.retcode, -500, "HTTP 码取负保留可区分性");
        assert_eq!(
            resp.msg, "milky 'send_group_message' returned HTTP 500",
            "msg 要带上 action 与状态码"
        );
        assert_eq!(resp.wording, "", "500 没有定义过的提示，留空而不是编一个");
        assert_eq!(
            resp.data,
            Value::Null,
            "HTTP 错误时不得把 body 当 data 透出去"
        );
    }

    #[test]
    fn retcode_is_the_negated_http_status_across_the_range() {
        // retcode 的构造规则要钉住：调用方靠「负数 = 传输/HTTP 层」判断是否重试。
        for status in [401u16, 403, 404, 415, 429, 500, 503] {
            let resp = normalize_response(status, "a", b"{}");
            assert_eq!(resp.retcode, -i64::from(status));
            assert!(resp.retcode < 0, "HTTP 错误码必须是负数");
            assert_eq!(resp.status, "failed");
        }
    }

    #[test]
    fn empty_and_partial_bodies_are_non_json_failures() {
        for body in [b"".as_slice(), b"   ", b"{", b"[1,", b"OK\n"] {
            let resp = normalize_response(200, "get_status", body);
            assert_eq!(resp.status, "failed", "body={body:?}");
            assert_eq!(resp.retcode, -1, "非 JSON 统一用 -1");
            assert!(resp.msg.contains("non-JSON"), "body={body:?}");
            assert!(resp.wording.is_empty());
        }
        // JSON 数组/标量也是合法 JSON，会走 retcode 推断而不是 non-JSON 分支
        let arr = normalize_response(200, "x", b"[1,2,3]");
        assert_eq!(arr.status, "ok", "数组没有 retcode → 兜底 ok（现行行为）");
        assert_eq!(arr.retcode, 0);
    }

    #[test]
    fn msg_prefers_message_and_falls_back_to_wording() {
        // Milky 用 message，个别实现只给 wording
        // 注：中文响应体只能用 `r#"…"#.as_bytes()`——`br#"…"#` 要求全 ASCII。
        let both = normalize_response(
            200,
            "x",
            r#"{"status":"failed","retcode":-400,"message":"主因","wording":"副因"}"#.as_bytes(),
        );
        assert_eq!(both.msg, "主因", "message 优先于 wording");

        let only_wording = normalize_response(
            200,
            "x",
            r#"{"status":"failed","retcode":-400,"wording":"副因"}"#.as_bytes(),
        );
        assert_eq!(only_wording.msg, "副因");

        // message 存在但不是字符串（对方回了 null）→ 仍应尝试 wording
        let null_msg = normalize_response(
            200,
            "x",
            r#"{"status":"failed","retcode":-1,"message":null,"wording":"副因"}"#.as_bytes(),
        );
        assert_eq!(null_msg.msg, "副因", "非字符串 message 视为没有");

        let neither = normalize_response(200, "x", br#"{"status":"failed","retcode":-1}"#);
        assert_eq!(neither.msg, "");
    }

    #[test]
    fn non_string_status_is_ignored_in_favour_of_retcode() {
        // status 字段必须是字符串才可信，否则回落到 retcode 推断
        let resp = normalize_response(200, "x", br#"{"status":"weird","retcode":0}"#);
        assert_eq!(resp.status, "weird", "字符串就照收，不归一化大小写");

        let resp = normalize_response(200, "x", br#"{"status":200,"retcode":-400}"#);
        assert_eq!(resp.status, "failed", "数字 status 不可信，按 retcode 推断");

        let resp = normalize_response(200, "x", br#"{"status":null,"retcode":0}"#);
        assert_eq!(resp.status, "ok");
    }

    #[test]
    fn data_is_forwarded_verbatim_or_null_when_absent() {
        let obj = normalize_response(200, "x", br#"{"retcode":0,"data":{"a":[1,2],"b":null}}"#);
        assert_eq!(obj.data["a"][1], json!(2), "data 结构必须原样保留");
        assert!(
            obj.data.get("b").expect("b 存在").is_null(),
            "data 里的 null 不能丢字段"
        );

        let arr = normalize_response(200, "get_group_list", br#"{"retcode":0,"data":[]}"#);
        assert_eq!(arr.data, json!([]), "空数组是合法 data，不等于没有");

        let missing = normalize_response(200, "x", br#"{"status":"ok","retcode":0}"#);
        assert_eq!(missing.data, Value::Null, "缺 data 时是 Null 而不是空对象");

        let scalar = normalize_response(200, "x", br#"{"retcode":0,"data":42}"#);
        assert_eq!(scalar.data, json!(42));
    }

    #[test]
    fn retcode_accepts_string_and_float_forms() {
        // 对端把数字打成字符串（JSON 里很常见）也要认出业务码
        let resp = normalize_response(200, "x", br#"{"retcode":"-400"}"#);
        assert_eq!(resp.retcode, -400);
        assert_eq!(resp.status, "failed", "字符串 retcode 同样参与 status 推断");

        let resp = normalize_response(200, "x", br#"{"retcode":" 0 "}"#);
        assert_eq!(resp.retcode, 0);
        assert_eq!(resp.status, "ok");

        // 浮点走 as_f64 as i64，向零截断
        let resp = normalize_response(200, "x", br#"{"retcode":-400.9}"#);
        assert_eq!(resp.retcode, -400, "浮点向零截断，不是四舍五入");
    }

    #[test]
    fn unparsable_retcode_is_treated_as_success() {
        // 行为锁定（不是推荐）：retcode 解析不出来时 unwrap_or(0) 会当成 0，
        // 于是没有 status 字段的响应被判成 ok。对端返回畸形码时会 fail-open。
        let resp = normalize_response(200, "x", br#"{"retcode":"abc"}"#);
        assert_eq!(resp.retcode, 0);
        assert_eq!(resp.status, "ok", "畸形 retcode 当前会被当成成功");

        let resp = normalize_response(200, "x", br#"{"retcode":true}"#);
        assert_eq!(resp.retcode, 0);
        assert_eq!(resp.status, "ok");

        // 但只要对方明确写了 status，就不会被这个兜底洗白
        let resp = normalize_response(200, "x", br#"{"status":"failed","retcode":"abc"}"#);
        assert_eq!(resp.status, "failed");
        assert_eq!(resp.retcode, 0);
    }

    // ---- as_i64 ----

    #[test]
    fn as_i64_truncates_floats_and_saturates_overflow() {
        assert_eq!(as_i64(&json!(42)), Some(42));
        assert_eq!(as_i64(&json!(-42)), Some(-42));
        assert_eq!(as_i64(&json!("42")), Some(42));
        assert_eq!(as_i64(&json!(" -7 ")), Some(-7));
        // 浮点走 as_f64 as i64：向零截断
        assert_eq!(as_i64(&json!(1.9)), Some(1));
        assert_eq!(as_i64(&json!(-1.9)), Some(-1));
        assert_eq!(as_i64(&json!(-0.5)), Some(0));
        // 溢出用饱和转换（Rust 的 float→int cast 语义），不会绕回负数
        assert_eq!(as_i64(&json!(1e30)), Some(i64::MAX));
        assert_eq!(as_i64(&json!(-1e30)), Some(i64::MIN));
        assert_eq!(as_i64(&json!(u64::MAX)), Some(i64::MAX));
        // 非数字/非字符串一律 None
        for v in [json!(null), json!(true), json!("abc"), json!([]), json!({})] {
            assert_eq!(as_i64(&v), None, "{v} 不该被当成整数");
        }
    }

    // ---- endpoint / token 归一化 ----

    #[test]
    fn endpoint_strips_all_trailing_slashes_only() {
        // trim_end_matches('/') 会去掉**全部**尾斜杠，但不动开头空白。
        assert_eq!(MilkyApi::new("http://h:1/", "t").endpoint(), "http://h:1");
        assert_eq!(
            MilkyApi::new("http://h:1///", "t").endpoint(),
            "http://h:1",
            "多个尾斜杠要一次清干净，否则拼出 //api/x"
        );
        // 只有斜杠的输入会被削成空串，于是 check_endpoint 报「empty」
        let only_slash = MilkyApi::new("///", "t");
        assert_eq!(only_slash.endpoint(), "");
        assert!(only_slash.check_endpoint().is_err());
    }

    #[test]
    fn leading_whitespace_is_not_trimmed_and_breaks_validation() {
        // 配置陷阱（按实现锁定）：只清理 endpoint 的**尾部斜杠**，
        // 前导空白保留下来，于是 starts_with("http://") 判定失败。
        // 从聊天窗口粘贴配置时会踩到，错误信息会带上带空白的原值便于发现。
        let api = MilkyApi::new("  http://127.0.0.1:8080", "t");
        assert_eq!(api.endpoint(), "  http://127.0.0.1:8080");
        let err = api
            .check_endpoint()
            .expect_err("前导空白必须让校验失败，不能静默连到奇怪的地方");
        assert!(
            err.to_string()
                .contains("must start with http:// or https://"),
            "实际：{err}"
        );
    }

    #[test]
    fn token_is_stored_verbatim_without_trimming() {
        // token 一个字符都不能改：两端各自 trim 会让 Bearer 对不上，
        // 而这类错误表现为 401，很难看出是配置里的空白造成的。
        assert_eq!(MilkyApi::new("http://h", "  tok  ").token(), "  tok  ");
        assert_eq!(MilkyApi::new("http://h", "").token(), "");
        assert_eq!(
            MilkyApi::new("http://h", "a\nb").token(),
            "a\nb",
            "换行也不动（含换行的 token 会在构造 header 时被拒绝，那是另一层防护）"
        );
    }

    #[tokio::test]
    async fn post_rejects_bad_endpoint_before_touching_the_network() {
        // check_endpoint 是 post() 的第一件事：配置不合法时**立刻**返回 Err，
        // 不会去建连接、也不会走超时。这里不 bind 也不连任何端口。
        for bad in ["", "127.0.0.1:8080", "ws://h", "  http://h"] {
            let api = MilkyApi::new(bad, "t");
            let err = api
                .post("get_status", json!({}))
                .await
                .expect_err("非法 endpoint 必须直接失败");
            let msg = err.to_string();
            assert!(
                msg.contains("milky endpoint"),
                "endpoint=`{bad}` 的错误应指向配置，实际：{msg}"
            );
        }
    }
}
