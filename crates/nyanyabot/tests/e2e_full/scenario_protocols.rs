//! 场景组 G·协议矩阵：Milky 与 Satori 两条非 OneBot 协议的端到端全链。
//!
//! 之前的 19 场景全部走 OneBot v11——而 Milky(REST) 和 Satori(WS) 有
//! 各自 ~1000 行的翻译代码（事件翻译 + action 映射 + 平台 quirks）。
//! 本组场景验证这些翻译链在真实进程环境中的正确性。
//!
//! G1 Milky 全链：FakeIM(Milky 形态) → 宿主 → Milky→OneBot 翻译 → echo 插件 → 回显
//! G2 Milky 私聊翻译正确性（message_scene=friend → OneBot private）
//! G3 Satori 全链：FakeIM(Satori 形态) → 宿主 → satori_translate 全链

use std::time::Duration;

use anyhow::{Context, bail};
use serde_json::{Value, json};

use crate::fake_im::ev;

// ---------------------------------------------------------------------------
// G1+G2：Milky 全链
// ---------------------------------------------------------------------------

pub async fn milky_full_chain() -> anyhow::Result<()> {
    let self_id = 10001i64;
    let group_id = 20001i64;

    // 1) FakeIM Milky 形态（HTTP API + /event WS 同端口）
    let fake = crate::fake_im::serve_milky(self_id).await?;
    let milky_port = fake.port;

    // 2) 宿主配 milky 协议（protocols.milky）
    let ws = crate::Workspace::new("g_milky")?;
    let data_dir = ws.root.join("data");
    std::fs::create_dir_all(&data_dir)?;
    let cfg = json!({
        "onebot": {"reverse_ws": {"listen_addr": format!("127.0.0.1:{}", crate::alloc_port()), "access_token": "u"}},
        "webui": {"listen_addr": format!("127.0.0.1:{}", crate::alloc_port()), "password": "p"},
        "plugins": {"external.echo": {"prefix": "e2e: "}},
        "plugin_controls": {
            "external.echo": {"enabled": true},
            "external.configdump": {"enabled": true},
        },
        "protocols": {
            "milky": {
                "enabled": true,
                "endpoint": format!("http://127.0.0.1:{milky_port}"),
                "access_token": "",
                "self_id": self_id,
            },
        },
    });
    std::fs::write(
        data_dir.join("config.json"),
        serde_json::to_vec_pretty(&cfg)?,
    )?;
    let plugins_dir = ws.root.join("plugins");
    std::fs::create_dir_all(&plugins_dir)?;
    for name in ["nyanyabot-plugin-echo", "nyanyabot-plugin-configdump"] {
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
        &[("RUST_LOG", "nyanyabot=debug,info")],
    )?;
    crate::wait_port(milky_port, "Milky FakeIM 端口", Duration::from_secs(30)).await?;

    // 3) 等宿主连入 /event（milky 事件循环 connect_and_pump）
    let fake_c = fake.clone();
    crate::eventually(
        "宿主连入 Milky /event",
        Duration::from_secs(30),
        Duration::from_millis(500),
        move || fake_c.has_client().then_some(()),
    )
    .await
    .context("宿主未连入 Milky /event")?;

    // 4) 推 Milky 群消息 → 翻译成 OneBot group → echo 回显 → 传回
    fake.push_milky(crate::fake_im::milky_ev::group_message(
        self_id,
        group_id,
        30001,
        "/echo hello milky",
    ))?;

    // 断言：echo 插件的 send_group_msg 到达 Milky HTTP API 侧
    let h = fake.handle.clone();
    let params = crate::eventually(
        "Milky 翻译后的 echo 回显",
        Duration::from_secs(45),
        Duration::from_millis(500),
        move || {
            h.record_snapshot().calls.iter().find_map(|c| {
                if c.action.contains("send_group_message") || c.action.contains("send_msg") {
                    let text = c.params.to_string();
                    if text.contains("hello milky") {
                        Some(c.params.clone())
                    } else {
                        None
                    }
                } else {
                    None
                }
            })
        },
    )
    .await
    .context("Milky 全链回显超时")?;
    anyhow::ensure!(!params.is_null(), "回显参数为空");

    // G2：Milky 私聊翻译（message_scene=friend → OneBot message_type=private）
    // 推私聊 → 宿主 dispatch → 命令路由（轻验证：私聊事件到达即日志
    // 出现 private 分支）。注意 ANSI 坑（知识条目 7）：tracing 把
    // message_type 与值夹色码——需 strip 后再匹配。
    fake.push_milky(crate::fake_im::milky_ev::private_message(
        self_id,
        50001,
        "/echo hi private milky",
    ))?;

    let log_path = host.stdout_path.clone();
    crate::eventually(
        "Milky 私聊翻译到 dispatch",
        Duration::from_secs(20),
        Duration::from_millis(500),
        || {
            std::fs::read_to_string(&log_path)
                .ok()
                .map(|s| {
                    let plain = strip_ansi_all(&s);
                    plain.contains("message_type=private")
                })
                .filter(|f| *f)
                .map(|_| ())
        },
    )
    .await
    .context("Milky 私聊翻译未到达 dispatch（日志无 private 分支）")?;

    let _ = host.stop().await;
    Ok(())
}

/// 全文 ANSI 剥离（tracing 彩色输出的通用解，见知识条目 7）。
fn strip_ansi_all(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == '\u{1b}' {
            for c2 in it.by_ref() {
                if c2.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// G3：Satori 全链
// ---------------------------------------------------------------------------

pub async fn satori_full_chain() -> anyhow::Result<()> {
    let self_id = 10001i64;

    // 1) FakeIM Satori 形态
    let fake = crate::fake_im::serve_satori(self_id).await?;
    let satori_port = fake.port;

    // 2) 宿主配 satori 协议
    let ws = crate::Workspace::new("g_satori")?;
    let data_dir = ws.root.join("data");
    std::fs::create_dir_all(&data_dir)?;
    let cfg = json!({
        "onebot": {"reverse_ws": {"listen_addr": format!("127.0.0.1:{}", crate::alloc_port()), "access_token": "u"}},
        "webui": {"listen_addr": format!("127.0.0.1:{}", crate::alloc_port()), "password": "p"},
        "plugins": {"external.echo": {"prefix": "e2e: "}, "external.e2efull": {}},
        "plugin_controls": {
            "external.echo": {"enabled": true},
            "external.configdump": {"enabled": true},
            "external.e2efull": {"enabled": true},
        },
        "protocols": {
            "satori": {
                "enabled": true,
                "endpoint": format!("http://127.0.0.1:{satori_port}"),
                "access_token": "",
                "platform": "qq",
                "self_id": self_id.to_string(),
            },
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
        &[("RUST_LOG", "nyanyabot=debug,info")],
    )?;

    // 3) 等宿主连入 /v1/events + IDENTIFY 完成
    let fc = fake.clone();
    crate::eventually(
        "宿主连入 Satori /v1/events",
        Duration::from_secs(30),
        Duration::from_millis(500),
        move || fc.has_client().then_some(()),
    )
    .await
    .context("宿主未连入 Satori /v1/events")?;

    // 4) 推 Satori message-created → satori_translate 翻译 → dispatch → echo
    fake.push_satori(crate::fake_im::satori_ev::group_message(
        self_id,
        "20001",
        "30001",
        "/echo hello satori",
    ))?;

    // 断言：翻译后的消息到达 dispatch（日志：message received 或 dispatching）
    let log_path = host.stdout_path.clone();
    crate::eventually(
        "Satori 翻译消息到达 dispatch",
        Duration::from_secs(45),
        Duration::from_millis(500),
        || {
            std::fs::read_to_string(&log_path)
                .ok()
                .map(|s| {
                    let plain = strip_ansi_all(&s);
                    plain.contains("hello satori") && plain.contains("message")
                })
                .filter(|f| *f)
                .map(|_| ())
        },
    )
    .await
    .context("Satori 事件翻译后未到达 dispatch")?;

    // 5) 未知事件类型兜底：satori_translate 产出 meta_event/unknown →
    //    dispatch 到 e2efull 的 exact 监听（meta_event.unknown）→ 回显
    //    经 Satori API（message.create, 参数 {channel_id, content}）落到
    //    fake server——注意 content 字段而非 OneBot 的 message。
    fake.push_satori(crate::fake_im::satori_ev::unknown_type(self_id))?;
    let h2 = fake.handle.clone();
    crate::eventually(
        "Satori 未知类型兜底（e2efull 收到 meta_event.unknown）",
        Duration::from_secs(20),
        Duration::from_millis(500),
        move || {
            h2.record_snapshot().calls.iter().find_map(|c| {
                let m = c
                    .params
                    .get("content")
                    .and_then(Value::as_str)
                    // OneBot 的 message 字段兜底（防未来参数结构变化）
                    .or_else(|| c.params.get("message").and_then(Value::as_str))?;
                m.contains("fullev|metaev-unknown").then_some(())
            })
        },
    )
    .await
    .context("Satori 未知事件未到达 e2efull（meta_event.unknown 兜底断裂）")?;

    let _ = host.stop().await;
    Ok(())
}
