//! Connect 与 NyaNyaBot 的**真实网络**端到端验证。
//!
//! 与之前基于 `tokio::io::duplex` 的测试不同，这里走真实 `TcpStream`：
//! 内核 socket、真实读写、真实分帧。握手与收发代码与生产完全一致，
//! 唯一省略的是 WebSocket 包装层（`WsByteStream` 已在单测中覆盖）。
//!
//! 覆盖两个方向：
//! 1. Connect → NyaNyaBot：下游事件经加密管道送达宿主 sink
//! 2. NyaNyaBot → Connect：宿主的 `call` 经管道下发，由下游处理并回 `reply`

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use nyanyabot_connect::downstream::{Downstream, DownstreamKind};
use nyanyabot_connect::session;
use nyanyabot_connect::crypto::generate_keypair;
use nyanyabot::onebot::transport::OneBotTransport;
use nyanyabot::protocol::connect::link::accept_handshake;
use nyanyabot::protocol::connect::link::spawn_link;
use nyanyabot::protocol::EventSink;
use serde_json::{Value, json};
use tokio::sync::mpsc;

const KEY_ID: [u8; 8] = [0xA1, 0xB2, 0xC3, 0xD4, 0xE5, 0xF6, 0x07, 0x18];

/// 假的 OneBot 下游：把收到的 action 直接回显成 data。
struct EchoDownstream;

#[async_trait]
impl Downstream for EchoDownstream {
    fn kind(&self) -> DownstreamKind {
        DownstreamKind::OneBot
    }
    fn bot_ids(&self) -> Vec<i64> {
        vec![10001]
    }
    async fn call(&self, _self_id: i64, action: &str, _params: Value) -> anyhow::Result<Value> {
        Ok(json!({
            "status": "ok",
            "retcode": 0,
            "data": { "handled": action },
        }))
    }
}

#[tokio::test]
async fn real_tcp_round_trip_both_directions() {
    // ---- 密钥材料：两侧各自一对静态密钥 + 共享 PSK ----
    let (host_priv, host_pub) = generate_keypair().expect("host keypair");
    let (client_priv, client_pub) = generate_keypair().expect("client keypair");
    let psk = [7u8; 32];

    let mut peers: HashMap<[u8; 8], (Vec<u8>, Vec<u8>)> = HashMap::new();
    peers.insert(KEY_ID, (client_pub.clone(), psk.to_vec()));

    // 宿主事件出口
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<Value>();
    let sink: EventSink = Arc::new(move |v: Value| {
        let _ = ev_tx.send(v);
    });

    // ---- 宿主：真实 TCP 监听 ----
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");

    let host_task = tokio::spawn(async move {
        let (mut stream, _peer) = listener.accept().await.expect("accept");
        let (transport, _kid) = accept_handshake(&mut stream, &host_priv, &peers)
            .await
            .expect("host handshake");
        spawn_link(transport, stream, sink)
    });

    // ---- Connect：真实 TCP 连接 + initiator 握手 ----
    let mut client_stream = tokio::net::TcpStream::connect(addr)
        .await
        .expect("client connect");
    let transport = session::handshake(
        &mut client_stream,
        &KEY_ID,
        &client_priv,
        &host_pub,
        &psk,
    )
    .await
    .expect("client handshake");

    let client_session = session::spawn_session(
        transport,
        client_stream,
        Arc::new(EchoDownstream) as Arc<dyn Downstream>,
    );

    let link = host_task.await.expect("host task");

    // ---- 方向 1：Connect → 宿主（下游事件）----
    client_session
        .emit_event(
            10001,
            json!({
                "post_type": "message",
                "message_type": "group",
                "self_id": 10001,
                "group_id": 42,
                "user_id": 7,
                "raw_message": "[CQ:at,qq=10001] 真实网络测试",
                "real_seq": 11
            }),
        )
        .expect("emit event");

    let got = tokio::time::timeout(Duration::from_secs(5), ev_rx.recv())
        .await
        .expect("event timeout")
        .expect("event channel closed");
    assert_eq!(got["raw_message"], json!("[CQ:at,qq=10001] 真实网络测试"));
    assert_eq!(got["real_seq"], json!(11));

    // ---- 方向 2：宿主 → Connect（call/reply）----
    let resp = tokio::time::timeout(
        Duration::from_secs(5),
        link.call(
            10001,
            "send_group_msg",
            json!({"group_id": 42}),
            Duration::from_secs(3),
        ),
    )
    .await
    .expect("call outer timeout")
    .expect("call failed");

    assert_eq!(resp.status, "ok");
    assert_eq!(resp.retcode, 0);
    assert_eq!(resp.data["handled"], json!("send_group_msg"));
}

#[tokio::test]
async fn unknown_key_id_is_rejected_over_real_tcp() {
    let (host_priv, _host_pub) = generate_keypair().expect("host");
    let (_c_priv, c_pub) = generate_keypair().expect("client");
    let mut peers: HashMap<[u8; 8], (Vec<u8>, Vec<u8>)> = HashMap::new();
    peers.insert([0xFFu8; 8], (c_pub, vec![1u8; 32]));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");

    let host_task = tokio::spawn(async move {
        let (mut stream, _p) = listener.accept().await.expect("accept");
        accept_handshake(&mut stream, &host_priv, &peers).await
    });

    // 发一个不在白名单的 key_id
    let mut client = tokio::net::TcpStream::connect(addr).await.expect("connect");
    use tokio::io::AsyncWriteExt;
    client.write_all(&[0x00u8; 8]).await.expect("write key_id");

    let result = host_task.await.expect("host task");
    let err = match result {
        Ok(_) => panic!("unknown key_id must be rejected"),
        Err(e) => e,
    };
    // 不泄露 key_id 是否存在
    let msg = err.to_string();
    assert!(msg.contains("handshake rejected"), "got: {msg}");
    assert!(!msg.contains("unknown"), "must not leak: {msg}");
}

// 让导入的 trait 被使用（连接是否可用由上行测试实际覆盖）
#[allow(dead_code)]
fn _trait_is_reachable(t: &dyn OneBotTransport) -> i64 {
    t.bot_ids().len() as i64
}