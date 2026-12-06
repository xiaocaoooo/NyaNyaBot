//! 场景组 C·事件分发：6 个功能点（事件类型 × 选择器语义）。
//!
//! e2efull 的 exact 选择器事件作为断言面：
//! 1. 私聊消息 → evf.msg.private 触发（fullev|msgprivate）
//! 2. 群消息 → evf.msg.group 触发；message_sent **不**触发命令
//!    （echo 的回显是宿主发出的 send → mock 侧无 message_sent 事件注入，
//!     由我们直接推 message_sent 事件验证它到达 evf.msg_sent 但不触发命令）
//! 3. notice.notify.poke（三段 key 最深层）→ evf.poke 触发
//! 4. request(group_add) → e2eprobe 的 request 监听（evt.probe.request）
//! 5. meta_event.lifecycle → evf.metalifecycle 触发
//! 6. exact 匹配语义：message（两段）vs message.group——
//!    message.group 不该收到私聊（防串扰反断言）

use std::time::Duration;

use anyhow::{Context, bail};
use serde_json::{Value, json};

use crate::fake_im::ev;

fn group_poke(self_id: i64, group_id: i64, user_id: i64, target: i64) -> Value {
    json!({
        "post_type": "notice",
        "notice_type": "notify",
        "sub_type": "poke",
        "group_id": group_id,
        "user_id": user_id,
        "target_id": target,
        "self_id": self_id,
        "time": 1700000000,
    })
}

fn group_add_request(self_id: i64, group_id: i64, user_id: i64, flag: &str) -> Value {
    json!({
        "post_type": "request",
        "request_type": "group",
        "sub_type": "add",
        "group_id": group_id,
        "user_id": user_id,
        "comment": "",
        "flag": flag,
        "self_id": self_id,
        "time": 1700000000,
    })
}

fn lifecycle_meta(self_id: i64) -> Value {
    json!({
        "post_type": "meta_event",
        "meta_event_type": "lifecycle",
        "sub_type": "connect",
        "self_id": self_id,
        "time": 1700000000,
    })
}

fn message_sent_event(self_id: i64, group_id: i64, text: &str) -> Value {
    json!({
        "post_type": "message_sent",
        "message_type": "group",
        "sub_type": "normal",
        "message_id": 990001,
        "user_id": self_id,
        "group_id": group_id,
        "self_id": self_id,
        "time": 1700000000,
        "raw_message": text,
        "message": text,
        "sender": {"user_id": self_id, "nickname": "FakeIM", "card": "", "role": "member"},
    })
}

pub async fn run() -> anyhow::Result<()> {
    // setup（复用组A结构但精简：不需要插件控制面特化）
    let ws_port = crate::alloc_port();
    let web_port = crate::alloc_port();
    let ws = crate::Workspace::new("c_events")?;
    let data_dir = ws.root.join("data");
    std::fs::create_dir_all(&data_dir)?;
    let cfg = json!({
        "onebot": {"reverse_ws": {"listen_addr": format!("127.0.0.1:{ws_port}"), "access_token": "e2e-rev-token"}},
        "webui": {"listen_addr": format!("127.0.0.1:{web_port}"), "password": "e2e-pass"},
        "plugins": {
            "external.echo": {},
            "external.e2eprobe": {},
            "external.e2efull": {},
        },
        "plugin_controls": {
            "external.echo": {"enabled": true},
            "external.configdump": {"enabled": true},
            "external.e2eprobe": {"enabled": true},
            "external.e2efull": {"enabled": true},
        },
    });
    std::fs::write(
        data_dir.join("config.json"),
        serde_json::to_vec_pretty(&cfg)?,
    )?;
    let plugins_dir = ws.root.join("plugins");
    std::fs::create_dir_all(&plugins_dir)?;
    for name in [
        "nyanyabot-plugin-echo",
        "nyanyabot-plugin-configdump",
        "nyanyabot-plugin-e2eprobe",
        "nyanyabot-plugin-e2efull",
    ] {
        let bin = crate::ensure_bin(name)?;
        let link = plugins_dir.join(name);
        if !link.exists() {
            std::os::unix::fs::symlink(&bin, &link)?;
        }
    }
    let host_bin = crate::ensure_bin("nyanyabot")?;
    let mut host = crate::ManagedProc::spawn(
        &ws,
        "nyanyabot",
        &host_bin,
        &[],
        Some(&ws.root),
        &[("RUST_LOG", "nyanyabot=info")],
    )?;
    crate::wait_port(ws_port, "宿主反向WS端口", Duration::from_secs(30)).await?;

    let handle = crate::fake_im::ImHandle::for_reverse(10001);
    let url = format!("ws://127.0.0.1:{ws_port}/onebot/v11/ws?access_token=e2e-rev-token");
    let link = crate::fake_im::rev_ws_pump(&url, handle.clone()).await?;
    link.wait_identified().await?;
    tokio::time::sleep(Duration::from_millis(500)).await;

    let result = body(&link, &handle).await;

    link.close().await;
    let _ = host.stop().await;
    result
}

async fn body(
    link: &crate::fake_im::RevWsLink,
    handle: &crate::fake_im::ImHandle,
) -> anyhow::Result<()> {
    // C1 私聊消息 → evf.msg.private
    link.push(ev::private_message(10001, 50001, "hi private"))
        .await?;
    wait_probe(handle, "msgprivate", "私聊事件").await?;

    // C2 群消息 → evf.msg.group；同一条**不**触发 msgprivate（exact 反断言）
    link.push(ev::group_message(10001, 20001, 30001, "gmsg"))
        .await?;
    wait_probe(handle, "msggroup", "群消息事件").await?;
    // msgprivate 现在最多只有 C1 那一条（不因群消息增加）
    let snap = handle.record_snapshot();
    let priv_count = snap
        .calls
        .iter()
        .filter(|c| {
            c.params
                .get("message")
                .and_then(Value::as_str)
                .map(|m| m.contains("fullev|msgprivate"))
                .unwrap_or(false)
        })
        .count();
    anyhow::ensure!(
        priv_count == 1,
        "群消息不应触发 msgprivate（count={priv_count}）"
    );

    // C3 message_sent：到达 evf.msg_sent 但**不**触发命令（echo 不回显它）
    let before = handle.record_snapshot().calls.len();
    link.push(message_sent_event(10001, 20001, "should-not-trigger-cmd"))
        .await?;
    wait_probe(handle, "msgsent", "message_sent 事件").await?;
    tokio::time::sleep(Duration::from_millis(800)).await;
    // echo 命令未被触发：不应出现新的 echo 回显（e2e: 前缀）
    let snap = handle.record_snapshot();
    let echo_after = snap
        .calls
        .iter()
        .filter(|c| {
            c.params
                .get("message")
                .and_then(Value::as_str)
                .map(|m| m.starts_with("e2e: should-not-trigger"))
                .unwrap_or(false)
        })
        .count();
    anyhow::ensure!(echo_after == 0, "message_sent 触发了命令（Go 语义禁止）");
    anyhow::ensure!(snap.calls.len() >= before, "事件计数倒退");

    // C4 notice.notify.poke（三段 key 最深层 exact）
    link.push(group_poke(10001, 20001, 30001, 10001)).await?;
    wait_probe(handle, "poke", "戳一戳事件").await?;

    // C5 request(group_add) → e2eprobe 的 evt.probe.request（flag 透传）
    link.push(group_add_request(10001, 20001, 30002, "flag-c-group-add"))
        .await?;
    let out = wait_probe_contains(handle, "e2eprobe|", "flag-c-group-add", 20).await?;
    let _ = out;

    // C6 meta_event.lifecycle
    link.push(lifecycle_meta(10001)).await?;
    wait_probe(handle, "lifecycle", "生命周期事件").await?;

    Ok(())
}

/// 等 e2efull 的探针回发（fullev|<tag>|…）到达探针群 90001。
async fn wait_probe(
    handle: &crate::fake_im::ImHandle,
    tag: &str,
    what: &str,
) -> anyhow::Result<Value> {
    wait_probe_contains(handle, &format!("fullev|{tag}"), "", 90)
        .await
        .map(|v| {
            let _ = what;
            v
        })
}

async fn wait_probe_contains(
    handle: &crate::fake_im::ImHandle,
    needle: &str,
    extra: &str,
    secs: u64,
) -> anyhow::Result<Value> {
    let h = handle.clone();
    let n = needle.to_string();
    let e = extra.to_string();
    crate::eventually(
        &format!("探针回发 {needle}"),
        Duration::from_secs(secs),
        Duration::from_millis(400),
        move || {
            h.record_snapshot().calls.iter().find_map(|c| {
                let text = c
                    .params
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if text.contains(&n) && (e.is_empty() || text.contains(&e)) {
                    Some(c.params.clone())
                } else {
                    None
                }
            })
        },
    )
    .await
    .context("探针事件未到达")
}
