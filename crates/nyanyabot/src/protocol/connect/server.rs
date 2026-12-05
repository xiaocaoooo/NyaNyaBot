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
use std::time::Duration;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use anyhow::{Context as _, Result, anyhow};
use axum::Router;
use axum::extract::State;
use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tracing::{info, warn};

use super::link::{KEY_ID_LEN, ConnectLink, accept_handshake, spawn_link};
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

    let app = Router::new().route(&path, get(ws_upgrade)).with_state(state);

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

    let (transport, key_id) = accept_handshake(
        &mut stream,
        &state.local_private,
        &state.peers,
    )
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
}