//! 场景组 H·压力与边界 + J·去重统计（6 个功能点）。
//!
//! H1 10KB 长消息：100 个 CQ 数组段（at/text/reply 混合）
//! H2 宿主冷启动：起进程后 <1s 内立刻发消息（最激进的 identified 竞态）
//! J1 real_seq 重复消息去重（同一 seq 推两次 → 只处理一次）
//! J2 stats 递增：full_stat 前后对比计数一致增长

use std::time::Duration;

use anyhow::Context;
use serde_json::{Value, json};

use crate::fake_im::ev;

// ---------------------------------------------------------------------------
// H1：超长消息（10KB 数组段）
// ---------------------------------------------------------------------------

pub async fn long_message() -> anyhow::Result<()> {
    let ws_port = crate::alloc_port();
    let web_port = crate::alloc_port();
    let mut host = crate::host::launch(ws_port, web_port, "e2e-rev-token", 10001)?;
    host.wait_ready().await?;

    let handle = crate::fake_im::ImHandle::for_reverse(10001);
    let url = format!("ws://127.0.0.1:{ws_port}/onebot/v11/ws?access_token=e2e-rev-token");
    let link = crate::fake_im::rev_ws_pump(&url, handle.clone()).await?;

    let result = long_message_body(handle, link.clone()).await;
    link.close().await;
    let _ = host.proc.stop().await;
    result
}

async fn long_message_body(
    handle: crate::fake_im::ImHandle,
    link: crate::fake_im::RevWsLink,
) -> anyhow::Result<()> {
    link.wait_identified().await?;

    // 100 段混合数组（~10KB）：首段带命令（content 提取拼接 text 段后以 / 开头——
    // message_prefix 是 ^/(?P<content>.+)$，命令必须在整个 content 的开头才能匹配）
    let mut segs = Vec::new();
    segs.push(json!({
        "type": "text",
        "data": {"text": "/echo longmsg"}
    }));
    for i in 0..99 {
        segs.push(json!({
            "type": "text",
            "data": {"text": format!("第{i:03}段-长消息负载-0123456789abcdef-")}
        }));
    }
    // 混合非 text 段（at/reply——被 content 提取跳过但参与段处理）
    segs.push(json!({"type": "at", "data": {"qq": "10001"}}));
    segs.push(json!({"type": "reply", "data": {"id": "123"}}));
    let mut msg = ev::group_message(10001, 20001, 30001, "");
    msg["message"] = Value::Array(segs);
    msg["raw_message"] = Value::String("/echo longmsg [at][reply] + 100段".into());
    link.push(msg).await?;

    // 断言：宿主没挂 + 命令被路由（longmsg tail echo 回显——echo 回显
    // 的是 content 的前缀 "longmsg" 后续段）
    let h = handle.clone();
    crate::eventually(
        "长消息 echo 回显",
        Duration::from_secs(45),
        Duration::from_millis(400),
        move || {
            h.record_snapshot().calls.iter().find_map(|c| {
                let m = c.params.get("message").and_then(Value::as_str)?;
                m.contains("longmsg").then_some(())
            })
        },
    )
    .await
    .context("长消息命令未被处理")?;

    Ok(())
}

// ---------------------------------------------------------------------------
// H2：冷启动竞态（identified 修复的双保险验证）
// ---------------------------------------------------------------------------

pub async fn cold_start_message() -> anyhow::Result<()> {
    let ws_port = crate::alloc_port();
    let web_port = crate::alloc_port();
    let mut host = crate::host::launch(ws_port, web_port, "e2e-rev-token", 10001)?;

    // 不等 wait_ready 的完全就绪——端口一通就抢连（等待间隔的下半程）
    crate::eventually(
        "端口可连（半就绪）",
        Duration::from_secs(30),
        Duration::from_millis(10),
        || {
            std::net::TcpStream::connect(("127.0.0.1", ws_port))
                .is_ok()
                .then_some(())
        },
    )
    .await?;

    // 立即连 + 立即发（identified 竞态的最激进形态）
    let handle = crate::fake_im::ImHandle::for_reverse(10001);
    let url = format!("ws://127.0.0.1:{ws_port}/onebot/v11/ws?access_token=e2e-rev-token");
    let link = crate::fake_im::rev_ws_pump(&url, handle.clone()).await?;

    let result = cold_start_body(handle, link.clone()).await;
    link.close().await;
    let _ = host.proc.stop().await;
    result
}

async fn cold_start_body(
    handle: crate::fake_im::ImHandle,
    link: crate::fake_im::RevWsLink,
) -> anyhow::Result<()> {
    // 不等 wait_identified——直接推（宿主侧 call_with_bot 的 2s 等待窗口兜底）
    link.push(ev::group_message(10001, 20001, 30001, "/echo coldstart"))
        .await?;

    let h = handle.clone();
    crate::eventually(
        "冷启动消息回显",
        Duration::from_secs(45),
        Duration::from_millis(400),
        move || {
            h.record_snapshot().calls.iter().find_map(|c| {
                let m = c.params.get("message").and_then(Value::as_str)?;
                m.contains("coldstart").then_some(())
            })
        },
    )
    .await
    .context("冷启动消息丢失（identified 竞态窗口修复无效？）")?;

    Ok(())
}

// ---------------------------------------------------------------------------
// J1：real_seq 去重
// ---------------------------------------------------------------------------

pub async fn dedup_same_seq() -> anyhow::Result<()> {
    // 注意：message_dedup 默认 true；group_id>0 且 real_seq>0 才走去重
    let ws_port = crate::alloc_port();
    let web_port = crate::alloc_port();
    let mut host = crate::host::launch(ws_port, web_port, "e2e-rev-token", 10001)?;
    host.wait_ready().await?;

    let handle = crate::fake_im::ImHandle::for_reverse(10001);
    let url = format!("ws://127.0.0.1:{ws_port}/onebot/v11/ws?access_token=e2e-rev-token");
    let link = crate::fake_im::rev_ws_pump(&url, handle.clone()).await?;

    let result = dedup_body(handle, link.clone()).await;
    link.close().await;
    let _ = host.proc.stop().await;
    result
}

async fn dedup_body(
    handle: crate::fake_im::ImHandle,
    link: crate::fake_im::RevWsLink,
) -> anyhow::Result<()> {
    link.wait_identified().await?;

    // 同一 real_seq 推两次（内容也相同）
    for _ in 0..2 {
        link.push(ev::group_message_with_seq(
            10001,
            20001,
            30001,
            "/echo dedup me",
            777001,
        ))
        .await?;
    }

    // 等 echo 处理落定
    tokio::time::sleep(Duration::from_millis(2500)).await;

    // 断言：回显只有一次（第二条被 dedup 拦截）
    let h = handle.clone();
    crate::eventually(
        "dedup 首条回显",
        Duration::from_secs(30),
        Duration::from_millis(400),
        move || {
            h.record_snapshot().calls.iter().find_map(|c| {
                let m = c.params.get("message").and_then(Value::as_str)?;
                m.contains("dedup me").then_some(())
            })
        },
    )
    .await?;
    let count = handle
        .record_snapshot()
        .calls
        .iter()
        .filter(|c| {
            c.params
                .get("message")
                .and_then(Value::as_str)
                .map(|m| m.contains("dedup me"))
                .unwrap_or(false)
        })
        .count();
    anyhow::ensure!(
        count == 1,
        "同 real_seq 消息被处理了 {count} 次（应去重为 1）"
    );

    Ok(())
}

// ---------------------------------------------------------------------------
// J2：stats 递增
// ---------------------------------------------------------------------------

pub async fn stats_increment() -> anyhow::Result<()> {
    let ws_port2 = crate::alloc_port();
    let web_port = crate::alloc_port();
    let ws = crate::Workspace::new("j_stats")?;
    let data_dir = ws.root.join("data");
    std::fs::create_dir_all(&data_dir)?;
    let cfg = json!({
        "onebot": {"reverse_ws": {"listen_addr": format!("127.0.0.1:{ws_port2}"), "access_token": "e2e-rev-token"}},
        "webui": {"listen_addr": format!("127.0.0.1:{web_port}"), "password": "p"},
        "plugins": {"external.e2efull": {}},
        "plugin_controls": {"external.echo": {"enabled": true}, "external.configdump": {"enabled": true}, "external.e2efull": {"enabled": true}},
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
        "nyanyabot-plugin-e2efull",
    ] {
        let bin = crate::ensure_bin(name)?;
        let l = plugins_dir.join(name);
        if !l.exists() {
            std::os::unix::fs::symlink(&bin, &l)?;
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
    crate::wait_port(ws_port2, "宿主端口", Duration::from_secs(30)).await?;

    let handle = crate::fake_im::ImHandle::for_reverse(10001);
    let url = format!("ws://127.0.0.1:{ws_port2}/onebot/v11/ws?access_token=e2e-rev-token");
    let link = crate::fake_im::rev_ws_pump(&url, handle.clone()).await?;

    let result = stats_body(handle, link.clone()).await;
    link.close().await;
    let _ = host.stop().await;
    result
}

async fn stats_body(
    handle: crate::fake_im::ImHandle,
    link: crate::fake_im::RevWsLink,
) -> anyhow::Result<()> {
    link.wait_identified().await?;

    // 第一次 full_stat（带计数）
    link.push(ev::group_message(10001, 20001, 30001, "/full_stat"))
        .await?;
    let h = handle.clone();
    let first = crate::eventually(
        "第一次 stats",
        Duration::from_secs(45),
        Duration::from_millis(400),
        move || {
            h.record_snapshot().calls.iter().find_map(|c| {
                let m = c.params.get("message").and_then(Value::as_str)?;
                if m.contains("full|stat|") {
                    Some(m.to_string())
                } else {
                    None
                }
            })
        },
    )
    .await?;

    // 推几条消息（计数应增长）
    for i in 0..3 {
        link.push(ev::group_message(10001, 20001, 30000 + i, "count msg"))
            .await?;
    }
    tokio::time::sleep(Duration::from_millis(1500)).await;

    // 第二次 full_stat
    link.push(ev::group_message(10001, 20001, 30004, "/full_stat"))
        .await?;
    let h2 = handle.clone();
    let second = crate::eventually(
        "第二次 stats（等条数到 2 后取最后）",
        Duration::from_secs(45),
        Duration::from_millis(400),
        move || {
            let all: Vec<String> = h2
                .record_snapshot()
                .calls
                .iter()
                .filter_map(|c| {
                    let m = c.params.get("message").and_then(Value::as_str)?;
                    if m.contains("full|stat|") {
                        Some(m.to_string())
                    } else {
                        None
                    }
                })
                .collect();
            (all.len() >= 2).then(|| all.last().cloned())?
        },
    )
    .await?;

    let num = |t: &str| -> i64 {
        t.split("recv_count:")
            .nth(1)
            .unwrap_or("0")
            .split(',')
            .next()
            .unwrap_or("0")
            .trim()
            .parse()
            .unwrap_or(0)
    };
    let (r1, r2) = (num(&first), num(&second));
    anyhow::ensure!(r2 > r1, "recv_count 未递增（{r1} → {r2}）：first={first:?}");
    Ok(())
}
