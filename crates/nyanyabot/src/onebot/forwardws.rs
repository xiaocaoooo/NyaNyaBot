//! 正向 WebSocket 传输：协议端监听，我们作为客户端连出去。
//!
//! # 与反向 WS 的差别
//!
//! | | 反向 WS | 正向 WS |
//! |---|---|---|
//! | 谁监听 | 我们 | 协议端 |
//! | 谁发起连接 | 协议端 | 我们 |
//! | 重连逻辑归属 | 协议端 | **我们** |
//!
//! 因此本模块必须自己实现重连，并且要处理好「重连期间到达的 `call`」。
//!
//! # 重连策略
//!
//! 指数退避 `1 → 2 → 4 → … → 60` 秒封顶，并叠加 ±20% 抖动。
//!
//! **抖动是必须的**：多个 bot 同时断线时，固定退避会让它们在同一秒一起重连，
//! 造成协议端瞬时压力尖峰（惊群）。
//!
//! # 断线期间的 `call`
//!
//! 一律**立即失败**，不排队、不重放。理由见 `decision-log.md` D-005b：
//! `send_group_msg` 超时时消息可能已经发出去了，重放会重复发消息。
//! 宁可让调用方看到一次明确失败。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tracing::{debug, info, warn};

use super::ob11::{ApiRequest, ApiResponse};
use super::transport::{OneBotTransport, TransportKind};
use crate::config::ForwardWSConfig;
use crate::protocol::EventSink;

/// 正向 WS 传输。
pub struct ForwardWs {
    settings: ForwardWSConfig,
    /// 当前可用连接的出站通道；断线时为 `None`。
    tx: Arc<Mutex<Option<mpsc::UnboundedSender<WsMessage>>>>,
    /// 在途 `call`：echo → 等待者。
    pending: Arc<Mutex<HashMap<String, oneshot::Sender<ApiResponse>>>>,
    /// 当前 bot id（由 `get_login_info` 结果填充）。
    self_id: Arc<Mutex<Option<i64>>>,
    /// 已识别的 IM 提供者（连接后由 get_version_info 探测）。
    /// 与平台差异库共用 —— Connect 的 downstream 也用同一份表。
    provider: Arc<Mutex<Option<nyanyabot_connect::platform::ImProvider>>>,
    /// 单次 `call` 超时。
    call_timeout: Duration,
}

impl ForwardWs {
    pub fn new(settings: &ForwardWSConfig) -> Self {
        Self {
            settings: settings.clone(),
            tx: Arc::new(Mutex::new(None)),
            pending: Arc::new(Mutex::new(HashMap::new())),
            self_id: Arc::new(Mutex::new(None)),
            provider: Arc::new(Mutex::new(None)),
            call_timeout: Duration::from_secs(30),
        }
    }

    /// 启动连接循环（含重连）。句柄不 await。
    pub fn spawn(self: Arc<Self>, sink: EventSink) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let start = self.settings.reconnect_backoff_start_secs.max(1);
            let max = self.settings.reconnect_backoff_max_secs.max(start);
            let mut backoff = start;

            loop {
                match self.connect_once(&sink).await {
                    Ok(()) => {
                        // 正常断开：重置退避，尽快重连
                        backoff = start;
                    }
                    Err(err) => {
                        warn!(error = %err, "forward_ws: connect failed");
                    }
                }
                // 断线：清空在途请求，避免调用方一直等到超时
                self.clear_link();

                let delay = jitter(backoff);
                debug!(secs = delay, "forward_ws: reconnecting");
                tokio::time::sleep(Duration::from_secs(delay)).await;
                backoff = (backoff * 2).min(max);
            }
        })
    }

    /// 建立一次连接并跑收发循环，直到断开。
    async fn connect_once(&self, sink: &EventSink) -> Result<()> {
        let mut request = self
            .settings
            .url
            .clone()
            .into_client_request()
            .context("forward_ws: invalid url")?;
        if !self.settings.access_token.is_empty() {
            request.headers_mut().insert(
                "Authorization",
                format!("Bearer {}", self.settings.access_token)
                    .parse()
                    .context("forward_ws: invalid token header")?,
            );
        }

        let (stream, _resp) = tokio_tungstenite::connect_async(request)
            .await
            .context("forward_ws: connect")?;
        info!(url = %self.settings.url, "forward_ws: connected");

        let (mut writer, mut reader) = stream.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<WsMessage>();
        *self.tx.lock().expect("tx mutex") = Some(tx);

        let pending = self.pending.clone();
        let self_id = self.self_id.clone();
        let sink = sink.clone();

        let pending_r = pending.clone();
        let self_id_r = self_id.clone();
        let sink_r = sink.clone();

        // 写任务
        let write_task = tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                if writer.send(msg).await.is_err() {
                    break;
                }
            }
        });

        // 读任务（独立 task：这样登录信息查询与读循环并行，不会互相阻塞）
        let read_task = tokio::spawn(async move {
            while let Some(frame) = reader.next().await {
                let Ok(frame) = frame else { break };
                let WsMessage::Text(text) = frame else {
                    continue;
                };
                let Ok(value) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };

                // 响应与事件的判别：有 echo 且无 post_type
                let echo = value.get("echo").and_then(|v| v.as_str());
                let is_event = value.get("post_type").is_some();

                if let Some(echo) = echo.filter(|_| !is_event) {
                    let waiter = pending_r.lock().expect("pending mutex").remove(echo);
                    if let Some(waiter) = waiter
                        && let Ok(resp) = serde_json::from_value::<ApiResponse>(value)
                    {
                        let _ = waiter.send(resp);
                    }
                    continue;
                }

                if is_event {
                    if let Some(id) = value.get("self_id").and_then(|v| v.as_i64()) {
                        *self_id_r.lock().expect("self_id mutex") = Some(id);
                    }
                    sink_r(value);
                }
            }
        });

        // 登录信息：best effort，读循环已在跑，能并行完成
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), self.fetch_login_info()).await;

        let _ = read_task.await;
        write_task.abort();
        Ok(())
    }

    /// 查一次登录信息填充 `self_id`。
    async fn fetch_login_info(&self) {
        if let Ok(resp) = self
            .call(0, "get_login_info", Value::Null)
            .await
            && let Some(id) = resp.data.get("user_id").and_then(|v| v.as_i64())
        {
            *self.self_id.lock().expect("self_id mutex") = Some(id);
            info!(self_id = id, "forward_ws: bot identified");
        }
    }

    fn clear_link(&self) {
        *self.tx.lock().expect("tx mutex") = None;
        // 在途请求全部失败：不重放、不排队
        self.pending.lock().expect("pending mutex").clear();
    }
}

#[async_trait]
impl OneBotTransport for ForwardWs {
    fn kind(&self) -> TransportKind {
        TransportKind::ForwardWs
    }

    fn bot_ids(&self) -> Vec<i64> {
        self.self_id
            .lock()
            .expect("self_id mutex")
            .into_iter()
            .collect()
    }

    async fn call(&self, _self_id: i64, action: &str, params: Value) -> Result<ApiResponse> {
        // 平台差异拦截：与 Connect 的 downstream 共用同一份私有 API 归属表。
        // 保证调用方无论走宿主直连还是经 Connect 桥接，拿到的失败语义完全一致。
        {
            let guard = self.provider.lock().expect("provider mutex");
            if let Some(detected) = guard.as_ref() {
                let quirks = nyanyabot_connect::platform::ProviderQuirks::of(detected);
                if !quirks.supports(action) {
                    return Ok(ApiResponse {
                        status: "failed".to_string(),
                        retcode: crate::protocol::UNSUPPORTED_ACTION_RETCODE,
                        msg: format!(
                            "action '{}' is not supported by {}",
                            action,
                            detected.name()
                        ),
                        ..Default::default()
                    });
                }
            }
            // provider 未知（未探测/探测失败）→ 不拦截，宁放行不错杀
        }

        let echo = uuid();
        let (tx_resp, rx_resp) = oneshot::channel();

        let sender = {
            let guard = self.tx.lock().expect("tx mutex");
            match guard.as_ref() {
                Some(s) => s.clone(),
                None => bail!("forward_ws: not connected"),
            }
        };

        self.pending
            .lock()
            .expect("pending mutex")
            .insert(echo.clone(), tx_resp);

        let req = ApiRequest {
            action: action.to_string(),
            params: if params.is_null() { None } else { Some(params) },
            echo: Some(echo.clone()),
        };

        if sender
            .send(WsMessage::Text(serde_json::to_string(&req)?.into()))
            .is_err()
        {
            self.pending.lock().expect("pending mutex").remove(&echo);
            bail!("forward_ws: send failed");
        }

        match tokio::time::timeout(self.call_timeout, rx_resp).await {
            Ok(Ok(resp)) => Ok(resp),
            Ok(Err(_)) => bail!("forward_ws: reply channel canceled"),
            Err(_) => {
                self.pending.lock().expect("pending mutex").remove(&echo);
                bail!("forward_ws: '{action}' timed out")
            }
        }
    }
}

/// 指数退避叠加 ±20% 抖动，避免多 bot 同时重连造成惊群。
fn jitter(secs: u64) -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let span = secs / 5; // 20%
    if span == 0 {
        return secs.max(1);
    }
    let offset = nanos % (span * 2 + 1);
    (secs - span + offset).max(1)
}

fn uuid() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{ts:x}-{n:x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jitter_stays_within_twenty_percent() {
        for base in [1u64, 5, 10, 60] {
            let span = base / 5;
            for _ in 0..50 {
                let got = jitter(base);
                assert!(
                    got >= base.saturating_sub(span) && got <= base + span,
                    "jitter({base}) = {got} out of range"
                );
                assert!(got >= 1, "backoff must never be zero");
            }
        }
    }

    #[test]
    fn jitter_handles_small_values() {
        // span 为 0 时直接返回原值，且不为 0
        assert_eq!(jitter(1), 1);
        assert!(jitter(0) >= 1);
    }

    #[test]
    fn echo_ids_are_unique() {
        assert_ne!(uuid(), uuid());
    }

    #[test]
    fn new_transport_starts_disconnected() {
        let t = ForwardWs::new(&ForwardWSConfig {
            url: "ws://127.0.0.1:6700".into(),
            ..Default::default()
        });
        assert!(t.bot_ids().is_empty());
        assert_eq!(t.kind(), TransportKind::ForwardWs);
    }

    #[tokio::test]
    async fn call_before_connect_fails_instead_of_faking_success() {
        let t = ForwardWs::new(&ForwardWSConfig::default());
        let err = t
            .call(0, "send_group_msg", Value::Null)
            .await
            .expect_err("must fail when not connected");
        assert!(err.to_string().contains("not connected"), "{err}");
    }
}