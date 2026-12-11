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

#[cfg(test)]
mod tests {
    //! 本 crate 是 `crates/nyanyabot/tests/e2e_full/**` 的**测试替身**：黑盒场景把它的
    //! 二进制软链进沙盒 `plugins/`（`rig.rs:49` 的 `E2EFULL_BINS`），再由宿主以
    //! `external.e2efull` 加载，然后拿它回发的 `full|…` / `fullev|…` / `fullcron|…`
    //! 文本当断言面。所以本文件锁的是**场景语义的地基**：id 字面量、事件选择器、
    //! 命令正则、认领（handled）语义、导出方法的参数契约、配置缓存语义。
    //!
    //! 刻意**不改**任何生产行，也不新建快照文件（本仓库另 4 个插件用
    //! `snapshots/descriptor.json` 做金标准，那条路要新增非 `.rs` 产物，超出本轮
    //! 「只许追加 mod tests」的授权范围，改进建议见报告）。
    //!
    //! 可测边界：`HostClient` 只能经 gRPC `connect()` 构造、字段私有
    //! （`nyanyabot-proto/src/host_client.rs:21-34`），插件侧没有可注入的宿主抽象，
    //! 所以「回发文本怎么拼」（`full|dep|…`、`full|native|ok|…`、`fullev|<tag>|…`）
    //! 在本 crate 内不可单测；缺口见报告 §5，不用假断言填。

    use super::*;
    use nyanyabot_proto::ErrorCode;

    /// 无宿主的替身：`host` 通道为 `None`，等价于「插件已就绪但宿主还没 AttachHost」。
    /// `config` 用 `main()` 里同一初始值，保证 status 的初始形态与真实进程一致。
    fn plugin_without_host() -> E2eFullPlugin {
        E2eFullPlugin {
            host: Arc::new(RwLock::new(None)),
            config: SyncRwLock::new(Value::Null),
        }
    }

    /// descriptor 里声明的全部 listener id（命令 + 事件 + cron），排序后返回。
    fn declared_listener_ids() -> Vec<String> {
        let d = plugin_descriptor();
        let mut ids: Vec<String> = d
            .commands
            .iter()
            .map(|c| c.id.clone())
            .chain(d.events.iter().map(|e| e.id.clone()))
            .chain(d.crons.iter().map(|c| c.id.clone()))
            .collect();
        ids.sort();
        ids
    }

    /// 无宿主时**仍然认领**（handled=true）的 listener —— 它们的实现不取 host，
    /// 或只在分支里可选地用 host（react）。
    const CLAIMS_WITHOUT_HOST: &[&str] = &[
        "cmd.full.priv",
        "cmd.full.cfg",
        "cmd.full.react",
        "cmd.full.die",
    ];

    /// 无宿主时**让路**（handled=false）的 listener —— 实现开头就是
    /// `let Some(mut host) = self.host().await else { return default }`。
    const YIELDS_WITHOUT_HOST: &[&str] = &[
        "cmd.full.dep",
        "cmd.full.stat",
        "cmd.full.cap",
        "cmd.full.native",
        "evf.msg.group",
        "evf.msg.private",
        "evf.msg_sent.group",
        "evf.poke",
        "evf.metalifecycle",
        "evf.metaev.unknown",
        "cron.full.tick",
    ];

    // ------------------------------------------------------------------
    // 宿主事件匹配语义的**有意副本**（与 e2eprobe 各自一份，两 crate 无法共享）
    // ------------------------------------------------------------------
    //
    // 复刻 `crates/nyanyabot/src/dispatch/mod.rs` 的 `compute_event_keys`
    // （同文件 :466-481）与 `match_event`（同文件 :487-496），用来反向校验
    // 「本插件声明的 6 条 exact 选择器能不能命中场景真实注入的载荷」。
    // 宿主侧规则本身由同文件的 `match_event_go_parity`（:577-594）锁住，
    // 两侧各锁一边才闭合；副本与宿主的漂移目前只能靠人工比对（报告 §5）。

    /// 镜像宿主 `get_string`：数字转字符串，缺失得空串
    /// （宿主侧证据 `crates/nyanyabot/src/dispatch/mod.rs:597-604`）。
    fn host_field(raw: &Value, key: &str) -> String {
        match raw.get(key) {
            Some(Value::Number(n)) => n.to_string(),
            Some(Value::String(s)) => s.clone(),
            _ => String::new(),
        }
    }

    /// 镜像 `compute_event_keys`：full key **不含 sub_type**，且
    /// `message_sent` 不拼 message_type 后缀（Go 语义，见宿主 :465 的注释）。
    fn host_event_keys(raw: &Value) -> (String, String) {
        let post = host_field(raw, "post_type");
        let detail = match post.as_str() {
            "message" => host_field(raw, "message_type"),
            "notice" => host_field(raw, "notice_type"),
            "request" => host_field(raw, "request_type"),
            "meta_event" => host_field(raw, "meta_event_type"),
            _ => String::new(),
        };
        let full = if detail.is_empty() {
            String::new()
        } else {
            format!("{post}.{detail}")
        };
        (post, full)
    }

    /// 镜像 `match_event`：空选择器恒假；带 `.` 须等于 full key；不带 `.` 须等于 post_type。
    fn host_match(pattern: &str, raw: &Value) -> bool {
        let (key, full) = host_event_keys(raw);
        let pattern = pattern.trim();
        if pattern.is_empty() {
            return false;
        }
        if pattern.contains('.') {
            return pattern == full;
        }
        pattern == key
    }

    /// 按 id 取事件选择器。
    fn selector(id: &str) -> String {
        plugin_descriptor()
            .events
            .into_iter()
            .find(|e| e.id == id)
            .unwrap_or_else(|| panic!("descriptor 里没有事件 {id}"))
            .event
    }

    // ------------------------------------------------------------------
    // 1. descriptor：场景寻址用的字面量
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn descriptor_identity_is_frozen() {
        // rig 用这个 id 写宿主配置（`rig.rs:116` 的 "plugins.external.e2efull"）。
        let d = plugin_descriptor();
        assert_eq!(d.plugin_id, "external.e2efull");
        // 注意 name 就是 "E2EFul"（少一个 l）——**现状刻画**：它是展示名，
        // 场景不断言它，但 webui 的插件列表会显示它，改它属于对外可见变更。
        assert_eq!(d.name, "E2EFul");
        assert_eq!(d.version, "0.1.0");
        assert_eq!(d.author, "nyanyabot-e2e");
    }

    #[tokio::test]
    async fn command_ids_are_exactly_the_eight_the_scenarios_address() {
        // 每个 id 都是 `handle()` 里一条 match 臂的字符串。少一条 = 该功能点在
        // 34 个场景里静默失去断言面（宿主仍会按 descriptor 派发，插件回
        // handled=false，场景等到超时或压根没等到东西）。
        let d = plugin_descriptor();
        let ids: Vec<&str> = d.commands.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "cmd.full.priv",
                "cmd.full.dep",
                "cmd.full.cfg",
                "cmd.full.die",
                "cmd.full.stat",
                "cmd.full.react",
                "cmd.full.cap",
                "cmd.full.native",
            ]
        );
        // 顺序 = descriptor 顺序 = 宿主注册顺序；名字与 handler 名一并冻结
        let names: Vec<&str> = d.commands.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "full_priv",
                "full_dep",
                "full_cfg",
                "full_die",
                "full_stat",
                "full_react",
                "full_cap",
                "full_native",
            ]
        );
        assert!(
            d.commands.iter().all(|c| !c.match_raw),
            "全部命令都走「剥前缀后匹配 content」口径（match_raw 必须为 false）"
        );
    }

    #[tokio::test]
    async fn command_patterns_are_the_text_the_scenarios_send() {
        // 这 8 条正则决定「场景发的文本能不能命中」。逐条冻结字面量。
        let d = plugin_descriptor();
        let patterns: Vec<&str> = d.commands.iter().map(|c| c.pattern.as_str()).collect();
        assert_eq!(
            patterns,
            vec![
                r"^full_priv\s+(.+)$",
                r"^full_dep\s+(\S+)$",
                r"^full_cfg$",
                r"^full_die$",
                r"^full_stat$",
                r"^full_react(?:\s+(\S+))?$",
                r"^full_cap$",
                r"^full_native\s+(\S+)\s+(\S+)\s+(.+)$",
            ]
        );
    }

    #[tokio::test]
    async fn react_and_native_pattern_arity_matches_what_handlers_read() {
        // 真正的耦合在「正则捕获组数 ↔ handler 读几个 group」：
        // h_react 读 groups[0]，h_native 读 groups[0..3]（见两个 handler 实现）。
        // 若 react 的捕获组被改成非捕获或被拆走，`full_react silent` 会静默退回
        // 默认 report 分支 —— 场景 scenario_reactions.rs:148 的
        // `full|react|silent` 就永远等不到，而 descriptor 看起来完全正常。
        let d = plugin_descriptor();
        let react = d
            .commands
            .iter()
            .find(|c| c.id == "cmd.full.react")
            .unwrap_or_else(|| panic!("descriptor 里没有 cmd.full.react"));
        // 恰好一个**捕获**组（外层 (?:...) 是非捕获的可选段）
        assert_eq!(react.pattern.matches("(?").count(), 1);
        assert_eq!(
            react.pattern.matches('(').count() - react.pattern.matches("(?").count(),
            1,
            "h_react 只读 groups[0]，正则必须且只能有一个捕获组"
        );
        let native = d
            .commands
            .iter()
            .find(|c| c.id == "cmd.full.native")
            .unwrap_or_else(|| panic!("descriptor 里没有 cmd.full.native"));
        assert_eq!(
            native.pattern.matches('(').count(),
            3,
            "h_native 读 groups[0..3]（action / self_id / params）"
        );
    }

    #[tokio::test]
    async fn event_ids_and_selectors_are_frozen() {
        let d = plugin_descriptor();
        let pairs: Vec<(&str, &str)> = d
            .events
            .iter()
            .map(|e| (e.id.as_str(), e.event.as_str()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("evf.msg.group", "message.group"),
                ("evf.msg.private", "message.private"),
                ("evf.msg_sent.group", "message_sent"),
                ("evf.poke", "notice.notify"),
                ("evf.metalifecycle", "meta_event.lifecycle"),
                ("evf.metaev.unknown", "meta_event.unknown"),
            ]
        );
    }

    #[tokio::test]
    async fn event_listener_names_describe_more_than_the_selector_can_do() {
        // 现状刻画（也是最容易被"顺手修正"踩坏的一处）：`evf.msg_sent.group` 的
        // 描述写着 "exact: message_sent.group"，而**能工作的**选择器是裸
        // `message_sent` —— 因为宿主算不出 message_sent 的 full key（见
        // dotted_message_sent_selector_can_never_fire）。
        // 谁照描述把选择器"补全"成 message_sent.group，这条声明就永久失配，
        // 而 e2e 里唯一断言它的 scenario_events.rs:172 会直接超时失败。
        let d = plugin_descriptor();
        let sent = d
            .events
            .iter()
            .find(|e| e.id == "evf.msg_sent.group")
            .unwrap_or_else(|| panic!("descriptor 里没有 evf.msg_sent.group"));
        assert_eq!(sent.event, "message_sent");
        assert!(
            sent.description.contains("message_sent.group"),
            "描述与选择器的落差是本测试存在的前提：{:?}",
            sent.description
        );
        // 其余 5 条都是带点的 exact 选择器
        let dotted: Vec<&str> = d
            .events
            .iter()
            .filter(|e| e.event.contains('.'))
            .map(|e| e.id.as_str())
            .collect();
        assert_eq!(dotted.len(), 5);
        assert!(!dotted.contains(&"evf.msg_sent.group"));
    }

    #[tokio::test]
    async fn cron_surface_is_frozen() {
        // scenario_plugin_ecosystem 的 cron 段等 `fullcron|tick`；schedule 一歪
        // （少一位变成 5 字段口径）宿主解析出的触发时刻就整体平移，场景只能超时。
        let d = plugin_descriptor();
        assert_eq!(d.crons.len(), 1);
        let cron = &d.crons[0];
        assert_eq!(cron.id, "cron.full.tick");
        assert_eq!(cron.name, "full_cron");
        // 6 字段：秒 分 时 日 月 周 —— 每分钟第 0 秒
        assert_eq!(cron.schedule, "0 * * * * *");
        assert_eq!(cron.handler, "CronTick");
    }

    #[tokio::test]
    async fn declares_configdump_as_its_only_dependency() {
        // h_dep 调的就是这个 id；rig 也据此决定先链哪个二进制
        // （`rig.rs:49`：configdump 必须排在 e2efull 前面）。
        let d = plugin_descriptor();
        assert_eq!(d.dependencies, vec!["external.configdump".to_string()]);
    }

    #[tokio::test]
    async fn exports_double_with_numeric_contract() {
        let d = plugin_descriptor();
        assert_eq!(d.exports.len(), 1);
        let export = &d.exports[0];
        assert_eq!(export.name, "double");
        assert_eq!(
            export.params_schema,
            json!({"type": "object", "properties": {"n": {"type": "number"}}})
        );
        assert_eq!(export.result_schema, json!({"type": "number"}));
    }

    #[tokio::test]
    async fn config_spec_default_marker_is_m0() {
        // 热更场景（scenario_webui_api.rs:202 起）拿 marker 字段的变化当
        // 「configure 回调确实到了插件」的证据，默认值必须与 schema 里的
        // default 一致，否则首帧 full|cfg| 的内容就成了随机数。
        let cfg = plugin_descriptor()
            .config
            .expect("e2efull 必须声明 ConfigSpec");
        assert_eq!(cfg.version.as_deref(), Some("1"));
        assert_eq!(cfg.description.as_deref(), Some("E2E full probe config"));
        assert_eq!(cfg.default, Some(json!({"marker": "m0"})));
        assert_eq!(
            cfg.schema,
            Some(json!({
                "type": "object",
                "properties": {"marker": {"type": "string", "default": "m0"}},
                "additionalProperties": true
            }))
        );
    }

    #[tokio::test]
    async fn listener_ids_are_unique_across_commands_events_and_crons() {
        // handle() 是一个字符串 match：id 撞车会让后一条臂永远不可达，
        // 而且 descriptor 校验不报错，只表现为「某个功能点静默失效」。
        let all = declared_listener_ids();
        let mut dedup = all.clone();
        dedup.dedup();
        assert_eq!(dedup.len(), all.len(), "listener id 有重复：{all:?}");
        assert_eq!(all.len(), 15, "8 命令 + 6 事件 + 1 cron");
    }

    // ------------------------------------------------------------------
    // 2. 选择器 × 场景真实载荷（镜像校验）
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn group_and_private_selectors_do_not_bleed_into_each_other() {
        // 场景侧的防串扰反断言（scenario_events.rs:151-166「群消息不应触发
        // msgprivate」）在**单元层**的对偶：两条 exact 选择器必须互斥。
        let group = json!({"post_type": "message", "message_type": "group", "sub_type": "normal"});
        let private =
            json!({"post_type": "message", "message_type": "private", "sub_type": "friend"});
        assert!(host_match(&selector("evf.msg.group"), &group));
        assert!(!host_match(&selector("evf.msg.group"), &private));
        assert!(host_match(&selector("evf.msg.private"), &private));
        assert!(!host_match(&selector("evf.msg.private"), &group));
    }

    #[tokio::test]
    async fn poke_selector_relies_on_sub_type_being_excluded() {
        // 载荷对齐 scenario_events.rs:20 group_poke()：post_type=notice /
        // notice_type=notify / sub_type=poke。选择器是 `notice.notify`，
        // **成立的前提就是宿主的 full key 不含 sub_type**；
        // 若哪天 full key 改成三段（notice.notify.poke），evf.poke 会静默失配。
        let poke = json!({
            "post_type": "notice", "notice_type": "notify", "sub_type": "poke",
            "group_id": 20001, "user_id": 30001, "target_id": 10001,
        });
        assert_eq!(
            host_event_keys(&poke),
            ("notice".into(), "notice.notify".into())
        );
        assert!(host_match(&selector("evf.poke"), &poke));
        // 同 key 下的别的 notify 子类（如 uid 变更）也会命中——这是刻意的覆盖面，
        // 但也意味着 evf.poke 并不只回发 poke。
        assert!(host_match(
            &selector("evf.poke"),
            &json!({"post_type": "notice", "notice_type": "notify", "sub_type": "other"})
        ));
    }

    #[tokio::test]
    async fn lifecycle_selector_only_matches_lifecycle() {
        // 载荷对齐 scenario_events.rs:48 lifecycle_meta()（sub_type=connect）。
        let lifecycle = json!({
            "post_type": "meta_event", "meta_event_type": "lifecycle", "sub_type": "connect",
        });
        let heartbeat = json!({"post_type": "meta_event", "meta_event_type": "heartbeat"});
        assert!(host_match(&selector("evf.metalifecycle"), &lifecycle));
        assert!(!host_match(&selector("evf.metalifecycle"), &heartbeat));
        // Satori 未映射事件的兜底面（scenario_protocols.rs:286 等
        // `fullev|metaev-unknown`）
        let unknown = json!({"post_type": "meta_event", "meta_event_type": "unknown"});
        assert!(host_match(&selector("evf.metaev.unknown"), &unknown));
        assert!(!host_match(&selector("evf.metaev.unknown"), &lifecycle));
    }

    #[tokio::test]
    async fn dotted_message_sent_selector_can_never_fire() {
        // 见 event_listener_names_describe_more_than_the_selector_can_do：
        // 这条测试把「为什么描述里的写法不能用」变成可执行事实。
        let sent =
            json!({"post_type": "message_sent", "message_type": "group", "sub_type": "normal"});
        assert_eq!(
            host_event_keys(&sent),
            ("message_sent".into(), String::new())
        );
        assert!(host_match("message_sent", &sent));
        assert!(!host_match("message_sent.group", &sent));
        assert!(!host_match("", &sent));
        // 消息类事件的 full key 只到 message_type，sub_type 不参与
        let group_msg =
            json!({"post_type": "message", "message_type": "group", "sub_type": "normal"});
        assert_eq!(
            host_event_keys(&group_msg),
            ("message".into(), "message.group".into())
        );
    }

    // ------------------------------------------------------------------
    // 3. handle：无宿主可见的「认领 / 让路」二分
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn every_listener_id_is_covered_by_the_handled_table() {
        // 表与 descriptor 必须一一对应：新加一条声明却不写 match 臂、或忘了更新
        // 本表，都会在这里响，而不是等到 e2e 超时才发现。
        let mut expected: Vec<&str> = CLAIMS_WITHOUT_HOST.to_vec();
        expected.extend_from_slice(YIELDS_WITHOUT_HOST);
        let mut expected: Vec<String> = expected.iter().map(|s| (*s).to_string()).collect();
        expected.sort();
        assert_eq!(declared_listener_ids(), expected);
    }

    #[tokio::test]
    async fn listeners_that_claim_without_host_stay_claiming() {
        // priv/cfg 的实现压根不取 host；react 只在**可选**分支里用 host。
        // 这条二分是宿主反应记账的输入：handled=true 才算「命令被消费」。
        // 把 priv 改成 host-gated，scenario_plugin_ecosystem.rs:190 等
        // `full|priv|` 会直接超时。
        let plugin = plugin_without_host();
        let event = json!({
            "post_type": "message", "message_type": "private", "content": "x",
            "user_id": 10001, "self_id": 10001,
        });
        for id in CLAIMS_WITHOUT_HOST {
            let got = plugin
                .handle(id, event.clone(), None, "trace-claim")
                .await
                .unwrap_or_else(|e| panic!("{id} 不应返回 Err: {e}"));
            assert!(got.handled, "{id} 必须在无宿主时也认领");
        }
    }

    #[tokio::test]
    async fn host_gated_listeners_yield_when_host_is_absent() {
        // 反半边：需要宿主调用的 listener 一律不认领（handled=false），
        // 这样同一事件还能被别的插件处理，也不会让宿主误记一次成功的命令。
        let plugin = plugin_without_host();
        let event = json!({"post_type": "notice", "notice_type": "notify", "sub_type": "poke"});
        for id in YIELDS_WITHOUT_HOST {
            let got = plugin
                .handle(id, event.clone(), None, "trace-yield")
                .await
                .unwrap_or_else(|e| panic!("{id} 不应返回 Err: {e}"));
            assert_eq!(got, HandleResult::default(), "{id} 在无宿主时应让路");
        }
    }

    #[tokio::test]
    async fn react_claims_in_both_modes_without_host() {
        // mode 的解析来自 match_data.groups[0]（空/缺省 → report，"silent" → silent），
        // 两种 mode 在无宿主时都得认领：scenario_reactions.rs:116/148 分别等
        // `full|react|report` 与 `full|react|silent`，两者的 handled 语义必须一致，
        // 否则宿主对 start 表情的收尾会分叉。
        // （mode 落到回发文本里的那一半需要宿主，见报告 §5。）
        let plugin = plugin_without_host();
        let event = json!({"post_type": "message", "message_type": "group", "group_id": 20001});
        let cases = [
            ("无 match_data（默认 report）", None),
            (
                "groups[0]=silent",
                Some(CommandMatch {
                    full: "full_react silent".into(),
                    groups: vec!["silent".into()],
                }),
            ),
            (
                "groups[0] 为空白（回落默认）",
                Some(CommandMatch {
                    full: "full_react    ".into(),
                    groups: vec!["   ".into()],
                }),
            ),
        ];
        for (what, md) in cases {
            let got = plugin
                .handle("cmd.full.react", event.clone(), md, "trace-react")
                .await
                .unwrap_or_else(|e| panic!("cmd.full.react 不应返回 Err: {e}"));
            assert!(got.handled, "{what}：react 必须认领");
        }
    }

    #[tokio::test]
    async fn die_handler_returns_before_the_injected_crash() {
        // full_die 是替身**故意模拟的故障**：宿主靠它验证 ensure_awake 拉活
        // （scenario_plugin_ecosystem.rs:263/278 崩溃前后各要一次 `full|stat|`）。
        // 关键在于崩溃必须是**异步注入**（tokio::spawn 里 panic），handler 自己
        // 先回 handled=true。若有人把它改成同步 panic，宿主拿到的就不再是
        // 「应答已发出、进程随后死掉」，而是 gRPC 层报错——拉活断言的语义会变。
        //
        // 本测试跑在当前线程运行时上且不主动让出，被 spawn 的 panic 任务不会被
        // 轮询（runtime 析构时直接丢弃），因此这里可断言「handler 同步返回且认领」。
        let plugin = plugin_without_host();
        let got = plugin
            .handle("cmd.full.die", json!({}), None, "trace-die")
            .await
            .expect("cmd.full.die 不得返回 Err");
        assert!(got.handled);
    }

    #[tokio::test]
    async fn unknown_listener_ids_are_ignored_not_errored() {
        let plugin = plugin_without_host();
        for id in [
            "",
            "cmd.full",
            "evt.probe.notice",
            "evf.msg.group.extra",
            "cron.full",
        ] {
            let got = plugin
                .handle(id, json!({"post_type": "message"}), None, "trace-x")
                .await
                .unwrap_or_else(|e| panic!("未知 listener {id:?} 不应 Err: {e}"));
            assert_eq!(
                got,
                HandleResult::default(),
                "未知 listener {id:?} 不得认领"
            );
        }
    }

    // ------------------------------------------------------------------
    // 4. invoke：导出方法 double 的参数契约
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn double_returns_f64_not_integer() {
        // 返回类型是 f64 乘积。`json!(42.0)` 与 `json!(42)` 在 serde_json 里是
        // **不同**的 Number 变体，这里冻结成浮点口径 —— descriptor 的
        // result_schema 写的是 number，而调用方（dep 探针）会把 Debug 原样回发，
        // 变体一变，场景里对 `full|dep|` 文本的比对就会不匹配。
        let plugin = plugin_without_host();
        for (n, expected) in [
            (21.0_f64, 42.0_f64),
            (0.5, 1.0),
            (-3.0, -6.0),
            (0.0, 0.0),
            (1e10, 2e10),
        ] {
            let got = plugin
                .invoke("double", json!({"n": n}), "external.configdump")
                .await
                .expect("合法数字参数不得报错");
            assert_eq!(got, json!(expected), "n={n}");
            assert!(got.is_f64(), "n={n} 必须返回 f64 形态：{got}");
        }
    }

    #[tokio::test]
    async fn double_rejects_missing_or_non_numeric_n_with_invalid_params() {
        // 必须是 INVALID_PARAMS（不是 Internal / NotFound）：宿主按错误码决定
        // 是否计入插件故障，错成 Internal 会把「参数用错」升级成插件重启。
        let plugin = plugin_without_host();
        for params in [
            json!({}),
            json!({"n": null}),
            json!({"n": "21"}),
            json!({"n": [21]}),
            json!({"m": 21}),
            json!(21),
            Value::Null,
        ] {
            let err = plugin
                .invoke("double", params.clone(), "external.configdump")
                .await
                .expect_err("缺 n / n 非数字必须报错");
            assert_eq!(err.code, ErrorCode::InvalidParams, "params={params}");
            assert_eq!(err, StructuredError::invalid_params("缺少数字参数 n"));
            assert_eq!(err.to_string(), "INVALID_PARAMS: 缺少数字参数 n");
        }
    }

    #[tokio::test]
    async fn unexported_methods_are_not_found() {
        let plugin = plugin_without_host();
        for method in ["", "Double", "triple", "dump", "double "] {
            let err = plugin
                .invoke(method, json!({"n": 1}), "external.echo")
                .await
                .expect_err("未导出方法必须报错");
            assert_eq!(err.code, ErrorCode::NotFound, "method={method:?}");
            assert_eq!(err, StructuredError::not_found("method is not exported"));
        }
    }

    #[tokio::test]
    async fn overflowing_double_degrades_to_null() {
        // 现状刻画（一个真实的边界缺陷）：`json!(n * 2.0)` 遇到 inf 时 serde_json
        // 给的是 Value::Null，而不是报错——与 result_schema 的 number 承诺冲突。
        // 场景不会打到这个量级，所以这里只做记录，不改行为（改它属于行为变更）。
        let plugin = plugin_without_host();
        let got = plugin
            .invoke("double", json!({"n": f64::MAX}), "external.configdump")
            .await
            .expect("溢出路径当前不报错");
        assert_eq!(got, Value::Null, "f64::MAX*2 溢出后 json! 退化成 Null");
        // 有限但极大的值仍走正常乘法
        let ok = plugin
            .invoke("double", json!({"n": 1e307}), "external.configdump")
            .await
            .expect("1e307*2 不溢出");
        assert_eq!(ok, json!(2e307));
    }

    // ------------------------------------------------------------------
    // 5. configure / status：配置缓存与热更可见性
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn status_reports_null_config_before_first_configure() {
        // 与 main() 的初始值（Value::Null）一致：宿主在 AttachHost 之前就能问 status。
        let plugin = plugin_without_host();
        assert_eq!(
            plugin.status().await.expect("status 不得报错"),
            "OK(config=null)"
        );
    }

    #[tokio::test]
    async fn configure_caches_config_and_status_shows_it() {
        let plugin = plugin_without_host();
        plugin
            .configure(json!({"marker": "m1"}))
            .await
            .expect("configure 不得拒绝合法配置");
        // 无宿主时 configure 只是「记下来」：回发 fullreconf| 的那一步被 host
        // 缺席跳过（见 configure 里的 `if let Some(...)`），这正是早期启动不炸的原因。
        assert_eq!(
            plugin.status().await.expect("status 不得报错"),
            r#"OK(config={"marker":"m1"})"#
        );
    }

    #[tokio::test]
    async fn reconfigure_replaces_instead_of_merging() {
        // 热更语义是**整体覆盖**：scenario_webui_api.rs:202 起用 PUT 把 marker 从
        // m0 换成 webui-v2，若实现哪天改成 merge，旧键会残留进 full|cfg| 的回发里，
        // 场景对 cfg 全文的比对就不再等价于「宿主下发的那份」。
        let plugin = plugin_without_host();
        plugin
            .configure(json!({"marker": "m1", "stale": 1}))
            .await
            .expect("configure 不得报错");
        plugin
            .configure(json!({"marker": "webui-v2"}))
            .await
            .expect("reconfigure 不得报错");
        assert_eq!(
            plugin.status().await.expect("status 不得报错"),
            r#"OK(config={"marker":"webui-v2"})"#
        );
    }

    #[tokio::test]
    async fn configure_accepts_any_json_shape_without_validation() {
        // 替身刻意不做校验（校验住在宿主）：数组 / 标量 / null 都得收下，
        // 且 status 里的序列化要跟着变。serde_json 未启用 preserve_order，
        // 对象键按字典序输出——这条顺带把该前提钉住（多键配置的期望串写死）。
        let plugin = plugin_without_host();
        let cases = [
            (json!({"b": 1, "a": 2}), r#"OK(config={"a":2,"b":1})"#),
            (json!([1, 2, 3]), "OK(config=[1,2,3])"),
            (json!("plain"), "OK(config=\"plain\")"),
            (Value::Null, "OK(config=null)"),
        ];
        for (config, expected) in cases {
            plugin
                .configure(config.clone())
                .await
                .unwrap_or_else(|e| panic!("configure({config}) 不得报错: {e}"));
            assert_eq!(
                plugin.status().await.expect("status 不得报错"),
                expected,
                "config={config}"
            );
        }
    }

    #[tokio::test]
    async fn shutdown_is_inert_and_status_still_answers() {
        let plugin = plugin_without_host();
        plugin
            .configure(json!({"marker": "m9"}))
            .await
            .expect("configure 不得报错");
        plugin.shutdown().await.expect("shutdown 不得报错");
        // 关闭后仍能应答（宿主在 shutdown 期间还会问一次 status；返回 Err 会让
        // 宿主把「正常退出」记成插件异常）
        assert_eq!(
            plugin.status().await.expect("shutdown 后 status 必须可用"),
            r#"OK(config={"marker":"m9"})"#
        );
    }

    #[tokio::test]
    async fn descriptor_is_a_fresh_equal_copy() {
        let plugin = plugin_without_host();
        let a = plugin.descriptor().await.expect("descriptor 不得报错");
        assert_eq!(a, plugin_descriptor());
        assert_eq!(plugin.descriptor().await.expect("descriptor 不得报错"), a);
    }

    // ------------------------------------------------------------------
    // 6. 探针群常量
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn probe_group_is_the_group_the_scenarios_poll() {
        // 所有 fullev| / fullcron| / fullreconf| 的回发目标。场景侧等的是
        // 90001（scenario_messages.rs:207 的 Some(90001)、scenario_events.rs:207
        // 的注释），改这个数字 = 回发进一个没人看的群，断言集体失明。
        assert_eq!(PROBE_GROUP, 90001);
    }
}
