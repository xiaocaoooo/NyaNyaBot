//! Connect 的 WSS 监听与 WebSocket 字节流适配。
//!
//! # 为什么需要适配器
//!
//! [`super::link`] 的握手与收发逻辑写在 `AsyncRead + AsyncWrite` 之上（这样测试
//! 可以用 `tokio::io::duplex` 直接驱动，不依赖网络）。但 axum 给的是
//! `WebSocket`（`Stream<Message>` + `Sink<Message>`）。
//!
//! [`WsByteStream`] 把后者桥接成前者。
//!
//! # 简化取舍
//!
//! 每次 `poll_write` 把整个缓冲区作为一个 Binary 帧发出，并报告「全部写入」。
//! 这依赖调用方以「一次 `write_all` = 一个完整帧」的方式使用 —— [`super::link`]
//! 正是如此。协议本身有长度前缀，所以即便将来改成多次写也能恢复。
//!
//! # TLS
//!
//! 本模块只提供明文 WS。TLS 由反向代理终止（部署里已有 Caddy，
//! 见 `docker-compose.yaml` 的 `caddy-net`）。Noise 已经加密全部内容，
//! TLS 在这套架构里是额外的纵深防御，不是唯一防线。

use std::collections::HashMap;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow};
use axum::Router;
use axum::extract::State;
use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tracing::{info, warn};

use super::link::{ConnectLink, KEY_ID_LEN, accept_handshake, spawn_link};
use super::{ConnectSettings, frame};
use crate::protocol::EventSink;

/// 把 axum 的 `WebSocket` 桥接成 `AsyncRead + AsyncWrite`。
///
/// 读：缓存收到的 Binary 帧载荷，够多少给多少。
/// 写：每次把整个缓冲作为一个 Binary 帧发出。
pub struct WsByteStream {
    socket: WebSocket,
    /// 已收到但尚未被读走的字节。
    pending: Vec<u8>,
    /// 待写出的字节（一次 `poll_write` 直接发完，所以通常为空）。
    write_buf: Vec<u8>,
    /// 对端已关闭。
    closed: bool,
}

impl WsByteStream {
    pub fn new(socket: WebSocket) -> Self {
        Self {
            socket,
            pending: Vec::new(),
            write_buf: Vec::new(),
            closed: false,
        }
    }
}

impl AsyncRead for WsByteStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        // 先吐缓冲区里的
        if !self.pending.is_empty() {
            let n = self.pending.len().min(buf.remaining());
            let (head, tail) = self.pending.split_at(n);
            buf.put_slice(head);
            self.pending = tail.to_vec();
            return Poll::Ready(Ok(()));
        }
        if self.closed {
            return Poll::Ready(Ok(())); // EOF
        }

        // 再从 socket 取
        loop {
            match self.socket.poll_next_unpin(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => {
                    self.closed = true;
                    return Poll::Ready(Ok(()));
                }
                Poll::Ready(Some(Err(e))) => {
                    return Poll::Ready(Err(io::Error::other(e.to_string())));
                }
                Poll::Ready(Some(Ok(msg))) => match msg {
                    WsMessage::Binary(data) => {
                        if data.is_empty() {
                            continue; // 空帧忽略
                        }
                        let n = data.len().min(buf.remaining());
                        let (head, tail) = data.split_at(n);
                        buf.put_slice(head);
                        self.pending = tail.to_vec();
                        return Poll::Ready(Ok(()));
                    }
                    WsMessage::Close(_) => {
                        self.closed = true;
                        return Poll::Ready(Ok(()));
                    }
                    // Text/Ping/Pong 不属于本协议；Ping 由 axum 自动回 Pong
                    _ => continue,
                },
            }
        }
    }
}

impl AsyncWrite for WsByteStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.write_buf.extend_from_slice(buf);
        let payload = std::mem::take(&mut self.write_buf);

        match self.socket.poll_ready_unpin(cx) {
            Poll::Pending => {
                // 没准备好：把数据放回去，等下次
                self.write_buf = payload;
                return Poll::Pending;
            }
            Poll::Ready(Err(e)) => {
                return Poll::Ready(Err(io::Error::other(e.to_string())));
            }
            Poll::Ready(Ok(())) => {}
        }

        let len = payload.len();
        match self
            .socket
            .start_send_unpin(WsMessage::Binary(payload.into()))
        {
            Ok(()) => Poll::Ready(Ok(len)),
            Err(e) => Poll::Ready(Err(io::Error::other(e.to_string()))),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.socket.poll_flush_unpin(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(())) => Poll::Ready(Ok(())),
            Poll::Ready(Err(e)) => Poll::Ready(Err(io::Error::other(e.to_string()))),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.socket.poll_close_unpin(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(())) => Poll::Ready(Ok(())),
            Poll::Ready(Err(e)) => Poll::Ready(Err(io::Error::other(e.to_string()))),
        }
    }
}

/// 链路槽：监听器写入，适配器读取。两侧共享同一个 `Arc`。
pub type LinkSlot = Arc<tokio::sync::RwLock<Option<Arc<ConnectLink>>>>;

/// 监听器共享状态。
pub struct ServerState {
    pub settings: ConnectSettings,
    /// 己方静态私钥。
    pub local_private: Vec<u8>,
    /// `key_id -> (对端静态公钥, PSK)`。
    pub peers: HashMap<[u8; KEY_ID_LEN], (Vec<u8>, Vec<u8>)>,
    /// 事件出口。
    pub sink: EventSink,
    /// 与适配器共享的链路槽。
    pub link: LinkSlot,
}

/// 启动监听。
///
/// 返回后**不阻塞**：内部用 `tokio::spawn` 跑 `axum::serve`。
/// 调用方通过句柄持有 `ServerState`，从中取 [`ServerState::link`] 发请求。
pub fn start(state: Arc<ServerState>) -> Result<tokio::task::JoinHandle<()>> {
    let addr: std::net::SocketAddr = state
        .settings
        .listen_addr
        .parse()
        .map_err(|e| anyhow!("invalid connect listen addr: {e}"))?;
    let path = if state.settings.path.is_empty() {
        "/connect".to_string()
    } else {
        state.settings.path.clone()
    };

    let app = Router::new()
        .route(&path, get(ws_upgrade))
        .with_state(state);

    Ok(tokio::spawn(async move {
        let listener = match tokio::net::TcpListener::bind(addr).await {
            Ok(l) => l,
            Err(err) => {
                warn!(%addr, error = %err, "connect: bind failed");
                return;
            }
        };
        info!(%addr, path = %path, "connect: listening");
        if let Err(err) = axum::serve(listener, app).await {
            warn!(error = %err, "connect: serve ended");
        }
    }))
}

async fn ws_upgrade(ws: WebSocketUpgrade, State(state): State<Arc<ServerState>>) -> Response {
    // WS 本身不携带身份，真正的认证发生在 Noise 握手（静态公钥 + PSK）。
    ws.on_upgrade(move |socket| async move {
        if let Err(err) = handle_socket(socket, state).await {
            warn!(error = %err, "connect: connection ended");
        }
    })
    .into_response()
}

/// 单条连接的生命周期：key_id → 握手 → 收发。
async fn handle_socket(socket: WebSocket, state: Arc<ServerState>) -> Result<()> {
    let mut stream = WsByteStream::new(socket);

    let (transport, key_id) = accept_handshake(&mut stream, &state.local_private, &state.peers)
        .await
        .context("connect: handshake")?;

    info!(key_id = %hex(&key_id), "connect: handshake complete");

    let link = Arc::new(spawn_link(transport, stream, state.sink.clone()));

    // 发布链路：后续 call 会用它
    *state.link.write().await = Some(link.clone());

    // 心跳：定期发 ping，并按「多久没收到 pong」判定存活。
    //
    // 关键点：**不能只看 ping 是否发得出去**。对端假死（TCP 还在、进程不再响应）
    // 时发送依然成功，只有 Pong 超时才能发现这种情况。
    let interval = Duration::from_secs(state.settings.heartbeat_interval_secs.max(1));
    let timeout = Duration::from_secs(state.settings.heartbeat_timeout_secs.max(1));
    let timeout_ms = timeout.as_millis() as i64;

    loop {
        tokio::time::sleep(interval).await;

        if link
            .send_control(nyanyabot_connect::protocol::ControlOp::Ping)
            .is_err()
        {
            info!(key_id = %hex(&key_id), "connect: link closed (send failed)");
            break;
        }

        let silent_ms = link.ms_since_last_pong();
        if silent_ms > timeout_ms {
            warn!(
                key_id = %hex(&key_id),
                silent_ms,
                "connect: heartbeat timeout; dropping link"
            );
            break;
        }
    }

    // 只有当前链路是我们才清空，避免误清新建立的连接
    {
        let mut guard = state.link.write().await;
        if let Some(current) = guard.as_ref()
            && Arc::ptr_eq(current, &link)
        {
            *guard = None;
        }
    }
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// 供测试与上层使用：把 `frame` 模块重新导出，免得调用方到处找。
pub use frame::{decode_frame, encode_frame};

/// 一些类型别名，让上层少写一层路径。
pub type ConnectTransport = nyanyabot_connect::crypto::Transport;

#[allow(dead_code)]
fn _assert_ws_message_is_binary_capable() {
    // 编译期提示：本模块依赖 Binary 帧承载字节流
    let _ = WsMessage::Binary(Vec::new().into());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_formats_key_id() {
        assert_eq!(hex(&[0x00, 0xff, 0x10]), "00ff10");
        assert_eq!(hex(&[]), "");
    }

    #[test]
    fn status_code_available_for_error_paths() {
        // 监听器在握手失败时不会回 HTTP 状态（WS 已升级），
        // 但保留 StatusCode 供将来非 WS 的健康检查使用。
        assert_eq!(axum::http::StatusCode::UNAUTHORIZED.as_u16(), 401);
    }

    fn sink() -> EventSink {
        Arc::new(|_| {})
    }

    fn state_with(listen_addr: &str) -> Arc<ServerState> {
        Arc::new(ServerState {
            settings: ConnectSettings {
                listen_addr: listen_addr.into(),
                ..Default::default()
            },
            local_private: vec![0u8; 32],
            peers: HashMap::new(),
            sink: sink(),
            link: Arc::new(tokio::sync::RwLock::new(None)),
        })
    }

    #[tokio::test]
    async fn start_rejects_unparsable_listen_addr_before_spawning() {
        // 地址解析必须**在 tokio::spawn 之前**完成：否则错误只出现在日志里，
        // 调用方拿到 Ok(handle) 却永远等不到监听，表现为「配了但连不上」。
        // 这里不 bind 任何端口——走的正是 spawn 之前的 return 分支。
        for bad in ["not-an-address", "", ":1", "127.0.0.1", "999.1.1.1:80"] {
            let err = start(state_with(bad))
                .expect_err("{bad} 不是合法的 SocketAddr，start 必须同步报错");
            assert!(
                err.to_string().contains("invalid connect listen addr"),
                "地址 `{bad}` 的错误信息应明确指出是监听地址问题，实际：{err}"
            );
        }
    }

    #[test]
    fn hex_pads_zero_and_keeps_lowercase() {
        // 日志里用 hex(key_id) 定位端点：缺前导零会让 0x0a 打成 "a"，
        // 运维照抄去配置 peers 就会对不上。
        assert_eq!(hex(&[0x0a, 0x00, 0xf0]), "0a00f0");
        assert_eq!(hex(&[0xAB; KEY_ID_LEN]), "abababababababab");
        assert_eq!(hex(&[0xAB; KEY_ID_LEN]).len(), KEY_ID_LEN * 2);
        // 空切片与全零要能区分（全零是合法 key_id，不是「没有 key_id」）
        assert_eq!(hex(&[0u8; KEY_ID_LEN]), "0000000000000000");
    }

    #[test]
    fn frame_reexports_are_usable_by_upper_layers() {
        // `pub use frame::{decode_frame, encode_frame}` 是给上层（适配器/测试）的入口，
        // 一旦有人删掉这行 re-export，上层就得自己去够 connect::frame。
        let ct = vec![0x5Au8; frame::MIN_CIPHERTEXT + 8];
        let framed = encode_frame(&ct).expect("re-exported encode");
        assert_eq!(framed.len(), frame::LEN_PREFIX + ct.len());
        let (back, consumed) = decode_frame(&framed).expect("decode").expect("complete");
        assert_eq!(back, ct.as_slice());
        assert_eq!(consumed, framed.len());

        // 上限语义也必须一致：超过 Noise 单帧上限要报错
        assert!(encode_frame(&vec![0u8; frame::MAX_CIPHERTEXT + 1]).is_err());
    }

    #[test]
    fn connect_transport_alias_names_the_crypto_transport() {
        // 类型别名靠「能否互相赋值」来锁定：同型才编译得过。
        // 将来若把别名改成自定义包装，这个断言会直接编译失败而不是悄悄漂移。
        let aliased: Option<ConnectTransport> = None;
        let concrete: Option<nyanyabot_connect::crypto::Transport> = aliased;
        assert!(concrete.is_none());
    }

    #[test]
    fn ws_binary_frame_carries_arbitrary_bytes() {
        // 本模块的地基假设：Noise 帧字节流靠 WsMessage::Binary 原样承载。
        // 若换成 Text 或被 UTF-8 校验拦下，poll_write/poll_read 双双失效。
        // 注：本版本 axum 的 `Message` 没有 `is_binary()`，只能按变体判定，
        // 而 poll_read 也正是 `match msg { WsMessage::Binary(..) => .. }` 这么写的。
        let raw: Vec<u8> = vec![0x00, 0xFF, 0x7F, 0x80, 0x01];
        let msg = WsMessage::Binary(raw.clone().into());
        assert!(
            matches!(msg, WsMessage::Binary(_)),
            "Connect 只用 Binary 帧"
        );
        match msg {
            WsMessage::Binary(data) => assert_eq!(
                data.as_ref(),
                raw.as_slice(),
                "字节必须原样承载，含非法 UTF-8 序列也不能被改写"
            ),
            _ => unreachable!("上面刚断言过是 Binary"),
        }
        // 非二进制帧类型必须可区分（poll_read 靠这个把它们跳过）
        assert!(!matches!(
            WsMessage::Text("hi".into()),
            WsMessage::Binary(_)
        ));
        assert!(!matches!(WsMessage::Close(None), WsMessage::Binary(_)));
        assert!(!matches!(
            WsMessage::Ping(vec![1].into()),
            WsMessage::Binary(_)
        ));
        assert!(!matches!(
            WsMessage::Pong(vec![1].into()),
            WsMessage::Binary(_)
        ));
    }

    #[test]
    fn ws_byte_stream_satisfies_link_driver_bounds() {
        // 实测发现（按实现锁定）：`WsByteStream` 是 `Send` 但**不是 `Sync`**，
        // 因为 axum 的 `WebSocket` 内部是 `Box<dyn hyper::upgrade::Io + Send>`，
        // 那个 trait object 只保证 Send。生产路径不受影响：
        // `accept_handshake` 只要 `AsyncRead + AsyncWrite + Unpin`，
        // `spawn_link` 只要 `AsyncRead + AsyncWrite + Send + Unpin + 'static`，
        // 流被 `tokio::io::split` 后各自只被一个任务独占。
        //
        // 这条测试锁的是「适配器 ↔ 链路驱动」的能力边界：
        // 若哪天有人给 spawn_link 加 `Sync` 要求，这里会直接编译失败而不是线上炸。
        fn assert_handshake_compat<S: AsyncRead + AsyncWrite + Unpin>() {}
        fn assert_link_compat<S: AsyncRead + AsyncWrite + Send + Unpin + 'static>() {}
        assert_handshake_compat::<WsByteStream>();
        assert_link_compat::<WsByteStream>();
    }

    #[test]
    fn server_state_is_send_sync_static_for_axum_state() {
        // `Arc<ServerState>` 会作为 axum 的 State 跨任务共享；
        // 谁要是往里塞 `Rc`/`RefCell`，这个测试会**编译失败**而不是运行时炸。
        fn assert_send_sync_static<T: Send + Sync + 'static>() {}
        assert_send_sync_static::<ServerState>();
        assert_send_sync_static::<LinkSlot>();

        let st = state_with("127.0.0.1:9443");
        assert_eq!(st.settings.listen_addr, "127.0.0.1:9443");
        assert!(
            st.link.try_read().expect("链路槽可随时读").is_none(),
            "未建立连接时链路槽必须为空"
        );
    }

    #[test]
    fn peer_table_is_keyed_by_exact_eight_byte_key_id() {
        // peers 表的键是 [u8; 8]，差一个字节就是「不存在」——
        // 而握手对外的错误统一是 handshake rejected，不泄露存在性，
        // 所以这里只能从表本身锁定：精确命中/近似不命中。
        let mut peers: HashMap<[u8; KEY_ID_LEN], (Vec<u8>, Vec<u8>)> = HashMap::new();
        let key_id = [0x01u8; KEY_ID_LEN];
        peers.insert(key_id, (vec![2u8; 32], vec![3u8; 32]));

        let st = Arc::new(ServerState {
            settings: ConnectSettings::default(),
            local_private: vec![0u8; 32],
            peers,
            sink: sink(),
            link: Arc::new(tokio::sync::RwLock::new(None)),
        });

        let (pub_key, psk) = st.peers.get(&key_id).expect("精确 key_id 必须命中");
        assert_eq!(pub_key.len(), 32, "对端静态公钥按 32 字节存");
        assert_eq!(psk.len(), 32, "PSK 按 32 字节存");

        let mut near = key_id;
        near[7] ^= 0x01;
        assert!(
            !st.peers.contains_key(&near),
            "最后一字节不同就是另一个端点"
        );

        // 全零 key_id 是合法键，不能当「未设置」处理
        let zero = [0u8; KEY_ID_LEN];
        assert!(
            !st.peers.contains_key(&zero),
            "没登记过的全零 id 也必须拒绝"
        );
    }

    // ─────────────────────────────────────────────────────────────────────────
    // WsByteStream：真正的字节流适配器
    //
    // `axum::extract::ws::WebSocket` 没有公开构造函数，而手写一个假流只能证明
    // 「适配器和自己达成一致」。所以这里起一个真的 WS 端点，两端都走完整握手：
    // 服务端拿到 `WebSocket` 交给 WsByteStream，客户端用 tungstenite 发真帧。
    // 端口由内核分配（:0），不占用固定端口；所有等待都以「读到数据」为条件，
    // 没有任何固定 sleep。
    // ─────────────────────────────────────────────────────────────────────────

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::mpsc;
    use tokio_tungstenite::tungstenite;

    type Client = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    /// The upgrade endpoint: hands the **server-side** socket to the test task.
    async fn hand_socket_over(
        ws: WebSocketUpgrade,
        State(tx): State<mpsc::Sender<WebSocket>>,
    ) -> Response {
        ws.on_upgrade(move |socket| async move {
            // The test keeps the socket alive, which is what keeps the connection
            // open; dropping it here would close the connection immediately.
            let _ = tx.send(socket).await;
        })
    }

    async fn ws_pair() -> (WsByteStream, Client) {
        let (tx, mut rx) = mpsc::channel::<WebSocket>(1);
        let app = Router::new()
            .route("/connect", get(hand_socket_over))
            .with_state(tx);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local_addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (client, _handshake) = tokio_tungstenite::connect_async(format!("ws://{addr}/connect"))
            .await
            .expect("WS 握手必须成功");
        let server_socket = rx.recv().await.expect("服务端必须交出 socket");
        (WsByteStream::new(server_socket), client)
    }

    async fn client_send(client: &mut Client, msg: tungstenite::Message) {
        // `SinkExt` is already in scope through `use super::*`.
        client.send(msg).await.expect("客户端发送失败");
    }

    fn binary(bytes: &[u8]) -> tungstenite::Message {
        tungstenite::Message::Binary(bytes.to_vec().into())
    }

    #[tokio::test]
    async fn a_fresh_stream_holds_no_bytes_and_is_not_marked_closed() {
        // 初值错了会一路污染整条连接：`closed` 若初值为 true，每条新连接一建立
        // 就被 AsyncRead 当成 EOF（读端立刻看到 0 字节），链路连握手都进不去。
        let (stream, _client) = ws_pair().await;
        assert_eq!(stream.pending.len(), 0, "新流不得带着残留字节");
        assert_eq!(stream.write_buf.len(), 0, "新流不得带着待写字节");
        assert!(!stream.closed, "新流必须是「未关闭」——否则第一次读就是 EOF");
    }

    #[tokio::test]
    async fn a_frame_bigger_than_the_read_buffer_is_never_truncated_or_reordered() {
        // `poll_read` 只填 `buf.remaining()`，剩下必须留在 `pending` 里下次给。
        // 丢了尾巴就等于把 Noise 的长度前缀和密文错开——表现是握手随机失败、
        // 且失败点离真正的 bug 隔了好几层。
        let (mut server, mut client) = ws_pair().await;
        client_send(&mut client, binary(b"hello")).await;

        let mut small = [0u8; 3];
        let n = server.read(&mut small).await.expect("first read");
        assert_eq!(&small[..n], b"hel", "一次读不得超出调用方给的缓冲");

        let n = server.read(&mut small).await.expect("second read");
        assert_eq!(n, 2, "剩下的 2 字节必须还在，不能被 Close/换帧冲掉");
        assert_eq!(&small[..n], b"lo");
    }

    #[tokio::test]
    async fn frame_boundaries_are_invisible_to_the_reader() {
        // 本适配器对上是**字节流**语义：link 靠长度前缀自己切帧。三帧发出去，
        // 读端必须能当连续的 6 个字节读回来，一字节都不能丢、不能换位。
        let (mut server, mut client) = ws_pair().await;
        for frame in ["aa", "bb", "cc"] {
            client_send(&mut client, binary(frame.as_bytes())).await;
        }
        let mut six = [0u8; 6];
        server.read_exact(&mut six).await.expect("跨帧 read_exact");
        assert_eq!(&six, b"aabbcc", "帧边界不得在字节流里留下痕迹");
    }

    #[tokio::test]
    async fn empty_and_non_binary_frames_are_never_reported_as_data_or_eof() {
        // 读侧最要紧的一条：空 Binary 帧**不能**变成一次 0 字节读取。
        // AsyncRead 里「Ready(Ok(())) 且没填任何字节」就是 EOF——那样一条普通
        // keepalive 空帧就会被 link 判成对端关闭，把稳定的连接打成一个周期性的
        // 断连风暴。Text/Ping/Pong 同理：必须 continue，既不报错也不返回 0。
        let (mut server, mut client) = ws_pair().await;
        client_send(&mut client, binary(b"")).await;
        client_send(&mut client, tungstenite::Message::Text("junk".into())).await;
        client_send(&mut client, tungstenite::Message::Ping(vec![1, 2].into())).await;
        client_send(&mut client, tungstenite::Message::Pong(vec![3].into())).await;
        client_send(&mut client, binary(b"real")).await;

        let mut four = [0u8; 4];
        // read_exact 只有在「读到 0 字节 = EOF」时才会以 UnexpectedEof 失败，
        // 所以它本身就是「中途有没有出现 0 字节读」的机检形式。
        server
            .read_exact(&mut four)
            .await
            .expect("应跳过噪声帧读到 real");
        assert_eq!(&four, b"real", "四种噪声帧一个字节都不许混进字节流");
    }

    #[tokio::test]
    async fn buffered_bytes_are_drained_before_a_close_frame_becomes_eof() {
        // 顺序契约：`poll_read` 先吐 `pending`，之后才看 `closed`。
        // 反过来写的话，对端一 Close 就会把还没读完的半帧整段丢掉——
        // 表现是「最后一条消息偶发丢失」，几乎无法复现，且只在大帧时出现。
        let (mut server, mut client) = ws_pair().await;
        client_send(&mut client, binary(b"abcde")).await;
        let mut small = [0u8; 3];
        let n = server.read(&mut small).await.expect("first read");
        assert_eq!(&small[..n], b"abc");

        // 直接发一个 Close 帧，而不用 `WebSocketStream::close()`：后者会等服务端
        // 回一个 Close 才算完成，而此刻服务端 socket 只由本测试持有、还没被 poll，
        // 于是会互相等死。发裸帧才是「对端已关闭」这个场景的真实形状。
        client_send(&mut client, tungstenite::Message::Close(None)).await;

        let n = server.read(&mut small).await.expect("buffered read");
        assert_eq!(n, 2, "Close 之后必须先交出已缓冲的 2 字节，而不是直接 EOF");
        assert_eq!(&small[..n], b"de");

        let n = server.read(&mut small).await.expect("eof read");
        assert_eq!(n, 0, "缓冲排空之后才允许 EOF");
    }

    #[tokio::test]
    async fn one_write_becomes_exactly_one_binary_frame() {
        // 本模块的立论前提（见模块头）：一次 `poll_write` 发一个 Binary 帧，
        // `link` 正是按「一个 Noise 帧一次 write_all」来用的。若哪天改成攒批发送，
        // 对端的帧边界会静默变形，而这里会先红。
        let (mut server, mut client) = ws_pair().await;

        // 含非法 UTF-8 的字节必须原样承载（Noise 密文就是这个样子）
        let raw: &[u8] = &[0x00, 0xFF, 0x7F, 0x80, 0xC3];
        server.write_all(raw).await.expect("write 1");
        server.flush().await.expect("flush 1");
        let first = client.next().await.expect("一帧").expect("无 WS 错误");
        match first {
            tungstenite::Message::Binary(data) => {
                assert_eq!(&data[..], raw, "字节必须逐字节原样，非法 UTF-8 也不例外")
            }
            other => panic!("必须用 Binary 帧承载，实际收到 {other:?}"),
        }

        // 第二次写必须是**另一个**帧，不能和上一帧粘成一帧
        let second: &[u8] = b"second";
        server.write_all(second).await.expect("write 2");
        server.flush().await.expect("flush 2");
        let next = client.next().await.expect("二帧").expect("无 WS 错误");
        match next {
            tungstenite::Message::Binary(data) => {
                assert_eq!(&data[..], second, "两次 write 必须是两帧，各自内容独立")
            }
            other => panic!("第二帧也必须是 Binary，实际收到 {other:?}"),
        }
    }

    #[tokio::test]
    async fn shutdown_ends_the_peer_stream_without_an_error() {
        // `AsyncWrite::poll_shutdown` 落到 WS 的关闭握手。对端必须看到一次
        // **正常**结束（Close 或流自然收尾），而不是 I/O 错误——否则重连侧会把
        // 这次断开记成异常并退避到更长的间隔，白等。
        let (mut server, mut client) = ws_pair().await;
        server.write_all(b"last").await.expect("write");
        server.flush().await.expect("flush");
        let last = client.next().await.expect("最后一帧").expect("无错误");
        assert_eq!(&last.into_data()[..], b"last");

        server.shutdown().await.expect("优雅关闭不得报错");
        match client.next().await {
            None => {}
            Some(Ok(tungstenite::Message::Close(_))) => {}
            Some(Ok(other)) => panic!("期望 Close 或流结束，实际收到 {other:?}"),
            Some(Err(err)) => panic!("正常关闭不该让对端看到错误：{err}"),
        }
    }

    // ─────────────────────────────────────────────────────────────────────────
    // start() 的 path 归一化（同步可观察的部分）
    // ─────────────────────────────────────────────────────────────────────────

    fn state_with_path(listen_addr: &str, path: &str) -> Arc<ServerState> {
        Arc::new(ServerState {
            settings: ConnectSettings {
                listen_addr: listen_addr.into(),
                path: path.into(),
                ..Default::default()
            },
            local_private: vec![0u8; 32],
            peers: HashMap::new(),
            sink: sink(),
            link: Arc::new(tokio::sync::RwLock::new(None)),
        })
    }

    #[tokio::test]
    async fn a_blank_connect_path_falls_back_to_the_same_route_the_defaults_use() {
        // 回落目标不是随手写的一个字符串：它必须和 `ConnectSettings::default().path`
        // 完全一致。两处各写一份 `/connect` 就是漂移点——一旦有人只改其中一处，
        // 「显式写空串的配置」和「用默认值」就会监听在两个不同路径上，
        // 而 Connect 客户端只认一个，症状是「握手失败」这种看不出根因的报错。
        assert_eq!(
            ConnectSettings::default().path,
            "/connect",
            "默认 path 必须等于 `start()` 里硬编码的回落值"
        );
        // 顺带钉住这条分支到底什么时候会被走到：`ConnectSettings` 上是**容器级**
        // `#[serde(default)]`，所以「配置文件里省略 path」会从 Default 取到
        // `/connect`，**不会**落到空串；真正触发回落的只有显式写 `path = ""`。
        let omitted: ConnectSettings =
            serde_json::from_str(r#"{"listen_addr":"127.0.0.1:0"}"#).expect("最小配置必须可解析");
        assert_eq!(
            omitted.path, "/connect",
            "省略 path 时应由容器级 default 补成 /connect，而不是空串"
        );
        let explicit_empty: ConnectSettings =
            serde_json::from_str(r#"{"path":""}"#).expect("显式空串必须可解析");
        assert_eq!(
            explicit_empty.path, "",
            "显式空串会原样进来，正是要靠回落分支接住的那种输入"
        );

        // 守卫若被删掉，`Router::route("")` 会立刻 panic，这条就会红。
        let handle = start(state_with_path("127.0.0.1:0", ""))
            .expect("显式空 path 必须回落到 `/connect`，既不 panic 也不报错");
        handle.abort();
    }

    #[tokio::test]
    async fn a_whitespace_only_connect_path_panics_where_webhook_would_fall_back() {
        // 两个 HTTP/WS 监听器的默认路径守卫**不一致**（本轮不动生产码）：
        //   本文件：`if state.settings.path.is_empty()` —— 只看空串，没有 trim
        //   `onebot/httpwebhook.rs`：`if self.settings.path.trim().is_empty()`
        // 于是配置里多打一个空格的 `"  "`，webhook 侧安静回落到 `/`，
        // connect 侧却把它原样交给 axum，axum 直接 panic（`"  "` 非空、又不以
        // `/` 开头，走的是「缺前导斜杠」分支）。而 panic 点在 `tokio::spawn` 之前，
        // 打的是启动流程的线程 —— 一路协议的笔误让**整个宿主**起不来。
        // 见交付报告：两个守卫应统一，且这类配置错误该返回 Err 而不是 panic。
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = start(state_with_path("127.0.0.1:0", "  "));
        }));
        let payload = match outcome {
            Ok(()) => {
                panic!("空白 path 当前会 panic；若已改成 trim 回落或返回 Err，请同步更新本测试")
            }
            Err(p) => p,
        };
        let msg = payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_string()))
            .unwrap_or_else(|| panic!("意外的 panic payload 类型"));
        assert_eq!(
            msg, "Paths must start with a `/`",
            "走的是「缺前导斜杠」分支而不是「空路径」分支：这本身就说明串没被 trim 过"
        );
    }

    #[tokio::test]
    async fn a_path_without_a_leading_slash_panics_rather_than_returning_err() {
        // 与上一条同族：`start` 的签名返回 `Result`，调用方期望 Err，但 axum 对
        // 不以 `/` 开头的路径直接 panic，且 panic 点在 `tokio::spawn` **之前**，
        // 所以它会打在启动流程的线程上。见交付报告「需改生产码」项。
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = start(state_with_path("127.0.0.1:0", "connect"));
        }));
        let payload = match outcome {
            Ok(()) => {
                panic!("缺前导斜杠的 path 当前会 panic；若已改成返回 Err，请同步更新本测试")
            }
            Err(p) => p,
        };
        let msg = payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_string()))
            .unwrap_or_else(|| panic!("意外的 panic payload 类型"));
        assert_eq!(msg, "Paths must start with a `/`");
    }
}
