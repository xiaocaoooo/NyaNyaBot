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
    // The production module talks hyper directly; the test peer is an axum app.
    use axum::Router;
    use axum::extract::State;
    use axum::http::HeaderMap;
    use axum::response::IntoResponse;
    use serde_json::json;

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

    #[tokio::test]
    async fn a_whitespace_only_base_url_is_refused_before_the_request() {
        // yaml 里 `base_url: "   "` 等价于没填。若守卫只判 `is_empty()`，就会拼出
        // `   /send_msg`，最终报错是 hyper 的 invalid URI，完全看不出是配置为空。
        let t = HttpApi::new(&HttpApiConfig {
            base_url: "   ".into(),
            ..Default::default()
        });
        let err = t
            .call(1, "send_msg", Value::Null)
            .await
            .expect_err("空白 base_url 必须拒绝");
        assert_eq!(err.to_string(), "http_api: base_url is not configured");
    }

    // ─────────────────────────────────────────────────────────────────────────
    // normalize_response：HTTP 层与业务层的边界，以及「宽松解析」的代价
    // ─────────────────────────────────────────────────────────────────────────

    #[test]
    fn only_exactly_http_200_counts_as_a_transport_success() {
        // 判定是 `!= 200`，不是 `!(2xx)`。201/204 会被判成传输失败——
        // 这与 `protocol/satori/api.rs` 的 `200..300` 窗口是**两套不同约定**，
        // 两边各自钉住：谁「顺手统一成 2xx」，这里会立刻变红而不是静默漂移。
        assert_eq!(
            normalize_response(200, "x", br#"{"retcode":0}"#).status,
            "ok"
        );

        let created = normalize_response(201, "x", br#"{"retcode":0,"data":{"id":7}}"#);
        assert_eq!(created.status, "failed");
        assert_eq!(created.retcode, -201);
        assert_eq!(
            created.data,
            Value::Null,
            "非 200 时响应体整段不解析，data 只能是 Null"
        );

        assert_eq!(normalize_response(204, "x", b"").retcode, -204);
        assert_eq!(normalize_response(302, "x", b"").retcode, -302);
    }

    #[test]
    fn an_http_failure_names_the_action_and_the_status_in_the_message() {
        // 同一次运行里可能有几十只 bot 在发不同 action。msg 不带 action 名，
        // 线上出现 500 时只能靠猜定位；retcode 取负是为了不和业务码共用数轴。
        let resp = normalize_response(500, "get_group_member_list", b"<html>gateway</html>");
        assert_eq!(resp.status, "failed");
        assert_eq!(resp.retcode, -500);
        assert_eq!(
            resp.msg, "http_api 'get_group_member_list' returned HTTP 500",
            "错误文案必须同时含 action 与状态码"
        );
        assert_eq!(resp.data, Value::Null, "网关 HTML 不该混进 data");
        assert_eq!(resp.wording, "");
        assert_eq!(resp.echo, "");
    }

    #[test]
    fn an_http_404_and_a_business_retcode_of_minus_404_collapse_to_one_code() {
        // 现实歧义（按现状锁定，非理想设计）：HTTP 层失败编码成负 retcode，
        // 而业务失败体里的 retcode 是**原样透传**的，部分实现就填负数。
        // 两者可能撞成同一个数，status 也都是 "failed"，只有 msg 能区分——
        // 所以插件不能靠 `retcode < 0` 判断「协议端没起来」。
        let transport = normalize_response(404, "send_msg", b"");
        let business = normalize_response(200, "send_msg", br#"{"retcode":-404,"msg":"no route"}"#);
        assert_eq!(transport.retcode, business.retcode);
        assert_eq!(transport.status, business.status);
        assert_eq!(transport.msg, "http_api 'send_msg' returned HTTP 404");
        assert_eq!(business.msg, "no route");
    }

    #[test]
    fn any_json_document_without_a_retcode_is_read_as_success() {
        // 缺 retcode 一律当 0。取舍的代价必须写清楚：`null`、`[]`、`"nope"`
        // 这些**根本不是 OneBot 响应**的 body 也会被判成功——反向代理兜底页
        // 或空实现返回的就是这种东西。插件只能靠 data 是否为 Null 二次判断。
        for body in ["null", "[]", "{}", "\"nope\"", "[1,2,3]", "123"] {
            let resp = normalize_response(200, "get_login_info", body.as_bytes());
            assert_eq!(resp.status, "ok", "body `{body}`");
            assert_eq!(resp.retcode, 0, "body `{body}`");
            assert_eq!(resp.data, Value::Null, "body `{body}`");
        }
    }

    #[test]
    fn a_string_typed_retcode_becomes_zero_and_therefore_ok() {
        // TS 侧把 retcode 序列化成 `"1400"` 是真实事故（JS 没有整数类型）。
        // `and_then(Value::as_i64)` 取不到就当缺失，兜底 0，于是**失败被读成成功**。
        // 这条按现状锁定：真要改成严格解析或容忍数字字符串，必须连同本测试一起改，
        // 因为它记录的是「插件当前会静默吞掉这类失败」这一事实。
        let resp = normalize_response(200, "send_msg", br#"{"retcode":"1400","msg":"bad param"}"#);
        assert_eq!(resp.retcode, 0, "非整数 retcode 当缺失处理");
        assert_eq!(resp.status, "ok", "retcode 0 → 兜底推断为 ok（误判）");
        assert_eq!(resp.msg, "bad param", "msg 是唯一还能看出真相的字段");
    }

    #[test]
    fn a_float_or_null_retcode_turns_a_real_failure_into_a_success() {
        // `retcode` 是**上游可控**字段，而下面这些形态都不是理论构造：
        // JS/TS 侧的序列化会把整数写成 `500.0`；失败分支漏赋值会写出 `"retcode":null`。
        // `as_i64()` 对它们一律返回 None，`unwrap_or(0)` 再兜底成 0 —— 于是
        // `if resp.retcode != 0 { 重试/上报 }` 这条分支永远不进，插件拿着上游的
        // 明确报错向用户回执「已发送」。
        for (body, why, want_msg) in [
            (
                r#"{"retcode":500.0,"msg":"internal error"}"#,
                "浮点 500.0",
                "internal error",
            ),
            (
                r#"{"retcode":null,"msg":"internal error"}"#,
                "null",
                "internal error",
            ),
            (
                r#"{"retcode":1.5,"msg":"bad param"}"#,
                "非整数浮点",
                "bad param",
            ),
            (r#"{"retcode":true,"msg":"bad param"}"#, "布尔", "bad param"),
        ] {
            let resp = normalize_response(200, "send_msg", body.as_bytes());
            assert_eq!(resp.retcode, 0, "{why} 被当作缺失，兜底成 0");
            assert_eq!(resp.status, "ok", "{why} → 兜底推断成 ok，失败被吞");
            assert_eq!(resp.msg, want_msg, "{why} 时 msg 是唯一还能看出真相的字段");
        }

        // 对照组：同一个数写成**整数**就正常判失败 —— 决定命运的是类型，不是大小。
        let integer_form = normalize_response(
            200,
            "send_msg",
            br#"{"retcode":500,"msg":"internal error"}"#,
        );
        assert_eq!(integer_form.retcode, 500);
        assert_eq!(integer_form.status, "failed");
    }

    #[test]
    fn msg_wins_over_the_message_alias_when_both_are_present() {
        // 部分实现用 `message`，v11 标准是 `msg`。两个都在时必须优先标准字段，
        // 否则同一条响应在不同实现下会暴露不同文案。
        let both = normalize_response(
            200,
            "x",
            br#"{"retcode":0,"msg":"standard","message":"alias"}"#,
        );
        assert_eq!(both.msg, "standard", "msg 优先，别名只做兜底");
        let alias = normalize_response(200, "x", br#"{"retcode":0,"message":"alias"}"#);
        assert_eq!(alias.msg, "alias");
    }

    #[test]
    fn a_non_string_status_or_echo_degrades_to_the_fallback_instead_of_a_string() {
        // `status: 123` / `echo: 42` 类型不符时按「缺失」处理：status 走 retcode
        // 兜底、echo 归一成空串。若把 "123" 塞进 String，下游 `match status` 会
        // 既不等于 "ok" 也不等于 "failed"，落进无人处理的分支。
        let resp = normalize_response(
            200,
            "x",
            br#"{"status":123,"retcode":7,"echo":42,"wording":null,"data":{"a":1},"msg":null}"#,
        );
        assert_eq!(resp.status, "failed", "status 类型不符 → 按 retcode=7 推断");
        assert_eq!(resp.retcode, 7);
        assert_eq!(resp.echo, "", "非字符串 echo 归一成空串而不是 \"42\"");
        assert_eq!(resp.wording, "");
        assert_eq!(resp.msg, "");
        assert_eq!(
            resp.data["a"],
            serde_json::json!(1),
            "data 与类型错误字段无关"
        );
    }

    #[test]
    fn wording_survives_because_it_is_the_user_facing_text() {
        // v11 里 wording 是「可直接展示给用户」的文案，msg 面向开发者。
        // 丢掉 wording 就等于逼宿主把内部错误直接甩到群里。
        let resp = normalize_response(
            200,
            "send_msg",
            r#"{"status":"failed","retcode":1400,"msg":"invalid param","wording":"消息内容不合规"}"#
                .as_bytes(),
        );
        assert_eq!(resp.wording, "消息内容不合规");
        assert_eq!(resp.msg, "invalid param", "msg 与 wording 不得互相覆盖");
        assert_eq!(resp.retcode, 1400);
        assert_eq!(resp.status, "failed");
    }

    // ─────────────────────────────────────────────────────────────────────────
    // 出站请求：真的发到线上的是什么
    // ─────────────────────────────────────────────────────────────────────────

    #[derive(Clone)]
    struct FakePeer {
        /// `get_version_info` 的 canned data，用来让宿主探测出指定 provider。
        version_data: Value,
        hits: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    /// Answers like a OneBot v11 peer **and echoes what it saw on the wire**, so
    /// tests can assert on the request itself, not only on the parsed response.
    async fn fake_peer(
        State(peer): State<FakePeer>,
        uri: axum::http::Uri,
        headers: HeaderMap,
        raw: String,
    ) -> axum::Json<Value> {
        peer.hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let action = uri.path().trim_start_matches('/').to_string();
        if action == "get_version_info" {
            return axum::Json(json!({"status":"ok","retcode":0,"data": peer.version_data}));
        }
        let body: Value = serde_json::from_str(&raw).unwrap_or(Value::String(raw));
        let header = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("<absent>")
                .to_string()
        };
        axum::Json(json!({
            "status": "ok",
            "retcode": 0,
            "data": {
                "path": uri.path(),
                "action": action,
                "body": body,
                "authorization": header(AUTHORIZATION.as_str()),
                "content_type": header(CONTENT_TYPE.as_str()),
            }
        }))
    }

    /// Loopback listener on an OS-assigned port (never a fixed one).
    async fn serve_peer(
        version_data: Value,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::Arc;
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let peer = FakePeer {
            version_data,
            hits: hits.clone(),
        };
        let app = Router::new().fallback(fake_peer).with_state(peer);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local_addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), hits)
    }

    #[tokio::test]
    async fn the_action_is_appended_with_exactly_one_separator() {
        // `base_url` 配成 `http://h:5700/` 是常见写法。若不在拼接前剥尾斜杠，
        // URL 会变成 `//send_msg`，而相当一部分实现把它当另一个路由直接 404。
        let (base, _hits) = serve_peer(Value::Null).await;
        for suffix in ["", "/", "//"] {
            let t = HttpApi::new(&HttpApiConfig {
                base_url: format!("{base}{suffix}"),
                ..Default::default()
            });
            let resp = t
                .call(1, "get_group_list", Value::Null)
                .await
                .expect("call");
            assert_eq!(
                resp.data["path"], "/get_group_list",
                "base_url 以 {suffix:?} 结尾时拼出的路径必须只有一个前导斜杠"
            );
        }
    }

    #[tokio::test]
    async fn an_empty_access_token_sends_no_authorization_header_at_all() {
        // 用 `<absent>` 哨兵区分「头不存在」与「头存在但为空」：
        // 发出空的 `Authorization:` 会被一些实现当成非法 token 直接 401，
        // 比不带更难排查。
        let (base, _hits) = serve_peer(Value::Null).await;
        let anonymous = HttpApi::new(&HttpApiConfig {
            base_url: base.clone(),
            access_token: String::new(),
            ..Default::default()
        });
        let resp = anonymous
            .call(1, "get_login_info", Value::Null)
            .await
            .expect("call");
        assert_eq!(
            resp.data["authorization"], "<absent>",
            "空 token 时该头必须缺席"
        );
        assert_eq!(
            resp.data["content_type"], "application/json",
            "Content-Type 与 token 无关，必须始终带上"
        );

        let keyed = HttpApi::new(&HttpApiConfig {
            base_url: base,
            access_token: "s3cret".into(),
            ..Default::default()
        });
        let resp = keyed
            .call(1, "get_login_info", Value::Null)
            .await
            .expect("call");
        assert_eq!(resp.data["authorization"], "Bearer s3cret");
    }

    #[tokio::test]
    async fn a_null_param_set_is_posted_as_an_empty_object_not_an_empty_body() {
        // 模块注释里的硬约定：无参数也要传 `{}`。空 body 会被部分实现按
        // `Content-Length: 0` 拒绝；传字面量 `null` 则会让服务端解参直接抛类型错。
        let (base, _hits) = serve_peer(Value::Null).await;
        let t = HttpApi::new(&HttpApiConfig {
            base_url: base,
            ..Default::default()
        });

        let resp = t
            .call(1, "get_group_list", Value::Null)
            .await
            .expect("call");
        assert_eq!(
            resp.data["body"],
            json!({}),
            "params 为 null 必须序列化成 {{}} 而不是空体或 null"
        );

        // 非 null 参数必须原样透传，不能被「优化」掉任何字段。
        let resp = t
            .call(
                1,
                "send_msg",
                json!({"user_id": 10001, "message": [{"type":"text","data":{"text":"hi"}}], "auto_escape": false}),
            )
            .await
            .expect("call");
        assert_eq!(resp.data["action"], "send_msg");
        assert_eq!(resp.data["body"]["user_id"], json!(10001));
        assert_eq!(resp.data["body"]["auto_escape"], json!(false));
        assert_eq!(resp.data["body"]["message"][0]["type"], "text");
    }

    // ─────────────────────────────────────────────────────────────────────────
    // 平台差异本地拦截
    // ─────────────────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn an_unsupported_action_is_blocked_locally_without_a_second_request() {
        // 差异表命中时不该再发一次注定失败的往返；更关键的是插件拿到的是宿主
        // 统一的 1404，而不是各家实现五花八门的错误码。
        let (base, hits) = serve_peer(json!({"app_name": "PicoOnebot"})).await;
        let t = HttpApi::new(&HttpApiConfig {
            base_url: base,
            ..Default::default()
        });

        // 第一次调用顺带完成 provider 探测（PicoOnebot 无群管理、无戳一戳）。
        let probe = t
            .call(1, "get_login_info", Value::Null)
            .await
            .expect("call");
        assert_eq!(probe.data["action"], "get_login_info");
        let after_probe = hits.load(std::sync::atomic::Ordering::SeqCst);

        let blocked = t
            .call(1, "set_group_ban", json!({"group_id": 1}))
            .await
            .expect("本地拦截返回 Ok(failed)，不是 Err");
        assert_eq!(blocked.status, "failed");
        assert_eq!(
            blocked.retcode,
            crate::protocol::UNSUPPORTED_ACTION_RETCODE,
            "必须用宿主统一的 1404，插件才能跨协议一致判断"
        );
        assert_eq!(blocked.retcode, 1404);
        assert_eq!(
            blocked.msg, "action 'set_group_ban' is not supported by PicoOnebot",
            "msg 要同时给出 action 与 provider，否则插件作者会去查自己的参数"
        );
        assert_eq!(blocked.data, Value::Null);
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            after_probe,
            "被本地拦截的动作一个请求都不该发出去"
        );

        // 反证：同一路径上「被允许」的动作必须真的产生一次往返，
        // 否则上面那条「hits 没变」的断言毫无意义（服务器根本没在计数）。
        let allowed = t
            .call(1, "send_group_msg", json!({"group_id": 1}))
            .await
            .expect("call");
        assert_eq!(allowed.data["action"], "send_group_msg");
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            after_probe + 1,
            "未被拦截时必须有一次真实往返"
        );
    }

    #[tokio::test]
    async fn an_unrecognized_provider_is_never_blocked_locally() {
        // 与上一条成对：未识别实现按全能力放行——宁可让协议端拒绝，也不要在
        // 本地错拦实际可用的动作。少了这条，「默认拒绝」式的反向改动会静默通过。
        let (base, hits) = serve_peer(json!({"app_name": "MyOwnOneBot"})).await;
        let t = HttpApi::new(&HttpApiConfig {
            base_url: base,
            ..Default::default()
        });
        let resp = t
            .call(1, "set_group_ban", json!({"group_id": 1}))
            .await
            .expect("call");
        assert_eq!(resp.status, "ok", "未识别平台不得本地拦截");
        assert_eq!(
            resp.data["action"], "set_group_ban",
            "动作必须真的转发到对端"
        );
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "1 次探测 + 1 次转发"
        );
    }

    #[tokio::test]
    async fn the_provider_is_probed_exactly_once_across_calls() {
        // 若每次都重新 get_version_info，每个动作都要多一次往返（延迟翻倍），
        // 且协议端会看到大量重复探测。provider 是 Arc<Mutex<Option<_>>> 缓存。
        let (base, hits) = serve_peer(json!({"app_name": "NapCat"})).await;
        let t = HttpApi::new(&HttpApiConfig {
            base_url: base,
            ..Default::default()
        });
        for action in ["get_login_info", "get_group_list", "send_group_msg"] {
            let resp = t.call(1, action, Value::Null).await.expect("call");
            assert_eq!(resp.data["action"], action, "{action} 必须真的转发出去");
        }
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            4,
            "1 次探测 + 3 次调用；探测不得重复"
        );
    }

    // ─────────────────────────────────────────────────────────────────────────
    // 超时
    // ─────────────────────────────────────────────────────────────────────────

    #[test]
    fn a_zero_second_timeout_is_clamped_up_instead_of_being_instant() {
        // `timeout_secs: 0` 若直通 `tokio::time::timeout`，每个请求都会在同一个
        // poll 里立即超时——表现是「协议端明明在线却全量失败」。max(1) 是兜底。
        let zero = HttpApiConfig {
            base_url: "http://h:1".into(),
            timeout_secs: 0,
            ..Default::default()
        };
        assert_eq!(HttpApi::new(&zero).timeout, Duration::from_secs(1));

        let big = HttpApiConfig {
            base_url: "http://h:1".into(),
            timeout_secs: 45,
            ..Default::default()
        };
        assert_eq!(HttpApi::new(&big).timeout, Duration::from_secs(45));

        let unset = HttpApiConfig::default();
        assert_eq!(
            HttpApi::new(&unset).timeout,
            Duration::from_secs(unset.timeout_secs.max(1)),
            "默认配置不得被 clamp 改写"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_peer_times_out_naming_the_action() {
        // 协议端 accept 了 TCP 却从不回字节（进程假死、反向代理的上游挂了）时，
        // 没有超时这一次 call 会永远挂着，插件侧表现为「发消息毫无反应」。
        //
        // 用 paused 虚拟时钟：不睡任何真实时长，运行时无事可做时直接把时钟推到
        // deadline，因此这条既是确定性的、也是瞬时的。
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local_addr");
        // 只 accept、绝不写回任何字节；socket 由 accepted 集合持有到测试结束。
        let silencer = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });

        let t = HttpApi::new(&HttpApiConfig {
            base_url: format!("http://{addr}"),
            timeout_secs: 3,
            ..Default::default()
        });
        let err = t
            .call(1, "send_group_msg", json!({"content": "hi"}))
            .await
            .expect_err("对端不应答必须超时而不是永挂");
        assert_eq!(
            err.to_string(),
            "http_api: 'send_group_msg' timed out",
            "超时错误必须带 action，且不能是 context 包过的 send 失败"
        );
        silencer.abort();
    }

    // ─────────────────────────────────────────────────────────────────────────
    // 跨适配器口径
    // ─────────────────────────────────────────────────────────────────────────

    #[derive(Clone, Copy)]
    struct FixedResponse {
        status: axum::http::StatusCode,
        body: &'static str,
    }

    async fn fixed(State(r): State<FixedResponse>) -> axum::response::Response {
        if r.body.is_empty() {
            r.status.into_response()
        } else {
            (r.status, r.body).into_response()
        }
    }

    /// Serves one fixed status on an OS-assigned loopback port, so **both** HTTP
    /// adapters in this repo can be aimed at byte-identical peer behaviour.
    async fn serve_status(status: axum::http::StatusCode, body: &'static str) -> String {
        let app = Router::new()
            .fallback(fixed)
            .with_state(FixedResponse { status, body });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local_addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn http_api_rejects_a_204_that_satori_would_accept() {
        // **已上报待裁决的口径不对称**（本轮不动生产码）：
        //   本文件按 `http_status != 200` 判定 —— 只认 200；
        //   `protocol/satori/api.rs` 按 `200..300` 判定 —— 认整个 2xx。
        // 同一个上游回 204 时，Satori 侧算成功，http_api 侧算失败，而且失败被
        // 编码成 `retcode = -204`，在插件眼里和「协议端根本没起来」长得一样——
        // 一次完全正常的成功响应会被当成传输故障去重连/告警。
        //
        // 这条刻意按**现状**锁定：将来谁统一口径，这条会红，从而逼他同时改两侧
        // 与相关文档，而不是只改一个适配器就宣布修完。
        use crate::protocol::satori::api::SatoriApi;

        let base = serve_status(axum::http::StatusCode::NO_CONTENT, "").await;

        let http_api = HttpApi::new(&HttpApiConfig {
            base_url: base.clone(),
            ..Default::default()
        });
        let via_http_api = http_api
            .call(1, "get_login_info", Value::Null)
            .await
            .expect("http_api 不会把 204 当传输错误抛出");
        assert_eq!(via_http_api.status, "failed", "http_api 只认 200");
        assert_eq!(via_http_api.retcode, -204);
        assert_eq!(
            via_http_api.msg, "http_api 'get_login_info' returned HTTP 204",
            "被当成故障时至少要能看出是状态码问题，而不是超时/拒连"
        );

        let satori = SatoriApi::new(base, "", "qq", "1");
        let via_satori = satori
            .call("login.get", json!({}))
            .await
            .expect("satori 不会把 204 当错误");
        assert_eq!(via_satori.status, "ok", "同一个 204，Satori 侧算成功");
        assert_eq!(via_satori.retcode, 0);
        assert_eq!(via_satori.data, Value::Null, "204 的空体归一成 null");

        // 201 同理，但这次上游**带了**响应体：Satori 收下 data，http_api 整段丢弃。
        let base = serve_status(axum::http::StatusCode::CREATED, r#"{"id":7}"#).await;
        let http_api = HttpApi::new(&HttpApiConfig {
            base_url: base.clone(),
            ..Default::default()
        });
        let via_http_api = http_api
            .call(1, "send_msg", Value::Null)
            .await
            .expect("call");
        assert_eq!(via_http_api.retcode, -201);
        assert_eq!(
            via_http_api.data,
            Value::Null,
            "http_api 在非 200 时不解析 body，成功返回的 id 被丢掉"
        );

        let satori = SatoriApi::new(base, "", "qq", "1");
        let via_satori = satori
            .call("message.create", json!({}))
            .await
            .expect("call");
        assert_eq!(via_satori.status, "ok");
        assert_eq!(
            via_satori.data["id"],
            json!(7),
            "Satori 侧 201 的 data 完整保留"
        );
    }
}
