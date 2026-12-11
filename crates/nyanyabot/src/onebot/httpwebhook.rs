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
    if let Err(reason) = nyanyabot_connect::shared::check_inbound_token(
        &state.secret,
        &headers,
        query.access_token.as_deref(),
    ) {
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
        assert!(
            nyanyabot_connect::shared::check_inbound_token("", &HeaderMap::new(), None).is_ok()
        );
    }

    #[test]
    fn bearer_header_is_accepted() {
        let h = headers_with("Bearer s3cret");
        assert!(nyanyabot_connect::shared::check_inbound_token("s3cret", &h, None).is_ok());
    }

    #[test]
    fn lowercase_bearer_is_accepted() {
        // 大小写不敏感，避免实现差异导致鉴权莫名失败
        let h = headers_with("bearer s3cret");
        assert!(nyanyabot_connect::shared::check_inbound_token("s3cret", &h, None).is_ok());
    }

    #[test]
    fn query_token_is_accepted() {
        assert!(
            nyanyabot_connect::shared::check_inbound_token(
                "s3cret",
                &HeaderMap::new(),
                Some("s3cret")
            )
            .is_ok()
        );
    }

    #[test]
    fn wrong_token_is_rejected() {
        let h = headers_with("Bearer wrong");
        assert!(nyanyabot_connect::shared::check_inbound_token("s3cret", &h, None).is_err());
        assert!(
            nyanyabot_connect::shared::check_inbound_token(
                "s3cret",
                &HeaderMap::new(),
                Some("wrong")
            )
            .is_err()
        );
        assert!(
            nyanyabot_connect::shared::check_inbound_token("s3cret", &HeaderMap::new(), None)
                .is_err()
        );
    }

    #[test]
    fn constant_time_eq_matches_string_equality() {
        assert!(nyanyabot_connect::shared::constant_time_eq("abc", "abc"));
        assert!(!nyanyabot_connect::shared::constant_time_eq("abc", "abd"));
        assert!(!nyanyabot_connect::shared::constant_time_eq("abc", "ab"));
        assert!(nyanyabot_connect::shared::constant_time_eq("", ""));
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

    // ─────────────────────────────────────────────────────────────────────────
    // receive()：直接调用 handler，不起 socket、不选端口、不进调度器
    // ─────────────────────────────────────────────────────────────────────────

    /// Sink that records every dispatched event so a test can assert that a
    /// rejection really dispatched **nothing**.
    fn recording_sink() -> (EventSink, Arc<Mutex<Vec<Value>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let shared = Arc::clone(&seen);
        let sink: EventSink = Arc::new(move |ev: Value| {
            Arc::clone(&shared).lock().expect("sink mutex").push(ev);
        });
        (sink, seen)
    }

    fn seen_len(seen: &Arc<Mutex<Vec<Value>>>) -> usize {
        seen.lock().expect("sink mutex").len()
    }

    /// Builds the handler state the way `spawn` does — sharing the `self_ids`
    /// Arc — so the self_id assertions below go through the public `bot_ids()`
    /// view that routing actually consults.
    fn transport_and_state(secret: &str, sink: EventSink) -> (Arc<HttpWebhook>, Arc<WebhookState>) {
        let t = Arc::new(HttpWebhook::new(&HttpWebhookConfig {
            secret: secret.into(),
            ..Default::default()
        }));
        let st = Arc::new(WebhookState {
            secret: secret.into(),
            sink,
            self_ids: Arc::clone(&t.self_ids),
        });
        (t, st)
    }

    async fn post(
        st: &Arc<WebhookState>,
        query_token: Option<&str>,
        headers: HeaderMap,
        body: &str,
    ) -> Response {
        receive(
            State(Arc::clone(st)),
            Query(TokenQuery {
                access_token: query_token.map(str::to_string),
            }),
            headers,
            Bytes::from(body.to_string()),
        )
        .await
    }

    #[tokio::test]
    async fn a_rejected_post_never_reaches_the_event_sink() {
        // 这是 webhook 的核心安全契约：401 不只是「状态码对不对」，
        // 而是**未授权的事件绝不能进事件管道**。一旦先派发再鉴权，
        // 任何能连上端口的人都能伪造消息、指挥插件动作。
        let (sink, seen) = recording_sink();
        let (_t, st) = transport_and_state("s3cret", sink);

        let resp = post(
            &st,
            None,
            headers_with("Bearer wrong"),
            r#"{"self_id":1,"post_type":"message","message":"pwn"}"#,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(seen_len(&seen), 0, "鉴权失败时一个事件都不许派发");

        // 只有查询参数、没有头，同样算未授权
        let resp = post(&st, Some("guess"), HeaderMap::new(), "{}").await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        // 完全不带凭据也一样
        let resp = post(&st, None, HeaderMap::new(), "{}").await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(seen_len(&seen), 0, "三次拒绝都不该留下任何事件");
    }

    #[tokio::test]
    async fn the_token_check_runs_before_the_body_is_parsed() {
        // 顺序本身就是契约：未授权者拿到的是 401，永远拿不到 400，
        // 因此不能用状态码差异来探测「这个 body 是不是合法 JSON」，
        // 把一个不需要鉴权的 JSON 有效性预言机暴露出去。
        let (sink, seen) = recording_sink();
        let (_t, st) = transport_and_state("s3cret", sink);
        let resp = post(&st, None, headers_with("Bearer nope"), " definitely { json").await;
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "body 非法也必须先回 401，说明鉴权在解析之前"
        );
        assert_eq!(seen_len(&seen), 0);
    }

    #[tokio::test]
    async fn an_authenticated_post_with_an_unparseable_body_is_a_400_undispatched() {
        // 鉴权过了才轮到解析。空 body 是真实场景（探活、协议端把手误配成 GET 转发），
        // 必须回 400 而不是 500 panic，也不许把 Value::Null 塞进事件管道。
        let (sink, seen) = recording_sink();
        let (_t, st) = transport_and_state("s3cret", sink);
        for body in ["", "   ", "not json", "{", "[1", "<html></html>"] {
            let resp = post(&st, Some("s3cret"), HeaderMap::new(), body).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "body `{body}`");
        }
        assert_eq!(seen_len(&seen), 0, "六次非法 body 都不该有任何事件被派发");
    }

    #[tokio::test]
    async fn an_authenticated_event_is_dispatched_verbatim_as_204() {
        // 204 而不是 200：OneBot 实现大多只看 2xx，但 204 明确表示「无响应体」，
        // 省得对端去解析一个空 body。事件必须**逐字段原样**交给 sink——
        // webhook 是入站口，这里改一个字段就等于改了协议。
        let (sink, seen) = recording_sink();
        let (_t, st) = transport_and_state("s3cret", sink);
        let raw = r#"{"self_id":10001,"post_type":"message","message_type":"group",
                     "group_id":888,"sender":{"card":"猫娘"},"time":1700000000}"#;
        let resp = post(&st, Some("s3cret"), HeaderMap::new(), raw).await;
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);

        let guard = seen.lock().expect("sink mutex");
        assert_eq!(guard.len(), 1, "合法事件必须恰好派发一次");
        assert_eq!(
            guard[0],
            serde_json::from_str::<Value>(raw).expect("参考解析"),
            "sink 收到的必须是对 body 的直接解析结果，不得增删字段"
        );
        assert_eq!(guard[0]["sender"]["card"], "猫娘");
        assert_eq!(guard[0]["time"], 1700000000_i64);
    }

    #[tokio::test]
    async fn self_ids_are_sorted_even_though_events_arrive_out_of_order() {
        // bot_ids() 是路由与 WebUI 的输入。事件到达顺序由协议端决定，
        // 不排序会让「同一份配置」每次重启后 bot 列表顺序都不同。
        let (sink, _seen) = recording_sink();
        let (t, st) = transport_and_state("", sink);
        for id in [30_i64, 10, 20] {
            let resp = post(
                &st,
                None,
                HeaderMap::new(),
                &format!(r#"{{"self_id":{id}}}"#),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::NO_CONTENT, "self_id {id}");
        }
        assert_eq!(
            t.bot_ids(),
            vec![10, 20, 30],
            "插入顺序是 30/10/20，对外视图必须有序"
        );
    }

    #[tokio::test]
    async fn a_repeated_self_id_is_collected_only_once() {
        // 每条消息都带 self_id。若不去重，长跑进程的 bot_ids 会涨到几十万，
        // 每次路由都线性扫一遍，且 WebUI 列表会重复到不可用。
        let (sink, _seen) = recording_sink();
        let (t, st) = transport_and_state("", sink);
        for _ in 0..5 {
            let resp = post(&st, None, HeaderMap::new(), r#"{"self_id":7}"#).await;
            assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        }
        assert_eq!(t.bot_ids(), vec![7], "重复事件不得重复登记");
    }

    #[tokio::test]
    async fn a_non_numeric_or_absent_self_id_is_dispatched_but_not_collected() {
        // self_id 缺失或类型不对**不能**让事件被丢掉——那是一条真实消息，
        // 丢了就是「群里 @ 了机器人却没反应」。但它也不能污染 bot_ids：
        // 字符串 "12" 与数字 12 必须区分，否则自机过滤会把别人的消息当自己的处理。
        let (sink, seen) = recording_sink();
        let (t, st) = transport_and_state("", sink);
        for body in [
            r#"{"post_type":"message"}"#,
            r#"{"self_id":"12"}"#,
            r#"{"self_id":null}"#,
            r#"{"self_id":1.5}"#,
        ] {
            let resp = post(&st, None, HeaderMap::new(), body).await;
            assert_eq!(resp.status(), StatusCode::NO_CONTENT, "body `{body}`");
        }
        assert_eq!(seen_len(&seen), 4, "四条事件都必须照常派发");
        assert_eq!(t.bot_ids(), Vec::<i64>::new(), "非整数 self_id 不得登记");
    }

    #[tokio::test]
    async fn zero_and_negative_self_ids_are_collected_as_real_ids() {
        // `as_i64()` 对 0 返回 Some(0)。若实现写成 `if id != 0` 之类的「真值」判断，
        // self_id=0 的 bot 就永远不会被登记，路由查不到它的传输。
        let (sink, _seen) = recording_sink();
        let (t, st) = transport_and_state("", sink);
        for id in [0_i64, -1] {
            let resp = post(
                &st,
                None,
                HeaderMap::new(),
                &format!(r#"{{"self_id":{id}}}"#),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::NO_CONTENT, "self_id {id}");
        }
        assert_eq!(
            t.bot_ids(),
            vec![-1, 0],
            "0 与负数都是合法 id，且要排在正数前"
        );
    }

    #[tokio::test]
    async fn a_literal_null_body_is_accepted_and_dispatched_as_null() {
        // 现状（按实现锁定）：`serde_json::from_slice::<Value>("null")` 是 **Ok**，
        // 所以一个鉴权通过的 `null` body 会以 204 收下、并派发 Value::Null 事件。
        // 下游若按 object 索引会得到 Null 而不是报错，表现为「事件收到但全是空的」。
        // 见交付报告：这是「需改生产码」项，本测试只钉住当前的可观察后果。
        let (sink, seen) = recording_sink();
        let (t, st) = transport_and_state("s3cret", sink);
        let resp = post(&st, Some("s3cret"), HeaderMap::new(), "null").await;
        assert_eq!(
            resp.status(),
            StatusCode::NO_CONTENT,
            "null 是合法 JSON，当前不会被判 400"
        );
        assert_eq!(
            *seen.lock().expect("sink mutex"),
            vec![Value::Null],
            "派发的是 Null 本身"
        );
        assert!(t.bot_ids().is_empty(), "null 事件没有 self_id 可登记");
    }

    #[tokio::test]
    async fn an_empty_secret_accepts_unauthenticated_events_on_purpose() {
        // 显式锁死「空 secret = 不鉴权」：这是给内网部署留的口子，不是漏判。
        // 一旦哪天有人想默认拒绝，必须连带改这条并同步部署文档，而不是悄悄改行为。
        let (sink, seen) = recording_sink();
        let (_t, st) = transport_and_state("", sink);
        let resp = post(&st, None, HeaderMap::new(), r#"{"self_id":1}"#).await;
        assert_eq!(
            resp.status(),
            StatusCode::NO_CONTENT,
            "空 secret 时不带任何凭据也要收下"
        );
        assert_eq!(seen_len(&seen), 1);
    }

    // ─────────────────────────────────────────────────────────────────────────
    // spawn() 的 path 归一化（同步可观察的部分）
    // ─────────────────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn a_blank_path_falls_back_to_the_root_route() {
        // 多数 OneBot 实现直接把事件 POST 到根路径，所以空 path 必须回落成 `/`。
        // 这个 `/` 在 `spawn` 里是硬编码的，和配置层的 `default_webhook_path()`
        // 是两份字面量 —— 只改一处就会出现「省略 path 的配置监听 /、显式写空串的
        // 配置监听另一个值」这种分裂，先把它们钉在一起。
        assert_eq!(
            HttpWebhookConfig::default().path,
            "/",
            "`spawn` 里硬编码的回落值必须等于 default_webhook_path()"
        );
        // 与 connect 侧不同：这里是**字段级** `#[serde(default = ...)]`，
        // 所以「配置里省略 path」确实会补成 `/`。
        let cfg: HttpWebhookConfig =
            serde_json::from_str(r#"{"listen_addr":"127.0.0.1:0"}"#).expect("最小配置必须可解析");
        assert_eq!(cfg.path, "/", "省略 path 必须补成 `/`");

        // 纯空白同样算空（守卫用的是 `trim().is_empty()`）——否则 `"  "` 会被当成
        // 真实路径交给 axum，而 axum 对不以 `/` 开头的路径是直接 panic 的。
        // listen_addr 用 :0 由内核分配端口，不占用固定端口。
        for path in ["", "   ", "\t"] {
            let t = Arc::new(HttpWebhook::new(&HttpWebhookConfig {
                listen_addr: "127.0.0.1:0".into(),
                path: path.into(),
                ..Default::default()
            }));
            let sink: EventSink = Arc::new(|_| {});
            let handle = t
                .spawn(sink)
                .unwrap_or_else(|err| panic!("path {path:?} 必须回落成 `/` 而不是报错：{err}"));
            handle.abort();
        }
    }

    #[tokio::test]
    async fn a_path_without_a_leading_slash_panics_inside_spawn_rather_than_returning_err() {
        // 现状（按实现锁定）：`path` 原样喂给 `Router::route`，axum 对不以 `/`
        // 开头的路径 panic。而 `spawn` 的签名返回 `Result`，调用方（启动流程）
        // 期望的是 Err——配置里少写一个斜杠会让**整个宿主 panic**，
        // 不是「这一路传输被拒、其余照常起」。
        // 见交付报告：这是「需改生产码」项；本测试钉住当前的可观察后果。
        let t = Arc::new(HttpWebhook::new(&HttpWebhookConfig {
            listen_addr: "127.0.0.1:0".into(),
            path: "webhook".into(),
            ..Default::default()
        }));
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = t.spawn(Arc::new(|_| {}));
        }));
        let payload = match outcome {
            Ok(()) => {
                panic!("缺前导斜杠的 path 当前必须 panic；若已改成返回 Err，请同步更新本测试")
            }
            Err(p) => p,
        };
        let msg = payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_string()))
            .unwrap_or_else(|| panic!("意外的 panic payload 类型"));
        assert_eq!(
            msg, "Paths must start with a `/`",
            "panic 文案来自 axum 的路径校验；换文案说明依赖版本变了，要重看这条约束"
        );
    }
}
