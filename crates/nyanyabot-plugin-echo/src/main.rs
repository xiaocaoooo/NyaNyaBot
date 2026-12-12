use std::sync::Arc;

use async_trait::async_trait;
use nyanyabot_proto::{
    CommandListener, CommandMatch, ConfigSpec, Descriptor, HandleResult, HostClient, Plugin,
    StructuredError, run_plugin_with_host,
};
use parking_lot::RwLock as SyncRwLock;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::RwLock;

/// `/echo <文字>` 的命令匹配正则：首次使用时编译一次、之后复用。
///
/// 此前这行 `regex::Regex::new(...)` 写在 `handle()` 内部，等于每收到一条匹配消息就重新编译
/// 一次正则自动机。插件是常驻进程、`handle()` 是消息热路径，重复编译是纯粹的 CPU 浪费。
///
/// 注意收益口径：这是**省 CPU**，不是省内存。原先每次编译出的正则是局部变量，函数返回即
/// 释放，并不驻留。实测（spike 分支受控 A/B，见
/// `.agents/docs/spike-single-binary-plugin-measure.md` 附录 C）：只把编译位置改为共享实例、
/// 其余全部不变时，5 个插件进程空载 footprint 差 **0 KB**、负载差 **42 KB/插件**
/// （小于同组内 400 KB 的波动），即**内存收益测不出来**。
/// 字面量正则的编译结果恒定，不存在运行期变化，故共享是安全的。
static ECHO_CMD_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"^/?echo\s+(.+)$")
        .expect("`^/?echo\\s+(.+)$` 是字面量正则，编译不可能失败")
});
use tracing_subscriber::EnvFilter;

#[derive(Debug, Clone, Deserialize)]
struct EchoConfig {
    #[serde(default = "default_prefix")]
    prefix: String,
}

fn default_prefix() -> String {
    // Go Echo default prefix is empty string.
    String::new()
}

impl Default for EchoConfig {
    fn default() -> Self {
        Self {
            prefix: default_prefix(),
        }
    }
}

struct EchoPlugin {
    host: Arc<RwLock<Option<HostClient>>>,
    config: SyncRwLock<EchoConfig>,
}

fn plugin_descriptor() -> Descriptor {
    Descriptor {
        name: "Echo".into(),
        plugin_id: "external.echo".into(),
        version: "0.2.0".into(),
        author: "nyanyabot".into(),
        description: "回声测试插件".into(),
        config: Some(ConfigSpec {
            version: Some("1".into()),
            description: Some("Echo plugin config".into()),
            schema: Some(json!({
                "type": "object",
                "properties": {
                    "prefix": {"type": "string", "default": "", "description": "echo 回复前缀"}
                },
                "additionalProperties": true
            })),
            default: Some(json!({"prefix": ""})),
        }),
        dependencies: vec!["external.configdump".into()],
        commands: vec![
            CommandListener {
                name: "echo".into(),
                id: "cmd.echo".into(),
                description: "匹配 /echo xxx 并回声".into(),
                // Accept both "/echo ..." and "echo ..." (Go parity).
                pattern: r"^/?echo\s+(.+)$".into(),
                match_raw: false,
                handler: "HandleEcho".into(),
            },
            CommandListener {
                name: "echo_cfg".into(),
                id: "cmd.echo.cfg".into(),
                description: "调用 external.configdump 导出函数并回显结果".into(),
                pattern: r"^/?echo_cfg(?:\s+(pretty))?$".into(),
                match_raw: false,
                handler: "HandleEchoCfg".into(),
            },
        ],
        ..Default::default()
    }
}

#[async_trait]
impl Plugin for EchoPlugin {
    async fn descriptor(&self) -> Result<Descriptor, StructuredError> {
        Ok(plugin_descriptor())
    }

    async fn configure(&self, config: Value) -> Result<(), StructuredError> {
        let parsed: EchoConfig = serde_json::from_value(config).unwrap_or_default();
        *self.config.write() = parsed;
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
        match_data: Option<CommandMatch>,
        trace_id: &str,
    ) -> Result<HandleResult, StructuredError> {
        match listener_id {
            "cmd.echo" => self.handle_echo(event_raw, match_data, trace_id).await,
            "cmd.echo.cfg" => self.handle_echo_cfg(event_raw, match_data, trace_id).await,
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

impl EchoPlugin {
    async fn handle_echo(
        &self,
        event_raw: Value,
        match_data: Option<CommandMatch>,
        trace_id: &str,
    ) -> Result<HandleResult, StructuredError> {
        let mut text = match_data
            .as_ref()
            .and_then(|m| {
                m.groups
                    .first()
                    .filter(|g| !g.is_empty())
                    .cloned()
                    .or_else(|| {
                        if m.full.is_empty() {
                            None
                        } else {
                            Some(m.full.clone())
                        }
                    })
            })
            .unwrap_or_default();
        if text.is_empty()
            && let Some(content) = event_raw.get("content").and_then(|v| v.as_str())
            && let Some(caps) = ECHO_CMD_RE.captures(content)
            && let Some(g) = caps.get(1)
        {
            text = g.as_str().to_string();
        }
        if text.is_empty() {
            return Ok(HandleResult::ignored());
        }
        let prefix = self.config.read().prefix.clone();
        let reply = format!("{prefix}{text}");
        if let Some(mut host) = self.host.read().await.clone() {
            let _ = host.report_command_effective(trace_id).await;
            send_message(&mut host, &event_raw, &reply, trace_id).await;
        }
        Ok(HandleResult::handled())
    }

    async fn handle_echo_cfg(
        &self,
        event_raw: Value,
        match_data: Option<CommandMatch>,
        trace_id: &str,
    ) -> Result<HandleResult, StructuredError> {
        let pretty = match_data
            .as_ref()
            .and_then(|m| m.groups.first())
            .map(|s| s == "pretty")
            .unwrap_or(false);
        let Some(mut host) = self.host.read().await.clone() else {
            return Ok(HandleResult::ignored());
        };
        let _ = host.report_command_effective(trace_id).await;
        match host
            .call_dependency(
                "external.configdump",
                "configdump.snapshot",
                &json!({"pretty": pretty}),
            )
            .await
        {
            Ok(result) => {
                let reply = if pretty {
                    serde_json::to_string_pretty(&result).unwrap_or_else(|_| "{}".into())
                } else {
                    serde_json::to_string(&result).unwrap_or_else(|_| "{}".into())
                };
                send_message(
                    &mut host,
                    &event_raw,
                    &format!("dep result: {reply}"),
                    trace_id,
                )
                .await;
            }
            Err(err) => {
                send_message(
                    &mut host,
                    &event_raw,
                    &format!("dep call failed: {err}"),
                    trace_id,
                )
                .await;
            }
        }
        Ok(HandleResult::handled())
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
    let plugin = Arc::new(EchoPlugin {
        host: host.clone(),
        config: SyncRwLock::new(EchoConfig::default()),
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
        assert_eq!(
            actual.trim(),
            expected.trim(),
            "descriptor snapshot mismatch; run with UPDATE_SNAPSHOTS=1"
        );
    }
}

#[cfg(test)]
mod tests {
    //! 覆盖「不依赖宿主连接」的那一半：配置解析与默认值、监听器分派、
    //! 回声文本的三级回退链、以及 descriptor 声明的正则与插件自带的那份正则是否同源。
    //!
    //! 结构性限制（详见 `.agents/docs/testing-round-7-plugins-builtin.md`）：
    //! `HostClient` 只有 `connect()` 一个构造入口（gRPC 通道），而这四个插件 crate 都
    //! 不依赖 `tonic`，因此无法在单测里伪造一个可记录的宿主。所有
    //! `if let Some(mut host) = self.host...` 的「有宿主」侧都不可达，
    //! 能观察到的只有 `HandleResult.handled` 与插件自身的私有状态。
    use super::*;

    fn plugin_with_prefix(prefix: &str) -> EchoPlugin {
        EchoPlugin {
            host: Arc::new(RwLock::new(None)),
            config: SyncRwLock::new(EchoConfig {
                prefix: prefix.to_string(),
            }),
        }
    }

    fn matched(full: &str, groups: &[&str]) -> CommandMatch {
        CommandMatch {
            full: full.to_string(),
            groups: groups.iter().map(|g| g.to_string()).collect(),
        }
    }

    /// 宿主侧真正用来匹配 `/echo` 的那条正则，取自 descriptor，而不是插件内部另写的那份。
    fn advertised_pattern() -> regex::Regex {
        let descriptor = plugin_descriptor();
        let pattern = descriptor
            .commands
            .iter()
            .find(|c| c.id == "cmd.echo")
            .expect("descriptor 必须声明 cmd.echo")
            .pattern
            .clone();
        regex::Regex::new(&pattern).expect("cmd.echo 的 pattern 必须是合法正则")
    }

    #[test]
    fn the_echo_prefix_defaults_to_empty_so_a_fresh_plugin_replies_bare() {
        // Go 版 Echo 的前缀是空串（见 default_prefix 的注释）。前缀一旦不再是空串，
        // 所有没配过 config 的环境里的回声都会突然多出前缀。
        assert_eq!(EchoConfig::default().prefix, String::new());
        let parsed: EchoConfig = serde_json::from_value(json!({})).expect("空对象必须可解析");
        assert_eq!(parsed.prefix, String::new());
    }

    #[test]
    fn the_advertised_config_default_is_what_the_parser_actually_produces() {
        // WebUI 用 descriptor 的 config.default 预填表单，插件运行时用 default_prefix()。
        // 两者一旦分叉，「不碰表单直接保存」的效果就和表单上显示的不一样，而且无人报错。
        let descriptor = plugin_descriptor();
        let declared = descriptor
            .config
            .as_ref()
            .and_then(|c| c.default.clone())
            .expect("echo 必须声明 config.default");
        let from_declared: EchoConfig =
            serde_json::from_value(declared).expect("声明的默认值必须能被插件自己的解析器接受");
        assert_eq!(from_declared.prefix, EchoConfig::default().prefix);
    }

    #[tokio::test]
    async fn unknown_config_keys_are_accepted_and_leave_the_prefix_alone() {
        // schema 写的是 additionalProperties: true；若解析器改成拒绝未知键，
        // 宿主多传一个字段就会让整个插件退回默认前缀。
        let plugin = plugin_with_prefix("");
        let outcome = plugin
            .configure(json!({"prefix": "bot>", "unrelated": [1, 2]}))
            .await;
        assert_eq!(outcome, Ok(()));
        assert_eq!(plugin.config.read().prefix, "bot>");
    }

    #[tokio::test]
    async fn a_malformed_config_wipes_the_prefix_and_configure_still_reports_success() {
        // 现状锁定：坏 config 经 unwrap_or_default() 变成「回到默认值」，而不是报错。
        // 故障症状：热更新时手滑把前缀写成数字，宿主收到 Configure 成功，
        // WebUI 显示保存成功，但线上前缀已被清空 —— 日志里没有任何一行说明发生过什么。
        let plugin = plugin_with_prefix("");
        plugin
            .configure(json!({"prefix": "bot> "}))
            .await
            .expect("合法配置");
        assert_eq!(plugin.config.read().prefix, "bot> ");

        let outcome = plugin.configure(json!({"prefix": 42})).await;
        assert_eq!(outcome, Ok(()), "解析失败被吞掉，宿主只看到 Ok");
        assert_eq!(plugin.config.read().prefix, String::new());
    }

    #[tokio::test]
    async fn every_exported_method_is_refused_because_nothing_is_exported() {
        // 断的是整个错误值（code + message），不是 is_err()：
        // 宿主按 code 决定这是「插件没这个方法」还是「插件坏了」，文案也进日志。
        let plugin = plugin_with_prefix("");
        for method in ["echo.send", "HandleEcho", "", "configdump.snapshot"] {
            let err = plugin
                .invoke(method, json!({}), "external.configdump")
                .await
                .expect_err("echo 不导出任何方法，必须返回错误");
            assert_eq!(
                err,
                StructuredError::not_found("method is not exported"),
                "方法 {method:?} 的错误值变了"
            );
        }
    }

    #[tokio::test]
    async fn an_unrouted_listener_id_claims_nothing() {
        // HandleResult 只有 handled 一个字段，ignored() 与 default() 是同一个值，
        // 所以这里断的是可观察的字段本身，不去假装能区分两个构造器。
        let plugin = plugin_with_prefix("");
        let outcome = plugin
            .handle("cmd.echo.cfgg", json!({"content": "echo hi"}), None, "t-1")
            .await
            .expect("未注册的监听器不应报错");
        assert!(
            !outcome.handled,
            "未注册的 listener_id 不能把消息占下来，否则别的插件再也没机会应答"
        );
    }

    #[tokio::test]
    async fn an_echo_argument_makes_the_command_effective_even_without_a_host() {
        let plugin = plugin_with_prefix("");
        let outcome = plugin
            .handle(
                "cmd.echo",
                json!({"content": "echo hi"}),
                Some(matched("/echo hi", &["hi"])),
                "t-1",
            )
            .await
            .expect("handle 不应报错");
        assert!(outcome.handled);
    }

    #[tokio::test]
    async fn an_empty_capture_group_falls_back_to_the_whole_match() {
        // groups[0] 为空串时改用 full，而 full 含命令名本身 —— 于是用户看到的回声
        // 是 "/echo hi" 整句，不是 "hi"。这条锁住回退确实发生（无宿主时只能观察 handled）。
        let plugin = plugin_with_prefix("");
        let by_empty_group = plugin
            .handle(
                "cmd.echo",
                json!({}),
                Some(matched("/echo hi", &[""])),
                "t-1",
            )
            .await
            .expect("不应报错");
        assert!(
            by_empty_group.handled,
            "空捕获组必须回退到 full；若回退被删掉，这里会变成未处理"
        );

        // 对照：groups 与 full 全空且没有 content 可回退时，必须让开。
        let nothing_at_all = plugin
            .handle("cmd.echo", json!({}), Some(matched("", &[])), "t-1")
            .await
            .expect("不应报错");
        assert!(!nothing_at_all.handled);
    }

    #[tokio::test]
    async fn the_fallback_regex_and_the_advertised_pattern_never_diverge() {
        // 本文件里有两条同形正则：descriptor 的 pattern（宿主用它判定命令命中），
        // 和 handle_echo 里硬编码的那条（插件用它重新取参数）。
        // 只改一条就会错位：宿主认为命令命中并交给插件，插件却取不出文本，
        // 用户看到的是「发 /echo xxx 完全没反应」，而日志显示插件被调用过。
        // 这条测试用同一批语料同时喂两边，把「两份实现同源」钉成不变量。
        let pattern = advertised_pattern();
        let plugin = plugin_with_prefix("");
        for content in [
            "echo hi",
            "/echo hi",
            "echo  a b",
            "/echo hi\n",
            "hello",
            "/echo",
            "/echo ",
            "echohi x",
            "/echo_cfg pretty",
        ] {
            let advertised = pattern
                .captures(content)
                .and_then(|caps| caps.get(1))
                .is_some_and(|g| !g.as_str().is_empty());
            let outcome = plugin
                .handle("cmd.echo", json!({"content": content}), None, "t-1")
                .await
                .expect("不应报错");
            assert_eq!(
                outcome.handled, advertised,
                "对 {content:?} 两份正则的判定不一致：descriptor 认为该有参数={advertised}，\
                 插件自己的回退链得出的却是 handled={}",
                outcome.handled
            );
        }
    }

    #[tokio::test]
    async fn the_two_listeners_disagree_about_a_missing_host() {
        // 同一种「宿主还没 attach」的状态下：
        //   cmd.echo     -> handled = true （文本已算出，发送失败被 let _ = 吞掉）
        //   cmd.echo.cfg -> handled = false（直接 return ignored()）
        // 后果不同：前者消息被占掉、没人再接，用户什么都收不到；后者还会让别人应答。
        // 两条路径的取舍没有注释说明，这条测试把现状钉住，任何一侧被改动都会变红。
        let plugin = plugin_with_prefix("");
        let echo = plugin
            .handle(
                "cmd.echo",
                json!({"content": "echo hi"}),
                Some(matched("/echo hi", &["hi"])),
                "t-1",
            )
            .await
            .expect("不应报错");
        let cfg = plugin
            .handle(
                "cmd.echo.cfg",
                json!({"content": "/echo_cfg"}),
                Some(matched("/echo_cfg", &[])),
                "t-1",
            )
            .await
            .expect("不应报错");
        assert!(echo.handled, "cmd.echo 在无宿主时仍上报 handled（现状）");
        assert!(!cfg.handled, "cmd.echo.cfg 在无宿主时上报未处理（现状）");
    }

    #[tokio::test]
    async fn status_and_shutdown_give_the_bare_no_op_answers() {
        let plugin = plugin_with_prefix("");
        assert_eq!(plugin.status().await.expect("status 不应报错"), "OK");
        assert_eq!(plugin.shutdown().await, Ok(()));
    }
}

#[cfg(test)]
mod regex_reuse_equivalence_tests {
    //! 证明「`handle()` 内每次 `Regex::new`」与「复用 `LazyLock` 共享实例」在语义上完全等价。
    //!
    //! 这里刻意**不写死期望值**（不猜"`echo  ` 到底匹不匹配"），而是把同一批输入同时喂给
    //! 两种写法并要求输出逐项相同 —— 对一个纯重构来说，这才是有效的等价性证明；
    //! 猜出来的期望值只能证明"代码和我猜的一样"，不能证明"改动前后一样"。

    use super::ECHO_CMD_RE;

    fn grab_with_shared(s: &str) -> Option<String> {
        ECHO_CMD_RE
            .captures(s)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string())
    }

    fn grab_with_per_call(s: &str) -> Option<String> {
        let re = regex::Regex::new(r"^/?echo\s+(.+)$").expect("字面量正则");
        re.captures(s)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string())
    }

    #[test]
    fn shared_regex_is_equivalent_to_per_call_regex() {
        let corpus = [
            "echo hello world",
            "/echo hi",
            "echo    spaced   out",
            "echo\tp tabbed",
            "echo 中文 参数",
            "echo",
            "echo ",
            "echo  ",
            "reply me",
            "Echo Caps",
            "ECHO shout",
            "xecho leading",
            "/Echo Mixed",
            "echo one\ntwo",
            "echo trailing\n",
            "",
            "/",
            "echo  ",
        ];
        let mut matched = 0usize;
        for s in corpus {
            let old = grab_with_per_call(s);
            let new = grab_with_shared(s);
            assert_eq!(old, new, "两种写法在输入 {s:?} 上出现语义漂移");
            if new.is_some() {
                matched += 1;
            }
        }
        // 防止语料退化成一堆"全不匹配"导致上面的循环空转通过。
        assert!(
            matched >= 5,
            "语料里至少应有 5 条命中，实际 {matched} 条 —— 说明测试输入本身出了问题"
        );
    }

    #[test]
    fn shared_regex_captures_the_payload_after_the_command() {
        // 唯一可以写死期望的部分：命中时捕获的必须是命令之后的正文本身。
        assert_eq!(
            grab_with_shared("echo hello world").as_deref(),
            Some("hello world")
        );
        assert_eq!(grab_with_shared("/echo hi").as_deref(), Some("hi"));
        assert_eq!(
            grab_with_shared("echo 中文 参数").as_deref(),
            Some("中文 参数")
        );
    }
}
