//! Milky 事件接收循环。
//!
//! Milky 的事件推送端点是 `GET {endpoint}/event`，同一个路径既支持 WebSocket
//! （`Upgrade: websocket`）也支持 SSE。这里只实现 WebSocket：SSE 需要自己处理
//! 分块 `data:` 行与重连，而 WS 由协议端保证帧边界，实现更稳。
//!
//! 鉴权两种方式都支持，这里统一用 `?access_token=` 查询参数（Milky 官方允许），
//! 因为它对 WS 握手和代理穿透都最省事；同时不额外发 `Authorization` 头，避免
//! 某些协议端实现只解析其中一种时出现歧义。
//!
//! 循环语义：只要 `shutdown` 未触发，任何原因导致的断开都会进入指数退避重连
//! （1s 起，翻倍，上限 30s）。

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use futures_util::StreamExt;
use serde_json::Value;
use tokio::sync::Notify;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::{AUTHORIZATION, HeaderValue};
use tracing::{debug, info, warn};

use super::translate;
use crate::protocol::EventSink;

/// 首次重连间隔。
const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
/// 重连间隔上限。
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// 一次连接的生命周期结果。
enum PumpOutcome {
    /// 收到 shutdown 通知，正常退出。
    Shutdown,
    /// 连接断开或建立失败，需要退避重连。
    Lost { connected: bool, reason: String },
}

/// 持续接收 Milky 事件并翻译成 OneBot 形状后交给 `sink`。
///
/// 该函数只在 `shutdown` 被通知时返回 `Ok`；其它情况会一直重连，因此调用方
/// 通常把它放进 `tokio::spawn`（见 [`super::MilkyAdapter::spawn`]）。
pub async fn run_event_loop(
    endpoint: String,
    token: String,
    self_id_hint: i64,
    sink: EventSink,
    shutdown: Arc<Notify>,
) -> Result<()> {
    let url = event_ws_url(&endpoint, &token)?;

    let mut backoff = INITIAL_BACKOFF;
    loop {
        match connect_and_pump(&url, &token, self_id_hint, &sink, &shutdown).await {
            PumpOutcome::Shutdown => {
                info!(endpoint = %endpoint, "milky event loop stopped");
                return Ok(());
            }
            PumpOutcome::Lost { connected, reason } => {
                if connected {
                    // 连上过说明链路本身可用，退避从初始值重来。
                    backoff = INITIAL_BACKOFF;
                }
                warn!(
                    endpoint = %endpoint,
                    retry_in_secs = backoff.as_secs(),
                    reason = %reason,
                    "milky event stream lost, reconnecting"
                );
            }
        }

        // 退避期间也必须能被 shutdown 打断，否则关机会卡最多 30 秒。
        let sleep = tokio::time::sleep(backoff);
        tokio::pin!(sleep);
        let shutdown_signal = shutdown.notified();
        tokio::pin!(shutdown_signal);
        tokio::select! {
            _ = &mut shutdown_signal => {
                info!(endpoint = %endpoint, "milky event loop stopped while backing off");
                return Ok(());
            }
            _ = &mut sleep => {}
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

/// 建立一次 WS 连接并把帧泵到 `sink`，直到断开或 shutdown。
async fn connect_and_pump(
    url: &str,
    token: &str,
    self_id_hint: i64,
    sink: &EventSink,
    shutdown: &Arc<Notify>,
) -> PumpOutcome {
    let mut request = match url.into_client_request() {
        Ok(request) => request,
        Err(err) => {
            return PumpOutcome::Lost {
                connected: false,
                reason: format!("invalid milky event url: {err}"),
            };
        }
    };
    if !token.is_empty() {
        match HeaderValue::from_str(&format!("Bearer {token}")) {
            Ok(value) => {
                request.headers_mut().insert(AUTHORIZATION, value);
            }
            Err(err) => {
                return PumpOutcome::Lost {
                    connected: false,
                    reason: format!("invalid milky access token: {err}"),
                };
            }
        }
    }

    // 连接阶段也要响应 shutdown：协议端不可达时 connect 可能长时间挂住。
    let shutdown_signal = shutdown.notified();
    tokio::pin!(shutdown_signal);
    let connected = tokio::select! {
        _ = &mut shutdown_signal => return PumpOutcome::Shutdown,
        result = connect_async(request) => result,
    };

    let mut ws = match connected {
        Ok((ws, _response)) => ws,
        Err(err) => {
            return PumpOutcome::Lost {
                connected: false,
                reason: format!("websocket connect failed: {err}"),
            };
        }
    };
    info!(url = %redact_token(url), "milky event stream connected");

    loop {
        tokio::select! {
            _ = &mut shutdown_signal => return PumpOutcome::Shutdown,
            incoming = ws.next() => {
                let Some(incoming) = incoming else {
                    return PumpOutcome::Lost {
                        connected: true,
                        reason: "event stream ended".to_string(),
                    };
                };
                let message = match incoming {
                    Ok(message) => message,
                    Err(err) => {
                        return PumpOutcome::Lost {
                            connected: true,
                            reason: format!("websocket error: {err}"),
                        };
                    }
                };
                match message {
                    Message::Text(text) => handle_frame(text.as_str(), self_id_hint, sink),
                    Message::Binary(bytes) => match std::str::from_utf8(&bytes) {
                        Ok(text) => handle_frame(text, self_id_hint, sink),
                        Err(_) => debug!("milky sent a non-utf8 binary frame, ignored"),
                    },
                    Message::Close(frame) => {
                        return PumpOutcome::Lost {
                            connected: true,
                            reason: format!("closed by peer: {frame:?}"),
                        };
                    }
                    // Ping/Pong 由 tungstenite 自动处理；Frame 不会从 stream 产出。
                    _ => {}
                }
            }
        }
    }
}

/// 解析一帧事件 JSON，翻译成功就交给 sink。
fn handle_frame(text: &str, self_id_hint: i64, sink: &EventSink) {
    let raw: Value = match serde_json::from_str(text) {
        Ok(raw) => raw,
        Err(err) => {
            debug!(error = %err, "milky event frame is not valid json, ignored");
            return;
        }
    };
    match translate::translate_event(&raw, self_id_hint) {
        Some(event) => sink(event),
        None => {
            let event_type = raw
                .get("event_type")
                .and_then(Value::as_str)
                .unwrap_or_default();
            debug!(
                event_type,
                "milky event type has no OneBot mapping, ignored"
            );
        }
    }
}

/// 把 HTTP endpoint 转成事件流的 WS URL。
///
/// 明文走 `ws://`，TLS 走 `wss://`（与 HTTP 客户端的 scheme 保持一致）：
/// - `http://host:8080`  → `ws://host:8080/event`
/// - `https://host:443`  → `wss://host:443/event`
///
/// token 非空时追加 `?access_token=<urlencoded>`。
fn event_ws_url(endpoint: &str, token: &str) -> Result<String> {
    let trimmed = endpoint.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        bail!("milky endpoint is empty");
    }

    // scheme 决定事件流的传输层：https 必须配 wss，否则会在明文端口上握手失败。
    let (scheme, host) = if let Some(rest) = trimmed.strip_prefix("https://") {
        ("wss", rest)
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        ("ws", rest)
    } else {
        bail!("milky endpoint '{trimmed}' must start with http:// or https://");
    };
    if host.is_empty() {
        bail!("milky endpoint '{trimmed}' has no host");
    }

    let mut url = format!("{scheme}://{host}/event");
    if !token.is_empty() {
        let encoded: String = url::form_urlencoded::byte_serialize(token.as_bytes()).collect();
        url.push_str("?access_token=");
        url.push_str(&encoded);
    }
    Ok(url)
}

/// 日志里不打印 token。
fn redact_token(url: &str) -> String {
    match url.split_once("access_token=") {
        Some((head, _)) => format!("{head}access_token=***"),
        None => url.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ws_url_from_http_endpoint() {
        assert_eq!(
            event_ws_url("http://127.0.0.1:8080", "").expect("url"),
            "ws://127.0.0.1:8080/event"
        );
        // 尾部斜杠要吃掉，否则会拼出 //event
        assert_eq!(
            event_ws_url("http://127.0.0.1:8080/", "").expect("url"),
            "ws://127.0.0.1:8080/event"
        );
        // 带路径的 endpoint 保留前缀
        assert_eq!(
            event_ws_url("http://host:8080/milky", "").expect("url"),
            "ws://host:8080/milky/event"
        );
    }

    #[test]
    fn ws_url_from_https_endpoint_uses_wss() {
        // TLS endpoint 的事件流必须走 wss，否则会在明文端口上握手失败。
        assert_eq!(
            event_ws_url("https://milky.example.com", "").expect("url"),
            "wss://milky.example.com/event"
        );
        assert_eq!(
            event_ws_url("https://milky.example.com/", "t").expect("url"),
            "wss://milky.example.com/event?access_token=t"
        );
        // 非 http(s) 的 scheme 仍然报错
        assert!(event_ws_url("ftp://host", "").is_err());
        assert!(event_ws_url("", "").is_err());
    }

    #[test]
    fn ws_url_carries_url_encoded_token() {
        let url = event_ws_url("http://127.0.0.1:8080", "a b&c").expect("url");
        assert_eq!(url, "ws://127.0.0.1:8080/event?access_token=a+b%26c");

        let redacted = redact_token(&url);
        assert_eq!(redacted, "ws://127.0.0.1:8080/event?access_token=***");
        assert!(!redacted.contains('b'));
    }

    #[test]
    fn ws_url_rejects_junk() {
        // https 现在受支持（见 ws_url_from_https_endpoint_uses_wss）；
        // 这里只覆盖真正非法输入。
        assert!(event_ws_url("", "").is_err());
        assert!(event_ws_url("127.0.0.1:8080", "").is_err());
        assert!(event_ws_url("http://", "").is_err());
        assert!(event_ws_url("ftp://host", "").is_err());
    }
}
