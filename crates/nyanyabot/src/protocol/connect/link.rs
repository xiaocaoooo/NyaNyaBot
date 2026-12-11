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

    // ============================================================
    // dispatch_inbound：入站分发的纯状态机
    //
    // 手工搭齐它需要的四个共享句柄（pending / bot_ids / last_pong_ms /
    // tx_reply）加一个 sink，就能**不经任何 I/O** 覆盖全部七个分支。
    // 这里没有 sleep、没有计时器，因此与机器快慢无关。
    // ============================================================

    /// `dispatch_inbound` 的运行环境。
    struct Dispatch {
        pending: Arc<Mutex<HashMap<String, oneshot::Sender<ApiResponse>>>>,
        bot_ids: Arc<RwLock<Vec<i64>>>,
        events: Arc<Mutex<Vec<Value>>>,
        sink: EventSink,
        last_pong: Arc<AtomicI64>,
        tx_reply: mpsc::UnboundedSender<Message>,
        rx_reply: mpsc::UnboundedReceiver<Message>,
    }

    impl Dispatch {
        fn new() -> Self {
            let events: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
            let sink: EventSink = {
                let events = events.clone();
                Arc::new(move |v: Value| {
                    events.lock().expect("events mutex").push(v);
                })
            };
            let (tx_reply, rx_reply) = mpsc::unbounded_channel();
            Self {
                pending: Arc::new(Mutex::new(HashMap::new())),
                bot_ids: Arc::new(RwLock::new(Vec::new())),
                events,
                sink,
                // 刻意初始化成 0：这样「有没有被 Pong 刷新」是可观测的
                last_pong: Arc::new(AtomicI64::new(0)),
                tx_reply,
                rx_reply,
            }
        }

        /// 跑一次分发。
        async fn run(&mut self, message: Message) {
            dispatch_inbound(
                message,
                &self.pending,
                &self.bot_ids,
                &self.sink,
                &self.last_pong,
                &self.tx_reply,
            )
            .await;
        }

        /// 挂一个等待者，返回它的接收端。
        fn wait(&mut self, id: &str) -> oneshot::Receiver<ApiResponse> {
            let (tx, rx) = oneshot::channel();
            self.pending
                .lock()
                .expect("pending mutex")
                .insert(id.to_string(), tx);
            rx
        }

        fn pending_len(&self) -> usize {
            self.pending.lock().expect("pending mutex").len()
        }

        fn delivered(&self) -> Vec<Value> {
            self.events.lock().expect("events mutex").clone()
        }

        /// 断言出站通道上没有堆积任何消息。
        fn assert_nothing_sent(&mut self) {
            assert!(
                self.rx_reply.try_recv().is_err(),
                "这个分支不该往链路上写任何东西"
            );
        }
    }

    fn reply(id: &str, status: &str, retcode: i64, msg: &str, data: Value) -> Message {
        Message::Reply {
            v: PROTOCOL_VERSION,
            id: id.to_string(),
            status: status.to_string(),
            retcode,
            msg: msg.to_string(),
            data,
        }
    }

    fn control(op: ControlOp, bots: Option<Vec<BotDescriptor>>, reason: Option<&str>) -> Message {
        Message::Control {
            v: PROTOCOL_VERSION,
            id: None,
            op,
            bots,
            reason: reason.map(str::to_string),
        }
    }

    fn bot(self_id: i64) -> BotDescriptor {
        BotDescriptor {
            self_id,
            protocol: "onebot".to_string(),
            nickname: String::new(),
        }
    }

    #[tokio::test]
    async fn reply_wakes_exactly_the_matching_waiter() {
        let mut d = Dispatch::new();
        let hit = d.wait("r1");
        let _other = d.wait("r2");

        d.run(reply("r1", "ok", 0, "", json!({ "message_id": 7 })))
            .await;

        let resp = tokio::time::timeout(Duration::from_secs(1), hit)
            .await
            .expect("等待者必须被立即唤醒")
            .expect("发送端应成功送达");
        assert_eq!(resp.status, "ok");
        assert_eq!(resp.retcode, 0);
        assert_eq!(resp.data["message_id"], json!(7));

        // 契约：只摘走命中的那一个，别的等待者继续等在途
        assert_eq!(d.pending_len(), 1, "未命中的等待者不能被误清");
        assert!(
            d.pending.lock().expect("pending mutex").contains_key("r2"),
            "r2 必须还在表里"
        );
    }

    #[tokio::test]
    async fn reply_does_not_populate_echo_or_wording() {
        // 行为锁定：分发时是用 `..Default::default()` 造 ApiResponse 的，
        // 所以协议里的 `id` **不会**被回填进 `echo`。
        // 依赖 echo 做关联的插件在 Connect 链路上会拿到空串——这是现行语义，
        // 真要改得连 OneBot HTTP 侧一起对齐，不在单测里顺手改。
        let mut d = Dispatch::new();
        let rx = d.wait("r9");
        d.run(reply("r9", "ok", 0, "hello", Value::Null)).await;

        let resp = tokio::time::timeout(Duration::from_secs(1), rx)
            .await
            .expect("timeout")
            .expect("send failed");
        assert_eq!(resp.echo, "", "id 不回填 echo");
        assert_eq!(resp.wording, "", "Connect 的 reply 没有 wording 概念");
        assert_eq!(resp.msg, "hello");
        assert_eq!(resp.data, Value::Null, "缺 data 时是 Null 而不是空对象");
    }

    #[tokio::test]
    async fn business_failure_reply_is_not_a_transport_error() {
        // 业务失败也走 reply（status=failed + 负 retcode），调用方拿到的是 Ok(ApiResponse)，
        // 不是 Err —— 与 OneBot 侧的约定一致，插件只需看 status。
        let mut d = Dispatch::new();
        let rx = d.wait("rf");
        d.run(reply("rf", "failed", -400, "bad group_id", Value::Null))
            .await;

        let resp = tokio::time::timeout(Duration::from_secs(1), rx)
            .await
            .expect("timeout")
            .expect("failed 也必须正常唤醒等待者，不能变成 Err");
        assert_eq!(resp.status, "failed");
        assert_eq!(resp.retcode, -400);
        assert_eq!(resp.msg, "bad group_id");
        assert_eq!(d.pending_len(), 0);
    }

    #[tokio::test]
    async fn late_or_unknown_reply_is_dropped_silently() {
        let mut d = Dispatch::new();

        // ① 表里根本没有这个 id（例如 call 已超时摘走）
        d.run(reply("ghost", "ok", 0, "", json!({"late": true})))
            .await;
        assert_eq!(d.pending_len(), 0);
        assert!(d.delivered().is_empty(), "reply 不该进 sink");
        d.assert_nothing_sent();

        // ② 等待者已经放弃（接收端被 drop）：send 失败必须被忽略而不是 panic
        let abandoned = d.wait("gone");
        drop(abandoned);
        d.run(reply("gone", "ok", 0, "", Value::Null)).await;
        assert_eq!(d.pending_len(), 0, "命中的条目要被摘走，不能泄漏");
    }

    #[tokio::test]
    async fn event_is_handed_to_the_sink_verbatim() {
        let mut d = Dispatch::new();
        let event = json!({
            "post_type": "message",
            "message_type": "group",
            "self_id": 10001,
            "group_id": 42,
            "real_seq": "3"
        });
        d.run(Message::Event {
            v: PROTOCOL_VERSION,
            self_id: 555,
            event: event.clone(),
        })
        .await;

        let got = d.delivered();
        assert_eq!(got.len(), 1, "一条事件交付一次，不重复");
        assert_eq!(got[0], event, "事件必须原样交给 sink");
        // 契约：外层 self_id **不会**被注入到事件里。
        // 所以 Connect 侧必须把 self_id 写进事件本体，否则下游看到 0。
        assert_eq!(
            got[0].get("self_id").and_then(Value::as_i64),
            Some(10001),
            "sink 收到的是事件本体，外层 self_id=555 不参与"
        );
        assert_eq!(d.pending_len(), 0, "事件不该动在途表");
        d.assert_nothing_sent();
    }

    #[tokio::test]
    async fn hello_replaces_the_bot_list_and_keeps_order() {
        let mut d = Dispatch::new();

        // ① 带列表的 hello：顺序必须原样保留（实现没有排序）
        d.run(control(ControlOp::Hello, Some(vec![bot(2), bot(1)]), None))
            .await;
        assert_eq!(
            d.bot_ids.try_read().expect("bot_ids 可读").clone(),
            vec![2, 1],
            "bot 列表按对端给的顺序存，不排序"
        );

        // ② 再来一次 hello 是**整表替换**，不是追加：掉线的 bot 必须消失
        d.run(control(ControlOp::Hello, Some(vec![bot(9)]), None))
            .await;
        assert_eq!(
            d.bot_ids.try_read().expect("可读").clone(),
            vec![9],
            "hello 必须整表替换，否则下线的 bot 会永远挂在列表里"
        );

        // ③ bots 缺省 ⇒ 空表（而不是保留旧值）
        d.run(control(ControlOp::Hello, None, None)).await;
        assert!(
            d.bot_ids.try_read().expect("可读").is_empty(),
            "空 hello 应把表清空"
        );
        d.assert_nothing_sent();
    }

    #[tokio::test]
    async fn pong_refreshes_the_liveness_clock() {
        let mut d = Dispatch::new();
        // 初始 0 表示「很久没收到 pong」
        assert!(
            now_ms() - d.last_pong.load(Ordering::Relaxed) > 1_000,
            "初值 0 应当被视为早已超时"
        );

        d.run(control(ControlOp::Pong, None, None)).await;
        let after = d.last_pong.load(Ordering::Relaxed);
        assert!(after > 0, "Pong 必须写入时刻");
        assert!(
            now_ms() - after < 1_000,
            "Pong 之后应视为刚刚存活，实际差 {}ms",
            now_ms() - after
        );

        // 心跳判活看的是这个值，不是「ping 有没有发出去」
        let link_age = now_ms() - after;
        assert!(link_age >= 0, "时钟不能倒挂");
        d.assert_nothing_sent();
    }

    #[tokio::test]
    async fn ping_is_answered_with_a_bare_pong() {
        let mut d = Dispatch::new();
        d.run(control(ControlOp::Ping, None, Some("probe"))).await;

        let sent = tokio::time::timeout(Duration::from_secs(1), d.rx_reply.recv())
            .await
            .expect("收到 Ping 必须立刻回 Pong")
            .expect("出站通道不该被关闭");

        match sent {
            Message::Control {
                v,
                id,
                op,
                bots,
                reason,
            } => {
                assert_eq!(op, ControlOp::Pong, "回的是 Pong");
                assert_eq!(v, PROTOCOL_VERSION, "版本号要跟着出去");
                assert!(id.is_none(), "控制消息不带 id");
                assert!(bots.is_none(), "Pong 不该附带 bot 列表");
                assert!(
                    reason.is_none(),
                    "对方的 reason 不能被原样回传，实际：{reason:?}"
                );
            }
            other => panic!("只可能回 Control/Pong，实际：{other:?}"),
        }
        // Pong 回答不改变自己的存活判定
        assert_eq!(d.last_pong.load(Ordering::Relaxed), 0);
        assert!(d.delivered().is_empty());
    }

    #[tokio::test]
    async fn bye_and_rekey_have_no_side_effects_on_the_host_side() {
        let mut d = Dispatch::new();
        d.run(control(ControlOp::Hello, Some(vec![bot(5)]), None))
            .await;
        let pong_before = d.last_pong.load(Ordering::Relaxed);

        // Bye 只打日志：链路清理由读循环遇到 EOF/断链负责，不在这里
        d.run(control(ControlOp::Bye, None, Some("peer shutting down")))
            .await;
        // Rekey 由上层处理：这里必须什么都不做
        d.run(control(ControlOp::Rekey, None, None)).await;

        assert_eq!(
            d.bot_ids.try_read().expect("可读").clone(),
            vec![5],
            "Bye/Rekey 不得改动 bot 列表"
        );
        assert_eq!(
            d.last_pong.load(Ordering::Relaxed),
            pong_before,
            "Bye/Rekey 不得假装成心跳"
        );
        assert!(d.delivered().is_empty(), "控制消息不该进 sink");
        d.assert_nothing_sent();
        assert_eq!(d.pending_len(), 0);
    }

    #[tokio::test]
    async fn inbound_call_and_stray_fragment_are_ignored_without_breaking_the_link() {
        let mut d = Dispatch::new();
        let rx = d.wait("keep");

        // 方向是单向的：宿主收到 call 只能记日志，不能回应、也不能清空在途表
        d.run(Message::Call {
            v: PROTOCOL_VERSION,
            id: "evil".to_string(),
            self_id: 1,
            action: "send_group_msg".to_string(),
            params: json!({}),
        })
        .await;

        // 正常路径下 Frag 已被 read_loop 的重组器吃掉，漏到这里说明实现有问题：
        // 也只能丢弃，绝不能 panic 把整条读循环带崩
        d.run(Message::Frag {
            v: PROTOCOL_VERSION,
            msg_id: "m1".to_string(),
            seq: 0,
            total: 3,
            data: "AAAA".to_string(),
        })
        .await;

        assert!(d.delivered().is_empty(), "两者都不该进 sink");
        d.assert_nothing_sent();
        assert_eq!(d.pending_len(), 1, "在途 call 不能被误清");
        assert!(
            !d.pending.lock().expect("mutex").contains_key("evil"),
            "宿主不处理入站 call，更不能为它建等待者"
        );
        // 在途的 "keep" 仍可被正常唤醒，说明链路状态没被污染
        d.run(reply("keep", "ok", 0, "", Value::Null)).await;
        tokio::time::timeout(Duration::from_secs(1), rx)
            .await
            .expect("被污染后这条会超时")
            .expect("send failed");
    }

    // ============================================================
    // accept_handshake：握手状态机的非法输入序列
    //
    // 全部走 `tokio::io::duplex` 内存管道，不 bind 任何端口。
    // 每条都用 `timeout` 兜住：如果某个分支变成了「一直等更多字节」，
    // 测试会明确报「host 挂住」而不是自己也跟着挂。
    // ============================================================

    /// 一对已配对的密钥材料 + peers 表。
    struct Keys {
        host_priv: Vec<u8>,
        host_pub: Vec<u8>,
        client_priv: Vec<u8>,
        client_pub: Vec<u8>,
        psk: Vec<u8>,
        key_id: [u8; KEY_ID_LEN],
    }

    impl Keys {
        fn new(psk_byte: u8, key_id_byte: u8) -> Self {
            let (host_priv, host_pub) = generate_keypair().expect("host keygen");
            let (client_priv, client_pub) = generate_keypair().expect("client keygen");
            Self {
                host_priv,
                host_pub,
                client_priv,
                client_pub,
                psk: vec![psk_byte; 32],
                key_id: [key_id_byte; KEY_ID_LEN],
            }
        }

        /// 宿主认可的 peers 表。
        fn peers(&self) -> HashMap<[u8; KEY_ID_LEN], (Vec<u8>, Vec<u8>)> {
            let mut peers = HashMap::new();
            peers.insert(self.key_id, (self.client_pub.clone(), self.psk.clone()));
            peers
        }

        /// 客户端算出的合法 m1。
        fn initiator(&self) -> Handshake {
            Handshake::initiator(&self.client_priv, &self.host_pub, &self.psk).expect("initiator")
        }
    }

    /// 跑一次宿主侧握手，保证不会挂死。
    async fn host_handshake(
        stream: &mut tokio::io::DuplexStream,
        keys: &Keys,
    ) -> Result<(Transport, [u8; KEY_ID_LEN])> {
        let peers = keys.peers();
        tokio::time::timeout(
            Duration::from_secs(2),
            accept_handshake(stream, &keys.host_priv, &peers),
        )
        .await
        .expect("host 握手不该挂住（多半是在等永远不会来的字节）")
    }

    /// 同 `host_handshake`，但把成功值抹成 `()`。
    ///
    /// 必要性：`Transport` 没有实现 `Debug`，而 `Result::expect_err` 要求
    /// `T: Debug`，所以失败用例必须走这个「不可 Debug 也能量化失败」的入口。
    async fn host_handshake_unit(stream: &mut tokio::io::DuplexStream, keys: &Keys) -> Result<()> {
        host_handshake(stream, keys).await.map(|_| ())
    }

    /// 客户端按协议写：key_id(8) + u32BE 长度 + m1。
    async fn send_handshake_msg(
        stream: &mut tokio::io::DuplexStream,
        key_id: &[u8; KEY_ID_LEN],
        m1: &[u8],
    ) {
        stream.write_all(key_id).await.expect("key_id");
        stream
            .write_all(&(m1.len() as u32).to_be_bytes())
            .await
            .expect("m1 len");
        stream.write_all(m1).await.expect("m1 body");
        stream.flush().await.expect("flush");
    }

    #[tokio::test]
    async fn truncated_key_id_fails_before_any_crypto_work() {
        let keys = Keys::new(1, 10);
        let (mut host, mut client) = tokio::io::duplex(1 << 12);

        // 只发 7 字节（少一字节）就关闭：read_exact 必须失败
        client
            .write_all(&keys.key_id[..KEY_ID_LEN - 1])
            .await
            .expect("partial key_id");
        drop(client);

        let err = host_handshake_unit(&mut host, &keys)
            .await
            .expect_err("key_id 读不满必须失败");
        assert!(
            err.to_string().contains("read key_id"),
            "应报读 key_id 失败，实际：{err}"
        );
    }

    #[tokio::test]
    async fn immediate_eof_fails_the_same_way() {
        let keys = Keys::new(2, 11);
        let (mut host, client) = tokio::io::duplex(1 << 12);
        drop(client);

        let err = host_handshake_unit(&mut host, &keys)
            .await
            .expect_err("对端立刻断开必须失败");
        assert!(err.to_string().contains("read key_id"), "实际：{err}");
    }

    #[tokio::test]
    async fn unknown_key_ids_all_fail_with_an_identical_message() {
        // 防枚举（安全属性）：任意未知 key_id 的错误必须**逐字节相同**，
        // 且不得包含 key_id 本身，否则攻击者可以用错误差异枚举已配对的端点。
        let keys = Keys::new(3, 12);
        let mut messages: Vec<String> = Vec::new();

        for probe in [
            [0xAAu8; KEY_ID_LEN],
            [0x00u8; KEY_ID_LEN],
            [7u8; KEY_ID_LEN],
        ] {
            let (mut host, mut client) = tokio::io::duplex(1 << 12);
            client.write_all(&probe).await.expect("probe key_id");
            let err = host_handshake_unit(&mut host, &keys)
                .await
                .expect_err("未知 key_id 必须被拒");
            let msg = err.to_string();
            assert!(
                msg.contains("handshake rejected"),
                "应走统一拒绝分支，实际：{msg}"
            );
            for leak in ["unknown", "not found", "no such", "exists"] {
                assert!(
                    !msg.to_lowercase().contains(leak),
                    "错误信息不得暗示「是否存在」（{leak}）：{msg}"
                );
            }
            // 不得把探测用的 key_id 回显出来
            let echoed: String = probe.iter().map(|b| format!("{b:02x}")).collect();
            assert!(!msg.contains(&echoed), "不得回显 key_id：{msg}");
            messages.push(msg);
        }

        assert!(
            messages.windows(2).all(|w| w[0] == w[1]),
            "所有未知 key_id 必须给出完全相同的错误，实际：{messages:?}"
        );
    }

    #[tokio::test]
    async fn oversized_m1_length_is_refused_before_reading_the_body() {
        let keys = Keys::new(4, 13);
        // 造一个「声明长度超大」的帧：只写前缀，故意不写正文
        let (mut host2, mut client2) = tokio::io::duplex(1 << 20);
        client2.write_all(&keys.key_id).await.expect("key_id");
        let huge = (MAX_FRAME as u32 + 1).to_be_bytes();
        client2.write_all(&huge).await.expect("huge len");
        // 故意不写正文：如果长度检查失效，这里会变成读正文而卡住
        let err = host_handshake_unit(&mut host2, &keys)
            .await
            .expect_err("超大长度必须被拒");
        assert!(
            err.to_string().contains("too large"),
            "应报长度超限，实际：{err}"
        );

        // 边界是**开区间**：恰好等于 MAX_FRAME 不算超限，会继续去读正文
        let (mut host3, mut client3) = tokio::io::duplex(MAX_FRAME + 64);
        client3.write_all(&keys.key_id).await.expect("key_id");
        client3
            .write_all(&(MAX_FRAME as u32).to_be_bytes())
            .await
            .expect("max len");
        drop(client3); // 正文永不补齐 → 走读失败分支
        let err = host_handshake_unit(&mut host3, &keys)
            .await
            .expect_err("正文缺失必须失败");
        assert!(
            err.to_string().contains("read m1") && !err.to_string().contains("too large"),
            "MAX_FRAME 本身不该被判成超限，实际：{err}"
        );
    }

    #[tokio::test]
    async fn truncated_m1_body_is_a_read_failure() {
        let keys = Keys::new(5, 14);
        let mut init = keys.initiator();
        let m1 = init.write().expect("m1");

        let (mut host, mut client) = tokio::io::duplex(1 << 16);
        client.write_all(&keys.key_id).await.expect("key_id");
        client
            .write_all(&(m1.len() as u32).to_be_bytes())
            .await
            .expect("len");
        // 只给一半正文再断开
        client
            .write_all(&m1[..m1.len() / 2])
            .await
            .expect("half m1");
        drop(client);

        let err = host_handshake_unit(&mut host, &keys)
            .await
            .expect_err("m1 不完整必须失败");
        assert!(err.to_string().contains("read m1"), "实际：{err}");
    }

    #[tokio::test]
    async fn zero_length_m1_does_not_panic() {
        let keys = Keys::new(6, 15);
        let (mut host, mut client) = tokio::io::duplex(1 << 12);
        send_handshake_msg(&mut client, &keys.key_id, b"").await;

        let err = host_handshake_unit(&mut host, &keys)
            .await
            .expect_err("空 m1 不可能是合法握手");
        // 关键是「明确失败」而不是 panic / 挂住；具体落在 noise 的 read 上
        let msg = err.to_string();
        assert!(msg.contains("read m1"), "空 m1 应被握手层拒绝，实际：{msg}");
    }

    #[tokio::test]
    async fn garbage_m1_is_rejected_by_the_noise_layer() {
        let keys = Keys::new(7, 16);
        let (mut host, mut client) = tokio::io::duplex(1 << 12);
        // 长度合法（KKpsk0 的 m1 = 32 字节 ephemeral 公钥 + tag），内容是随机字节
        send_handshake_msg(&mut client, &keys.key_id, &[0xEEu8; 48]).await;

        let err = host_handshake_unit(&mut host, &keys)
            .await
            .expect_err("垃圾 m1 必须失败");
        assert!(err.to_string().contains("read m1"), "实际：{err}");
    }

    #[tokio::test]
    async fn psk_mismatch_yields_no_transport() {
        // key_id 命中 peers 表，但客户端用了**另一把 PSK**：
        // 必须失败，绝不能因为 key_id 对得上就放行一个解不开的链路。
        let keys = Keys::new(8, 17);
        let wrong = vec![9u8; 32];
        let mut init = Handshake::initiator(&keys.client_priv, &keys.host_pub, &wrong)
            .expect("initiator with wrong psk");
        let m1 = init.write().expect("m1");

        let (mut host, mut client) = tokio::io::duplex(1 << 16);
        send_handshake_msg(&mut client, &keys.key_id, &m1).await;

        let err = host_handshake_unit(&mut host, &keys)
            .await
            .expect_err("PSK 不匹配必须失败");
        assert!(err.to_string().contains("read m1"), "实际：{err}");
    }

    #[tokio::test]
    async fn wrong_client_static_key_is_rejected() {
        // peers 里登记的是 client_pub，但客户端用的是**另一对密钥**（PSK 正确）。
        // KK 模式下 responder 已预置对端静态公钥，m1 解不开就该失败。
        let keys = Keys::new(9, 18);
        let (other_priv, _other_pub) = generate_keypair().expect("other");
        let mut init =
            Handshake::initiator(&other_priv, &keys.host_pub, &keys.psk).expect("initiator");
        let m1 = init.write().expect("m1");

        let (mut host, mut client) = tokio::io::duplex(1 << 16);
        send_handshake_msg(&mut client, &keys.key_id, &m1).await;

        let err = host_handshake_unit(&mut host, &keys)
            .await
            .expect_err("未登记的静态公钥必须失败");
        assert!(err.to_string().contains("read m1"), "实际：{err}");
    }

    #[tokio::test]
    async fn m2_is_framed_with_a_big_endian_length_prefix() {
        // 协议 §2.2：握手消息也用 u32 大端长度前缀。
        // 对端（Connect）是按这个规则切帧的，写错字节序就是互不兼容。
        let keys = Keys::new(10, 19);
        let mut init = keys.initiator();
        let m1 = init.write().expect("m1");

        let (mut host, mut client) = tokio::io::duplex(1 << 16);
        send_handshake_msg(&mut client, &keys.key_id, &m1).await;

        let (mut transport, returned_key_id) = host_handshake(&mut host, &keys)
            .await
            .expect("合法握手应成功");
        assert_eq!(returned_key_id, keys.key_id, "必须把对端的 key_id 原样交回");

        let mut len_buf = [0u8; 4];
        client.read_exact(&mut len_buf).await.expect("read m2 len");
        let declared = u32::from_be_bytes(len_buf) as usize;
        assert!(declared > 0, "m2 不该是空帧");

        let mut m2 = vec![0u8; declared];
        client.read_exact(&mut m2).await.expect("read m2 body");

        // 大端序专项：几十字节的长度在大端下是 00 00 00 XX，
        // 小端则是 XX 00 00 00 —— 首字节是否为 0 能一票定音。
        assert_eq!(
            len_buf,
            (declared as u32).to_be_bytes(),
            "长度前缀必须是大端"
        );
        // m2 的具体尺寸由 KKpsk0 的图案决定，会随实现微调，所以这里不硬编码字节数，
        // 只钉两件不随版本漂移的事：长度落在合法帧内、且大端写法的最高字节必为 0
        // （m2 远小于 16MiB；若写成小端，最高字节会是 0x30/0x50 这类值）。
        assert!(
            declared > 0 && declared < MAX_FRAME,
            "m2 长度必须落在合法帧区间内：{declared}"
        );
        assert_eq!(
            (len_buf[0], len_buf[1], len_buf[2]),
            (0u8, 0u8, 0u8),
            "大端前缀：m2 只有几十字节，高三个字节必须全 0"
        );

        // 客户端吃掉 m2 之后，两侧就能真的收发（证明 into_transport 时机正确）
        init.read(&m2).expect("client read m2");
        let mut client_transport = init.into_transport().expect("client transport");
        let payload = br#"{"kind":"control","v":1,"op":"pong"}"#;
        let sealed = client_transport.seal(payload).expect("client seal");
        let opened = transport
            .open(&sealed)
            .expect("宿主必须能用刚建立的 transport 解开");
        assert_eq!(opened, payload, "握手后的 transport 必须立即可用");
    }

    // ============================================================
    // read_loop：解帧 → 解密 → 重组 → 分发
    //
    // 喂给它的是**对端会发的真实字节**（用配对的 Transport seal 后再 encode_frame），
    // 走 `&[u8]`（tokio 给它实现了 AsyncRead）或 `tokio::io::duplex`，
    // 因此不需要任何 socket。EOF 时 read_loop 自然返回。
    // ============================================================

    /// 纯内存完成一次 KKpsk0 双向握手，拿到配对的两侧 transport。
    ///
    /// 握手本身不需要 I/O（`Handshake` 的 read/write 只吃字节切片），
    /// 所以这里能直接得到一对**nonce 已对齐**的 transport 用于喂帧。
    fn paired_transports(keys: &Keys) -> (Transport, Transport) {
        let mut responder =
            Handshake::responder(&keys.host_priv, &keys.client_pub, &keys.psk).expect("responder");
        let mut initiator = keys.initiator();
        let m1 = initiator.write().expect("m1");
        responder.read(&m1).expect("responder read m1");
        let m2 = responder.write().expect("m2");
        initiator.read(&m2).expect("initiator read m2");
        (
            responder.into_transport().expect("host transport"),
            initiator.into_transport().expect("client transport"),
        )
    }

    /// 按 write_loop 的规则把若干消息变成链路上的字节：分片 → seal → 分帧。
    fn seal_frames(client: &mut Transport, messages: &[Message]) -> Vec<u8> {
        let mut out = Vec::new();
        for msg in messages {
            for piece in nyanyabot_connect::fragment::fragment(msg).expect("fragment") {
                let plaintext = piece.encode().expect("encode piece");
                let ciphertext = client.seal(&plaintext).expect("seal");
                out.extend(encode_frame(&ciphertext).expect("encode frame"));
            }
        }
        out
    }

    fn event_msg(blob: &str) -> Message {
        Message::Event {
            v: PROTOCOL_VERSION,
            self_id: 10001,
            event: json!({ "post_type": "message", "blob": blob }),
        }
    }

    impl Dispatch {
        /// 在 `&[u8]` 上跑一次 read_loop，直到 EOF。
        async fn read_from_bytes(&mut self, bytes: &[u8], host: Transport) -> Result<()> {
            let pending = self.pending.clone();
            let bot_ids = self.bot_ids.clone();
            let sink = self.sink.clone();
            let last = self.last_pong.clone();
            let tx = self.tx_reply.clone();
            read_loop(
                bytes,
                Arc::new(Mutex::new(host)),
                pending,
                bot_ids,
                sink,
                last,
                tx,
            )
            .await
        }
    }

    #[tokio::test]
    async fn clean_eof_is_not_an_error() {
        // 对端正常关闭 = 读满 0 字节 = Ok(())。
        // 若这里报 Err，宿主日志里会每次重连都刷一条 warn，掩盖真故障。
        let keys = Keys::new(20, 30);
        let (host, _client) = paired_transports(&keys);
        let mut d = Dispatch::new();
        d.read_from_bytes(&[], host).await.expect("空流应正常收尾");
        assert!(d.delivered().is_empty());
        d.assert_nothing_sent();
    }

    #[tokio::test]
    async fn digests_several_frames_arriving_in_one_read() {
        // 一次 read 拿到 3 帧：内层 `while let Some(..)` 必须全消化掉，
        // 只处理第一帧会让后面两帧永远压在 buf 里。
        let keys = Keys::new(21, 31);
        let (host, mut client) = paired_transports(&keys);
        let msgs = vec![event_msg("a"), event_msg("b"), event_msg("c")];
        let bytes = seal_frames(&mut client, &msgs);

        let mut d = Dispatch::new();
        d.read_from_bytes(&bytes, host).await.expect("read loop");

        let got = d.delivered();
        assert_eq!(got.len(), 3, "三帧必须一次读循环全部交付");
        assert_eq!(
            got.iter()
                .map(|v| v["blob"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["a", "b", "c"],
            "顺序不能乱：下游按 real_seq 去重与排序都依赖到达序"
        );
    }

    #[tokio::test]
    async fn frame_split_across_many_reads_is_still_delivered() {
        // 用 16 字节的 duplex 强制「一帧被拆成很多次 read」：
        // 半帧必须是「等更多字节」，不能当成解帧错误把链路打断。
        let keys = Keys::new(22, 32);
        let (host, mut client) = paired_transports(&keys);
        let msgs = vec![event_msg("one"), event_msg("two")];
        let bytes = seal_frames(&mut client, &msgs);

        let (mut writer, reader) = tokio::io::duplex(16);
        // 先把共享句柄克隆出来（克隆完就不再借用 d），再把所有权交给读任务
        let d = Dispatch::new();
        let pending = d.pending.clone();
        let bot_ids = d.bot_ids.clone();
        let sink = d.sink.clone();
        let last = d.last_pong.clone();
        let tx = d.tx_reply.clone();
        let task = tokio::spawn(read_loop(
            reader,
            Arc::new(Mutex::new(host)),
            pending,
            bot_ids,
            sink,
            last,
            tx,
        ));

        for chunk in bytes.chunks(7) {
            writer.write_all(chunk).await.expect("chunk write");
            writer.flush().await.expect("chunk flush");
        }
        drop(writer); // EOF

        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("read_loop 挂住了")
            .expect("task panicked")
            .expect("零散字节不该是错误");

        let got = d.delivered();
        assert_eq!(got.len(), 2, "分片到达也要完整交付");
        assert_eq!(got[0]["blob"], json!("one"));
        assert_eq!(got[1]["blob"], json!("two"));
    }

    #[tokio::test]
    async fn reassembles_a_fragmented_message_into_exactly_one_event() {
        // 大消息在 write 侧被切成 N 个 Frag，读侧必须拼回**一条**事件：
        // 既不能漏片（少交付），也不能把半成品交给 sink（下游会看到截断消息）。
        let keys = Keys::new(23, 33);
        let (host, mut client) = paired_transports(&keys);
        let blob = "x".repeat(200_000);
        let big = event_msg(&blob);

        let frags = nyanyabot_connect::fragment::fragment(&big).expect("fragment");
        assert!(frags.len() > 1, "这条消息必须真的被分片");
        let bytes = seal_frames(&mut client, &frags);

        let mut d = Dispatch::new();
        d.read_from_bytes(&bytes, host).await.expect("read loop");

        let got = d.delivered();
        assert_eq!(got.len(), 1, "N 个分片只能还原成 1 条事件");
        assert_eq!(got[0]["blob"].as_str().expect("blob").len(), blob.len());
        assert_eq!(got[0], big_event(&big), "还原结果必须与原消息逐字节相同");
    }

    /// 取出一条 Event 消息里 sink 实际会收到的那部分（事件本体）。
    fn big_event(msg: &Message) -> Value {
        match msg {
            Message::Event { event, .. } => event.clone(),
            other => panic!("测试里只该传 Event，实际：{other:?}"),
        }
    }

    #[tokio::test]
    async fn incomplete_fragments_never_reach_the_sink() {
        // 只送前 N-1 片：必须**什么都不交付**，而不是把残缺消息发下去。
        let keys = Keys::new(24, 34);
        let (host, mut client) = paired_transports(&keys);
        let big = event_msg(&"y".repeat(200_000));
        let mut frags = nyanyabot_connect::fragment::fragment(&big).expect("fragment");
        assert!(frags.len() >= 2);
        let last = frags.len() - 1;
        frags.remove(last); // 故意丢掉最后一片

        let bytes = seal_frames(&mut client, &frags);
        let mut d = Dispatch::new();
        d.read_from_bytes(&bytes, host)
            .await
            .expect("没收齐不是错误，只是还没到");
        assert!(
            d.delivered().is_empty(),
            "残缺消息绝不能进 sink，否则下游会记录一条被截断的消息"
        );
    }

    #[tokio::test]
    async fn duplicated_fragments_are_idempotent() {
        // 每片发两遍：重组必须幂等，仍然只出 1 条事件。
        let keys = Keys::new(25, 35);
        let (host, mut client) = paired_transports(&keys);
        let big = event_msg(&"z".repeat(200_000));
        let frags = nyanyabot_connect::fragment::fragment(&big).expect("fragment");

        let mut both: Vec<Message> = Vec::new();
        for f in &frags {
            both.push(f.clone());
            both.push(f.clone());
        }
        let bytes = seal_frames(&mut client, &both);

        let mut d = Dispatch::new();
        d.read_from_bytes(&bytes, host).await.expect("read loop");
        let got = d.delivered();
        assert_eq!(got.len(), 1, "重复分片不得让事件交付两次");
        assert_eq!(got[0]["blob"].as_str().expect("blob").len(), 200_000);
    }

    #[tokio::test]
    async fn protocol_violating_fragments_are_dropped_and_the_loop_survives() {
        // 三类协议级畸形：seq 越界、total 为 0、data 不是合法 base64。
        // 它们走 `Err` 分支（warn + continue），链路必须活着。
        let keys = Keys::new(26, 36);
        let (host, mut client) = paired_transports(&keys);
        let bad = vec![
            Message::Frag {
                v: PROTOCOL_VERSION,
                msg_id: "m-seq".to_string(),
                seq: 5,
                total: 2,
                data: "AAAA".to_string(),
            },
            Message::Frag {
                v: PROTOCOL_VERSION,
                msg_id: "m-zero".to_string(),
                seq: 0,
                total: 0,
                data: "AAAA".to_string(),
            },
            Message::Frag {
                v: PROTOCOL_VERSION,
                msg_id: "m-b64".to_string(),
                seq: 0,
                total: 1,
                data: "这不是 base64!!!".to_string(),
            },
            // 畸形之后紧跟一条正常事件：能交付就证明读循环没被打断
            event_msg("alive"),
        ];
        let bytes = seal_frames(&mut client, &bad);

        let mut d = Dispatch::new();
        d.read_from_bytes(&bytes, host)
            .await
            .expect("坏分片只该被丢弃，不该结束读循环");

        let got = d.delivered();
        assert_eq!(got.len(), 1, "只有那条正常事件该被交付");
        assert_eq!(
            got[0]["blob"],
            json!("alive"),
            "读循环必须在坏分片后继续工作"
        );
    }

    #[tokio::test]
    async fn fragment_with_conflicting_total_discards_the_whole_message() {
        // 同一 msg_id 上报两个不同的 total：重组器会整条丢弃（Ok(None) 分支），
        // 既不能拼出错误内容，也不能 panic。
        let keys = Keys::new(27, 37);
        let (host, mut client) = paired_transports(&keys);
        let frags = vec![
            Message::Frag {
                v: PROTOCOL_VERSION,
                msg_id: "conflict".to_string(),
                seq: 0,
                total: 3,
                data: "AAAA".to_string(),
            },
            Message::Frag {
                v: PROTOCOL_VERSION,
                msg_id: "conflict".to_string(),
                seq: 1,
                total: 2,
                data: "AAAA".to_string(),
            },
            event_msg("after"),
        ];
        let bytes = seal_frames(&mut client, &frags);

        let mut d = Dispatch::new();
        d.read_from_bytes(&bytes, host).await.expect("read loop");
        let got = d.delivered();
        assert_eq!(got.len(), 1, "冲突的那条必须整条丢掉");
        assert_eq!(got[0]["blob"], json!("after"));
    }

    #[tokio::test]
    async fn undersized_frame_length_is_a_framing_error() {
        // 声明长度小于 AEAD tag（16）：这不是「还没收完」而是对端实现有问题，
        // read_loop 必须把它当错误抛出去（返回 Err），让上层重连。
        let keys = Keys::new(28, 38);
        let (host, _client) = paired_transports(&keys);
        let mut d = Dispatch::new();

        let err = d
            .read_from_bytes(&[0x00, 0x00, 0x00, 0x04, 1, 2, 3, 4], host)
            .await
            .expect_err("非法帧长必须报错");
        assert!(
            err.to_string().contains("decode frame"),
            "应报解帧失败，实际：{err}"
        );
    }

    #[tokio::test]
    async fn tampered_ciphertext_fails_authentication_and_stops_the_link() {
        // 篡改一个密文字节：AEAD 必须解开失败 → read_loop 返回 Err。
        // 这是「不能静默忽略损坏帧」的关键：静默会让攻击者用大量坏帧把链路变成黑洞。
        let keys = Keys::new(29, 39);
        let (host, mut client) = paired_transports(&keys);
        let mut bytes = seal_frames(&mut client, &[event_msg("payload")]);
        assert!(bytes.len() > 16 + 4);
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF; // 改最后一个字节（在 tag 里）

        let mut d = Dispatch::new();
        let err = d
            .read_from_bytes(&bytes, host)
            .await
            .expect_err("tag 不匹配必须失败");
        assert!(
            err.to_string().contains("noise open"),
            "应报解密失败，实际：{err}"
        );
        assert!(d.delivered().is_empty(), "解不开的帧绝不能进 sink");
    }

    #[tokio::test]
    async fn control_and_event_frames_interleave_through_the_real_read_path() {
        // 把 Hello / Event / Ping / Pong 混在同一股字节流里过真实读路径，
        // 验证四类分支在同一条链路上互不干扰。
        let keys = Keys::new(30, 40);
        let (host, mut client) = paired_transports(&keys);
        let msgs = vec![
            control(ControlOp::Hello, Some(vec![bot(11), bot(22)]), None),
            event_msg("mid"),
            control(ControlOp::Ping, None, None),
            control(ControlOp::Pong, None, None),
        ];
        let bytes = seal_frames(&mut client, &msgs);

        let mut d = Dispatch::new();
        d.read_from_bytes(&bytes, host).await.expect("read loop");

        assert_eq!(
            d.bot_ids.try_read().expect("可读").clone(),
            vec![11, 22],
            "Hello 要更新 bot 列表"
        );
        let got = d.delivered();
        assert_eq!(got.len(), 1, "只有 Event 那帧该进 sink");
        assert_eq!(got[0]["blob"], json!("mid"));
        assert!(
            d.last_pong.load(Ordering::Relaxed) > 0,
            "收到 Pong 必须刷新存活时钟"
        );
        // Ping 换来一个 Pong 出站
        let sent = tokio::time::timeout(Duration::from_secs(1), d.rx_reply.recv())
            .await
            .expect("应回一个 Pong")
            .expect("通道未关");
        assert!(
            matches!(
                sent,
                Message::Control {
                    op: ControlOp::Pong,
                    ..
                }
            ),
            "实际：{sent:?}"
        );
    }
}
