//! Connect Noise 全链：FakeIM ── nyanyabot-connect（Noise 加密）── nyanyabot 宿主。
//!
//! 生产拓扑（这是 Connect 的本职形态）：
//!
//! ```text
//! FakeIM(反向WS server?) 不对——Connect 的下游是 onebot 正向 WS client：
//!   FakeIM ──WS──> nyanyabot-connect ──Noise WS──> nyanyabot 宿主 ──gRPC──> echo 插件
//!      ^______________________回显原路返回_____________________________|
//! ```
//!
//! 故事线：
//! 1. 宿主开 connect 监听（Noise KKpsk0，peers 白名单）
//! 2. FakeIM 以「正向 WS server」形态起在本地（Connect 作为 client 连它）
//! 3. nyanyabot-connect 真子进程：下游连 FakeIM、上游 Noise 握手连宿主
//! 4. 用户群消息 → Connect 翻译上报宿主 → echo 插件 → 宿主 call 经 Connect
//!    回下发 → FakeIM 收到 send_group_msg → 断言文本/群号
//! 5. 断链恢复：杀 Connect → 重启 Connect → 再发消息 → 断言依然回显

use std::time::Duration;

use anyhow::{Context, bail};
use serde_json::{Value, json};

use crate::fake_im::{ImHandle, ev};

/// 全链主体。
pub async fn run() -> anyhow::Result<()> {
    let self_id = 10001i64;
    let group_id = 20001i64;

    // 1) 密钥材料：真 Curve25519 keypair + PSK（与生产 keygen 等价）
    let (host_priv, host_pub) = nyanyabot_connect::crypto::generate_keypair().expect("host kp");
    let (conn_priv, conn_pub) = nyanyabot_connect::crypto::generate_keypair().expect("conn kp");
    let psk = [7u8; 32];
    let key_id = "e2e0cafe0123abcd";
    use base64::Engine as _;
    let b64 = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);

    // 2) FakeIM 起正向 WS server（Connect 的下游）
    let im_handle = ImHandle::for_forward(self_id);
    let im_port = crate::fake_im::serve_forward_ws(im_handle.clone()).await?;

    // 3) 宿主：connect 监听 + 反向 WS 关（事件只从 connect 进）
    let conn_port = crate::alloc_port();
    let ws = crate::Workspace::new("connectfull")?;
    let data_dir = ws.root.join("data");
    std::fs::create_dir_all(&data_dir)?;
    let idkey_path = ws.root.join("host-identity.key");
    std::fs::write(&idkey_path, b64(&host_priv))?;
    let cfg = json!({
        "onebot": {
            "reverse_ws": {
                "listen_addr": format!("127.0.0.1:{}", crate::alloc_port()),
                "access_token": "unused",
            },
        },
        "webui": {
            "listen_addr": format!("127.0.0.1:{}", crate::alloc_port()),
            "password": "e2e-test-pass",
        },
        "plugins": {
            "external.echo": {"prefix": "e2e: "},
        },
        "plugin_controls": {
            "external.echo": {"enabled": true},
            "external.configdump": {"enabled": true},
        },
        "protocols": {
            "connect": {
                "enabled": true,
                "listen_addr": format!("127.0.0.1:{conn_port}"),
                "path": "/connect",
                "tls_cert": "",
                "tls_key": "",
                "identity_key_file": idkey_path.display().to_string(),
                "peers": [{
                    "key_id": key_id,
                    "public_key": b64(&conn_pub),
                    "psk": b64(&psk),
                }],
                "heartbeat_interval_secs": 5,
                "heartbeat_timeout_secs": 15,
                "call_timeout_secs": 20,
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
    crate::wait_port(conn_port, "宿主 connect 端口", Duration::from_secs(30)).await?;

    // 4) Connect 真子进程
    let conn_cfg = json!({
        "upstream": {
            "url": format!("ws://127.0.0.1:{conn_port}/connect"),
            "key_id": key_id,
            "private_key": b64(&conn_priv),
            "remote_public_key": b64(&host_pub),
            "psk": b64(&psk),
        },
        "downstream": {
            "kind": "onebot",
            "url": format!("ws://127.0.0.1:{im_port}/ws"),
            "access_token": "",
            "user_id": self_id,
        },
        "webui": {"listen_addr": format!("127.0.0.1:{}", crate::alloc_port())},
    });
    let conn_ws = crate::Workspace::new("connectproc")?;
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

    // 5) 等 Connect 连上 FakeIM（下游 ready）
    crate::eventually(
        "Connect 下游连上 FakeIM",
        Duration::from_secs(20),
        Duration::from_millis(400),
        || im_handle.has_ws_client().then_some(()),
    )
    .await
    .context("Connect 未连上模拟器")?;

    // 6) 用户发消息 → 全链回显断言
    im_handle.broadcast(ev::group_message(
        self_id,
        group_id,
        30001,
        "/echo hello noise",
    ))?;
    assert_reply(&im_handle, group_id, "e2e: hello noise").await?;

    // 7) 断链恢复：杀 Connect → 重启 → 再发一条 → 依然回显
    conn.stop().await?;
    let mut conn2 = crate::ManagedProc::spawn(
        &conn_ws,
        "nyanyabot-connect",
        &conn_bin,
        &["run", conn_cfg_path.to_str().unwrap()],
        None,
        &[("RUST_LOG", "info")],
    )?;
    crate::eventually(
        "Connect 重启后再次连上 FakeIM",
        Duration::from_secs(45),
        Duration::from_millis(500),
        || im_handle.has_ws_client().then_some(()),
    )
    .await
    .context("Connect 断链重启后未恢复")?;

    im_handle.broadcast(ev::group_message(
        self_id,
        group_id,
        30002,
        "/echo after reconnect",
    ))?;
    assert_reply(&im_handle, group_id, "e2e: after reconnect").await?;

    let _ = host.stop().await;
    let _ = conn2.stop().await;
    Ok(())
}

async fn assert_reply(handle: &ImHandle, group_id: i64, want_prefix: &str) -> anyhow::Result<()> {
    let h = handle.clone();
    let want = want_prefix.to_string();
    let want_in_probe = want.clone();
    let params = crate::eventually(
        "echo 回显动作（经 Connect 下发）",
        Duration::from_secs(45),
        Duration::from_millis(400),
        move || {
            h.record_snapshot().calls.iter().find_map(|c| {
                if (c.action == "send_group_msg" || c.action == "send_msg")
                    && c.params.get("group_id").and_then(|v| v.as_i64()) == Some(group_id)
                {
                    // 消息文本需匹配期望前缀（多轮场景跳过上一轮的旧回显）；
                    // want 以引用捕获供末尾复用
                    let text = c
                        .params
                        .get("message")
                        .and_then(|m| m.as_str())
                        .unwrap_or("");
                    if text.starts_with(want_in_probe.as_str()) {
                        return Some(c.params.clone());
                    }
                }
                None
            })
        },
    )
    .await
    .context("等待回显超时")?;

    let msg: String = params
        .get("message")
        .and_then(|m| m.as_str())
        .map(|s| s.to_string())
        .or_else(|| {
            let segs = params.get("message")?.as_array()?;
            let joined = segs
                .iter()
                .filter_map(|s| {
                    s.get("data")
                        .and_then(|d| d.get("text"))
                        .and_then(Value::as_str)
                })
                .collect::<Vec<_>>()
                .join("");
            if joined.is_empty() {
                None
            } else {
                Some(joined)
            }
        })
        .context("回显消息缺 message")?;
    if !msg.starts_with(&want) {
        bail!("回显前缀不符：{msg:?}（期望 {want:?}）");
    }
    Ok(())
}
