//! Connect ↔ NyaNyaBot 的**真实 WebSocket** 端到端验证。
//!
//! 之前 `connect_realnet_e2e` 走的是裸 TCP；这里两侧都经过**真实 axum WebSocket**：
//! - 宿主侧：`connect::server::start` 起 axum WS 监听，`WsByteStream` 接收
//! - Connect 侧：`tokio_tungstenite` 连上，`wsstream::WsByteStream` 包装
//!
//! 这补上了此前标注为「未做」的**真 WS 包装层**，是双进程 e2e 的核心路径
//! （唯一区别是两侧跑在同一进程里，省去二进制编排）。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use nyanyabot::protocol::EventSink;
use nyanyabot::protocol::connect::ConnectSettings;
use nyanyabot::protocol::connect::server::{LinkSlot, ServerState, start};
use nyanyabot_connect::crypto::generate_keypair;
use nyanyabot_connect::downstream::{Downstream, DownstreamKind};
use nyanyabot_connect::session;
use nyanyabot_connect::wsstream::WsByteStream;
use serde_json::{Value, json};
use tokio::sync::mpsc;

const KEY_ID: [u8; 8] = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];

struct EchoDownstream;

#[async_trait]
impl Downstream for EchoDownstream {
    fn kind(&self) -> DownstreamKind {
        DownstreamKind::OneBot
    }
    fn bot_ids(&self) -> Vec<i64> {
        vec![10001]
    }
    async fn call(&self, _s: i64, action: &str, _p: Value) -> anyhow::Result<Value> {
        Ok(json!({"status":"ok","retcode":0,"data":{"handled":action}}))
    }
}

async fn free_port() -> u16 {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    l.local_addr().expect("addr").port()
}

#[tokio::test]
async fn real_websocket_end_to_end() {
    let (host_priv, host_pub) = generate_keypair().expect("host kp");
    let (client_priv, client_pub) = generate_keypair().expect("client kp");
    let psk = [7u8; 32];

    let mut peers: HashMap<[u8; 8], (Vec<u8>, Vec<u8>)> = HashMap::new();
    peers.insert(KEY_ID, (client_pub.clone(), psk.to_vec()));

    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<Value>();
    let sink: EventSink = Arc::new(move |v: Value| {
        let _ = ev_tx.send(v);
    });

    let port = free_port().await;
    let link_slot: LinkSlot = Arc::new(tokio::sync::RwLock::new(None));

    let state = Arc::new(ServerState {
        settings: ConnectSettings {
            listen_addr: format!("127.0.0.1:{port}"),
            path: "/connect".to_string(),
            ..Default::default()
        },
        local_private: host_priv,
        peers,
        sink,
        link: link_slot.clone(),
    });
    let _server = start(state).expect("start server");
    tokio::time::sleep(Duration::from_millis(300)).await;

    // Connect 侧：连真实 WS，用 WsByteStream 包装
    let url = format!("ws://127.0.0.1:{port}/connect");
    let (socket, _resp) = tokio_tungstenite::connect_async(&url)
        .await
        .expect("ws connect");
    let mut stream = WsByteStream::new(socket);

    let transport = session::handshake(&mut stream, &KEY_ID, &client_priv, &host_pub, &psk)
        .await
        .expect("handshake");

    let sess = session::spawn_session(
        transport,
        stream,
        Arc::new(EchoDownstream) as Arc<dyn Downstream>,
    );

    // 等宿主把链路发布到 link_slot
    let mut waited = 0;
    let link = loop {
        if let Some(l) = link_slot.read().await.clone() {
            break l;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        waited += 50;
        assert!(waited < 3000, "link never published");
    };

    // 方向 1：Connect → 宿主事件
    sess.emit_event(
        10001,
        json!({
            "post_type":"message","message_type":"group","self_id":10001,
            "group_id":42,"user_id":7,
            "raw_message":"[CQ:at,qq=10001] ws e2e","real_seq":21
        }),
    )
    .expect("emit");

    let got = tokio::time::timeout(Duration::from_secs(5), ev_rx.recv())
        .await
        .expect("event timeout")
        .expect("channel closed");
    assert_eq!(got["raw_message"], json!("[CQ:at,qq=10001] ws e2e"));
    assert_eq!(got["real_seq"], json!(21));

    // 方向 2：宿主 → Connect call/reply
    let resp = tokio::time::timeout(
        Duration::from_secs(5),
        link.call(
            10001,
            "send_group_msg",
            json!({"group_id":42}),
            Duration::from_secs(3),
        ),
    )
    .await
    .expect("call outer timeout")
    .expect("call failed");

    assert_eq!(resp.status, "ok");
    assert_eq!(resp.data["handled"], json!("send_group_msg"));
}

/// 回归：超过 Noise 单帧上限（65519 字节）的事件必须经分片送达。
///
/// 分片实现之前，这类事件在 `seal()` 处直接失败、被静默丢弃。
#[tokio::test]
async fn oversized_event_is_fragmented_across_real_websocket() {
    let (host_priv, host_pub) = generate_keypair().expect("host kp");
    let (client_priv, client_pub) = generate_keypair().expect("client kp");
    let psk = [3u8; 32];

    let mut peers: HashMap<[u8; 8], (Vec<u8>, Vec<u8>)> = HashMap::new();
    peers.insert(KEY_ID, (client_pub.clone(), psk.to_vec()));

    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<Value>();
    let sink: EventSink = Arc::new(move |v: Value| {
        let _ = ev_tx.send(v);
    });

    let port = free_port().await;
    let link_slot: LinkSlot = Arc::new(tokio::sync::RwLock::new(None));
    let state = Arc::new(ServerState {
        settings: ConnectSettings {
            listen_addr: format!("127.0.0.1:{port}"),
            path: "/connect".to_string(),
            ..Default::default()
        },
        local_private: host_priv,
        peers,
        sink,
        link: link_slot.clone(),
    });
    let _server = start(state).expect("start server");
    tokio::time::sleep(Duration::from_millis(300)).await;

    let url = format!("ws://127.0.0.1:{port}/connect");
    let (socket, _) = tokio_tungstenite::connect_async(&url)
        .await
        .expect("ws connect");
    let mut stream = WsByteStream::new(socket);

    let transport = session::handshake(&mut stream, &KEY_ID, &client_priv, &host_pub, &psk)
        .await
        .expect("handshake");
    let sess = session::spawn_session(
        transport,
        stream,
        Arc::new(EchoDownstream) as Arc<dyn Downstream>,
    );

    // 等链路发布
    let mut waited = 0;
    while link_slot.read().await.is_none() {
        tokio::time::sleep(Duration::from_millis(50)).await;
        waited += 50;
        assert!(waited < 3000, "link never published");
    }

    // 200 KB payload：远超 65519，必须分片
    let big = "x".repeat(200 * 1024);
    sess.emit_event(
        10001,
        json!({
            "post_type": "message",
            "message_type": "group",
            "self_id": 10001,
            "group_id": 42,
            "user_id": 7,
            "raw_message": "[CQ:at,qq=10001] big",
            "real_seq": 77,
            "payload": big.clone(),
        }),
    )
    .expect("emit");

    let got = tokio::time::timeout(Duration::from_secs(10), ev_rx.recv())
        .await
        .expect("oversized event should arrive (fragmented)")
        .expect("channel closed");

    assert_eq!(got["real_seq"], json!(77));
    assert_eq!(
        got["payload"].as_str().map(str::len),
        Some(big.len()),
        "分片重组后 payload 长度必须与原文一致"
    );
    assert_eq!(got["payload"].as_str(), Some(big.as_str()));
}
