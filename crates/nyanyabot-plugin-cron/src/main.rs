use std::sync::Arc;

use async_trait::async_trait;
use nyanyabot_proto::{
    CommandListener, CommandMatch, ConfigSpec, CronListener, Descriptor, HandleResult, HostClient,
    Plugin, StructuredError, run_plugin_with_host,
};
use parking_lot::RwLock as SyncRwLock;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::RwLock;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Clone, Deserialize, Default)]
struct CronConfig {
    #[serde(default)]
    group_id: i64,
}

struct CronTimePlugin {
    host: Arc<RwLock<Option<HostClient>>>,
    config: SyncRwLock<CronConfig>,
}

fn plugin_descriptor() -> Descriptor {
    Descriptor {
        name: "CronTime".into(),
        plugin_id: "external.cron_time".into(),
        version: "0.1.0".into(),
        author: "nyanyabot".into(),
        description: "每分钟在特定群聊发送当前时间的测试插件".into(),
        config: Some(ConfigSpec {
            version: Some("1".into()),
            description: Some("CronTime plugin config".into()),
            schema: Some(json!({
                "type":"object",
                "properties":{"group_id":{"type":"integer","description":"要发送时间的群聊ID"}},
                "required":["group_id"],
                "additionalProperties": false
            })),
            default: Some(json!({"group_id": 0})),
        }),
        commands: vec![CommandListener {
            name: "set_group".into(),
            id: "cmd.set_group".into(),
            description: "设置发送时间的群号：/set_group 123456".into(),
            pattern: r"^/?set_group\s+(\d+)$".into(),
            match_raw: false,
            handler: "HandleSetGroup".into(),
        }],
        crons: vec![CronListener {
            name: "send_time".into(),
            id: "cron.send_time".into(),
            description: "每分钟发送当前时间".into(),
            schedule: "0 * * * * *".into(),
            handler: "HandleCronTime".into(),
        }],
        ..Default::default()
    }
}

#[async_trait]
impl Plugin for CronTimePlugin {
    async fn descriptor(&self) -> Result<Descriptor, StructuredError> {
        Ok(plugin_descriptor())
    }

    async fn configure(&self, config: Value) -> Result<(), StructuredError> {
        let parsed: CronConfig = serde_json::from_value(config).unwrap_or_default();
        *self.config.write() = parsed;
        Ok(())
    }

    async fn invoke(
        &self,
        _method: &str,
        _params: Value,
        _caller: &str,
    ) -> Result<Value, StructuredError> {
        Err(StructuredError::not_found("method is not exported"))
    }

    async fn handle(
        &self,
        listener_id: &str,
        event_raw: Value,
        match_data: Option<CommandMatch>,
        trace_id: &str,
    ) -> Result<HandleResult, StructuredError> {
        match listener_id {
            "cmd.set_group" => {
                if let Some(g) = match_data.and_then(|m| m.groups.first().cloned())
                    && let Ok(id) = g.parse::<i64>()
                {
                    self.config.write().group_id = id;
                }
                let gid = self.config.read().group_id;
                let reply = format!("已设置发送时间的群号为: {gid}");
                if let Some(mut host) = self.host.read().await.clone() {
                    let _ = host.report_command_effective(trace_id).await;
                    send_message(&mut host, &event_raw, &reply, trace_id).await;
                }
                return Ok(HandleResult::handled());
            }
            "cron.send_time" => {
                let gid = self.config.read().group_id;
                if gid == 0 {
                    return Ok(HandleResult::default());
                }
                let now = chrono::Local::now();
                let message = format!(
                    "当前时间：{}\n星期{}",
                    now.format("%Y-%m-%d %H:%M:%S"),
                    now.format("%A")
                );
                if let Some(mut host) = self.host.read().await.clone() {
                    let _ = host
                        .call_onebot(
                            "send_group_msg",
                            &json!({"group_id": gid, "message": message}),
                            0,
                            trace_id,
                        )
                        .await;
                }
            }
            _ => return Ok(HandleResult::default()),
        }
        Ok(HandleResult::default())
    }

    async fn status(&self) -> Result<String, StructuredError> {
        Ok("OK".into())
    }

    async fn shutdown(&self) -> Result<(), StructuredError> {
        Ok(())
    }
}

async fn send_message(host: &mut HostClient, event_raw: &Value, text: &str, trace_id: &str) {
    let msg_type = event_raw
        .get("message_type")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let self_id = event_raw
        .get("self_id")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    if msg_type == "group" {
        let group_id = event_raw.get("group_id").cloned().unwrap_or(Value::Null);
        let _ = host
            .call_onebot(
                "send_group_msg",
                &json!({"group_id": group_id, "message": text}),
                self_id,
                trace_id,
            )
            .await;
    } else {
        let user_id = event_raw.get("user_id").cloned().unwrap_or(Value::Null);
        let _ = host
            .call_onebot(
                "send_private_msg",
                &json!({"user_id": user_id, "message": text}),
                self_id,
                trace_id,
            )
            .await;
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();
    let host = Arc::new(RwLock::new(None));
    let plugin = Arc::new(CronTimePlugin {
        host: host.clone(),
        config: SyncRwLock::new(CronConfig::default()),
    });
    run_plugin_with_host(plugin, host).await
}

#[cfg(test)]
mod descriptor_snapshot_tests {
    use super::plugin_descriptor;

    #[test]
    fn descriptor_matches_snapshot() {
        let mut d = plugin_descriptor();
        nyanyabot_proto::ensure_descriptor_arrays(&mut d);
        let actual = serde_json::to_string_pretty(&d).expect("serialize descriptor");
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("snapshots/descriptor.json");
        if std::env::var("UPDATE_SNAPSHOTS").is_ok() {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, format!("{actual}\n")).unwrap();
        }
        let expected = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("missing descriptor snapshot at {}: {e}", path.display()));
        assert_eq!(actual.trim(), expected.trim());
    }
}

#[cfg(test)]
mod tests {
    //! 覆盖配置解析、`/set_group` 对插件状态的影响、以及分派返回值。
    //!
    //! 两处结构性限制（详见 `.agents/docs/testing-round-7-plugins-builtin.md`）：
    //! 1. 本 crate 不依赖 `regex`（只有 `chrono`），所以命令 pattern 只能靠基线的
    //!    descriptor 快照锁字面量，做不了「这条正则真的匹配 /set_group 123」的行为断言；
    //!    要补那层需要加 dev-dependency。
    //! 2. 本 crate 也不依赖 `cron`：schedule 字符串只是 descriptor 里的数据，
    //!    表达式解析发生在宿主 `crates/nyanyabot/src/cron`，插件侧无可解析逻辑可测。
    use super::*;

    fn plugin() -> CronTimePlugin {
        CronTimePlugin {
            host: Arc::new(RwLock::new(None)),
            config: SyncRwLock::new(CronConfig::default()),
        }
    }

    fn stored_group(plugin: &CronTimePlugin) -> i64 {
        plugin.config.read().group_id
    }

    fn matched(groups: &[&str]) -> CommandMatch {
        CommandMatch {
            full: format!("/set_group {}", groups.first().copied().unwrap_or("")),
            groups: groups.iter().map(|g| g.to_string()).collect(),
        }
    }

    #[tokio::test]
    async fn a_fresh_plugin_has_no_group_and_the_cron_claims_nothing() {
        // group_id == 0 是「未配置」的哨兵值：定时任务必须因此什么都不做。
        // 若 0 被当成合法群号，插件会每分钟往群 0 发一次消息（错误被 let _ = 吞掉，无人察觉）。
        let plugin = plugin();
        assert_eq!(stored_group(&plugin), 0);
        let outcome = plugin
            .handle("cron.send_time", json!({}), None, "t-1")
            .await
            .expect("cron 触发不应报错");
        assert!(!outcome.handled);
    }

    #[tokio::test]
    async fn the_advertised_default_group_id_is_what_the_parser_produces() {
        // descriptor 的 config.default 供 WebUI 预填，CronConfig::default() 是运行时真值。
        let descriptor = plugin_descriptor();
        let declared = descriptor
            .config
            .as_ref()
            .and_then(|c| c.default.clone())
            .expect("cron 必须声明 config.default");
        let from_declared: CronConfig =
            serde_json::from_value(declared).expect("声明的默认值必须能被插件解析器接受");
        assert_eq!(from_declared.group_id, CronConfig::default().group_id);
    }

    #[tokio::test]
    async fn configure_stores_an_integer_group_id() {
        let plugin = plugin();
        let outcome = plugin.configure(json!({"group_id": 123456})).await;
        assert_eq!(outcome, Ok(()));
        assert_eq!(stored_group(&plugin), 123456);
    }

    #[tokio::test]
    async fn a_string_group_id_becomes_zero_and_configure_still_reports_success() {
        // 现状锁定：坏类型经 unwrap_or_default() 退回 0，而 0 正是「静默不发」。
        // 故障症状：表单/脚本把群号写成字符串 "123456"，宿主收到 Configure 成功，
        // 但定时时间消息从此永久停发，日志里一行记录都没有。
        let plugin = plugin();
        plugin
            .configure(json!({"group_id": 123456}))
            .await
            .expect("合法配置");
        assert_eq!(stored_group(&plugin), 123456);

        let outcome = plugin.configure(json!({"group_id": "123456"})).await;
        assert_eq!(outcome, Ok(()), "解析失败被吞掉，宿主只看到 Ok");
        assert_eq!(
            stored_group(&plugin),
            0,
            "群号被悄悄清零，定时任务从此不再发送"
        );
    }

    #[tokio::test]
    async fn the_schema_calls_group_id_required_but_the_parser_does_not() {
        // schema.required=["group_id"] 是给宿主/WebUI 看的声明；插件自己的解析器
        // 因为字段带 #[serde(default)]，缺字段照样接受。这条把「声明与实现不一致」
        // 钉成显式事实：哪一侧被修好（解析器开始拒绝、或 schema 去掉 required），
        // 都会让这条变红，逼着改动者重新核对两端口径。
        let descriptor = plugin_descriptor();
        let schema = descriptor
            .config
            .as_ref()
            .and_then(|c| c.schema.clone())
            .expect("cron 必须声明 config.schema");
        assert_eq!(schema.get("required"), Some(&json!(["group_id"])));

        let plugin = plugin();
        let outcome = plugin.configure(json!({})).await;
        assert_eq!(outcome, Ok(()), "解析器并没有执行 schema 声明的 required");
        assert_eq!(stored_group(&plugin), 0);
    }

    #[tokio::test]
    async fn the_set_group_command_stores_the_parsed_group() {
        let plugin = plugin();
        let outcome = plugin
            .handle(
                "cmd.set_group",
                json!({"message_type": "group", "group_id": 1}),
                Some(matched(&["123456"])),
                "t-1",
            )
            .await
            .expect("不应报错");
        assert!(outcome.handled);
        assert_eq!(stored_group(&plugin), 123456);
    }

    #[tokio::test]
    async fn a_group_number_too_large_for_i64_keeps_the_previous_group_silently() {
        // 群的 capture 是 \d+，长度不设限，所以任意长的数字都会走到 parse::<i64>()。
        // 溢出时 if-let-Ok 不成立 -> 配置保持旧值，但插件仍回复「已设置…群号为: <旧值>」
        // 并上报 handled。故障症状：用户手滑多打几位，回显的是旧群号，
        // 看起来像设置成功了一样，实际什么都没改。
        let plugin = plugin();
        plugin
            .configure(json!({"group_id": 777}))
            .await
            .expect("合法配置");
        let outcome = plugin
            .handle(
                "cmd.set_group",
                json!({}),
                Some(matched(&["99999999999999999999999"])),
                "t-1",
            )
            .await
            .expect("不应报错");
        assert!(outcome.handled, "解析失败仍上报 handled（现状）");
        assert_eq!(stored_group(&plugin), 777, "溢出的群号必须被丢弃而不是截断");
    }

    #[tokio::test]
    async fn a_set_group_call_without_capture_data_changes_nothing_but_claims_success() {
        let plugin = plugin();
        plugin
            .configure(json!({"group_id": 777}))
            .await
            .expect("合法配置");
        for match_data in [None, Some(CommandMatch::default()), Some(matched(&[]))] {
            let outcome = plugin
                .handle("cmd.set_group", json!({}), match_data, "t-1")
                .await
                .expect("不应报错");
            assert!(outcome.handled);
            assert_eq!(stored_group(&plugin), 777);
        }
    }

    #[tokio::test]
    async fn the_handler_stores_whatever_capture_it_receives_even_a_negative_group() {
        // cmd.set_group 的 pattern 是 \d+，永远不会产出负号；但 handle 不重新校验，
        // 宿主或未来的新 pattern 一旦传入 "-5" 就会被原样存下。
        // 之后 send_group_msg 会带着 -5 发出去，失败被 let _ = 吞掉 ——
        // 症状是「定时消息再也不发，日志一片干净」。这条把「插件完全信任 capture」写明。
        let plugin = plugin();
        let outcome = plugin
            .handle("cmd.set_group", json!({}), Some(matched(&["-5"])), "t-1")
            .await
            .expect("不应报错");
        assert!(outcome.handled);
        assert_eq!(stored_group(&plugin), -5);
    }

    #[tokio::test]
    async fn send_time_reports_the_same_result_whether_or_not_a_group_is_set() {
        // 这条是「测不到」的证据，不是「测到了」的功劳：
        // gid==0 走 L108 提前 return，gid!=0 走 L116 的 if-let 后落到 L129，
        // 两个分支返回的都是 HandleResult::default()，返回值完全同值。
        // 因此「群已配置时确实去发消息」这件事在单测里不可观察（详见报告「需改生产码」）。
        let unset = plugin();
        let set = plugin();
        set.configure(json!({"group_id": 4242}))
            .await
            .expect("配置");
        let unset_outcome = unset
            .handle("cron.send_time", json!({}), None, "t-1")
            .await
            .expect("不应报错");
        let set_outcome = set
            .handle("cron.send_time", json!({}), None, "t-2")
            .await
            .expect("不应报错");
        assert!(!unset_outcome.handled);
        assert!(!set_outcome.handled);
        assert_eq!(
            stored_group(&set),
            4242,
            "两条返回值相同的分支，内部状态却不同"
        );
    }

    #[tokio::test]
    async fn invoke_is_refused_and_unrouted_listeners_decline() {
        let plugin = plugin();
        let err = plugin
            .invoke("cron.now", json!({}), "builtin.status")
            .await
            .expect_err("cron 不导出任何方法");
        assert_eq!(err, StructuredError::not_found("method is not exported"));

        let outcome = plugin
            .handle("cmd.set_groups", json!({}), Some(matched(&["1"])), "t-1")
            .await
            .expect("不应报错");
        assert!(!outcome.handled);
    }

    #[tokio::test]
    async fn status_and_shutdown_give_the_bare_no_op_answers() {
        let plugin = plugin();
        assert_eq!(plugin.status().await.expect("status 不应报错"), "OK");
        assert_eq!(plugin.shutdown().await, Ok(()));
    }
}
