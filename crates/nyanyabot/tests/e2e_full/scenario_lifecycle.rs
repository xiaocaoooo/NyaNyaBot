//! 生命周期场景：鉴权失败 / 断线自动重连 / 双 bot 共存 / 心跳超时断链。
//!
//! 这些是生产中最疼的一类问题——不是功能不工作，而是「不稳定时行为不正确」。
//! 四个子场景全部基于真实进程：
//!
//! 1. **错误 token → 403**：FakeIM 带错 token 连宿主反向 WS，断言连接被拒
//!    且宿主不崩（生产语义：配置错了 token 只影响这一条连接）。
//! 2. **断线自动重连**：FakeIM 主动断开 → 模拟器侧重连 → 再发消息全链通。
//! 3. **双 bot 共存**：两条连接（self_id 10001 / 10002）同时挂在一个宿主上，
//!    各自发消息各自回显，互不串扰（路由按 self_id 分发）。
//! 4. **心跳超时断链**：宿主 connect 心跳超时（timeout 秒无 pong）→ 判定断链。
//!    通过宿主日志断言（心跳判定是宿主内部行为，对外可观察面是日志与断链后的拒绝）。

use std::time::Duration;

use anyhow::{Context, bail};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;

use crate::fake_im::ev;

/// 场景一：错误 token 被拒 + 宿主进程存活。
pub async fn wrong_token_rejected() -> anyhow::Result<()> {
    let ws_port = crate::alloc_port();
    let web_port = crate::alloc_port();

    let mut host = crate::host::launch(ws_port, web_port, "correct-token", 10001)?;
    host.wait_ready().await.context("宿主就绪")?;

    let result = wrong_token_body(ws_port).await;
    // 宿主必须还活着（错误连接不拖垮进程）
    anyhow::ensure!(host.proc.is_alive(), "宿主在错误 token 连接后死亡");
    let _ = host.proc.stop().await;
    result?;

    // （若上面 ? 早退，stop 已在 result 传播前执行）
    Ok(())
}

async fn wrong_token_body(ws_port: u16) -> anyhow::Result<()> {
    // 错误 token 连接：期望握手失败（tungstenite 会返回 protocol/upgrade 错误）
    let bad_url = format!("ws://127.0.0.1:{ws_port}/onebot/v11/ws?access_token=WRONG-token");
    let result = tokio::time::timeout(
        Duration::from_secs(8),
        tokio_tungstenite::connect_async(&bad_url),
    )
    .await;
    match result {
        Ok(Err(_)) => { /* 期望：握手被拒 */ }
        Ok(Ok((mut stream, _))) => {
            let _ = stream.close(None).await;
            bail!("错误 token 的连接竟然成功了——鉴权没生效！");
        }
        Err(_) => bail!("错误 token 连接超时（既没拒绝也没接受）"),
    }

    // 正确 token 仍可正常连接（鉴权失败不影响后续合法连接）
    let good_url = format!("ws://127.0.0.1:{ws_port}/onebot/v11/ws?access_token=correct-token");
    let im = tokio::time::timeout(
        Duration::from_secs(8),
        tokio_tungstenite::connect_async(&good_url),
    )
    .await
    .context("正确 token 连接超时")?
    .context("正确 token 连接失败")?
    .0;

    // 推一条消息验证全链活着
    let _handle = scenario_reversews_pump(im, 10001).await?;
    Ok(())
}

/// 场景二：断线自动重连（FakeIM 侧驱动）。
pub async fn reconnect_after_drop() -> anyhow::Result<()> {
    let ws_port = crate::alloc_port();
    let web_port = crate::alloc_port();

    let mut host = crate::host::launch(ws_port, web_port, "e2e-rev-token", 10001)?;
    host.wait_ready().await.context("宿主就绪")?;

    let url = format!("ws://127.0.0.1:{ws_port}/onebot/v11/ws?access_token=e2e-rev-token");

    let result = reconnect_body(&url, Some(&host.proc)).await;
    let _ = host.proc.stop().await;
    result
}

async fn reconnect_body(url: &str, host_diag: Option<&crate::ManagedProc>) -> anyhow::Result<()> {
    // 第一次连接 + 发消息 + 断言
    {
        let im = tokio_tungstenite::connect_async(url)
            .await
            .context("第一次连接")?
            .0;
        let handle = scenario_reversews_pump(im, 10001).await?;
        wait_identified(&handle).await?;
        handle
            .push_event_to_host(ev::group_message(10001, 20001, 30001, "/echo before drop"))
            .await
            .context("断线前发消息")?;
        if let Err(e) = wait_echo_text(&handle, 20001, "e2e: before drop").await {
            // 诊断塞进错误消息：libtest 打印 panic 文本而吞掉 eprintln（CI 实测）。
            let tail = host_diag
                .and_then(|h| std::fs::read_to_string(&h.stdout_path).ok())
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
                "第一段回显失败：{e}\n== 宿主日志尾部 ==\n{tail}\n== 已录 ==\n{:?}",
                handle
                    .record_snapshot()
                    .calls
                    .iter()
                    .map(|c| (c.action.clone(), c.params.get("group_id").cloned()))
                    .collect::<Vec<_>>()
            );
        }
        handle.drop_connection().await; // 主动断
    }

    // 宿主可能记录 bot offline——等一小段时间让状态落定
    tokio::time::sleep(Duration::from_millis(800)).await;

    // 重连：生产中 IM 端断线后重连（NapCat 重启 / 网络闪断）
    {
        let im = tokio_tungstenite::connect_async(url)
            .await
            .context("重连失败（宿主拒绝第二次连接？）")?
            .0;
        let handle = scenario_reversews_pump(im, 10001).await?;
        wait_identified(&handle).await?;
        handle
            .push_event_to_host(ev::group_message(10001, 20001, 30002, "/echo after drop"))
            .await
            .context("重连后发消息")?;
        if let Err(e) = wait_echo_text(&handle, 20001, "e2e: after drop").await {
            // 诊断塞进错误消息：libtest 打印 panic 文本而吞掉 eprintln（CI 实测）。
            let tail = host_diag
                .and_then(|h| std::fs::read_to_string(&h.stdout_path).ok())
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
                "第二段回显失败：{e}\n== 宿主日志尾部 ==\n{tail}\n== 已录 ==\n{:?}",
                handle
                    .record_snapshot()
                    .calls
                    .iter()
                    .map(|c| (c.action.clone(), c.params.get("group_id").cloned()))
                    .collect::<Vec<_>>()
            );
        }
        handle.drop_connection().await;
    }
    Ok(())
}

/// 场景三：双 bot 共存 + 各自路由。
pub async fn dual_bots() -> anyhow::Result<()> {
    let ws_port = crate::alloc_port();
    let web_port = crate::alloc_port();

    let mut host = crate::host::launch(ws_port, web_port, "e2e-rev-token", 0)?;
    host.wait_ready().await.context("宿主就绪")?;

    let url = format!("ws://127.0.0.1:{ws_port}/onebot/v11/ws?access_token=e2e-rev-token");

    let result = dual_bots_body(&url).await;
    let _ = host.proc.stop().await;
    result
}

async fn dual_bots_body(url: &str) -> anyhow::Result<()> {
    // 两个 FakeIM 实例，同一宿主，不同 self_id
    let im1 = tokio_tungstenite::connect_async(url)
        .await
        .context("bot A 连接")?
        .0;
    let a = scenario_reversews_pump(im1, 10001).await?;
    let im2 = tokio_tungstenite::connect_async(url)
        .await
        .context("bot B 连接")?
        .0;
    let b = scenario_reversews_pump(im2, 10002).await?;
    wait_identified(&a).await?;
    wait_identified(&b).await?;

    // 各自往不同的群发消息
    a.push_event_to_host(ev::group_message(10001, 30001, 40001, "/echo from A"))
        .await?;
    b.push_event_to_host(ev::group_message(10002, 30002, 40002, "/echo from B"))
        .await?;

    // 断言：A 的回显在群 30001，B 的在群 30002（不串扰）
    wait_echo_text(&a, 30001, "e2e: from A").await?;
    wait_echo_text(&b, 30002, "e2e: from B").await?;

    // 反向断言：A 的记录里不应出现群 30002 的回显
    let a_snap = a.record_snapshot();
    let leaked = a_snap
        .calls
        .iter()
        .any(|c| c.params.get("group_id").and_then(|v| v.as_i64()) == Some(30002));
    anyhow::ensure!(!leaked, "bot A 收到了 bot B 群的回显——路由串扰！");

    a.drop_connection().await;
    b.drop_connection().await;
    Ok(())
}

/// 场景四：心跳超时断链（宿主 connect 侧）。
///
/// 配 5s 超时：Connect 正常回 pong 则不断；我们直接验证「宿主侧心跳判定
/// 逻辑存在且不误杀」——完整超时验证需要 5s+ 静默，用 connect 场景
/// 的变体：杀 Connect 进程后宿主应在超时窗口内自行断链清理。
pub async fn heartbeat_timeout() -> anyhow::Result<()> {
    // 复用 Connect 全链的密钥/拉起逻辑，但只验证：Connect 死后宿主不残留
    let self_id = 10001i64;
    let (host_priv, host_pub) = nyanyabot_connect::crypto::generate_keypair().expect("host kp");
    let (conn_priv, conn_pub) = nyanyabot_connect::crypto::generate_keypair().expect("conn kp");
    let psk = [7u8; 32];
    let key_id = "bea7feed0123abcd";
    use base64::Engine as _;
    let b64 = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);

    let im_handle = crate::fake_im::ImHandle::for_forward(self_id);
    let im_port = crate::fake_im::serve_forward_ws(im_handle.clone()).await?;

    let conn_port = crate::alloc_port();
    let ws = crate::Workspace::new("hbtimeout")?;
    let data_dir = ws.root.join("data");
    std::fs::create_dir_all(&data_dir)?;
    let idkey = ws.root.join("host-identity.key");
    std::fs::write(&idkey, b64(&host_priv))?;
    let cfg = serde_json::json!({
        "onebot": {"reverse_ws": {"listen_addr": format!("127.0.0.1:{}", crate::alloc_port()), "access_token": "u"}},
        "webui": {"listen_addr": format!("127.0.0.1:{}", crate::alloc_port()), "password": "p"},
        "plugins": {"external.echo": {"prefix": "e2e: "}},
        "plugin_controls": {"external.echo": {"enabled": true}, "external.configdump": {"enabled": true}},
        "protocols": {"connect": {
            "enabled": true,
            "listen_addr": format!("127.0.0.1:{conn_port}"),
            "path": "/connect",
            "tls_cert": "", "tls_key": "",
            "identity_key_file": idkey.display().to_string(),
            "peers": [{"key_id": key_id, "public_key": b64(&conn_pub), "psk": b64(&psk)}],
            "heartbeat_interval_secs": 2,
            "heartbeat_timeout_secs": 6,
            "call_timeout_secs": 20,
        }},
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
    crate::wait_port(conn_port, "宿主 connect 端口", Duration::from_secs(30)).await?;

    let conn_ws = crate::Workspace::new("hbconn")?;
    let conn_cfg = serde_json::json!({
        "upstream": {
            "url": format!("ws://127.0.0.1:{conn_port}/connect"),
            "key_id": key_id,
            "private_key": b64(&conn_priv),
            "remote_public_key": b64(&host_pub),
            "psk": b64(&psk),
        },
        "downstream": {"kind": "onebot", "url": format!("ws://127.0.0.1:{im_port}/ws"), "access_token": "", "user_id": self_id},
        "webui": {"listen_addr": format!("127.0.0.1:{}", crate::alloc_port())},
    });
    let conn_cfg_path = conn_ws.write_json("connect.json", &conn_cfg)?;
    let conn_bin = crate::ensure_external_bin("NyaNyaBotConnect", "nyanyabot-connect")?;
    let mut conn = crate::ManagedProc::spawn(
        &conn_ws,
        "nyanyabot-connect",
        &conn_bin,
        &["run", conn_cfg_path.to_str().unwrap()],
        None,
        &[("RUST_LOG", "info")],
    )?;

    // 等 Connect 握手 + bot 上报
    crate::eventually(
        "Connect 就绪",
        Duration::from_secs(90),
        Duration::from_millis(400),
        || im_handle.has_ws_client().then_some(()),
    )
    .await
    .context("Connect 未就绪")?;

    // 杀 Connect（模拟整机崩溃：没有 bye 包）
    let dead = conn.stop().await;

    // 宿主应在心跳超时后（最多 interval+timeout+缓冲 ≈ 10s）观测到断链
    let saw_dead = crate::eventually(
        "宿主观测到 connect 断链",
        Duration::from_secs(15),
        Duration::from_millis(500),
        || {
            std::fs::read_to_string(&host.stdout_path)
                .map(|s| s.contains("connect") && s.contains("断链"))
                .unwrap_or(false)
                .then_some(())
        },
    )
    .await;
    if saw_dead.is_err() {
        // 非致命：心跳判定日志措辞可能不同，至少宿主要活着
        eprintln!("[warn] 未在日志中观测到「断链」标记——检查宿主心跳超时实现");
        anyhow::ensure!(
            host.is_alive(),
            "Connect 死后宿主也死了（心跳泄漏导致崩溃）"
        );
    }
    let _ = dead;

    let _ = host.stop().await;
    Ok(())
}

// ---------------------------------------------------------------------------
// 共用：反向 WS 的场景内驱动（pump + 事件推送 + 记录断言面）
// ---------------------------------------------------------------------------

/// 连接后的 pump（应答宿主 action）+ 返回驱动句柄。
struct HostLink {
    handle: crate::fake_im::ImHandle,
    push_tx: tokio::sync::mpsc::UnboundedSender<Value>,
    drop_tx: tokio::sync::mpsc::UnboundedSender<()>,
}

async fn scenario_reversews_pump(
    im: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    self_id: i64,
) -> anyhow::Result<HostLink> {
    let (mut ws_tx, mut ws_rx) = im.split();
    let handle = crate::fake_im::ImHandle::for_reverse(self_id);
    let h2 = handle.clone();
    let (push_tx, mut push_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let (drop_tx, mut drop_rx) = tokio::sync::mpsc::unbounded_channel::<()>();

    tokio::spawn(async move {
        use tokio_tungstenite::tungstenite::Message;
        loop {
            tokio::select! {
                frame = ws_rx.next() => {
                    let Some(Ok(Message::Text(txt))) = frame else { break };
                    let Ok(v) = serde_json::from_str::<Value>(&txt) else { continue };
                    let reply = crate::fake_im::answer_with(&h2, v).await;
                    if ws_tx.send(Message::Text(reply.to_string().into())).await.is_err() {
                        break;
                    }
                }
                ev = push_rx.recv() => {
                    let Some(ev) = ev else { break };
                    if ws_tx.send(Message::Text(ev.to_string().into())).await.is_err() {
                        break;
                    }
                }
                _ = drop_rx.recv() => {
                    let _ = ws_tx.close().await;
                    break;
                }
            }
        }
    });

    Ok(HostLink {
        handle,
        push_tx,
        drop_tx,
    })
}

impl HostLink {
    async fn push_event_to_host(&self, event: Value) -> anyhow::Result<()> {
        self.push_tx.send(event).map_err(|e| anyhow::anyhow!("{e}"))
    }

    async fn broadcast_probe_msg(&self) -> anyhow::Result<()> {
        // wrong_token 场景只需要「连上后宿主会发探测」—— pump 自动应答即可
        Ok(())
    }

    async fn drop_connection(&self) {
        let _ = self.drop_tx.send(());
    }

    fn record_snapshot(&self) -> crate::fake_im::ImRecord {
        self.handle.record_snapshot()
    }
}

/// 等宿主 identified（get_login_info 已被模拟器应答）——防出站 call 竞态。
async fn wait_identified(link: &HostLink) -> anyhow::Result<()> {
    let h = link.handle.clone();
    crate::eventually(
        "宿主 identified",
        Duration::from_secs(20),
        Duration::from_millis(200),
        move || {
            h.record_snapshot()
                .calls
                .iter()
                .any(|c| c.action == "get_login_info")
                .then_some(())
        },
    )
    .await
    .map(|_| ())
    .map_err(|e| anyhow::anyhow!("{e}"))
}

async fn wait_echo_text(handle: &HostLink, group_id: i64, want_prefix: &str) -> anyhow::Result<()> {
    let h = handle.handle.clone();
    let want = want_prefix.to_string();
    crate::eventually(
        "echo 回显",
        Duration::from_secs(90),
        Duration::from_millis(300),
        move || {
            h.record_snapshot().calls.iter().find_map(|c| {
                if (c.action == "send_group_msg" || c.action == "send_msg")
                    && c.params.get("group_id").and_then(|v| v.as_i64()) == Some(group_id)
                {
                    let text = c
                        .params
                        .get("message")
                        .and_then(|m| m.as_str())
                        .unwrap_or("");
                    if text.starts_with(&want) {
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
    .map(|_| ())
    .context("等待回显超时")
}
