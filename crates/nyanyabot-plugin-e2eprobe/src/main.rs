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

#[cfg(test)]
mod tests {
    //! 本 crate 是 `tests/e2e_full` 的**测试替身**：宿主以插件身份拉起它
    //! （`plugins.external.e2eprobe`，见 `crates/nyanyabot/tests/e2e_full/scenario_events.rs:85`
    //! 与 `scenario_messages.rs:41`），黑盒场景再拿它的回发文本当断言面。
    //! 因此这里锁住的是**场景正确性地基一样的字面量契约**（plugin id、listener id、
    //! 命令正则、事件选择器），而不是实现细节。
    //!
    //! 可测边界（详见 `.agents/docs/testing-round-7-plugins-e2edoubles.md` §5）：
    //! `HostClient` 只有 `connect()` 一个构造入口、字段私有且内部是 tonic Channel
    //! （`nyanyabot-proto/src/host_client.rs:21-34`），插件侧没有可注入的宿主抽象，
    //! 所以「宿主已连接」的分支（`proberes|` / `e2eprobe|` 文本拼装）在本 crate 内
    //! 无法单测；本轮只覆盖不依赖宿主的分支，缺口写进报告，不做假断言。

    use super::*;
    use nyanyabot_proto::ErrorCode;

    /// 无宿主的替身实例：`host` 通道保持 `None`，等价于「插件进程已就绪、
    /// 宿主还没 AttachHost」这一段窗口期。
    fn plugin_without_host() -> E2eProbePlugin {
        E2eProbePlugin {
            host: Arc::new(RwLock::new(None)),
        }
    }

    // ------------------------------------------------------------------
    // 宿主事件匹配语义的**有意副本**
    // ------------------------------------------------------------------
    //
    // 本 crate 不得依赖宿主，因此这里复刻 `crates/nyanyabot/src/dispatch/mod.rs`
    // 的两条纯函数：`compute_event_keys`（同文件 :466-481）与 `match_event`
    // （同文件 :487-496），用它反向校验「替身自己声明的 event 选择器能不能命中
    // 场景真实注入的载荷」。宿主侧规则本身由该文件的 `match_event_go_parity`
    // （同文件 :577-594）锁住 —— 两侧各自锁死才构成闭合，任何一侧改动都会有一边红。
    // 副本若与宿主漂移，本文件 §5 的交叉核对步骤能发现（手工比对，无自动机制）。

    /// 镜像宿主的 `get_string`：数字会被转成字符串，缺失字段得空串
    /// （宿主侧证据：`crates/nyanyabot/src/dispatch/mod.rs:597-604`）。
    fn host_field(raw: &Value, key: &str) -> String {
        match raw.get(key) {
            Some(Value::Number(n)) => n.to_string(),
            Some(Value::String(s)) => s.clone(),
            _ => String::new(),
        }
    }

    /// 镜像 `compute_event_keys`：key = post_type；full = post_type + 明细类型
    /// （**不含 sub_type**）；`message_sent` 在 Go 语义里不拼 message_type 后缀。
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

    /// 镜像 `match_event`：空选择器永不匹配；带 `.` 必须等于 full key；
    /// 不带 `.` 必须等于 post_type。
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

    // ------------------------------------------------------------------
    // 1. descriptor：黑盒场景寻址用的字面量
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn descriptor_identity_is_the_id_the_rig_loads() {
        // 场景配置里写死的 key 就是这个 plugin_id；改名 = 场景静默加载不到插件，
        // 宿主起得来、测试照样绿，只是再没人被断言。
        let d = plugin_descriptor();
        assert_eq!(d.plugin_id, "external.e2eprobe");
        assert_eq!(d.name, "E2EProbe");
        assert_eq!(d.version, "0.1.0");
        assert_eq!(d.author, "nyanyabot-e2e");
    }

    #[tokio::test]
    async fn command_surface_is_frozen() {
        let d = plugin_descriptor();
        let ids: Vec<&str> = d.commands.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, vec!["cmd.probe.call"]);
        assert_eq!(d.commands.len(), 1);
        let cmd = &d.commands[0];
        assert_eq!(cmd.name, "probe_call");
        // handle() 的 match 臂就是按这个 id 字面量分派的（见上文 handle 实现）
        assert_eq!(cmd.handler, "HandleProbeCall");
        // match_raw=false：宿主剥 message_prefix 后才拿 content 去匹配 pattern
        assert!(!cmd.match_raw);
    }

    #[tokio::test]
    async fn probe_call_pattern_is_the_only_thing_gating_the_command() {
        // 这个正则是**第一道**也几乎是唯一一道「什么文本算 probe_call」的闸门：
        // parse_probe_call 本身比它宽松得多（见
        // parse_probe_call_does_not_split_on_the_command_word_boundary）。
        // 若 pattern 被放宽，宿主会把别的文本送进 cmd.probe.call。
        let d = plugin_descriptor();
        assert_eq!(d.commands[0].pattern, r"^probe_call\s+(\S+)\s+(\{.*\})$");
        // 两个捕获组：action 与 params。捕获组数一减少，场景发的
        // `/probe_call <action> <json>` 就会整体不再匹配（proberes| 永不到达）。
        assert_eq!(d.commands[0].pattern.matches('(').count(), 2);
    }

    #[tokio::test]
    async fn event_surface_is_frozen() {
        let d = plugin_descriptor();
        let ids: Vec<&str> = d.events.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, vec!["evt.probe.notice", "evt.probe.request"]);
        let selectors: Vec<&str> = d.events.iter().map(|e| e.event.as_str()).collect();
        // 两条都是 **post_type 级**选择器（不带点）：notice 的明细类型有十几种
        // （group_recall / notify / ...），场景要求「所有 notice 都回发摘要」。
        assert_eq!(selectors, vec!["notice", "request"]);
        let handlers: Vec<&str> = d.events.iter().map(|e| e.handler.as_str()).collect();
        assert_eq!(handlers, vec!["HandleProbeEvent", "HandleProbeEvent"]);
        // 带点的选择器要求与 full key 全等，会让本插件只剩一种 notice 的通路
        assert!(
            selectors.iter().all(|s| !s.contains('.')),
            "evt.probe.* 必须停在 post_type 级：{selectors:?}"
        );
    }

    #[tokio::test]
    async fn no_crons_exports_or_dependencies_declared() {
        // 反契约：本插件**不导出任何东西**、不依赖任何插件、不挂 cron。
        // exports 一旦被人加上，invoke 的「一律 NotFound」就不再成立，
        // 而宿主侧的 call_dependency 权限面也会跟着变宽。
        let d = plugin_descriptor();
        assert!(d.crons.is_empty(), "e2eprobe 不得声明 cron：{:?}", d.crons);
        assert!(
            d.exports.is_empty(),
            "e2eprobe 不得导出方法：{:?}",
            d.exports
        );
        assert!(
            d.dependencies.is_empty(),
            "e2eprobe 不得声明依赖：{:?}",
            d.dependencies
        );
    }

    #[tokio::test]
    async fn config_spec_is_frozen() {
        let cfg = plugin_descriptor()
            .config
            .expect("e2eprobe 必须声明 ConfigSpec");
        assert_eq!(cfg.version.as_deref(), Some("1"));
        assert_eq!(cfg.description.as_deref(), Some("E2E probe config"));
        // additionalProperties:true 是刻意的：场景通过 webui 塞任意键做热更，
        // 收紧成 false 会让 reconfigure 在校验层就被拒（宿主返回 INVALID_PARAMS）。
        assert_eq!(
            cfg.schema,
            Some(json!({"type": "object", "additionalProperties": true}))
        );
        assert_eq!(cfg.default, Some(json!({})));
    }

    // ------------------------------------------------------------------
    // 2. 事件选择器 × 场景真实载荷（镜像校验）
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn event_selectors_hit_the_scenario_payloads() {
        // 载荷逐字段对齐场景侧构造函数：
        //   group_recall   → scenario_messages.rs:207（等 90001 收到 group_recall 摘要）
        //   group_add      → scenario_events.rs:33 group_add_request（等 flag 透传）
        //   friend request → scenario_messages.rs:230（等 90001 收到 friend 摘要）
        let recall = json!({
            "post_type": "notice", "notice_type": "group_recall",
            "group_id": 20001, "user_id": 10001, "message_id": 990001, "self_id": 10001,
        });
        let group_add = json!({
            "post_type": "request", "request_type": "group", "sub_type": "add",
            "group_id": 20001, "user_id": 30002, "comment": "", "flag": "flag-c-group-add",
        });
        let friend = json!({
            "post_type": "request", "request_type": "friend",
            "user_id": 30003, "comment": "hi", "flag": "f1",
        });
        let d = plugin_descriptor();
        assert!(
            host_match(&d.events[0].event, &recall),
            "notice 摘要断言会失效"
        );
        assert!(host_match(&d.events[1].event, &group_add));
        assert!(host_match(&d.events[1].event, &friend));
        // notice/request 的 full key 含明细类型，而选择器停在 post_type —— 这正是
        // 「一条声明覆盖所有明细类型」的机制；明细字段本身仍要能透传回摘要。
        assert_eq!(
            host_event_keys(&recall),
            ("notice".into(), "notice.group_recall".into())
        );
        assert_eq!(
            host_event_keys(&group_add),
            ("request".into(), "request.group".into())
        );
    }

    #[tokio::test]
    async fn event_selectors_reject_foreign_post_types() {
        // 反向半边：消息类事件绝不能命中 notice/request 选择器，否则探针群会被
        // 每条普通消息刷屏，`e2eprobe|` 断言会被无关噪声污染（先例：
        // scenario_events.rs:151-166 用「计数恰好为 1」防串扰）。
        let group_msg = json!({
            "post_type": "message", "message_type": "group", "sub_type": "normal",
            "group_id": 20001, "user_id": 10001, "raw_message": "/probe_call get_msg {}",
        });
        let lifecycle = json!({
            "post_type": "meta_event", "meta_event_type": "lifecycle", "sub_type": "connect",
        });
        let d = plugin_descriptor();
        for ev in &d.events {
            assert!(
                !host_match(&ev.event, &group_msg),
                "{} 串扰到消息事件",
                ev.id
            );
            assert!(
                !host_match(&ev.event, &lifecycle),
                "{} 串扰到 meta_event",
                ev.id
            );
        }
    }

    #[tokio::test]
    async fn dotted_selector_on_message_sent_can_never_fire() {
        // 记录一条**容易被当成 bug 去"修"**的语义：Go 口径下 message_sent 不拼
        // message_type 后缀，所以它的 full key 是空串（compute_event_keys :465 注释）。
        // 于是任何带点的 message_sent 选择器都恒不匹配 —— 想监听它只能用裸
        // `message_sent`。本插件没有这条声明，但 e2efull 有，这里把机制钉死，
        // 防止下一个人在本文件照抄出「`notice.group_recall` 更精确」式的"改良"。
        let sent = json!({"post_type": "message_sent", "message_type": "group"});
        assert_eq!(
            host_event_keys(&sent),
            ("message_sent".into(), String::new())
        );
        assert!(host_match("message_sent", &sent));
        assert!(!host_match("message_sent.group", &sent));
        // 空选择器同理恒假（宿主 :489-491）
        assert!(!host_match("", &sent));
    }

    // ------------------------------------------------------------------
    // 3. parse_probe_call：命令文本 → (action, params)
    // ------------------------------------------------------------------

    #[test]
    fn parse_probe_call_accepts_both_prefix_forms() {
        // content 到底带不带斜杠取决于宿主前缀配置与注入路径（见函数注释），
        // 两种形态都必须能解出来，否则场景的 `/probe_call ...` 会静默不认领。
        assert_eq!(
            parse_probe_call("/probe_call get_group_info {}"),
            Some(("get_group_info".to_string(), "{}".to_string()))
        );
        assert_eq!(
            parse_probe_call("probe_call get_group_info {}"),
            Some(("get_group_info".to_string(), "{}".to_string()))
        );
        // 首尾空白与制表符分隔
        assert_eq!(
            parse_probe_call("  /probe_call\tset_group_ban\t{}  "),
            Some(("set_group_ban".to_string(), "{}".to_string()))
        );
    }

    #[test]
    fn parse_probe_call_keeps_the_whole_remainder_as_params() {
        // 第一个空白之后**整段**都算 params，含 JSON 内部的空格。若在第二个空格
        // 处再切一刀，`{"group_id": 20001, "duration": 60}` 就变成非法 JSON，
        // 而调用处的兜底是 `unwrap_or(json!({}))` —— 参数会被静默丢成空对象。
        assert_eq!(
            parse_probe_call("/probe_call set_group_ban {\"group_id\": 20001}"),
            Some((
                "set_group_ban".to_string(),
                "{\"group_id\": 20001}".to_string()
            ))
        );
    }

    #[test]
    fn parse_probe_call_rejects_incomplete_commands() {
        // 缺 params / 缺 action / 只有命令词 —— 全部 None，handler 据此回
        // handled:false，让别的插件还有机绪接这条消息。
        assert_eq!(parse_probe_call("probe_call"), None);
        assert_eq!(parse_probe_call("probe_call   "), None);
        assert_eq!(parse_probe_call("probe_call get_msg"), None);
        assert_eq!(parse_probe_call("/"), None);
        assert_eq!(parse_probe_call(""), None);
        // 命令词大小写敏感
        assert_eq!(parse_probe_call("/PROBE_CALL get_msg {}"), None);
        // 别的插件的命令不能被当成 probe_call
        assert_eq!(parse_probe_call("/full_stat"), None);
    }

    #[test]
    fn parse_probe_call_does_not_split_on_the_command_word_boundary() {
        // 这是**现状刻画**（不是期望）：`probe_callopts {}` 会被解成
        // action="opts"，因为实现只 strip_prefix("probe_call") 再 trim，
        // 没有校验边界。挡住它的是 descriptor 里的 `\s+`（见
        // probe_call_pattern_is_the_only_thing_gating_the_command）。
        // 把这条钉住，是为了防止下一位「顺手收紧」解析器却没人察觉语义变了；
        // 真要收紧，必须连 pattern 一起改并跑全套 e2e。
        assert_eq!(
            parse_probe_call("probe_callopts {}"),
            Some(("opts".to_string(), "{}".to_string()))
        );
        // 同理：尾部多余的垃圾会整段留在 params 里（由调用处的 JSON 解析兜底）
        assert_eq!(
            parse_probe_call("probe_call get_msg {} trailing"),
            Some(("get_msg".to_string(), "{} trailing".to_string()))
        );
    }

    // ------------------------------------------------------------------
    // 4. Plugin trait：无宿主可见的分支
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn invoke_rejects_every_method_with_not_found() {
        // 本插件 exports 为空，所以**任何**方法名都必须 NotFound。
        // 这条是宿主侧 call_dependency 权限面的地基：一旦这里改成 Ok，
        // 「未导出方法必须被拒」的场景断言就失去对照物。
        let plugin = plugin_without_host();
        for method in ["", "double", "get_status", "HandleProbeCall", "probe_call"] {
            let err = plugin
                .invoke(method, json!({"n": 1}), "external.e2efull")
                .await
                .expect_err("未导出的方法必须报错");
            assert_eq!(err.code, ErrorCode::NotFound, "method={method:?}");
            assert_eq!(err, StructuredError::not_found("method is not exported"));
            // Display 是宿主日志/错误透传里实际看到的形状
            assert_eq!(err.to_string(), "NOT_FOUND: method is not exported");
        }
    }

    #[tokio::test]
    async fn handle_ignores_listener_ids_outside_the_descriptor() {
        // 未声明的 id 走 `_` 臂：不认领、不报错。报 Err 会让宿主把整条事件
        // 记成插件故障（故障隔离场景会误判）。
        let plugin = plugin_without_host();
        for id in ["", "cmd.probe", "evt.probe", "cmd.full.priv", "evf.poke"] {
            let got = plugin
                .handle(id, json!({"post_type": "notice"}), None, "trace-1")
                .await
                .unwrap_or_else(|e| panic!("listener {id:?} 不应返回 Err: {e}"));
            assert_eq!(got, HandleResult::default(), "listener {id:?} 不应认领");
        }
    }

    #[tokio::test]
    async fn probe_call_does_not_claim_without_host() {
        // 宿主还没连上时 cmd.probe.call 必须让路（handled=false）。若这里改成
        // handled=true，宿主会认为命令已被消费，场景里那条 `/probe_call` 就
        // 永远等不到 proberes| —— 症状是"场景超时"，但根因在替身。
        let plugin = plugin_without_host();
        let event = json!({
            "post_type": "message", "message_type": "group",
            "content": "probe_call get_msg {}", "group_id": 20001, "self_id": 10001,
        });
        let got = plugin
            .handle("cmd.probe.call", event, None, "trace-1")
            .await
            .expect("cmd.probe.call 不得返回 Err");
        assert_eq!(got, HandleResult::default());
    }

    #[tokio::test]
    async fn probe_events_do_not_claim_without_host() {
        // notice/request 的回发摘要**必须**经宿主发出，没宿主就没产出，
        // 因此不认领（与 e2efull 的 priv/cfg 不同，那两个不依赖宿主也认领）。
        let plugin = plugin_without_host();
        let cases = [
            (
                "evt.probe.notice",
                json!({"post_type": "notice", "notice_type": "group_recall"}),
            ),
            (
                "evt.probe.request",
                json!({"post_type": "request", "request_type": "group", "flag": "f"}),
            ),
        ];
        for (id, event) in cases {
            let got = plugin
                .handle(id, event, None, "trace-1")
                .await
                .unwrap_or_else(|e| panic!("{id} 不应返回 Err: {e}"));
            assert_eq!(got, HandleResult::default(), "{id} 在无宿主时应让路");
        }
    }

    #[tokio::test]
    async fn message_events_never_produce_probe_summaries() {
        // handler 里那条 `post_type == "message"` 早退（见 handle_probe_event）
        // 与「无宿主」早退在**本 crate 内不可区分**：两者都返回 default。
        // 这里能锁住的是"消息事件绝不产出摘要"这个可观察结果；早退顺序
        // （先判 message、后取 host）需要可注入的宿主才能验证，已列入报告 §5。
        let plugin = plugin_without_host();
        for id in ["evt.probe.notice", "evt.probe.request"] {
            let got = plugin
                .handle(
                    id,
                    json!({"post_type": "message", "message_type": "group"}),
                    None,
                    "trace-1",
                )
                .await
                .expect("消息事件不应返回 Err");
            assert_eq!(got, HandleResult::default(), "{id} 不得认领消息事件");
        }
    }

    #[tokio::test]
    async fn lifecycle_hooks_are_inert_and_status_is_static_ok() {
        let plugin = plugin_without_host();
        assert_eq!(plugin.status().await.expect("status 不得报错"), "OK");
        // configure 接受任意配置并返回 Ok —— 与 e2efull 不同，本插件**不缓存**
        // 配置（结构体里就没有 config 字段），所以 status 不会随配置变化。
        plugin
            .configure(json!({"marker": "m1", "anything": 1}))
            .await
            .expect("configure 不得拒绝任何配置");
        assert_eq!(plugin.status().await.expect("status 不得报错"), "OK");
        plugin.shutdown().await.expect("shutdown 不得报错");
        assert_eq!(plugin.status().await.expect("shutdown 后仍可应答"), "OK");
    }

    #[tokio::test]
    async fn descriptor_is_rebuilt_identically_on_every_call() {
        // Descriptor 里没有共享状态：每次调用都得给出等价副本。若有人改成
        // 缓存 + 就地 mutate（例如把 ensure_descriptor_arrays 的结果写回去），
        // 这条会先响。
        let plugin = plugin_without_host();
        let a = plugin.descriptor().await.expect("descriptor 不得报错");
        let b = plugin_descriptor();
        assert_eq!(a, b);
        assert_eq!(plugin.descriptor().await.expect("descriptor 不得报错"), a);
    }
}
