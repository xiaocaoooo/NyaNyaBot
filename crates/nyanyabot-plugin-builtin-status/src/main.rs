use std::sync::Arc;

use async_trait::async_trait;
use nyanyabot_proto::{
    CommandListener, CommandMatch, Descriptor, HandleResult, HostClient, Plugin, StructuredError,
    run_plugin_with_host,
};
use serde_json::{Value, json};
use tokio::sync::RwLock;
use tracing_subscriber::EnvFilter;

struct StatusPlugin {
    host: Arc<RwLock<Option<HostClient>>>,
}

fn plugin_descriptor() -> Descriptor {
    Descriptor {
        name: "Builtin Status".into(),
        plugin_id: "builtin.status".into(),
        version: "0.1.0".into(),
        author: "nyanyabot".into(),
        description: "显示 NyaNyaBot 运行状态".into(),
        commands: vec![CommandListener {
            name: "status".into(),
            id: "cmd.status".into(),
            description: "显示机器人状态（收发消息数、运行时间）".into(),
            pattern: r"(?i)^nyanya(bot)?$".into(),
            match_raw: false,
            handler: "HandleStatus".into(),
        }],
        ..Default::default()
    }
}

#[async_trait]
impl Plugin for StatusPlugin {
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
        if listener_id != "cmd.status" {
            return Ok(HandleResult::default());
        }
        let host = {
            let guard = self.host.read().await;
            guard.clone()
        };
        let Some(mut host) = host else {
            return Ok(HandleResult::default());
        };
        let _ = host.report_command_effective(trace_id).await;
        let stats = host.get_stats().await?;
        let reply = format!(
            "NyaNyaBot\n收/发: {}/{}\n运行时间: {}",
            stats.recv_count, stats.sent_count, stats.uptime
        );
        send_message(&mut host, &event_raw, &reply, trace_id).await;
        Ok(HandleResult::handled())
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
    let plugin = Arc::new(StatusPlugin { host: host.clone() });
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
    //! 这个插件没有自己的状态（`StatusPlugin` 只有一个 `host` 字段），
    //! 也不解析任何配置：它的每条业务路径都以一次宿主调用结束，
    //! 而宿主句柄在单测里造不出来。所以这里只有 5 条 —— 刻意不用重复断言凑数，
    //! 缺口清单见 `.agents/docs/testing-round-7-plugins-builtin.md`。
    use super::*;

    fn plugin() -> StatusPlugin {
        StatusPlugin {
            host: Arc::new(RwLock::new(None)),
        }
    }

    #[tokio::test]
    async fn configure_accepts_anything_because_there_is_nothing_to_configure() {
        // 内置插件在宿主拉起时总会收到一次 Configure（哪怕 descriptor 没声明 config）。
        // 若这里改成对未知字段报错，builtin.status 会在启动阶段就Attach失败。
        let plugin = plugin();
        for config in [
            json!({}),
            json!({"unexpected": true}),
            Value::Null,
            json!([]),
        ] {
            assert_eq!(
                plugin.configure(config.clone()).await,
                Ok(()),
                "configure 必须无条件接受 {config}"
            );
        }
    }

    #[tokio::test]
    async fn every_method_is_refused_because_nothing_is_exported() {
        let plugin = plugin();
        for method in ["status", "builtin.status.status", "", "get_stats"] {
            let err = plugin
                .invoke(method, json!({}), "external.echo")
                .await
                .expect_err("builtin.status 不导出任何方法");
            assert_eq!(
                err,
                StructuredError::not_found("method is not exported"),
                "方法 {method:?} 的错误值变了"
            );
        }
    }

    #[tokio::test]
    async fn an_unrouted_listener_id_claims_nothing() {
        let plugin = plugin();
        let outcome = plugin
            .handle("cmd.statuss", json!({"content": "nyanya"}), None, "t-1")
            .await
            .expect("不应报错");
        assert!(!outcome.handled, "未注册的 listener_id 不能把消息占下来");
    }

    #[tokio::test]
    async fn the_status_command_declines_until_the_host_is_attached() {
        // 与 echo 的 cmd.echo 相反：宿主缺失时这里返回 handled=false，
        // 所以「用户发了 nyanya 却什么都没回」是可被其它插件补救的。
        // 这条同时是「无宿主时不谎报 handled」的护栏：改成 handled() 就会红。
        let plugin = plugin();
        for event in [
            json!({"content": "nyanya"}),
            json!({"content": "NYANYABOT", "message_type": "group", "group_id": 1}),
            json!({"content": "nyanya", "message_type": "private", "user_id": 2}),
        ] {
            let outcome = plugin
                .handle("cmd.status", event.clone(), None, "t-1")
                .await
                .expect("handle 不应报错");
            assert!(!outcome.handled, "无宿主时不应对 {event} 上报 handled");
        }
    }

    #[tokio::test]
    async fn status_and_shutdown_give_the_bare_no_op_answers() {
        // status() 是宿主判断插件存活的唯一入口，"OK" 这个字面量是协议约定。
        let plugin = plugin();
        assert_eq!(plugin.status().await.expect("status 不应报错"), "OK");
        assert_eq!(plugin.shutdown().await, Ok(()));
    }
}
