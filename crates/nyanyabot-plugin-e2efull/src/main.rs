//! 全功能 E2E 探针插件：为黑盒 E2E 提供 31 个功能点的断言面。
//!
//! 与 e2eprobe（任意 action 调用）互补，本插件覆盖**插件生态自身的功能**：
//!
//! 命令处理器（每个 handler 回发 `full|<标记>|<负载>` 到来源处）：
//! - `full_priv <text>`（私聊）：验证私聊命令路由（group_id=0 语义）
//! - `full_dep <method>`：call_dependency → configdump 的导出函数
//! - `full_cfg`：回发当前配置内容（验证热更）
//! - `full_die`：注入崩溃（panic!），验证宿主 ensure_awake 自动拉活
//! - `full_stat`：get_stats（宿主统计）回发
//!
//! 事件订阅（exact 选择器，验证 dispatch 的 key 语义）：
//! - `evf.msg.group`：message.group —— 群消息（不含私聊）
//! - `evf.msg.private`：message.private —— 私聊消息
//! - `evf.msg_sent.group`：message_sent.group —— 自身发送（不触发命令的事件）
//! - `evf.poke`：notice.notify（full key 只两段，sub_type 不参与）
//! - `evf.metalifecycle`：meta_event.lifecycle
//!
//! 全部回发 `fullev|<id>|<摘要>` 到探针群 90001。
//!
//! cron：every 分钟回发 `fullcron|定时到点`
//! exports：`double`（参数倍乘），供 call_dependency 断言
//! configure 回调：回发 `fullreconf|<配置摘要>`（热更断言面）

use std::sync::Arc;

use async_trait::async_trait;
use nyanyabot_proto::{
    CommandListener, CommandMatch, ConfigSpec, CronListener, Descriptor, EventListener, ExportSpec,
    HandleResult, HostClient, Plugin, StructuredError, run_plugin_with_host,
};
use parking_lot::RwLock as SyncRwLock;
use serde_json::{Value, json};
use tokio::sync::RwLock;

const PROBE_GROUP: i64 = 90001;

struct E2eFullPlugin {
    host: Arc<RwLock<Option<HostClient>>>,
    config: SyncRwLock<Value>,
}

fn plugin_descriptor() -> Descriptor {
    Descriptor {
        name: "E2EFul".into(),
        plugin_id: "external.e2efull".into(),
        version: "0.1.0".into(),
        author: "nyanyabot-e2e".into(),
        description: "全功能 E2E 探针（仅测试环境）".into(),
        config: Some(ConfigSpec {
            version: Some("1".into()),
            description: Some("E2E full probe config".into()),
            schema: Some(json!({
                "type": "object",
                "properties": {"marker": {"type": "string", "default": "m0"}},
                "additionalProperties": true
            })),
            default: Some(json!({"marker": "m0"})),
        }),
        dependencies: vec!["external.configdump".into()],
        exports: vec![ExportSpec {
            name: "double".into(),
            description: "双倍返回输入数字（call_dependency 断言用）".into(),
            params_schema: json!({"type": "object", "properties": {"n": {"type": "number"}}}),
            result_schema: json!({"type": "number"}),
        }],
        commands: vec![
            CommandListener {
                name: "full_priv".into(),
                id: "cmd.full.priv".into(),
                description: "私聊命令路由探针".into(),
                pattern: r"^full_priv\s+(.+)$".into(),
                match_raw: false,
                handler: "HandlePriv".into(),
            },
            CommandListener {
                name: "full_dep".into(),
                id: "cmd.full.dep".into(),
                description: "跨插件依赖调用探针".into(),
                pattern: r"^full_dep\s+(\S+)$".into(),
                match_raw: false,
                handler: "HandleDep".into(),
            },
            CommandListener {
                name: "full_cfg".into(),
                id: "cmd.full.cfg".into(),
                description: "配置查询（热更断言面）".into(),
                pattern: r"^full_cfg$".into(),
                match_raw: false,
                handler: "HandleCfg".into(),
            },
            CommandListener {
                name: "full_die".into(),
                id: "cmd.full.die".into(),
                description: "注入崩溃（宿主拉活断言面）".into(),
                pattern: r"^full_die$".into(),
                match_raw: false,
                handler: "HandleDie".into(),
            },
            CommandListener {
                name: "full_stat".into(),
                id: "cmd.full.stat".into(),
                description: "宿主统计查询探针".into(),
                pattern: r"^full_stat$".into(),
                match_raw: false,
                handler: "HandleStat".into(),
            },
            CommandListener {
                name: "full_react".into(),
                id: "cmd.full.react".into(),
                description: "命令表情生命周期探针（连报两次 effective，验证 start 不重复）".into(),
                pattern: r"^full_react(?:\s+(\S+))?$".into(),
                match_raw: false,
                handler: "HandleReact".into(),
            },
            CommandListener {
                name: "full_cap".into(),
                id: "cmd.full.cap".into(),
                description: "get_capabilities 内建动作探针".into(),
                pattern: r"^full_cap$".into(),
                match_raw: false,
                handler: "HandleCap".into(),
            },
            CommandListener {
                name: "full_native".into(),
                id: "cmd.full.native".into(),
                description: "native:<proto>.<action> 逃生门探针".into(),
                pattern: r"^full_native\s+(\S+)\s+(\S+)\s+(.+)$".into(),
                match_raw: false,
                handler: "HandleNative".into(),
            },
        ],
        events: vec![
            EventListener {
                name: "full_msg_group".into(),
                id: "evf.msg.group".into(),
                description: "群消息（exact: message.group）".into(),
                event: "message.group".into(),
                handler: "EvMsgGroup".into(),
            },
            EventListener {
                name: "full_msg_private".into(),
                id: "evf.msg.private".into(),
                description: "私聊消息（exact: message.private）".into(),
                event: "message.private".into(),
                handler: "EvMsgPrivate".into(),
            },
            EventListener {
                name: "full_msg_sent".into(),
                id: "evf.msg_sent.group".into(),
                description: "自身发送（exact: message_sent.group，无命令语义）".into(),
                // Go 语义：message_sent 无 message_type 后缀（full key 就是 message_sent）
                event: "message_sent".into(),
                handler: "EvMsgSent".into(),
            },
            EventListener {
                name: "full_poke".into(),
                id: "evf.poke".into(),
                description: "戳一戳（三段 key 最深层）".into(),
                // full key 只两段（sub_type 不参与）：notice.notify
                event: "notice.notify".into(),
                handler: "EvPoke".into(),
            },
            EventListener {
                name: "full_lifecycle".into(),
                id: "evf.metalifecycle".into(),
                description: "生命周期（exact: meta_event.lifecycle）".into(),
                event: "meta_event.lifecycle".into(),
                handler: "EvLifecycle".into(),
            },
            EventListener {
                name: "full_metaev_unknown".into(),
                id: "evf.metaev.unknown".into(),
                description: "Satori 未知事件兜底（exact: meta_event.unknown）".into(),
                event: "meta_event.unknown".into(),
                handler: "EvMetaUnknown".into(),
            },
        ],
        crons: vec![CronListener {
            name: "full_cron".into(),
            id: "cron.full.tick".into(),
            description: "每分钟一次（cron 触发断言面）".into(),
            schedule: "0 * * * * *".into(),
            handler: "CronTick".into(),
        }],
    }
}

#[async_trait]
impl Plugin for E2eFullPlugin {
    async fn descriptor(&self) -> Result<Descriptor, StructuredError> {
        Ok(plugin_descriptor())
    }

    async fn configure(&self, config: Value) -> Result<(), StructuredError> {
        // 热更断言面：宿主 reconfigure 会调这里；回发新配置摘要到探针群。
        // 注意 configure 可能在插件启动早期被调（初始注册）——host 可能还没连上，
        // 此时静默跳过（只记录）。
        let summary = serde_json::to_string(&config).unwrap_or_default();
        *self.config.write() = config;
        if let Some(mut host) = self.host.read().await.clone() {
            let _ = host
                .call_onebot(
                    "send_group_msg",
                    &json!({
                        "group_id": PROBE_GROUP,
                        "message": format!("fullreconf|{summary}")
                    }),
                    0,
                    "e2e-configure",
                )
                .await;
        }
        Ok(())
    }

    async fn invoke(
        &self,
        method: &str,
        params: Value,
        _caller_plugin_id: &str,
    ) -> Result<Value, StructuredError> {
        // 导出函数：double —— 参数 n 的双倍（call_dependency 端到端断言）
        match method {
            "double" => {
                let n = params
                    .get("n")
                    .and_then(Value::as_f64)
                    .ok_or_else(|| StructuredError::invalid_params("缺少数字参数 n"))?;
                Ok(json!(n * 2.0))
            }
            _ => Err(StructuredError::not_found("method is not exported")),
        }
    }

    async fn handle(
        &self,
        listener_id: &str,
        event_raw: Value,
        _match_data: Option<CommandMatch>,
        trace_id: &str,
    ) -> Result<HandleResult, StructuredError> {
        match listener_id {
            "cmd.full.priv" => self.h_cmd(event_raw, "priv", trace_id).await,
            "cmd.full.dep" => self.h_dep(event_raw, trace_id).await,
            "cmd.full.cfg" => self.h_cfg(event_raw, trace_id).await,
            "cmd.full.stat" => self.h_stat(event_raw, trace_id).await,
            "cmd.full.react" => self.h_react(event_raw, _match_data, trace_id).await,
            "cmd.full.cap" => self.h_cap(event_raw, trace_id).await,
            "cmd.full.native" => self.h_native(event_raw, _match_data, trace_id).await,
            "cmd.full.die" => {
                // 崩溃注入：spawn 一个 panic 的任务让进程死（宿主应拉活）
                tokio::spawn(async {
                    panic!("e2efull: full_die 崩溃注入（预期行为）");
                });
                Ok(HandleResult { handled: true })
            }
            "evf.msg.group" => self.h_ev(event_raw, "msggroup", trace_id).await,
            "evf.msg.private" => self.h_ev(event_raw, "msgprivate", trace_id).await,
            "evf.msg_sent.group" => self.h_ev(event_raw, "msgsent", trace_id).await,
            "evf.poke" => self.h_ev(event_raw, "poke", trace_id).await,
            "evf.metalifecycle" => self.h_ev(event_raw, "lifecycle", trace_id).await,
            "evf.metaev.unknown" => self.h_ev(event_raw, "metaev-unknown", trace_id).await,
            "cron.full.tick" => self.h_cron(trace_id).await,
            _ => Ok(HandleResult::default()),
        }
    }

    async fn status(&self) -> Result<String, StructuredError> {
        Ok(format!(
            "OK(config={})",
            serde_json::to_string(&*self.config.read()).unwrap_or_default()
        ))
    }

    async fn shutdown(&self) -> Result<(), StructuredError> {
        Ok(())
    }
}

impl E2eFullPlugin {
    async fn host(&self) -> Option<HostClient> {
        self.host.read().await.clone()
    }

    async fn reply(&self, event_raw: &Value, text: String, trace_id: &str) {
        let Some(mut host) = self.host().await else {
            return;
        };
        let self_id = event_raw
            .get("self_id")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let msg_type = event_raw
            .get("message_type")
            .and_then(Value::as_str)
            .unwrap_or("");
        let action = if msg_type == "private" {
            "send_private_msg"
        } else {
            "send_group_msg"
        };
        let payload = if msg_type == "private" {
            json!({"user_id": event_raw.get("user_id").cloned().unwrap_or(Value::Null), "message": text})
        } else {
            json!({"group_id": event_raw.get("group_id").cloned().unwrap_or(Value::Null), "message": text})
        };
        let _ = host.call_onebot(action, &payload, self_id, trace_id).await;
    }

    async fn h_cmd(
        &self,
        event_raw: Value,
        tag: &str,
        trace_id: &str,
    ) -> Result<HandleResult, StructuredError> {
        let text = event_raw
            .get("content")
            .and_then(Value::as_str)
            .or_else(|| event_raw.get("raw_message").and_then(Value::as_str))
            .unwrap_or("")
            .to_string();
        self.reply(&event_raw, format!("full|{tag}|{text}"), trace_id)
            .await;
        Ok(HandleResult { handled: true })
    }

    async fn h_dep(
        &self,
        event_raw: Value,
        trace_id: &str,
    ) -> Result<HandleResult, StructuredError> {
        let Some(mut host) = self.host().await else {
            return Ok(HandleResult::default());
        };
        let text = event_raw
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("");
        // 斜杠容错（与 e2eprobe 同款：content 注入路径对消息形态有差异）
        let t = text.trim().strip_prefix('/').unwrap_or(text.trim());
        let method = t
            .strip_prefix("full_dep")
            .map(str::trim)
            .unwrap_or_default();
        // 调 configdump 的导出方法（依赖已在 descriptor.dependencies 声明）。
        // 注：自依赖（e2efull→e2efull）被宿主以 Forbidden 拒绝——那是正确
        // 行为；double 导出的端到端调用路径由单元测试与场景组 B 覆盖。
        let dep_result = host
            .call_dependency("external.configdump", method, &json!({}))
            .await;
        let out = format!(
            "full|dep|{}|{dep_result:?}",
            serde_json::to_string(&json!({"method": method})).unwrap_or_default()
        );
        self.reply(&event_raw, out, trace_id).await;
        Ok(HandleResult { handled: true })
    }

    async fn h_cfg(
        &self,
        event_raw: Value,
        trace_id: &str,
    ) -> Result<HandleResult, StructuredError> {
        let cfg = serde_json::to_string(&*self.config.read()).unwrap_or_default();
        self.reply(&event_raw, format!("full|cfg|{cfg}"), trace_id)
            .await;
        Ok(HandleResult { handled: true })
    }

    async fn h_stat(
        &self,
        event_raw: Value,
        trace_id: &str,
    ) -> Result<HandleResult, StructuredError> {
        let Some(mut host) = self.host().await else {
            return Ok(HandleResult::default());
        };
        let stat = host.get_stats().await;
        self.reply(&event_raw, format!("full|stat|{stat:?}"), trace_id)
            .await;
        Ok(HandleResult { handled: true })
    }

    /// 命令表情生命周期探针。
    ///
    /// `mode` 取 `report`（默认）或 `silent`：
    /// - `report`：连报两次 `effective` 进度。宿主 `claim_start_send` 必须让
    ///   start 表情只发一次，且命令结束时 `finish_reactions` 不得补发第二次。
    /// - `silent`：完全不报进度，只靠 `handled=true` 收尾——start 表情应由宿主
    ///   在结束时补发一次（覆盖「插件只在末尾置 handled」这条宿主侧路径）。
    async fn h_react(
        &self,
        event_raw: Value,
        match_data: Option<CommandMatch>,
        trace_id: &str,
    ) -> Result<HandleResult, StructuredError> {
        let mode = match_data
            .as_ref()
            .and_then(|m| m.groups.first())
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("report")
            .to_string();
        if mode != "silent"
            && let Some(mut host) = self.host().await
        {
            // 重复上报是刻意的：断言宿主对同一 trace_id 的 start 表情去重
            let _ = host.report_command_effective(trace_id).await;
            let _ = host.report_command_effective(trace_id).await;
        }
        self.reply(&event_raw, format!("full|react|{mode}"), trace_id)
            .await;
        Ok(HandleResult { handled: true })
    }

    /// 内建动作 `get_capabilities` 探针：回发宿主应答原文。
    async fn h_cap(
        &self,
        event_raw: Value,
        trace_id: &str,
    ) -> Result<HandleResult, StructuredError> {
        let Some(mut host) = self.host().await else {
            return Ok(HandleResult::default());
        };
        let self_id = event_raw
            .get("self_id")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let out = match host
            .call_onebot("get_capabilities", &json!({}), self_id, trace_id)
            .await
        {
            Ok(v) => format!(
                "full|cap|ok|{}",
                serde_json::to_string(&v).unwrap_or_default()
            ),
            Err(err) => format!("full|cap|err|{err:?}"),
        };
        self.reply(&event_raw, out, trace_id).await;
        Ok(HandleResult { handled: true })
    }

    /// `native:<proto>.<action>` 逃生门探针。
    ///
    /// 参数：`<action> <self_id> <params-json>`。测试用同一 handler 分别发
    /// 逃生门口径（`native:satori.x`）与 OneBot 语义口径（`x`），对比 IM 侧
    /// 记录到的 action 名与 body 是否被翻译层改写。
    async fn h_native(
        &self,
        event_raw: Value,
        match_data: Option<CommandMatch>,
        trace_id: &str,
    ) -> Result<HandleResult, StructuredError> {
        let Some(mut host) = self.host().await else {
            return Ok(HandleResult::default());
        };
        let groups = match_data.map(|m| m.groups).unwrap_or_default();
        let action = groups.first().cloned().unwrap_or_default();
        let self_id: i64 = groups
            .get(1)
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0);
        let params: Value = groups
            .get(2)
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_else(|| json!({}));
        let out = match host.call_onebot(&action, &params, self_id, trace_id).await {
            Ok(v) => format!(
                "full|native|ok|{action}|{}",
                serde_json::to_string(&v).unwrap_or_default()
            ),
            Err(err) => format!("full|native|err|{action}|{err:?}"),
        };
        self.reply(&event_raw, out, trace_id).await;
        Ok(HandleResult { handled: true })
    }

    async fn h_ev(
        &self,
        event: Value,
        tag: &str,
        trace_id: &str,
    ) -> Result<HandleResult, StructuredError> {
        let Some(mut host) = self.host().await else {
            return Ok(HandleResult::default());
        };
        // 事件回发到探针群：fullev|<tag>|<关键字段摘要>
        let sub = event
            .get("sub_type")
            .or_else(|| event.get("notice_type"))
            .or_else(|| event.get("meta_event_type"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let user = event.get("user_id").cloned().unwrap_or(Value::Null);
        let self_id = event.get("self_id").and_then(Value::as_i64).unwrap_or(0);
        let _ = host
            .call_onebot(
                "send_group_msg",
                &json!({
                    "group_id": PROBE_GROUP,
                    "message": format!("fullev|{tag}|{sub}|{user}")
                }),
                self_id,
                trace_id,
            )
            .await;
        Ok(HandleResult { handled: true })
    }

    async fn h_cron(&self, trace_id: &str) -> Result<HandleResult, StructuredError> {
        let Some(mut host) = self.host().await else {
            return Ok(HandleResult::default());
        };
        let _ = host
            .call_onebot(
                "send_group_msg",
                &json!({"group_id": PROBE_GROUP, "message": "fullcron|tick"}),
                0,
                trace_id,
            )
            .await;
        Ok(HandleResult { handled: true })
    }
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
    let plugin = Arc::new(E2eFullPlugin {
        host: host.clone(),
        config: SyncRwLock::new(Value::Null),
    });
    run_plugin_with_host(plugin, host).await
}
