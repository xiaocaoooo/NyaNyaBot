//! Satori 协议适配器。
//!
//! 协议来源：`@satorijs/protocol@1.7.0`（传输/结构）+ `@satorijs/element@3.2.0`
//! （消息元素语法）。翻译实现（事件/动作双向映射、消息元素编解码）统一住在
//! [`nyanyabot_connect::satori_translate`] 共享 crate，宿主不再重复持有副本——
//! 与 Milky/Connect 走同一套「协议翻译在 connect crate、宿主只做适配器接线」
//! 的职责边界（见 .agents/docs/responsibility-boundary.md）。本模块分工：
//!
//! - [`api`]：HTTP 客户端（`POST /v1/{method}`），错误归一化成 OneBot 语义
//! - `response`：Satori 响应体 → OneBot v11 形状的造型（`shape_onebot_data`）
//! - `Self`（本适配器）：WS 事件循环（IDENTIFY/READY/PING）、把翻译结果
//!   接到 [`EventSink`]，并把 OneBot 动作转成 Satori API 调用
//!
//! # 事件流
//!
//! 连 `{ws_endpoint}/v1/events`，帧格式 `{"op": number, "body": ...}`：
//!
//! ```text
//! EVENT=0  PING=1  PONG=2  IDENTIFY=3  READY=4  META=5
//! ```
//!
//! 客户端先发 `IDENTIFY{op:3, body:{token?, sn?}}`，随后服务端推 `READY`
//! （含 `logins` / `proxyUrls`）与 `EVENT`。`PING` 必须原样回 `PONG`。
//!
//! # 线上事件类型与协议声明不一致
//!
//! `@satorijs/core` 的 `dispatch()` 会在 emit 之前用别名表改写 `session.type`，
//! 所以**线上值永远是 `message-created`，`message` 永不出现**。详见
//! [`nyanyabot_connect::satori_translate::translate_event`]。

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tracing::{debug, info, warn};

use super::{Capabilities, EventSink, ProtocolAdapter, ProtocolKind};
use crate::onebot::ob11::ApiResponse;

pub mod api;

mod response;

pub use api::SatoriApi;
pub use nyanyabot_connect::satori_translate::Element;

/// `EVENT`
const OP_EVENT: i64 = 0;
/// `PING`
const OP_PING: i64 = 1;
/// `PONG`
const OP_PONG: i64 = 2;
/// `IDENTIFY`
const OP_IDENTIFY: i64 = 3;
/// `READY`
const OP_READY: i64 = 4;
/// `META`
const OP_META: i64 = 5;

/// 断线重连退避上限。
const MAX_BACKOFF_SECS: u64 = 30;

/// Satori 适配器配置。
///
/// `#[serde(default)]`：老配置文件里没有 `satori` 段落时也能反序列化。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SatoriSettings {
    pub enabled: bool,
    /// `"http://127.0.0.1:5140"` 或 `"ws://127.0.0.1:5140"`（带 `/v1` 后缀亦可）。
    pub endpoint: String,
    pub access_token: String,
    /// Satori 的适配器平台名，作为 HTTP 的 `X-Platform`。
    pub platform: String,
    /// Satori 的 self_id 是**字符串**（协议事实），这里保留原类型再解析成 i64。
    pub self_id: String,
}

impl Default for SatoriSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            endpoint: "http://127.0.0.1:5140".to_string(),
            access_token: String::new(),
            platform: "qq".to_string(),
            self_id: String::new(),
        }
    }
}

/// Satori 适配器。
pub struct SatoriAdapter {
    api: SatoriApi,
    self_id: i64,
    caps: Capabilities,
}

impl SatoriAdapter {
    pub fn new(settings: &SatoriSettings) -> Self {
        let self_id = settings.self_id.trim().parse::<i64>().unwrap_or_else(|_| {
            if settings.self_id.trim().is_empty() {
                0
            } else {
                nyanyabot_connect::satori_translate::id_from_str(&settings.self_id)
            }
        });
        Self {
            api: SatoriApi::new(
                settings.endpoint.clone(),
                settings.access_token.clone(),
                settings.platform.clone(),
                settings.self_id.clone(),
            ),
            self_id,
            caps: Capabilities::new(
                ProtocolKind::Satori,
                // 注意：没有 temp / forward / file_upload —— Satori 协议里不存在。
                &[
                    "group",
                    "private",
                    "guild",
                    "channel",
                    "reaction",
                    "native_api",
                ],
            ),
        }
    }

    /// 底层 HTTP 客户端。
    pub fn api(&self) -> &SatoriApi {
        &self.api
    }

    /// 配置里的 self_id（解析失败时退化为稳定哈希）。
    pub fn self_id(&self) -> i64 {
        self.self_id
    }

    /// 把带 `user_id` 占位的 `message.create` 补成真正的 `channel_id`。
    ///
    /// OneBot 的 `send_private_msg` 只有 `user_id`，Satori 的 `message.create`
    /// 只认 `channel_id`：必须先 `user.channel.create` 拿到 DIRECT channel。
    async fn materialize_channel(&self, method: &str, body: Value) -> Result<Value> {
        if method != "message.create" {
            return Ok(body);
        }
        let Value::Object(mut body) = body else {
            return Ok(body);
        };
        if body.contains_key("channel_id") {
            return Ok(Value::Object(body));
        }
        let Some(user_id) = body.get("user_id").cloned() else {
            return Ok(Value::Object(body));
        };
        if user_id.is_null() || nyanyabot_connect::satori_translate::js_string(&user_id).is_empty()
        {
            bail!("satori: send_private_msg requires a non-empty user_id");
        }
        let user_id_text = nyanyabot_connect::satori_translate::js_string(&user_id);
        let response = self
            .api
            .call("user.channel.create", json!({ "user_id": user_id_text }))
            .await?;
        if response.status != "ok" {
            bail!(
                "satori: user.channel.create failed for user {user_id_text} (retcode {}): {}",
                response.retcode,
                response.msg
            );
        }
        let channel_id = response
            .data
            .get("id")
            .map(nyanyabot_connect::satori_translate::js_string)
            .unwrap_or_default();
        if channel_id.is_empty() {
            bail!("satori: user.channel.create returned no channel id for user {user_id_text}");
        }
        body.insert("channel_id".into(), json!(channel_id));
        body.remove("user_id");
        Ok(Value::Object(body))
    }

    /// 启动事件循环（WS 客户端 + 指数退避重连）。
    pub fn spawn(self: Arc<Self>, sink: EventSink, shutdown: Arc<Notify>) -> JoinHandle<()> {
        tokio::spawn(async move { self.run(sink, shutdown).await })
    }

    async fn run(self: Arc<Self>, sink: EventSink, shutdown: Arc<Notify>) {
        let mut sn: i64 = 0;
        let mut backoff: u64 = 1;
        loop {
            let outcome = tokio::select! {
                _ = shutdown.notified() => break,
                result = self.session(&sink, &mut sn) => result,
            };
            match outcome {
                Ok(()) => {
                    backoff = 1;
                    info!(endpoint = %self.api.endpoint, "satori: event stream closed");
                }
                Err(err) => {
                    warn!(endpoint = %self.api.endpoint, error = %err, "satori: event stream failed");
                }
            }
            tokio::select! {
                _ = shutdown.notified() => break,
                _ = tokio::time::sleep(Duration::from_secs(backoff)) => {}
            }
            backoff = (backoff * 2).min(MAX_BACKOFF_SECS);
        }
        info!("satori: event loop stopped");
    }

    /// 一次完整的 WS 会话（连上 → 握手 → 收帧 → 断开）。
    async fn session(&self, sink: &EventSink, sn: &mut i64) -> Result<()> {
        let url = self.api.events_url()?;
        let mut request = url
            .as_str()
            .into_client_request()
            .with_context(|| format!("satori: invalid events url '{url}'"))?;
        if !self.api.token.is_empty() {
            let value = format!("Bearer {}", self.api.token)
                .parse()
                .context("satori: invalid access_token (not a valid header value)")?;
            request.headers_mut().insert("Authorization", value);
        }
        let (stream, _response) = tokio_tungstenite::connect_async(request)
            .await
            .with_context(|| format!("satori: connect {url}"))?;
        let (mut ws_sink, mut ws_stream) = stream.split();

        // 握手：带上已有 sn 以便服务端断点续传。
        let identify = json!({
            "op": OP_IDENTIFY,
            "body": { "token": self.api.token, "sn": *sn },
        });
        ws_sink
            .send(Message::Text(identify.to_string().into()))
            .await
            .context("satori: send IDENTIFY")?;

        while let Some(frame) = ws_stream.next().await {
            let frame = frame.context("satori: websocket read")?;
            let text = match frame {
                Message::Text(text) => text.to_string(),
                Message::Binary(bytes) => match String::from_utf8(bytes.to_vec()) {
                    Ok(text) => text,
                    Err(err) => {
                        warn!(error = %err, "satori: dropped non-utf8 binary frame");
                        continue;
                    }
                },
                Message::Ping(payload) => {
                    // WebSocket 层心跳也必须回应，否则服务端会判定死连接。
                    let _ = ws_sink.send(Message::Pong(payload)).await;
                    continue;
                }
                Message::Close(_) => break,
                _ => continue,
            };

            let Ok(value) = serde_json::from_str::<Value>(&text) else {
                warn!(frame = %text, "satori: dropped unparsable frame");
                continue;
            };
            let op = value.get("op").and_then(Value::as_i64).unwrap_or(-1);
            let body = value.get("body").cloned().unwrap_or(Value::Null);

            match op {
                OP_EVENT => {
                    if let Some(event_sn) = body.get("sn").and_then(Value::as_i64) {
                        *sn = event_sn;
                    }
                    match nyanyabot_connect::satori_translate::translate_event(&body, self.self_id)
                    {
                        Some(event) => sink(event),
                        None => debug!(event = %body, "satori: dropped non-object event body"),
                    }
                }
                OP_PING => {
                    let pong = json!({ "op": OP_PONG, "body": body });
                    ws_sink
                        .send(Message::Text(pong.to_string().into()))
                        .await
                        .context("satori: send PONG")?;
                }
                OP_READY => {
                    let logins = body
                        .get("logins")
                        .and_then(Value::as_array)
                        .map(Vec::len)
                        .unwrap_or(0);
                    info!(logins, self_id = self.self_id, "satori: ready");
                }
                OP_META => debug!("satori: meta frame"),
                other => debug!(op = other, "satori: unknown opcode"),
            }
        }
        Ok(())
    }
}

#[async_trait]
impl ProtocolAdapter for SatoriAdapter {
    fn kind(&self) -> ProtocolKind {
        ProtocolKind::Satori
    }

    fn bot_ids(&self) -> Vec<i64> {
        if self.self_id == 0 {
            Vec::new()
        } else {
            vec![self.self_id]
        }
    }

    async fn call(&self, _self_id: i64, action: &str, params: Value) -> Result<ApiResponse> {
        let (method, body) =
            match nyanyabot_connect::satori_translate::translate_action(action, &params) {
                Ok(v) => v,
                // 协议不支持：归一化成结构化失败，而不是抛 Err 变成 gRPC 异常
                Err(err) if super::is_unsupported_action(&err) => {
                    return Ok(super::unsupported_action_response(action, "satori"));
                }
                Err(err) => return Err(err),
            };
        let body = self.materialize_channel(method.as_str(), body).await?;
        let mut response = self.api.call(&method, body).await?;
        // 成功响应才造型：失败响应的 `data` 通常是 null，造零会让插件误判成功。
        if response.status == "ok" {
            response.data = response::shape_onebot_data(action, response.data);
        }
        Ok(response)
    }

    async fn call_native(&self, _self_id: i64, action: &str, params: Value) -> Result<Value> {
        // `upload.create` 是 multipart/form-data，本 HTTP 客户端只发 JSON。
        if action == "upload.create" {
            bail!("satori: 'upload.create' requires multipart upload, which is not implemented");
        }
        let response = self.api.call(action, params).await?;
        if response.status != "ok" {
            // 逃生门保持"返回 data"语义，但失败必须留痕，避免静默 null。
            warn!(
                action,
                retcode = response.retcode,
                msg = %response.msg,
                "satori: native call failed"
            );
        }
        Ok(response.data)
    }

    fn capabilities(&self) -> Capabilities {
        self.caps.clone()
    }
}

#[cfg(test)]
mod unsupported_action_tests {
    use super::*;
    use serde_json::json;

    /// 与 Milky 对齐：不支持的 action 返回结构化失败，而不是 Err。
    #[tokio::test]
    async fn unsupported_action_returns_structured_failure() {
        let adapter = SatoriAdapter::new(&SatoriSettings {
            endpoint: "http://127.0.0.1:1".to_string(),
            platform: "test".to_string(),
            self_id: "1".to_string(),
            access_token: String::new(),
            ..Default::default()
        });

        let resp = adapter
            .call(1, "definitely_not_an_action", json!({}))
            .await
            .expect("不支持的 action 不应产生 Err");

        assert_eq!(resp.status, "failed");
        assert_eq!(resp.retcode, crate::protocol::UNSUPPORTED_ACTION_RETCODE);
        assert!(resp.msg.contains("definitely_not_an_action"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::extract::ws::{Message as AxumMessage, WebSocketUpgrade};
    use axum::response::Response;
    use axum::routing::get;
    use tokio::sync::mpsc;

    fn settings(endpoint: &str, self_id: &str) -> SatoriSettings {
        SatoriSettings {
            enabled: true,
            endpoint: endpoint.to_string(),
            access_token: "tok".to_string(),
            platform: "qq".to_string(),
            self_id: self_id.to_string(),
        }
    }

    #[test]
    fn settings_defaults() {
        let settings = SatoriSettings::default();
        assert!(!settings.enabled);
        assert_eq!(settings.endpoint, "http://127.0.0.1:5140");
        assert_eq!(settings.platform, "qq");
        assert!(settings.self_id.is_empty());

        // 老配置没有 satori 段也要能反序列化
        let parsed: SatoriSettings = serde_json::from_str("{}").expect("default");
        assert_eq!(parsed.endpoint, "http://127.0.0.1:5140");
    }

    #[test]
    fn kind_and_capabilities() {
        let adapter = SatoriAdapter::new(&settings("http://127.0.0.1:5140", "10001"));
        assert_eq!(adapter.kind(), ProtocolKind::Satori);
        let caps = adapter.capabilities();
        assert_eq!(caps.protocol, ProtocolKind::Satori);
        for feature in [
            "group",
            "private",
            "guild",
            "channel",
            "reaction",
            "native_api",
        ] {
            assert!(caps.supports(feature), "missing {feature}");
        }
        // Satori 不提供的能力必须不声明
        for feature in ["temp", "forward", "file_upload"] {
            assert!(!caps.supports(feature), "unexpected {feature}");
        }
    }

    #[test]
    fn bot_ids_empty_without_self_id() {
        let adapter = SatoriAdapter::new(&settings("http://127.0.0.1:5140", ""));
        assert!(adapter.bot_ids().is_empty());
        assert_eq!(adapter.self_id(), 0);

        let adapter = SatoriAdapter::new(&settings("http://127.0.0.1:5140", "10001"));
        assert_eq!(adapter.bot_ids(), vec![10001]);
        assert_eq!(adapter.self_id(), 10001);
    }

    #[test]
    fn non_numeric_self_id_is_hashed() {
        let adapter = SatoriAdapter::new(&settings("http://127.0.0.1:5140", "bot-abc"));
        assert_eq!(
            adapter.self_id(),
            nyanyabot_connect::satori_translate::id_from_str("bot-abc")
        );
        assert_eq!(adapter.bot_ids(), vec![adapter.self_id()]);
    }

    #[tokio::test]
    async fn unsupported_action_fails_before_network() {
        let adapter = SatoriAdapter::new(&settings("http://127.0.0.1:1", "10001"));

        // 刻意指向 127.0.0.1:1（必然连不上）：若实现先去访问网络，这里会得到
        // 传输错误而不是「不支持」的结论。返回 Ok(failed) 即证明它在触网前就失败了。
        //
        // 之所以断言 `Ok` 而不是 `Err`：插件侧拿到 `Err` 会被宿主转成
        // gRPC `Status::internal`，与 OneBot 的结构化 `{"status":"failed"}`
        // 不一致 —— 那会让插件感知到底层协议，违背「插件无感」。
        let resp = adapter
            .call(
                10001,
                "set_group_card",
                json!({"group_id": 1, "user_id": 2, "card": "x"}),
            )
            .await
            .expect("协议不支持应返回结构化失败，而非 Err");

        assert_eq!(resp.status, "failed");
        assert_eq!(resp.retcode, crate::protocol::UNSUPPORTED_ACTION_RETCODE);
        assert!(resp.msg.contains("set_group_card"));
        assert!(resp.msg.contains("satori"));
    }

    #[tokio::test]
    async fn multipart_upload_is_rejected() {
        let adapter = SatoriAdapter::new(&settings("http://127.0.0.1:1", "10001"));
        let err = adapter
            .call_native(10001, "upload.create", json!({"type": "image"}))
            .await
            .expect_err("must fail");
        assert!(err.to_string().contains("multipart"), "unexpected: {err}");
    }

    #[test]
    fn tls_endpoint_is_accepted() {
        // https / wss 现在受支持。endpoint 归一化（https→https、wss→https/wss）
        // 已在 api 层的 `tls_endpoints_are_supported` 里覆盖；这里只确认适配器
        // 能接受 TLS endpoint 并正确构造，**不发起任何网络请求**。
        for raw in ["https://example.com", "wss://example.com"] {
            let adapter = SatoriAdapter::new(&settings(raw, "10001"));
            assert_eq!(adapter.capabilities().protocol, ProtocolKind::Satori);
        }
    }

    /// fake Satori 协议端：`POST /v1/{method}` 直接回响应体（Satori 无外层包裹）。
    async fn fake_satori_method(method: &str, body: Value) -> String {
        let path = format!("/v1/{method}");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let app = Router::new().route(
                &path,
                axum::routing::post(move || async move { axum::Json(body) }),
            );
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn guild_response_is_shaped_at_the_call_boundary() {
        let endpoint =
            fake_satori_method("guild.get", json!({"id": "7001", "name": "测试群"})).await;
        let adapter = SatoriAdapter::new(&settings(&endpoint, "10001"));

        let resp = adapter
            .call(10001, "get_group_info", json!({"group_id": 7001}))
            .await
            .expect("call");
        assert_eq!(resp.status, "ok");
        // 宿主读的是 `data.group_name`，Satori 给的是 `name`。
        assert_eq!(resp.data["group_id"], json!(7001));
        assert_eq!(resp.data["group_name"], json!("测试群"));
        assert_eq!(resp.data["member_count"], json!(0));
    }

    #[tokio::test]
    async fn failed_call_keeps_null_data() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let app = Router::new().route(
                "/v1/guild.get",
                axum::routing::post(|| async {
                    (axum::http::StatusCode::BAD_REQUEST, "bad guild_id")
                }),
            );
            let _ = axum::serve(listener, app).await;
        });
        let adapter = SatoriAdapter::new(&settings(&format!("http://{addr}"), "10001"));

        let resp = adapter
            .call(10001, "get_group_info", json!({"group_id": 7001}))
            .await
            .expect("call");
        assert_eq!(resp.status, "failed");
        // 失败时绝不能被造型成一个"全零的成功对象"。
        assert_eq!(resp.data, Value::Null);
    }

    /// 假的 Satori 服务端：校验 IDENTIFY、推 READY + EVENT + PING、等 PONG。
    async fn fake_satori(ws: WebSocketUpgrade) -> Response {
        ws.on_upgrade(|mut socket| async move {
            // 1) IDENTIFY
            if let Some(Ok(AxumMessage::Text(text))) = socket.recv().await {
                let frame: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                assert_eq!(frame["op"], 3, "first frame must be IDENTIFY: {text}");
                assert_eq!(frame["body"]["token"], "tok");
            }
            // 2) READY
            let ready = json!({"op": 4, "body": {"logins": [], "proxyUrls": []}});
            let _ = socket
                .send(AxumMessage::Text(ready.to_string().into()))
                .await;
            // 3) EVENT（线上类型是 message-created）
            let event = json!({
                "op": 0,
                "body": {
                    "sn": 7,
                    "type": "message-created",
                    "self_id": "10001",
                    "timestamp": 1_700_000_000_000_i64,
                    "channel": {"id": "7788", "type": 0},
                    "user": {"id": "42", "name": "阿喵"},
                    "message": {"id": "1", "content": "hi"}
                }
            });
            let _ = socket
                .send(AxumMessage::Text(event.to_string().into()))
                .await;
            // 4) PING → 期待 PONG
            let ping = json!({"op": 1, "body": {"n": 1}});
            let _ = socket
                .send(AxumMessage::Text(ping.to_string().into()))
                .await;
            loop {
                match socket.recv().await {
                    Some(Ok(AxumMessage::Text(text))) => {
                        let frame: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                        if frame["op"] == 2 {
                            assert_eq!(frame["body"]["n"], 1);
                            break;
                        }
                    }
                    Some(Ok(_)) => continue,
                    _ => break,
                }
            }
        })
    }

    #[tokio::test]
    async fn websocket_identify_event_and_ping_pong() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route("/v1/events", get(fake_satori));
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let adapter = Arc::new(SatoriAdapter::new(&settings(
            &format!("http://{addr}"),
            "10001",
        )));
        let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
        let sink: EventSink = Arc::new(move |event: Value| {
            let _ = tx.send(event);
        });
        let shutdown = Arc::new(Notify::new());
        let handle = adapter.clone().spawn(sink, shutdown.clone());

        let event = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("timed out waiting for satori event")
            .expect("event channel closed");
        assert_eq!(event["post_type"], "message");
        assert_eq!(event["group_id"], 7788);
        assert_eq!(event["user_id"], 42);
        assert_eq!(event["raw_message"], "hi");

        shutdown.notify_one();
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    }

    /// 逃生门：`call_native` 不做 OneBot 造型，原样返回 Satori 的结构。
    ///
    /// 对照 `guild_response_is_shaped_at_the_call_boundary`：同一个 `guild.get`
    /// 走 `call` 会被改写成 `{group_id, group_name, ...}`，走 `call_native`
    /// 则保持 Satori 原样 `{id, name}`。
    #[tokio::test]
    async fn call_native_returns_raw_satori_shape() {
        let endpoint =
            fake_satori_method("guild.get", json!({"id": "20002", "name": "E2E群"})).await;
        let adapter = SatoriAdapter::new(&settings(&endpoint, "10001"));

        let data = adapter
            .call_native(10001, "guild.get", json!({"guild_id": "20002"}))
            .await
            .expect("call_native");
        assert_eq!(data["id"], json!("20002"));
        assert_eq!(data["name"], json!("E2E群"));
        // 造型层没有介入：不该出现 OneBot 的字段名
        assert!(data.get("group_id").is_none());
        assert!(data.get("group_name").is_none());
    }
}
