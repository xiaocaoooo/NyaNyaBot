//! Connect 链路的握手与帧收发驱动（宿主侧 = Noise responder）。
//!
//! # 类型来源
//!
//! 消息层与 Noise 加密层都来自 `nyanyabot-connect` crate —— 与客户端桥共用
//! 同一份协议定义，避免两侧实现漂移。
//!
//! # 为什么 `Transport` 要包在 `Mutex` 里
//!
//! Noise 的收发使用**两个独立的 nonce 计数器**，但 Rust 把整个 `TransportState`
//! 视作一个可变对象，`select!` 同时读写时借用检查器不允许两个 `&mut`。
//!
//! 解法：`Arc<Mutex<Transport>>`，每个方向只在**一次加解密操作期间**持锁。
//! `Mutex` 串行化同类操作，因此**每个方向内的帧序仍然严格一致** ——
//! 这正是 Noise 对顺序的要求（方向内保序，不要求跨方向）。
//!
//! # 收发模型
//!
//! ```text
//! 读任务：stream → decode_frame → open → Message → 分发
//!                                                    ├→ reply   → 唤醒 pending(id)
//!                                                    ├→ event   → 交给 EventSink
//!                                                    └→ control → hello / ping / bye
//! 写任务：mpsc<Message> → seal → encode_frame → stream
//! ```

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use nyanyabot_connect::crypto::{Handshake, Transport};
use nyanyabot_connect::protocol::{BotDescriptor, ControlOp, Message, PROTOCOL_VERSION};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{RwLock, mpsc, oneshot};
use tracing::{debug, warn};

use super::frame::{MAX_FRAME, decode_frame, encode_frame};
use crate::onebot::ob11::ApiResponse;
use crate::protocol::EventSink;

/// 握手阶段 key_id 前导的字节数。
pub const KEY_ID_LEN: usize = 8;

/// 一条已建立的 Connect 链路。
pub struct ConnectLink {
    /// 出站消息通道。
    tx: mpsc::UnboundedSender<Message>,
    /// 在途 `call`：请求 id → 等待者。
    pending: Arc<Mutex<HashMap<String, oneshot::Sender<ApiResponse>>>>,
    /// Connect 通过 `control/hello` 告知的 bot 列表。
    bot_ids: Arc<RwLock<Vec<i64>>>,
    /// 最近一次收到对端 `pong` 的时刻（Unix 毫秒）。
    ///
    /// 心跳判活必须看这个，而不是「ping 发出去成功了吗」——
    /// 后者在对端假死（TCP 还在但不再响应）时仍然为真。
    last_pong_ms: Arc<std::sync::atomic::AtomicI64>,
}

impl ConnectLink {
    /// 发起一次 `call` 并等待 `reply`。
    ///
    /// 超时后返回错误。**调用方不得重试同一个 `call`** —— `send_group_msg`
    /// 超时时消息可能已经发到 IM 平台，重放会造成重复发消息（见 D-005b 安全红线）。
    pub async fn call(
        &self,
        self_id: i64,
        action: &str,
        params: Value,
        timeout: std::time::Duration,
    ) -> Result<ApiResponse> {
        let id = request_id();
        let (tx, rx) = oneshot::channel();

        self.pending
            .lock()
            .expect("pending mutex")
            .insert(id.clone(), tx);

        if self
            .tx
            .send(Message::Call {
                v: PROTOCOL_VERSION,
                id: id.clone(),
                self_id,
                action: action.to_string(),
                params,
            })
            .is_err()
        {
            // 链路已断：清掉刚插入的等待者，避免泄漏
            self.pending.lock().expect("pending mutex").remove(&id);
            bail!("connect: link closed");
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(resp)) => Ok(resp),
            Ok(Err(_)) => bail!("connect: reply channel canceled"),
            Err(_) => {
                self.pending.lock().expect("pending mutex").remove(&id);
                bail!("connect: call '{action}' timed out")
            }
        }
    }

    /// 复制一个句柄（仅内部/测试使用）。
    ///
    /// `ConnectLink` 的字段都是共享句柄（channel / Arc），复制是廉价且安全的。
    /// 不实现 `Clone` 是为了避免调用方误以为「复制出来的链路是独立连接」。
    pub fn clone_for_test(&self) -> Self {
        Self {
            tx: self.tx.clone(),
            pending: self.pending.clone(),
            bot_ids: self.bot_ids.clone(),
            last_pong_ms: self.last_pong_ms.clone(),
        }
    }

    /// 距上次收到 `pong` 的毫秒数。用于心跳判活。
    pub fn ms_since_last_pong(&self) -> i64 {
        now_ms() - self.last_pong_ms.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// 当前已知的 bot id。
    pub async fn bot_ids(&self) -> Vec<i64> {
        self.bot_ids.read().await.clone()
    }

    /// 同步版本的 bot 列表，拿不到锁时返回空。
    ///
    /// 给 [`ProtocolAdapter::bot_ids`]（同步契约）用：宁可漏一两个 id
    /// 也不该在事件循环里阻塞。
    pub fn bot_ids_try(&self) -> Vec<i64> {
        match self.bot_ids.try_read() {
            Ok(guard) => guard.clone(),
            Err(_) => Vec::new(),
        }
    }

    /// 发送一条控制消息。
    pub fn send_control(&self, op: ControlOp) -> Result<()> {
        self.tx
            .send(Message::Control {
                v: PROTOCOL_VERSION,
                id: None,
                op,
                bots: None,
                reason: None,
            })
            .map_err(|_| anyhow::anyhow!("connect: link closed"))
    }
}

/// 在已握手的流上启动读/写任务，返回可用的链路句柄。
///
/// `stream` 是任意双向字节流：生产环境是 WebSocket 的 binary 流，
/// 测试里是 `tokio::io::duplex`。
pub fn spawn_link<S>(transport: Transport, stream: S, sink: EventSink) -> ConnectLink
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static,
{
    let (tx, rx) = mpsc::unbounded_channel::<Message>();
    let pending: Arc<Mutex<HashMap<String, oneshot::Sender<ApiResponse>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let bot_ids: Arc<RwLock<Vec<i64>>> = Arc::new(RwLock::new(Vec::new()));
    let last_pong_ms = Arc::new(std::sync::atomic::AtomicI64::new(now_ms()));

    let transport = Arc::new(Mutex::new(transport));
    let (read_half, write_half) = tokio::io::split(stream);

    {
        let transport = transport.clone();
        let pending = pending.clone();
        let bot_ids = bot_ids.clone();
        let last_pong_ms = last_pong_ms.clone();
        let tx_reply = tx.clone();
        tokio::spawn(async move {
            if let Err(err) = read_loop(
                read_half,
                transport,
                pending.clone(),
                bot_ids,
                sink,
                last_pong_ms,
                tx_reply,
            )
            .await
            {
                warn!(error = %err, "connect: read loop ended");
            }

            // 链路已断：清空在途 call，让调用方**立即**失败。
            //
            // 不清的话，这些 oneshot 的 Sender 只能随 Arc 释放才丢弃，
            // 调用方要干等满 call_timeout_secs（默认 30 秒）才知道失败。
            // Connect 侧的 forwardws::clear_link 一直是这么做的，两侧行为对齐。
            let dropped = {
                let mut guard = pending.lock().expect("pending mutex");
                let n = guard.len();
                guard.clear();
                n
            };
            if dropped > 0 {
                debug!(dropped, "connect: cleared in-flight calls on disconnect");
            }
        });
    }

    {
        let transport = transport.clone();
        tokio::spawn(async move {
            if let Err(err) = write_loop(write_half, transport, rx).await {
                warn!(error = %err, "connect: write loop ended");
            }
        });
    }

    ConnectLink {
        tx,
        pending,
        bot_ids,
        last_pong_ms,
    }
}

/// 读循环：解帧 → 解密 → 分发。
async fn read_loop<R>(
    mut reader: R,
    transport: Arc<Mutex<Transport>>,
    pending: Arc<Mutex<HashMap<String, oneshot::Sender<ApiResponse>>>>,
    bot_ids: Arc<RwLock<Vec<i64>>>,
    sink: EventSink,
    last_pong_ms: Arc<std::sync::atomic::AtomicI64>,
    tx_reply: mpsc::UnboundedSender<Message>,
) -> Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut buf: Vec<u8> = Vec::with_capacity(MAX_FRAME);
    let mut reassembler = nyanyabot_connect::fragment::Reassembler::new();

    loop {
        let mut chunk = [0u8; 8192];
        let n = reader.read(&mut chunk).await.context("connect: read")?;
        if n == 0 {
            debug!("connect: peer closed");
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..n]);

        // 一次读到多帧时全部消化掉
        while let Some((ciphertext, consumed)) =
            decode_frame(&buf).context("connect: decode frame")?
        {
            let plaintext = {
                let mut guard = transport.lock().expect("transport mutex");
                guard.open(ciphertext).context("connect: noise open")?
            };
            buf.drain(..consumed);

            let message = Message::decode(&plaintext).context("connect: decode message")?;

            // 分片先进重组器；未收齐则继续读
            let message = if let Message::Frag {
                msg_id,
                seq,
                total,
                data,
                ..
            } = message
            {
                match reassembler.push(&msg_id, seq, total, &data) {
                    Ok(Some(whole)) => whole,
                    Ok(None) => continue,
                    Err(err) => {
                        warn!(error = %err, "connect: bad fragment; dropped");
                        continue;
                    }
                }
            } else {
                message
            };

            dispatch_inbound(message, &pending, &bot_ids, &sink, &last_pong_ms, &tx_reply).await;
        }
    }
}

/// 分发一条入站消息。
async fn dispatch_inbound(
    message: Message,
    pending: &Arc<Mutex<HashMap<String, oneshot::Sender<ApiResponse>>>>,
    bot_ids: &Arc<RwLock<Vec<i64>>>,
    sink: &EventSink,
    last_pong_ms: &Arc<std::sync::atomic::AtomicI64>,
    tx_reply: &mpsc::UnboundedSender<Message>,
) {
    match message {
        Message::Reply {
            id,
            status,
            retcode,
            msg,
            data,
            ..
        } => {
            let waiter = pending.lock().expect("pending mutex").remove(&id);
            match waiter {
                Some(tx) => {
                    let resp = ApiResponse {
                        status,
                        retcode,
                        msg,
                        data,
                        ..Default::default()
                    };
                    // 接收端可能已超时放弃，忽略发送失败
                    let _ = tx.send(resp);
                }
                // 超时后迟到的回复，属于正常情况
                None => debug!(%id, "connect: reply for expired call id"),
            }
        }
        Message::Event { event, .. } => sink(event),
        Message::Control {
            op, bots, reason, ..
        } => match op {
            ControlOp::Hello => {
                let ids: Vec<i64> = bots
                    .unwrap_or_default()
                    .into_iter()
                    .map(|b: BotDescriptor| b.self_id)
                    .collect();
                debug!(count = ids.len(), "connect: received bot list");
                *bot_ids.write().await = ids;
            }
            ControlOp::Pong => {
                // 存活证据：更新时刻，供心跳判定
                last_pong_ms.store(now_ms(), std::sync::atomic::Ordering::Relaxed);
            }
            ControlOp::Ping => {
                // 对端探活，回一个 pong 证明自己活着。
                // 发送失败不影响这里——链路断了读循环自然结束。
                let _ = tx_reply.send(Message::Control {
                    v: PROTOCOL_VERSION,
                    id: None,
                    op: ControlOp::Pong,
                    bots: None,
                    reason: None,
                });
            }
            ControlOp::Rekey => {
                debug!("connect: rekey requested (handled by upper layer)");
            }
            ControlOp::Bye => {
                debug!(
                    reason = reason.as_deref().unwrap_or(""),
                    "connect: peer said bye"
                );
            }
        },
        Message::Call { .. } => {
            // 宿主不应该收到 call（方向单向），记录但不崩
            warn!("connect: unexpected inbound call on host side");
        }
        Message::Frag { .. } => {
            // 正常路径下 Frag 已在读循环里被重组器消化，不会走到这里；
            // 走到这里说明重组器返回了未收齐却放行，属实现错误。
            warn!("connect: unreassembled fragment reached dispatch (unexpected)");
        }
    }
}

/// 写循环：出站消息 → 加密 → 分帧 → 写流。
async fn write_loop<W>(
    mut writer: W,
    transport: Arc<Mutex<Transport>>,
    mut rx: mpsc::UnboundedReceiver<Message>,
) -> Result<()>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    while let Some(message) = rx.recv().await {
        // 超过 Noise 单帧上限的消息必须先分片，否则 seal 必然失败
        for piece in
            nyanyabot_connect::fragment::fragment(&message).context("connect: fragment message")?
        {
            let plaintext = piece.encode().context("connect: encode message")?;

            let frame = {
                let mut guard = transport.lock().expect("transport mutex");
                let ciphertext = guard.seal(&plaintext).context("connect: noise seal")?;
                encode_frame(&ciphertext).context("connect: encode frame")?
            };

            writer.write_all(&frame).await.context("connect: write")?;
            writer.flush().await.context("connect: flush")?;
        }
    }
    Ok(())
}

/// 在给定流上扮演 responder 完成握手。
///
/// 流程（协议文档 §2.2）：
/// 1. 读 8 字节明文 `key_id`
/// 2. 按 key_id 在 `peers` 表中查 `(对端公钥, PSK)`
/// 3. Noise `KKpsk0` responder：读 m1、写 m2
/// 4. 转 transport
///
/// 查不到 key_id 时必须**立即失败**，且对外统一报同一个错误，
/// 不泄露「该 key_id 是否存在」。
pub async fn accept_handshake<S>(
    stream: &mut S,
    local_private: &[u8],
    peers: &HashMap<[u8; KEY_ID_LEN], (Vec<u8>, Vec<u8>)>,
) -> Result<(Transport, [u8; KEY_ID_LEN])>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let mut key_id = [0u8; KEY_ID_LEN];
    stream
        .read_exact(&mut key_id)
        .await
        .context("connect: read key_id")?;

    let Some((remote_public, psk)) = peers.get(&key_id) else {
        bail!("connect: handshake rejected");
    };

    let mut handshake = Handshake::responder(local_private, remote_public, psk)?;

    // m1
    let mut len_buf = [0u8; 4];
    stream
        .read_exact(&mut len_buf)
        .await
        .context("connect: read m1 len")?;
    let m1_len = u32::from_be_bytes(len_buf) as usize;
    if m1_len > MAX_FRAME {
        bail!("connect: handshake message too large");
    }
    let mut m1 = vec![0u8; m1_len];
    stream
        .read_exact(&mut m1)
        .await
        .context("connect: read m1")?;
    handshake.read(&m1).context("connect: handshake read m1")?;

    // m2
    let m2 = handshake.write().context("connect: handshake write m2")?;
    stream
        .write_all(&(m2.len() as u32).to_be_bytes())
        .await
        .context("connect: write m2 len")?;
    stream.write_all(&m2).await.context("connect: write m2")?;
    stream.flush().await.context("connect: flush m2")?;

    let transport = handshake
        .into_transport()
        .context("connect: into transport")?;
    Ok((transport, key_id))
}

/// 生成请求 id。
///
/// 时间戳 + 进程内自增，足够避免碰撞，且不必为此引入 `uuid`。
/// 当前 Unix 毫秒。
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn request_id() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    static COUNTER: AtomicI64 = AtomicI64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{ts:x}-{n:x}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use nyanyabot_connect::crypto::generate_keypair;
    use nyanyabot_connect::protocol::{ControlOp as COp, Message as Msg, reply_ok};
    use serde_json::json;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn request_ids_are_unique() {
        let a = request_id();
        let b = request_id();
        assert_ne!(a, b, "consecutive request ids must differ");
    }

    /// 回归：链路断开时，在途 `call` 必须**立即**失败，而不是等满超时。
    ///
    /// 修复前 `pending` 只在 read_loop 里被持有，链断后没人清空，
    /// 调用方要干等 `call_timeout_secs`（默认 30 秒）才知道失败。
    #[tokio::test]
    async fn in_flight_call_fails_fast_on_disconnect() {
        use nyanyabot_connect::crypto::{Handshake, generate_keypair};

        let (host_priv, host_pub) = generate_keypair().expect("host");
        let (client_priv, client_pub) = generate_keypair().expect("client");
        let psk = [11u8; 32];
        let key_id = [3u8; 8];

        let mut peers: HashMap<[u8; KEY_ID_LEN], (Vec<u8>, Vec<u8>)> = HashMap::new();
        peers.insert(key_id, (client_pub, psk.to_vec()));

        let (host_stream, mut client_stream) = tokio::io::duplex(1 << 16);
        let sink: EventSink = Arc::new(|_| {});

        let host_task = tokio::spawn(async move {
            let mut stream = host_stream;
            let (transport, _) = accept_handshake(&mut stream, &host_priv, &peers)
                .await
                .expect("host handshake");
            spawn_link(transport, stream, sink)
        });

        // 客户端握手
        client_stream.write_all(&key_id).await.expect("key_id");
        let mut init = Handshake::initiator(&client_priv, &host_pub, &psk).expect("init");
        let m1 = init.write().expect("m1");
        client_stream
            .write_all(&(m1.len() as u32).to_be_bytes())
            .await
            .expect("m1 len");
        client_stream.write_all(&m1).await.expect("m1 body");
        let mut len_buf = [0u8; 4];
        client_stream
            .read_exact(&mut len_buf)
            .await
            .expect("m2 len");
        let mut m2 = vec![0u8; u32::from_be_bytes(len_buf) as usize];
        client_stream.read_exact(&mut m2).await.expect("m2");
        init.read(&m2).expect("read m2");
        let _ct = init.into_transport().expect("transport");

        let link = host_task.await.expect("host task");

        // 发起一个**永远不会有人回复**的调用，超时设得很大
        let call = tokio::spawn({
            let link = link.clone_for_test();
            async move {
                link.call(
                    10001,
                    "get_status",
                    serde_json::Value::Null,
                    std::time::Duration::from_secs(30),
                )
                .await
            }
        });

        // 给它一点时间真正把请求挂进 pending
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        // 断开对端
        drop(client_stream);

        // 关键断言：应在远小于 30 秒内返回错误
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), call)
            .await
            .expect("call should fail fast, not wait for the 30s timeout")
            .expect("task panicked");

        assert!(outcome.is_err(), "断链后在途调用必须失败");
    }

    #[tokio::test]
    async fn pong_updates_last_pong_and_ping_gets_reply() {
        use nyanyabot_connect::crypto::generate_keypair;
        use nyanyabot_connect::protocol::{ControlOp as COp, Message as Msg};

        let (host_priv, host_pub) = generate_keypair().expect("host");
        let (client_priv, client_pub) = generate_keypair().expect("client");
        let psk = [5u8; 32];
        let key_id = [7u8; 8];

        let mut peers: HashMap<[u8; KEY_ID_LEN], (Vec<u8>, Vec<u8>)> = HashMap::new();
        peers.insert(key_id, (client_pub, psk.to_vec()));

        let (host_stream, mut client_stream) = tokio::io::duplex(1 << 16);
        let sink: EventSink = Arc::new(|_| {});

        let host_task = tokio::spawn(async move {
            let mut stream = host_stream;
            let (transport, _kid) = accept_handshake(&mut stream, &host_priv, &peers)
                .await
                .expect("host handshake");
            spawn_link(transport, stream, sink)
        });

        // 客户端握手
        client_stream.write_all(&key_id).await.expect("key_id");
        let mut init =
            nyanyabot_connect::crypto::Handshake::initiator(&client_priv, &host_pub, &psk)
                .expect("init");
        let m1 = init.write().expect("m1");
        client_stream
            .write_all(&(m1.len() as u32).to_be_bytes())
            .await
            .expect("m1 len");
        client_stream.write_all(&m1).await.expect("m1 body");
        let mut len_buf = [0u8; 4];
        client_stream
            .read_exact(&mut len_buf)
            .await
            .expect("m2 len");
        let mut m2 = vec![0u8; u32::from_be_bytes(len_buf) as usize];
        client_stream.read_exact(&mut m2).await.expect("m2");
        init.read(&m2).expect("read m2");
        let mut ct = init.into_transport().expect("transport");

        let link = host_task.await.expect("host task");

        // 刚建链时应该"很久没收到 pong"是接近 0
        assert!(
            link.ms_since_last_pong() < 1000,
            "初始时刻应视为刚收到过 pong"
        );

        // 客户端主动推一个 Pong → 宿主记录时刻（这里只验证不 panic 且仍在阈值内）
        let pong = Msg::Control {
            v: 1,
            id: None,
            op: COp::Pong,
            bots: None,
            reason: None,
        };
        let pt = pong.encode().unwrap();
        let c = ct.seal(&pt).unwrap();
        let frame = crate::protocol::connect::frame::encode_frame(&c).unwrap();
        client_stream.write_all(&frame).await.expect("pong");
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert!(link.ms_since_last_pong() < 1000, "收到 pong 后应刷新");

        // 客户端发 Ping → 宿主应回 Pong
        let ping = Msg::Control {
            v: 1,
            id: None,
            op: COp::Ping,
            bots: None,
            reason: None,
        };
        let pt = ping.encode().unwrap();
        let c = ct.seal(&pt).unwrap();
        let frame = crate::protocol::connect::frame::encode_frame(&c).unwrap();
        client_stream.write_all(&frame).await.expect("ping");

        // 读回一帧，应是 Pong
        let mut len_buf = [0u8; 4];
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            client_stream.read_exact(&mut len_buf),
        )
        .await
        .expect("pong timeout")
        .expect("read len");
        let mut cipher = vec![0u8; u32::from_be_bytes(len_buf) as usize];
        client_stream
            .read_exact(&mut cipher)
            .await
            .expect("read body");
        let plain = ct.open(&cipher).expect("open");
        let reply = Msg::decode(&plain).expect("decode");
        match reply {
            Msg::Control { op, .. } => assert_eq!(op, COp::Pong, "收到 Ping 必须回 Pong"),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn key_id_len_matches_protocol() {
        // 与协议文档 §2.2 的 8 字节前导一致
        assert_eq!(KEY_ID_LEN, 8);
    }

    /// 端到端：完整握手 → 事件上报 → call/reply 往返。
    ///
    /// 用 `tokio::io::duplex` 代替真实网络：链路两端跑的是**和线上完全一样**的
    /// 握手与收发代码，只是字节走内存管道。
    #[tokio::test]
    async fn end_to_end_handshake_event_and_call() {
        let (host_priv, host_pub) = generate_keypair().expect("host keygen");
        let (client_priv, client_pub) = generate_keypair().expect("client keygen");
        let psk = [7u8; 32];
        let key_id = [1u8, 2, 3, 4, 5, 6, 7, 8];

        let mut peers: HashMap<[u8; KEY_ID_LEN], (Vec<u8>, Vec<u8>)> = HashMap::new();
        peers.insert(key_id, (client_pub.clone(), psk.to_vec()));

        let (host_stream, client_stream) = tokio::io::duplex(1 << 16);

        // 事件出口：宿主 sink 收到的事件塞进这个 channel 供断言
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<Value>();
        let sink: EventSink = Arc::new(move |v| {
            let _ = ev_tx.send(v);
        });

        // ---- 宿主侧：responder 握手后进入收发 ----
        let host_task = tokio::spawn(async move {
            let mut stream = host_stream;
            let (transport, kid) = accept_handshake(&mut stream, &host_priv, &peers)
                .await
                .expect("host handshake");
            assert_eq!(kid, key_id);
            spawn_link(transport, stream, sink)
        });

        // ---- 客户端侧：initiator 握手 ----
        let mut client = client_stream;
        client.write_all(&key_id).await.expect("write key_id");
        let mut init = Handshake::initiator(&client_priv, &host_pub, &psk).expect("initiator");

        let m1 = init.write().expect("m1");
        client
            .write_all(&(m1.len() as u32).to_be_bytes())
            .await
            .expect("m1 len");
        client.write_all(&m1).await.expect("m1 body");

        let mut len_buf = [0u8; 4];
        client.read_exact(&mut len_buf).await.expect("m2 len");
        let mut m2 = vec![0u8; u32::from_be_bytes(len_buf) as usize];
        client.read_exact(&mut m2).await.expect("m2 body");
        init.read(&m2).expect("read m2");

        let mut ct = init.into_transport().expect("client transport");
        let link = host_task.await.expect("host task");

        // ---- ① 客户端上报事件，宿主 sink 应收到 ----
        let ev = json!({
            "post_type": "message",
            "message_type": "group",
            "self_id": 10001,
            "group_id": 42,
            "user_id": 7,
            "raw_message": "[CQ:at,qq=10001] 你好",
            "real_seq": 3
        });
        let ev_msg = Msg::Event {
            v: 1,
            self_id: 10001,
            event: ev.clone(),
        };
        send_encrypted(&mut client, &mut ct, &ev_msg).await;

        let got = tokio::time::timeout(Duration::from_secs(3), ev_rx.recv())
            .await
            .expect("event timeout")
            .expect("event channel closed");
        assert_eq!(got["raw_message"], json!("[CQ:at,qq=10001] 你好"));
        assert_eq!(got["real_seq"], json!(3));

        // ---- ② 客户端后台循环：收到 call 就回 reply ----
        let client_task = tokio::spawn(async move {
            let mut buf: Vec<u8> = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                let n = client.read(&mut chunk).await.expect("client read");
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                while let Some((ctext, consumed)) =
                    crate::protocol::connect::frame::decode_frame(&buf).expect("decode")
                {
                    let pt = ct.open(ctext).expect("client open");
                    buf.drain(..consumed);
                    let msg = Msg::decode(&pt).expect("decode msg");
                    if let Msg::Call { id, action, .. } = msg {
                        let reply = reply_ok(id, json!({ "echo": action }));
                        let pt = reply.encode().expect("encode reply");
                        let c = ct.seal(&pt).expect("seal reply");
                        let frame =
                            crate::protocol::connect::frame::encode_frame(&c).expect("frame");
                        client.write_all(&frame).await.expect("write reply");
                        client.flush().await.expect("flush reply");
                    }
                }
            }
        });

        // ---- ③ 宿主发起 call，应拿到客户端回的 reply ----
        let resp = tokio::time::timeout(
            Duration::from_secs(3),
            link.call(
                10001,
                "send_group_msg",
                json!({"group_id": 42}),
                Duration::from_secs(2),
            ),
        )
        .await
        .expect("call outer timeout")
        .expect("call failed");

        assert_eq!(resp.status, "ok");
        assert_eq!(resp.data["echo"], json!("send_group_msg"));

        // ---- ④ 控制消息能发出去（ping） ----
        link.send_control(COp::Ping).expect("send ping");

        client_task.abort();
    }

    /// 用已建立的 transport 发一条加密消息（分帧）。
    async fn send_encrypted<S>(stream: &mut S, ct: &mut Transport, msg: &Msg)
    where
        S: tokio::io::AsyncWrite + Unpin,
    {
        let pt = msg.encode().expect("encode");
        let c = ct.seal(&pt).expect("seal");
        let frame = crate::protocol::connect::frame::encode_frame(&c).expect("frame");
        stream.write_all(&frame).await.expect("write");
        stream.flush().await.expect("flush");
    }

    #[tokio::test]
    async fn unknown_key_id_is_rejected_without_leaking() {
        let (host_priv, _host_pub) = generate_keypair().expect("host");
        let (_c_priv, c_pub) = generate_keypair().expect("client");

        let mut peers: HashMap<[u8; KEY_ID_LEN], (Vec<u8>, Vec<u8>)> = HashMap::new();
        peers.insert([9u8; KEY_ID_LEN], (c_pub, vec![1u8; 32]));

        let (mut host_stream, mut client_stream) = tokio::io::duplex(1024);

        // 客户端发一个不在白名单里的 key_id
        client_stream
            .write_all(&[0xAA; KEY_ID_LEN])
            .await
            .expect("write key_id");

        let err = match accept_handshake(&mut host_stream, &host_priv, &peers).await {
            Ok(_) => panic!("must reject unknown key_id"),
            Err(e) => e,
        };

        // 错误信息不得泄露「该 key_id 是否存在」
        let msg = err.to_string();
        assert!(msg.contains("handshake rejected"), "got: {msg}");
        assert!(!msg.contains("unknown"), "must not leak existence: {msg}");
    }
}
