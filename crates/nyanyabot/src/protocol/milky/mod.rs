//! Milky 协议适配器。
//!
//! Milky 与 OneBot v11 之间是**双向翻译**关系：
//!
//! - 入站：[`translate::translate_event`] 把 Milky 的 21 类事件翻成 OneBot v11
//!   形状（含合成 `raw_message` CQ 码），见 [`event::run_event_loop`]。
//! - 出站：[`translate::translate_action`] 把 OneBot action 翻成 Milky 端点名与
//!   裸参数 JSON，见 [`MilkyAdapter::call`]。
//! - 回程：响应 `data` 仍是 Milky 原生结构（多数 API 还多包一层 `group` /
//!   `members`），由 `response::shape_onebot_data` 造型回 OneBot v11 形状。
//!
//! 除了语义翻译这条主路，还保留两个逃生门：
//!
//! - `ProtocolRegistry` 的 `native:milky.<action>` 前缀，走
//!   [`ProtocolAdapter::call_native`] 直连原生端点。
//! - 入站事件上的 `_protocol` / `_native` 字段，原始 Milky 事件原样附带。
//!
//! 注意 Milky **没有** `send_message`：群聊与私聊是两个独立端点，因此 OneBot 的
//! 通用 `send_msg` 必须先按 `message_type` 分派，见 [`translate::translate_action`]。

pub mod api;
pub mod event;
pub mod translate;

mod response;

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Notify;
use tracing::warn;

use super::{Capabilities, EventSink, ProtocolAdapter, ProtocolKind};
use crate::onebot::ob11::ApiResponse;
use api::MilkyApi;

/// Milky 协议端配置。
///
/// 字段全部有默认值：配置文件里只写 `endpoint` 也能启动。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MilkySettings {
    pub enabled: bool,
    /// 协议端地址，例如 `http://127.0.0.1:8080`。不支持 `https://`。
    pub endpoint: String,
    /// 访问令牌；协议端未开启鉴权时留空。
    pub access_token: String,
    /// 机器人账号；`0` 表示未知，此时 [`ProtocolAdapter::bot_ids`] 返回空。
    pub self_id: i64,
}

/// Milky 协议适配器。
pub struct MilkyAdapter {
    api: MilkyApi,
    self_id: i64,
    caps: Capabilities,
}

impl MilkyAdapter {
    pub fn new(settings: &MilkySettings) -> Self {
        Self {
            api: MilkyApi::new(settings.endpoint.clone(), settings.access_token.clone()),
            self_id: settings.self_id,
            caps: Capabilities::new(
                ProtocolKind::Milky,
                &[
                    "group",
                    "private",
                    "temp",
                    "notice",
                    "request",
                    "forward",
                    "reaction",
                    "file_upload",
                    "native_api",
                ],
            ),
        }
    }

    /// 启动事件接收循环。
    ///
    /// 返回的句柄由宿主持有；`shutdown` 被通知后循环退出。事件循环自身只在
    /// shutdown 时返回，其它错误都在内部按退避重连，所以这里的 `JoinHandle`
    /// 通常不需要 `await`。
    pub fn spawn(
        self: Arc<Self>,
        sink: EventSink,
        shutdown: Arc<Notify>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let endpoint = self.api.endpoint().to_string();
            let token = self.api.token().to_string();
            if let Err(err) =
                event::run_event_loop(endpoint, token, self.self_id, sink, shutdown).await
            {
                warn!(error = %err, "milky event loop stopped");
            }
        })
    }
}

#[async_trait]
impl ProtocolAdapter for MilkyAdapter {
    fn kind(&self) -> ProtocolKind {
        ProtocolKind::Milky
    }

    fn bot_ids(&self) -> Vec<i64> {
        if self.self_id == 0 {
            // 未知账号：让 ProtocolRegistry 按"协议种类唯一"来定位。
            Vec::new()
        } else {
            vec![self.self_id]
        }
    }

    async fn call(&self, _self_id: i64, action: &str, params: Value) -> Result<ApiResponse> {
        let (endpoint, body) = match translate::translate_action(action, &params) {
            Ok(v) => v,
            // 协议不支持：归一化成结构化失败，而不是抛 Err 变成 gRPC 异常
            Err(err) if super::is_unsupported_action(&err) => {
                return Ok(super::unsupported_action_response(action, "milky"));
            }
            Err(err) => return Err(err),
        };
        let mut response = self.api.post(&endpoint, body).await?;
        // 成功响应才造型：失败响应的 `data` 通常是 null，造零会让插件误判成功。
        if response.status == "ok" {
            response.data = response::shape_onebot_data(action, response.data);
        }
        Ok(response)
    }

    async fn call_native(&self, _self_id: i64, action: &str, params: Value) -> Result<Value> {
        let response = self.api.post(action, params).await?;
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

    /// 协议不支持的 action 必须返回**结构化失败**，而不是 Err。
    ///
    /// `translate_action` 在访问网络之前就会失败，因此这里不需要真实协议端。
    /// 若返回 Err，宿主会把它转成 gRPC `Status::internal`，
    /// 插件就会「感知到」自己跑在 Milky 而不是 OneBot 上。
    #[tokio::test]
    async fn unsupported_action_returns_structured_failure() {
        let adapter = MilkyAdapter::new(&MilkySettings {
            endpoint: "http://127.0.0.1:1".to_string(),
            access_token: String::new(),
            self_id: 1,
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
    use serde_json::json;

    fn settings() -> MilkySettings {
        MilkySettings {
            enabled: true,
            endpoint: "http://127.0.0.1:8080".to_string(),
            access_token: "secret".to_string(),
            self_id: 10_000,
        }
    }

    #[test]
    fn settings_deserialize_with_defaults() {
        let parsed: MilkySettings =
            serde_json::from_value(json!({"endpoint": "http://127.0.0.1:8080"})).expect("settings");
        assert!(!parsed.enabled);
        assert_eq!(parsed.endpoint, "http://127.0.0.1:8080");
        assert!(parsed.access_token.is_empty());
        assert_eq!(parsed.self_id, 0);

        let roundtrip = serde_json::to_value(settings()).expect("ser");
        assert_eq!(roundtrip["self_id"], json!(10_000));
    }

    #[test]
    fn kind_and_capabilities() {
        let adapter = MilkyAdapter::new(&settings());
        assert_eq!(adapter.kind(), ProtocolKind::Milky);
        let caps = adapter.capabilities();
        assert_eq!(caps.protocol, ProtocolKind::Milky);
        for feature in [
            "group",
            "private",
            "temp",
            "notice",
            "request",
            "forward",
            "reaction",
            "file_upload",
            "native_api",
        ] {
            assert!(caps.supports(feature), "missing capability: {feature}");
        }
    }

    #[test]
    fn bot_ids_reflect_configured_self_id() {
        let adapter = MilkyAdapter::new(&settings());
        assert_eq!(adapter.bot_ids(), vec![10_000]);

        let mut unknown = settings();
        unknown.self_id = 0;
        let adapter = MilkyAdapter::new(&unknown);
        assert!(adapter.bot_ids().is_empty());
    }

    /// fake Milky 协议端：`POST /api/{action}` 直接回 status/retcode/data。
    async fn fake_milky(action: &str, data: Value) -> String {
        use axum::Router;
        use axum::routing::post;

        let payload = json!({"status": "ok", "retcode": 0, "data": data});
        let path = format!("/api/{action}");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let app = Router::new().route(
                &path,
                post(move || async move { axum::Json(payload) }),
            );
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn group_info_response_is_shaped_at_the_call_boundary() {
        let endpoint = fake_milky(
            "get_group_info",
            json!({
                "group": {
                    "group_id": 123,
                    "group_name": "测试群",
                    "member_count": 5,
                    "max_member_count": 200,
                }
            }),
        )
        .await;
        let adapter = MilkyAdapter::new(&MilkySettings {
            enabled: true,
            endpoint,
            access_token: String::new(),
            self_id: 10_000,
        });

        let resp = adapter
            .call(10_000, "get_group_info", json!({"group_id": 123}))
            .await
            .expect("call");
        assert_eq!(resp.status, "ok");
        // 宿主（app.rs 的群名补全）读的就是 `data.group_name`。
        assert_eq!(resp.data["group_name"], json!("测试群"));
        assert_eq!(resp.data["member_count"], json!(5));
        assert!(resp.data.get("group").is_none(), "wrapper must be flattened");
    }

    #[tokio::test]
    async fn send_response_exposes_message_id() {
        let endpoint = fake_milky(
            "send_group_message",
            json!({"message_seq": 4321, "time": 1_700_000_000}),
        )
        .await;
        let adapter = MilkyAdapter::new(&MilkySettings {
            enabled: true,
            endpoint,
            access_token: String::new(),
            self_id: 10_000,
        });

        let resp = adapter
            .call(
                10_000,
                "send_group_msg",
                json!({"group_id": 123, "message": [{"type": "text", "data": {"text": "hi"}}]}),
            )
            .await
            .expect("call");
        assert_eq!(resp.data["message_id"], json!(4321));
    }

    /// 逃生门：`call_native` 不做 OneBot 造型，原样返回协议的 data。
    #[tokio::test]
    async fn call_native_skips_onebot_shaping() {
        let endpoint = fake_milky(
            "get_cookies",
            json!({"cookies": [{"name": "uin", "value": "o123"}]}),
        )
        .await;
        let adapter = MilkyAdapter::new(&MilkySettings {
            enabled: true,
            endpoint,
            access_token: String::new(),
            self_id: 10_000,
        });

        let data = adapter
            .call_native(10_000, "get_cookies", json!({"domain": "qun.qq.com"}))
            .await
            .expect("call_native");
        // 原生结构原样保留，没有被 translate/response 层改写
        assert_eq!(data["cookies"][0]["name"], json!("uin"));
        assert_eq!(data["cookies"][0]["value"], json!("o123"));
    }

    /// `self_id` 未配置（0）时不应声称自己持有任何账号。
    #[test]
    fn bot_ids_empty_when_self_id_unset() {
        let adapter = MilkyAdapter::new(&MilkySettings {
            enabled: true,
            endpoint: "http://127.0.0.1:8080".to_string(),
            access_token: String::new(),
            self_id: 0,
        });
        assert!(adapter.bot_ids().is_empty());
    }
}
