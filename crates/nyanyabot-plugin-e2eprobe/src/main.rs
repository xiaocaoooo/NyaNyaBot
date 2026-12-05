//! E2E 探针插件：专为黑盒 E2E 场景设计的测试工具插件。
//!
//! 与 echo 不同，它不做「回显」——它把收到的消息当作控制指令：
//!
//! - `probe_call <action> <json>`（经 `/` 前缀触发）：向宿主发起任意
//!   OneBot action，把响应原样回发到事件来源群。E2E 用它验证
//!   1404 拦截（PicoOnebot 下调 set_group_ban）、错误处理等。
//! - 事件监听 `evt.probe`：所有 post_type 事件（notice/request 没有
//!   命令入口）回发一条摘要到固定探针群 90001，供 FakeIM 断言
//!   「recall / friend_request 等事件确实到达了插件」。
//!
//! 该插件只应出现在测试环境（依赖宿主的全量 call 权限）。

use std::sync::Arc;

use async_trait::async_trait;
use nyanyabot_proto::{
    CommandListener, CommandMatch, ConfigSpec, Descriptor, EventListener, HandleResult, HostClient,
    Plugin, StructuredError, run_plugin_with_host,
};
use parking_lot::RwLock as SyncRwLock;
use serde_json::{Value, json};
use tokio::sync::RwLock;

struct E2eProbePlugin {
    host: Arc<RwLock<Option<HostClient>>>,
}

fn plugin_descriptor() -> Descriptor {
    Descriptor {
        name: "E2EProbe".into(),
        plugin_id: "external.e2eprobe".into(),
        version: "0.1.0".into(),
        author: "nyanyabot-e2e".into(),
        description: "E2E 探针：任意 action 调用 + 事件回发（仅测试环境）".into(),
        config: Some(ConfigSpec {
            version: Some("1".into()),
            description: Some("E2E probe config".into()),
            schema: Some(json!({"type": "object", "additionalProperties": true})),
            default: Some(json!({})),
        }),
        dependencies: vec![],
        exports: vec![],
        commands: vec![CommandListener {
            name: "probe_call".into(),
            id: "cmd.probe.call".into(),
            description: "调用任意 action：/probe_call <action> <json>".into(),
            // 注意：宿主 strip 前缀后剩余文本是 "probe_call ..."，
            // pattern 匹配的是剥了 message_prefix 之后的 content。
            pattern: r"^probe_call\s+(\S+)\s+(\{.*\})$".into(),
            match_raw: false,
            handler: "HandleProbeCall".into(),
        }],
        // 事件选择器语义：带 '.' 精确匹配 full key；不带 '.' 匹配 post_type。
        // （空选择器永不匹配——见 dispatch::match_event）
        events: vec![
            EventListener {
                name: "probe_notice".into(),
                id: "evt.probe.notice".into(),
                description: "notice 类事件回发探针群摘要".into(),
                event: "notice".into(),
                handler: "HandleProbeEvent".into(),
            },
            EventListener {
                name: "probe_request".into(),
                id: "evt.probe.request".into(),
                description: "request 类事件回发探针群摘要".into(),
                event: "request".into(),
                handler: "HandleProbeEvent".into(),
            },
        ],
        crons: vec![],
    }
}

#[async_trait]
impl Plugin for E2eProbePlugin {
    async fn descriptor(&self) -> Result<Descriptor, StructuredError> {
        Ok(plugin_descriptor())
    }

    async fn configure(&self, _config: Value) -> Result<(), StructuredError> {
        Ok(())
    }

    async fn invoke(
        &self,
        _method: &str,
        _params: Value,
        _caller_plugin_id: &str,
    ) -> Result<Value, StructuredError> {
        Err(StructuredError::not_found("method is not exported"))
    }

    async fn handle(
        &self,
        listener_id: &str,
        event_raw: Value,
        _match_data: Option<CommandMatch>,
        trace_id: &str,
    ) -> Result<HandleResult, StructuredError> {
        eprintln!("[e2eprobe] handle 入口: listener_id={listener_id}");
        match listener_id {
            "cmd.probe.call" => self.handle_probe_call(event_raw, trace_id).await,
            "evt.probe.notice" | "evt.probe.request" => {
                self.handle_probe_event(event_raw, trace_id).await
            }
            _ => Ok(HandleResult::default()),
        }
    }

    async fn status(&self) -> Result<String, StructuredError> {
        Ok("OK".into())
    }

    async fn shutdown(&self) -> Result<(), StructuredError> {
        Ok(())
    }
}

impl E2eProbePlugin {
    async fn host(&self) -> Option<HostClient> {
        self.host.read().await.clone()
    }

    async fn handle_probe_call(
        &self,
        event_raw: Value,
        trace_id: &str,
    ) -> Result<HandleResult, StructuredError> {
        let Some(mut host) = self.host().await else {
            return Ok(HandleResult::default());
        };
        // content 字段：宿主剥前缀后的命令文本 "probe_call <action> <json>"
        let text = event_raw
            .get("content")
            .and_then(|v| v.as_str())
            .or_else(|| event_raw.get("raw_message").and_then(|v| v.as_str()))
            .unwrap_or("");
        eprintln!("[e2eprobe] probe_call 原文: {text:?}");
        let Some((action, params_str)) = parse_probe_call(text) else {
            eprintln!("[e2eprobe] 解析失败——probe_call 前缀或格式不符");
            return Ok(HandleResult { handled: false });
        };
        eprintln!("[e2eprobe] action={action} params={params_str}");
        let params: Value = serde_json::from_str(&params_str).unwrap_or(json!({}));
        let self_id = event_raw
            .get("self_id")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let group_id = event_raw
            .get("group_id")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);

        // 任意 action → 宿主（含平台拦截表的处理路径）
        let resp = host.call_onebot(&action, &params, self_id, trace_id).await;
        let out = match resp {
            Ok(v) => format!("{v}"),
            Err(e) => format!("ERR:{e}"),
        };
        // 响应原样回发：成功 / 失败 / retcode 1404 拦截全都能断言
        let _ = host
            .call_onebot(
                "send_group_msg",
                &json!({
                    "group_id": group_id,
                    "message": format!("proberes|{action}|{out}")
                }),
                self_id,
                trace_id,
            )
            .await;
        Ok(HandleResult { handled: true })
    }

    async fn handle_probe_event(
        &self,
        event: Value,
        trace_id: &str,
    ) -> Result<HandleResult, StructuredError> {
        // notice/request 事件没有命令入口；回发摘要到探针群供 FakeIM 断言。
        // 为避免消息事件也触发的噪断言，只回发非 message 类型。
        let post_type = event
            .get("post_type")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if post_type == "message" {
            return Ok(HandleResult { handled: false });
        }
        let Some(mut host) = self.host().await else {
            return Ok(HandleResult::default());
        };
        let sub = event
            .get("notice_type")
            .or_else(|| event.get("request_type"))
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        let summary = json!({
            "post_type": post_type,
            "sub": sub,
            "user_id": event.get("user_id"),
            "group_id": event.get("group_id"),
            "message_id": event.get("message_id"),
            "flag": event.get("flag"),
        });
        let self_id = event.get("self_id").and_then(|v| v.as_i64()).unwrap_or(0);
        let _ = host
            .call_onebot(
                "send_group_msg",
                &json!({
                    "group_id": 90001,
                    "message": format!("e2eprobe|{summary}")
                }),
                self_id,
                trace_id,
            )
            .await;
        Ok(HandleResult { handled: true })
    }
}

fn parse_probe_call(text: &str) -> Option<(String, String)> {
    // content 可能带也可能不带消息前缀斜杠（取决于宿主前缀配置与
    // message 形态的注入路径）——两种都接受。
    let text = text.trim().strip_prefix('/').unwrap_or(text.trim());
    let rest = text.strip_prefix("probe_call")?.trim();
    let (action, params) = rest.split_once(char::is_whitespace)?;
    Some((action.to_string(), params.to_string()))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    let host = Arc::new(RwLock::new(None));
    let plugin = Arc::new(E2eProbePlugin { host: host.clone() });
    let _ = SyncRwLock::<Value>::new(Value::Null); // 保持依赖树一致（无操作）
    run_plugin_with_host(plugin, host).await
}
