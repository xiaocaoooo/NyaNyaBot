use std::sync::Arc;

use async_trait::async_trait;
use nyanyabot_proto::{
    CommandListener, CommandMatch, ConfigSpec, Descriptor, ExportSpec, HandleResult, HostClient,
    Plugin, StructuredError, run_plugin_with_host,
};
use parking_lot::RwLock as SyncRwLock;
use serde_json::{Value, json};
use tokio::sync::RwLock;
use tracing_subscriber::EnvFilter;

#[derive(Default)]
struct State {
    raw_config: Value,
    prefix: String,
}

struct ConfigDumpPlugin {
    host: Arc<RwLock<Option<HostClient>>>,
    state: SyncRwLock<State>,
}

fn plugin_descriptor() -> Descriptor {
    Descriptor {
        name: "ConfigDump".into(),
        plugin_id: "external.configdump".into(),
        version: "0.1.0".into(),
        author: "nyanyabot".into(),
        description:
            "Test plugin: reply with the current runtime config (hot updated via Configure)".into(),
        exports: vec![ExportSpec {
            name: "configdump.snapshot".into(),
            description: "返回当前生效配置快照（供其他插件调用）".into(),
            params_schema: json!({"type":"object","properties":{"pretty":{"type":"boolean"}},"additionalProperties":false}),
            result_schema: json!({"type":"object","properties":{"caller_plugin_id":{"type":"string"},"prefix":{"type":"string"},"config":{"type":"object"}},"required":["caller_plugin_id","prefix","config"],"additionalProperties":true}),
        }],
        config: Some(ConfigSpec {
            version: Some("1".into()),
            description: Some("ConfigDump plugin config".into()),
            schema: Some(
                json!({"type":"object","properties":{"prefix":{"type":"string","description":"回复前缀（用于验证热更新是否生效）"}},"additionalProperties":true}),
            ),
            default: Some(json!({"prefix":"CFG: "})),
        }),
        commands: vec![CommandListener {
            name: "cfg".into(),
            id: "cmd.cfg".into(),
            description: "输入 /cfg 或 /cfg pretty，返回插件当前配置（用于测试热更新）".into(),
            pattern: r"^/?cfg(?:\s+(pretty))?$".into(),
            match_raw: false,
            handler: "HandleCfg".into(),
        }],
        ..Default::default()
    }
}

#[async_trait]
impl Plugin for ConfigDumpPlugin {
    async fn descriptor(&self) -> Result<Descriptor, StructuredError> {
        Ok(plugin_descriptor())
    }

    async fn configure(&self, config: Value) -> Result<(), StructuredError> {
        let prefix = config
            .get("prefix")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("CFG: ")
            .to_string();
        let mut st = self.state.write();
        st.raw_config = if config.is_null() { json!({}) } else { config };
        st.prefix = prefix;
        Ok(())
    }

    async fn invoke(
        &self,
        method: &str,
        params: Value,
        caller_plugin_id: &str,
    ) -> Result<Value, StructuredError> {
        if method != "configdump.snapshot" {
            return Err(StructuredError::not_found("method is not exported"));
        }
        let pretty = params
            .get("pretty")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let st = self.state.read();
        let mut payload = json!({
            "caller_plugin_id": caller_plugin_id,
            "prefix": st.prefix,
            "config": st.raw_config.clone(),
        });
        if pretty && let Ok(s) = serde_json::to_string_pretty(&st.raw_config) {
            payload
                .as_object_mut()
                .unwrap()
                .insert("config_pretty".into(), json!(s));
        }
        Ok(payload)
    }

    async fn handle(
        &self,
        listener_id: &str,
        event_raw: Value,
        match_data: Option<CommandMatch>,
        trace_id: &str,
    ) -> Result<HandleResult, StructuredError> {
        if listener_id != "cmd.cfg" {
            return Ok(HandleResult::ignored());
        }
        let pretty = match_data
            .as_ref()
            .and_then(|m| m.groups.first())
            .map(|s| s == "pretty")
            .unwrap_or(false);
        let reply = {
            let st = self.state.read();
            let body = if pretty {
                serde_json::to_string_pretty(&st.raw_config).unwrap_or_else(|_| "{}".into())
            } else {
                serde_json::to_string(&st.raw_config).unwrap_or_else(|_| "{}".into())
            };
            format!("{}{}", st.prefix, body)
        };
        if let Some(mut host) = self.host.read().await.clone() {
            let _ = host.report_command_effective(trace_id).await;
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
                        &json!({"group_id": group_id, "message": reply}),
                        self_id,
                        trace_id,
                    )
                    .await;
            } else {
                let user_id = event_raw.get("user_id").cloned().unwrap_or(Value::Null);
                let _ = host
                    .call_onebot(
                        "send_private_msg",
                        &json!({"user_id": user_id, "message": reply}),
                        self_id,
                        trace_id,
                    )
                    .await;
            }
        }
        Ok(HandleResult::handled())
    }

    async fn status(&self) -> Result<String, StructuredError> {
        Ok("OK".into())
    }

    async fn shutdown(&self) -> Result<(), StructuredError> {
        Ok(())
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
    let plugin = Arc::new(ConfigDumpPlugin {
        host: host.clone(),
        state: SyncRwLock::new(State {
            raw_config: json!({"prefix":"CFG: "}),
            prefix: "CFG: ".into(),
        }),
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
    //! configdump 是 e2e 用来验证「热更新是否真的生效」的探针，它的 `invoke` 完全不碰宿主，
    //! 所以这个 crate 的返回值形状是**可完整观察**的 —— 四个插件里逻辑覆盖最实的一个。
    use super::*;

    fn plugin() -> ConfigDumpPlugin {
        ConfigDumpPlugin {
            host: Arc::new(RwLock::new(None)),
            state: SyncRwLock::new(State::default()),
        }
    }

    async fn configured(config: Value) -> ConfigDumpPlugin {
        let plugin = plugin();
        plugin
            .configure(config)
            .await
            .expect("configure 按契约永远返回 Ok");
        plugin
    }

    async fn snapshot(plugin: &ConfigDumpPlugin, params: Value, caller: &str) -> Value {
        plugin
            .invoke("configdump.snapshot", params, caller)
            .await
            .expect("configdump.snapshot 必须成功")
    }

    #[tokio::test]
    async fn an_empty_prefix_is_replaced_by_the_default_prefix() {
        // 现状锁定：filter(|s| !s.is_empty()) 让「显式把前缀清空」做不到的事。
        // 故障症状：运营想把回复前缀去掉，WebUI 保存成功，回显却仍带 "CFG: "，
        // 而且没有任何地方说明空串被拒收。
        let plugin = configured(json!({"prefix": ""})).await;
        assert_eq!(plugin.state.read().prefix, "CFG: ");
        assert_eq!(
            snapshot(&plugin, json!({}), "c").await["prefix"],
            json!("CFG: ")
        );
    }

    #[tokio::test]
    async fn a_non_string_prefix_is_replaced_by_the_default_prefix() {
        // 数字/布尔/null 三种非字符串都落到同一条默认值路径（不报错、不回显原值）。
        for value in [json!(5), json!(true), json!(null), json!(["CFG: "])] {
            let plugin = configured(json!({"prefix": value})).await;
            assert_eq!(
                plugin.state.read().prefix,
                "CFG: ",
                "非字符串前缀 {value} 应退回默认值"
            );
        }
    }

    #[tokio::test]
    async fn the_advertised_default_prefix_is_what_an_empty_config_produces() {
        // descriptor 的 config.default 给 WebUI 预填，configure 里的字面量才是运行时真值。
        // 两处各写一遍 "CFG: "，改一处就会分叉。
        let descriptor = plugin_descriptor();
        let declared = descriptor
            .config
            .as_ref()
            .and_then(|c| c.default.clone())
            .expect("configdump 必须声明 config.default");
        let declared_prefix = declared
            .get("prefix")
            .cloned()
            .expect("声明的默认值必须带 prefix");

        let plugin = configured(json!({})).await;
        assert_eq!(json!(plugin.state.read().prefix), declared_prefix);
    }

    #[tokio::test]
    async fn a_null_config_is_stored_as_an_empty_object_not_as_null() {
        // L72 的特判决定了回显文本：null 会被序列化成 "null"，而这里存的是 "{}"。
        // e2e 直接断言回显字符串，所以这条是那个 e2e 期望值的根。
        let plugin = configured(Value::Null).await;
        assert_eq!(plugin.state.read().raw_config, json!({}));
        assert_eq!(snapshot(&plugin, json!({}), "c").await["config"], json!({}));
    }

    #[tokio::test]
    async fn the_dump_keeps_keys_the_plugin_does_not_understand() {
        // 探针的全部价值是「原样搬运行时的完整配置」。
        // 若哪天有人改成只挑认识的字段存，e2e 里「宿主下发的未知字段是否真到了插件」
        // 这类断言会集体失效，而回显看起来仍然正常 —— 因为认得的字段还在。
        let plugin = configured(json!({"prefix": "P", "nested": {"a": 1}, "extra": [1, 2]})).await;
        assert_eq!(
            plugin.state.read().raw_config.get("nested"),
            Some(&json!({"a": 1}))
        );
        assert_eq!(
            plugin.state.read().raw_config.get("extra"),
            Some(&json!([1, 2]))
        );
        assert_eq!(
            snapshot(&plugin, json!({}), "c").await["config"],
            json!({"prefix": "P", "nested": {"a": 1}, "extra": [1, 2]})
        );
    }

    #[tokio::test]
    async fn a_second_configure_replaces_rather_than_merges_the_previous_one() {
        // 现状锁定：第二次 Configure 没带 prefix 时，前缀回到默认值而不是保留上次的值。
        // 故障症状：WebUI 的分表单只提交变更字段 -> 一次「只改别的字段」的保存
        // 就把前缀悄悄重置，回显格式突变，日志里没有任何提示。
        let plugin = configured(json!({"prefix": "A"})).await;
        assert_eq!(plugin.state.read().prefix, "A");
        plugin
            .configure(json!({"something_else": 1}))
            .await
            .expect("configure 不应报错");
        assert_eq!(plugin.state.read().prefix, "CFG: ");
        assert_eq!(
            plugin.state.read().raw_config,
            json!({"something_else": 1}),
            "旧配置的任何字段都不应残留"
        );
    }

    #[tokio::test]
    async fn a_reconfigure_is_visible_in_the_next_snapshot() {
        // 热更新探针的核心契约：同进程内 Configure 之后，下一次 invoke 必须看到新值。
        let plugin = configured(json!({"prefix": "A"})).await;
        assert_eq!(
            snapshot(&plugin, json!({}), "external.echo").await["prefix"],
            json!("A")
        );
        plugin
            .configure(json!({"prefix": "B"}))
            .await
            .expect("configure 不应报错");
        let after = snapshot(&plugin, json!({}), "external.echo").await;
        assert_eq!(after["prefix"], json!("B"));
        assert_eq!(after["config"], json!({"prefix": "B"}));
    }

    #[tokio::test]
    async fn the_snapshot_relays_the_caller_plugin_id_verbatim_including_the_empty_one() {
        // caller_plugin_id 是探针唯一的「谁在调用」证据，空串也必须原样返回。
        // 若哪天加了 `if caller.is_empty() { "unknown" }` 之类的善意兜底，
        // e2e 里断 caller 身份的用例会变成永远为真的空断言。
        for caller in ["external.echo", "builtin.status", ""] {
            let payload = snapshot(&plugin(), json!({}), caller).await;
            assert_eq!(
                payload["caller_plugin_id"],
                json!(caller),
                "caller 必须原样透传"
            );
        }
    }

    #[tokio::test]
    async fn the_snapshot_has_exactly_the_three_fields_the_result_schema_promises() {
        // descriptor 的 result_schema.required 与插件实际构造的 payload 是两份独立代码。
        // 少一个字段的话宿主侧不会报错（additionalProperties: true），
        // 只有读快照的 e2e 会在一个不相干的位置失败。
        let payload = snapshot(&configured(json!({"prefix": "P"})).await, json!({}), "c").await;
        let mut keys: Vec<&str> = payload
            .as_object()
            .expect("payload 必须是对象")
            .keys()
            .map(|k| k.as_str())
            .collect();
        keys.sort_unstable();
        // 锁的是「字段集合 + 无多余字段」，不是顺序：serde_json 默认用 BTreeMap，
        // 键序是字典序而非 json! 的书写顺序（本条最初按书写顺序断，实跑红）。
        assert_eq!(keys, vec!["caller_plugin_id", "config", "prefix"]);

        let descriptor = plugin_descriptor();
        let required = descriptor.exports[0]
            .result_schema
            .get("required")
            .and_then(|v| v.as_array())
            .expect("result_schema 必须声明 required")
            .clone();
        for field in required {
            assert!(
                payload
                    .get(field.as_str().expect("required 项必须是字符串"))
                    .is_some(),
                "result_schema 声明的必填字段 {field} 没有出现在快照里"
            );
        }
    }

    #[tokio::test]
    async fn config_pretty_appears_only_when_the_caller_asks_for_it() {
        let plugin = configured(json!({"prefix": "P", "nested": {"a": 1}})).await;
        let expected =
            serde_json::to_string_pretty(&json!({"prefix": "P", "nested": {"a": 1}})).unwrap();

        let plain = snapshot(&plugin, json!({}), "c").await;
        assert_eq!(plain.get("config_pretty"), None::<&Value>);
        let explicit_false = snapshot(&plugin, json!({"pretty": false}), "c").await;
        assert_eq!(explicit_false.get("config_pretty"), None::<&Value>);

        let pretty = snapshot(&plugin, json!({"pretty": true}), "c").await;
        let text = pretty
            .get("config_pretty")
            .and_then(|v| v.as_str())
            .expect("pretty=true 时必须给出字符串形态的 config_pretty");
        assert_eq!(text, expected);
        assert!(text.contains('\n'), "pretty 形态必须是多行");
        assert!(
            plain["config"].is_object(),
            "非 pretty 分支也要照常返回 config"
        );
    }

    #[tokio::test]
    async fn a_string_true_for_pretty_is_not_treated_as_true() {
        // as_bool() 只认真布尔。故障症状：调用方传 "pretty":"true"，
        // 拿回的是单行 JSON，而它按多行去断言，失败信息指向一个不相干的字段。
        let plugin = configured(json!({"prefix": "P"})).await;
        for params in [
            json!({"pretty": "true"}),
            json!({"pretty": 1}),
            json!({"pretty": null}),
        ] {
            let payload = snapshot(&plugin, params.clone(), "c").await;
            assert_eq!(
                payload.get("config_pretty"),
                None::<&Value>,
                "非布尔的 pretty {params} 不应触发 pretty 分支"
            );
        }
    }

    #[tokio::test]
    async fn a_null_params_is_accepted_and_means_not_pretty() {
        // params 为 Null 时 .get("pretty") 返回 None；这条锁住不 panic、且走非 pretty 分支。
        let payload = snapshot(&configured(json!({"prefix": "P"})).await, Value::Null, "c").await;
        assert_eq!(payload["prefix"], json!("P"));
        assert_eq!(payload.get("config_pretty"), None::<&Value>);
    }

    #[tokio::test]
    async fn only_the_advertised_export_is_invocable() {
        // 含一个前缀近似名 configdump.snapshotx：宿主侧注册表若改成前缀匹配，
        // 这条会立刻红，而 descriptor 快照不会。
        let plugin = plugin();
        for method in ["configdump.snapshotx", "snapshot", "", "configdump"] {
            let err = plugin
                .invoke(method, json!({}), "external.echo")
                .await
                .expect_err("{method} 不是导出的方法");
            assert_eq!(err, StructuredError::not_found("method is not exported"));
        }
    }

    #[tokio::test]
    async fn a_snapshot_is_a_read_and_is_not_consumed_by_being_taken() {
        // 宿主可能连续问两次（echo 和 e2e 各问一次）。若 snapshot 改成取走即清，
        // 第二个调用者会拿到空配置，而第一个调用者的结果看起来完全正常。
        let plugin = configured(json!({"prefix": "P", "keep": true})).await;
        let first = snapshot(&plugin, json!({"pretty": true}), "external.echo").await;
        let second = snapshot(&plugin, json!({"pretty": true}), "builtin.status").await;
        assert_eq!(first["prefix"], json!("P"));
        assert_eq!(second["prefix"], json!("P"));
        assert_eq!(first["config"], second["config"]);
        assert_eq!(
            plugin.state.read().raw_config,
            json!({"prefix": "P", "keep": true})
        );
    }

    #[tokio::test]
    async fn only_cmd_cfg_is_claimed_and_it_is_claimed_even_without_a_host() {
        // 与 echo 的 cmd.echo.cfg 相反：这里的 handled=true 在「宿主还没 attach」时也给出去，
        // 于是回显被算出来又丢掉，消息被占住、没有任何一方应答。
        let plugin = configured(json!({"prefix": "CFG: "})).await;
        let unrouted = plugin
            .handle("cmd.cf", json!({}), None, "t-1")
            .await
            .expect("不应报错");
        assert!(!unrouted.handled);

        let cfg = plugin
            .handle(
                "cmd.cfg",
                json!({"message_type": "group", "group_id": 1}),
                Some(CommandMatch {
                    full: "/cfg".into(),
                    groups: vec![],
                }),
                "t-2",
            )
            .await
            .expect("不应报错");
        assert!(cfg.handled);
    }

    #[tokio::test]
    async fn status_and_shutdown_give_the_bare_no_op_answers() {
        let plugin = plugin();
        assert_eq!(plugin.status().await.expect("status 不应报错"), "OK");
        assert_eq!(plugin.shutdown().await, Ok(()));
    }
}
