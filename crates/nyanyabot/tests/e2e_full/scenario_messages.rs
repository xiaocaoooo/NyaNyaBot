//! 消息形态场景：特殊消息内容与事件类型在生产链路中的行为。
//!
//! 四段验证（全部经 e2eprobe 插件驱动真实链路）：
//! 1. **CQ 码混合消息**：at+图+回复的 raw_message 走命令路由与
//!    extract_content（数组段 / CQ 字符串两种形态）
//! 2. **recall 通知**：group_recall 事件穿透宿主分发到插件事件监听
//!    （探针群 90001 收到摘要断言）
//! 3. **好友 request**：friend_request 同上（含 flag 字段透传）
//! 4. **1404 拦截**（生产级断言）：宿主配 PicoOnebot 人格，
//!    probe_call 调它不支持的 set_group_ban → 响应含 retcode 1404
//!    的拦截标记，且该 action **没有到达模拟器**（被宿主侧挡下）

use std::time::Duration;

use anyhow::{Context, bail};
use serde_json::{Value, json};

use crate::fake_im::ev;

pub async fn run() -> anyhow::Result<()> {
    cq_mixed().await.context("CQ 码混合消息")?;
    recall_notice().await.context("recall 通知")?;
    friend_request().await.context("好友 request")?;
    interceptor_1404().await.context("1404 拦截")?;
    Ok(())
}

/// 公共拉起：宿主（载 e2eprobe）+ 反向 WS 连接。
async fn setup(tag: &str, persona: Option<&str>) -> anyhow::Result<Setup> {
    let ws_port = crate::alloc_port();
    let web_port = crate::alloc_port();

    let ws = crate::Workspace::new(tag)?;
    let data_dir = ws.root.join("data");
    std::fs::create_dir_all(&data_dir)?;
    let cfg = json!({
        "onebot": {"reverse_ws": {"listen_addr": format!("127.0.0.1:{ws_port}"), "access_token": "e2e-rev-token"}},
        "webui": {"listen_addr": format!("127.0.0.1:{web_port}"), "password": "e2e-pass"},
        "plugins": {
            "external.echo": {"prefix": "e2e: "},
            "external.e2eprobe": {},
        },
        "plugin_controls": {
            "external.echo": {"enabled": true},
            "external.configdump": {"enabled": true},
            "external.e2eprobe": {"enabled": true},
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
    ] {
        let bin = crate::ensure_bin(name)?;
        let link = plugins_dir.join(name);
        if !link.exists() {
            std::os::unix::fs::symlink(&bin, &link)?;
        }
    }
    let host_bin = crate::ensure_bin("nyanyabot")?;
    let host = crate::ManagedProc::spawn(
        &ws,
        "nyanyabot",
        &host_bin,
        &[],
        Some(&ws.root),
        &[("RUST_LOG", "nyanyabot=debug,info")],
    )?;
    crate::wait_port(ws_port, "宿主反向WS端口", Duration::from_secs(30)).await?;

    let handle = crate::fake_im::ImHandle::for_reverse(10001);
    if let Some(p) = persona {
        handle.set_persona_app_name(p);
    }
    let url = format!("ws://127.0.0.1:{ws_port}/onebot/v11/ws?access_token=e2e-rev-token");
    let link = crate::fake_im::rev_ws_pump(&url, handle.clone()).await?;
    // 等 identified：不然事件虽然能进（入站不查表），但 echo 的回显 call
    // 会因连接表未注册 self_id 被静默丢弃（ubuntu 实测竞态）。
    link.wait_identified().await?;

    Ok(Setup { handle, link, host })
}

struct Setup {
    handle: crate::fake_im::ImHandle,
    link: crate::fake_im::RevWsLink,
    host: crate::ManagedProc,
}

impl Setup {
    async fn teardown(mut self) {
        self.link.close().await;
        let _ = self.host.stop().await;
    }
}

/// 等 FakeIM 收到 send_group_msg 且文本含 needle（可指定群）。
async fn wait_send_containing(
    handle: &crate::fake_im::ImHandle,
    group_id: Option<i64>,
    needle: &str,
    what: &str,
) -> anyhow::Result<Value> {
    let h = handle.clone();
    let n = needle.to_string();
    crate::eventually(
        what,
        Duration::from_secs(90),
        Duration::from_millis(300),
        move || {
            h.record_snapshot().calls.iter().find_map(|c| {
                if c.action != "send_group_msg" && c.action != "send_msg" {
                    return None;
                }
                if let Some(g) = group_id
                    && c.params.get("group_id").and_then(|v| v.as_i64()) != Some(g)
                {
                    return None;
                }
                let text = c
                    .params
                    .get("message")
                    .and_then(|m| m.as_str())
                    .unwrap_or("");
                if text.contains(&n) {
                    Some(c.params.clone())
                } else {
                    None
                }
            })
        },
    )
    .await
}

// ---------------------------------------------------------------------------
// 1) CQ 码混合
// ---------------------------------------------------------------------------

async fn cq_mixed() -> anyhow::Result<()> {
    let s = setup("cqmix", None).await?;

    // 消息段数组形态（生产 OneBot 的标准数组消息）：
    // at + 文本 + 图片 + 回复混合 —— extract_content 要正确拼 text 段
    let mut msg = ev::group_message(10001, 20001, 30001, "");
    msg["message"] = json!([
        {"type": "at", "data": {"qq": "10001"}},
        {"type": "text", "data": {"text": "/echo cq array ok"}},
        {"type": "reply", "data": {"id": "12345"}},
        {"type": "image", "data": {"url": "https://example.invalid/x.png"}},
    ]);
    msg["raw_message"] =
        Value::String("[CQ:at,qq=10001]/echo cq array ok[CQ:reply,id=12345]".into());
    s.link.push(msg).await?;

    if let Err(e) =
        wait_send_containing(&s.handle, Some(20001), "e2e: cq array ok", "数组段消息回显").await
    {
        // 诊断塞进错误消息：libtest 打印 panic 文本而吞掉 eprintln（CI 实测）。
        let tail = std::fs::read_to_string(&s.host.stdout_path)
            .map(|s| {
                let v: Vec<&str> = s.lines().collect();
                v.into_iter()
                    .rev()
                    .take(25)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();
        anyhow::bail!(
            "CQ 段回显失败：{e}\n== 宿主日志尾部 ==\n{tail}\n== 模拟器已录 ==\n{:?}",
            s.handle
                .record_snapshot()
                .calls
                .iter()
                .map(|c| (c.action.clone(), c.params.get("group_id").cloned()))
                .collect::<Vec<_>>()
        );
    }

    s.teardown().await;
    Ok(())
}

// ---------------------------------------------------------------------------
// 2) recall 通知
// ---------------------------------------------------------------------------

async fn recall_notice() -> anyhow::Result<()> {
    let s = setup("recall", None).await?;

    s.link
        .push(ev::group_recall(10001, 20001, 30001, 555001))
        .await?;

    // 探针插件应把 notice 摘要回发到 90001 群
    let out =
        wait_send_containing(&s.handle, Some(90001), "group_recall", "recall 到达插件").await?;
    let text = out.get("message").and_then(|m| m.as_str()).unwrap_or("");
    anyhow::ensure!(text.contains("e2eprobe|"), "探针摘要格式异常：{text}");
    anyhow::ensure!(
        text.contains("555001") || text.contains("message_id"),
        "recall 的 message_id 未透传：{text}"
    );

    s.teardown().await;
    Ok(())
}

// ---------------------------------------------------------------------------
// 3) 好友 request
// ---------------------------------------------------------------------------

async fn friend_request() -> anyhow::Result<()> {
    let s = setup("freq", None).await?;

    s.link
        .push(ev::friend_request(10001, 40020, "flag-e2e-001"))
        .await?;

    let out = wait_send_containing(&s.handle, Some(90001), "friend", "好友请求到达插件").await?;
    let text = out.get("message").and_then(|m| m.as_str()).unwrap_or("");
    anyhow::ensure!(text.contains("flag-e2e-001"), "flag 未透传：{text}");

    s.teardown().await;
    Ok(())
}

// ---------------------------------------------------------------------------
// 4) 1404 拦截（生产级断言）
// ---------------------------------------------------------------------------

async fn interceptor_1404() -> anyhow::Result<()> {
    // PicoOnebot 人格：不支持 set_group_ban
    let s = setup("pico1404", Some("PicoOnebot")).await?;

    // 连接后先跑一次普通命令（触发惰性探测，让人格被识别）
    s.link
        .push(ev::group_message(
            10001,
            20001,
            30002,
            "/echo warm up detect",
        ))
        .await?;
    wait_send_containing(&s.handle, Some(20001), "e2e: warm up", "预热触发探测").await?;

    // 等 provider 探测完成（宿主发出过 get_version_info）
    let h = s.handle.clone();
    crate::eventually(
        "PicoOnebot 人格识别完成",
        Duration::from_secs(8),
        Duration::from_millis(300),
        || {
            h.record_snapshot()
                .calls
                .iter()
                .any(|c| c.action.starts_with("get_version"))
                .then_some(())
        },
    )
    .await
    .context("识别探测未发生")?;

    // 调 PicoOnebot 不支持的 action → 期待 1404 拦截响应
    let banned = "set_group_ban";
    let probe_cmd =
        format!("/probe_call {banned} {{\"group_id\":20001,\"user_id\":99999,\"duration\":60}}");
    s.link
        .push(ev::group_message(10001, 20001, 30003, &probe_cmd))
        .await?;

    // 断言 A：探针回发里带拦截响应（retcode 1404 字样）
    let out = wait_send_containing(
        &s.handle,
        Some(20001),
        &format!("proberes|{banned}|"),
        "探针响应回发",
    )
    .await?;
    let text = out.get("message").and_then(|m| m.as_str()).unwrap_or("");
    anyhow::ensure!(text.contains("1404"), "拦截响应应含 retcode 1404：{text}");

    // 断言 B（强断言）：set_group_ban 根本没到模拟器（被宿主侧挡下）
    let snap = s.handle.record_snapshot();
    let reached = snap.calls.iter().any(|c| {
        c.action == banned && c.params.get("group_id").and_then(|v| v.as_i64()) == Some(20001)
    });
    if reached {
        bail!("set_group_ban 竟然到达了模拟器——PicoOnebot 拦截没生效！");
    }

    s.teardown().await;
    Ok(())
}
