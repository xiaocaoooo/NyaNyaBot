use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use axum::Router;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, StatusCode, header::AUTHORIZATION};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::{SinkExt, StreamExt};
use parking_lot::{Mutex as SyncMutex, RwLock};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tracing::{info, warn};
use uuid::Uuid;

use crate::config::Store;
use crate::onebot::ob11::{ApiRequest, ApiResponse};
use crate::stats::Stats;

#[derive(Clone, Debug, Serialize)]
pub struct Group {
    pub group_id: i64,
    pub group_name: String,
    pub member_count: i64,
    pub max_member_count: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct BotInfo {
    pub self_id: i64,
    pub nickname: String,
    pub remote_addr: String,
    pub connected_at: chrono::DateTime<chrono::Utc>,
    pub group_count: usize,
    pub groups: Vec<Group>,
}

/// One reverse-WS connection. Shared for bootstrap + live API calls so pending
/// responses always land on the same map (Go single-session parity).
struct Session {
    self_id: AtomicI64,
    nickname: RwLock<String>,
    remote: String,
    connected_at: chrono::DateTime<chrono::Utc>,
    groups: RwLock<Vec<Group>>,
    tx: mpsc::UnboundedSender<Message>,
    pending: SyncMutex<HashMap<String, oneshot::Sender<ApiResponse>>>,
    closed: AtomicBool,
}

impl Session {
    fn close(&self, reason: &str) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        // Drop pending waiters so callers fail fast.
        self.pending.lock().clear();
        let _ = self.tx.send(Message::Close(Some(CloseFrame {
            code: 1000,
            reason: reason.to_string().into(),
        })));
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn info(&self) -> BotInfo {
        let groups = self.groups.read().clone();
        BotInfo {
            self_id: self.self_id.load(Ordering::SeqCst),
            nickname: self.nickname.read().clone(),
            remote_addr: self.remote.clone(),
            connected_at: self.connected_at,
            group_count: groups.len(),
            groups,
        }
    }
}

#[derive(Clone)]
pub struct Server {
    store: Arc<Store>,
    stats: Arc<Stats>,
    handler: Arc<RwLock<Option<crate::protocol::EventSink>>>,
    sessions: Arc<RwLock<HashMap<i64, Arc<Session>>>>,
    shutdown: Arc<tokio::sync::Notify>,
}

impl Server {
    pub fn new(store: Arc<Store>, stats: Arc<Stats>) -> Arc<Self> {
        Arc::new(Self {
            store,
            stats,
            handler: Arc::new(RwLock::new(None)),
            sessions: Arc::new(RwLock::new(HashMap::new())),
            shutdown: Arc::new(tokio::sync::Notify::new()),
        })
    }

    pub fn set_handler<F>(&self, f: F)
    where
        F: Fn(Value) + Send + Sync + 'static,
    {
        *self.handler.write() = Some(Arc::new(f));
    }

    pub fn get_bot_ids(&self) -> Vec<i64> {
        let mut ids: Vec<_> = self.sessions.read().keys().copied().collect();
        ids.sort_unstable();
        ids
    }

    pub fn get_bots(&self) -> Vec<BotInfo> {
        self.sessions.read().values().map(|s| s.info()).collect()
    }

    /// Lookup group_name from reverse-WS get_group_list cache across connected bots.
    pub fn lookup_group_name(&self, group_id: i64) -> Option<String> {
        if group_id <= 0 {
            return None;
        }
        for session in self.sessions.read().values() {
            for g in session.groups.read().iter() {
                if g.group_id == group_id {
                    let name = g.group_name.trim();
                    if !name.is_empty() {
                        return Some(name.to_string());
                    }
                }
            }
        }
        None
    }

    pub async fn call(&self, action: &str, params: Value) -> Result<ApiResponse> {
        let ids = self.get_bot_ids();
        match ids.as_slice() {
            [] => bail!("no onebot connection"),
            [bot] => self.call_with_bot(*bot, action, params).await,
            _ => bail!("multiple bots connected, use CallWithBot to specify self_id"),
        }
    }

    pub async fn call_with_bot(
        &self,
        self_id: i64,
        action: &str,
        params: Value,
    ) -> Result<ApiResponse> {
        // 【identified 竞态防护】反向 WS 的 bot 注册发生在「识别查询」
        // （get_login_info→get_group_list）完成之后；而入站事件在这之前就
        // 可能到达并触发插件的出站 call（生产形态：IM 端连接后用户立即
        // 发消息）。旧实现立即 bail("bot not connected") 导致回显静默
        // 丢失——黑盒 E2E 在 2 核 CI 上稳定复现（command matched 后
        // 38ms 才 identified）。
        //
        // 修复：未注册时等待短暂窗口（识别是毫秒级的本地往返），
        // 每 25ms 轮询一次，2s 上限后仍无则按原语义报错。
        const IDENTIFY_WAIT: Duration = Duration::from_secs(2);
        const POLL: Duration = Duration::from_millis(25);

        let deadline = tokio::time::Instant::now() + IDENTIFY_WAIT;
        let session = loop {
            if let Some(session) = self.sessions.read().get(&self_id).cloned() {
                break session;
            }
            if tokio::time::Instant::now() >= deadline {
                bail!("bot not connected: {self_id}");
            }
            tokio::time::sleep(POLL).await;
        };
        call_raw(&session, action, params, Some(self.stats.clone())).await
    }

    pub async fn start(self: Arc<Self>) -> Result<()> {
        let addr: SocketAddr = self
            .store
            .get()
            .onebot
            .reverse_ws
            .listen_addr
            .parse()
            .map_err(|e| anyhow!("invalid reverse ws addr: {e}"))?;
        let app = Router::new()
            .route("/", get(ws_upgrade))
            .route("/onebot/v11/ws", get(ws_upgrade))
            .with_state(self.clone());
        let listener = tokio::net::TcpListener::bind(addr).await?;
        info!(%addr, "onebot reverse ws listening");
        let this = self.clone();
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            this.shutdown.notified().await;
        })
        .await?;
        Ok(())
    }

    pub async fn shutdown(&self) {
        self.shutdown.notify_waiters();
    }
}

async fn ws_upgrade(
    ws: WebSocketUpgrade,
    State(server): State<Arc<Server>>,
    axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let remote = addr.to_string();
    let expected = server.store.get().onebot.reverse_ws.access_token;

    if let Err(reason) = check_access_token(&expected, &headers, raw_query.as_deref()) {
        warn!(%remote, reason = %reason, "onebot reverse ws handshake rejected");
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }

    ws.on_upgrade(move |socket| handle_socket(server, socket, remote))
}

/// 校验反向 WS 握手的访问令牌。
///
/// 语义：
/// - 期望值为空 → 不校验。这是为了不破坏现有部署（老配置里没有这个字段）。
/// - 否则接受两种携带方式，覆盖 NapCat / LLOneBot / go-cqhttp 的常见写法：
///   1. `Authorization: Bearer <token>`
///   2. `?access_token=<token>`（会先做百分号解码）
///
/// 比较使用常量时间实现，避免通过响应时间侧信道爆破令牌。
fn check_access_token(
    expected: &str,
    headers: &HeaderMap,
    raw_query: Option<&str>,
) -> Result<(), String> {
    let expected = expected.trim();
    if expected.is_empty() {
        return Ok(());
    }

    if let Some(value) = headers.get(AUTHORIZATION)
        && let Ok(text) = value.to_str()
        && let Some((scheme, token)) = text.split_once(' ')
        && scheme.eq_ignore_ascii_case("bearer")
        && nyanyabot_connect::shared::constant_time_eq(token.trim(), expected)
    {
        return Ok(());
    }

    if let Some(query) = raw_query {
        for pair in query.split('&') {
            let (key, value) = match pair.split_once('=') {
                Some(kv) => kv,
                None => continue,
            };
            if key == "access_token"
                && nyanyabot_connect::shared::constant_time_eq(&percent_decode(value), expected)
            {
                return Ok(());
            }
        }
    }

    Err("access token missing or mismatched".to_string())
}

/// 最小百分号解码，只处理 `%XX` 与 `+`，足够覆盖查询参数里的令牌。
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push(hi * 16 + lo);
            i += 3;
            continue;
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

async fn handle_socket(server: Arc<Server>, socket: WebSocket, remote: String) {
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
    let dispatch_events = Arc::new(AtomicBool::new(true));

    let write_task = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            let is_close = matches!(msg, Message::Close(_));
            if sink.send(msg).await.is_err() {
                break;
            }
            if is_close {
                break;
            }
        }
    });

    // Single session object for the whole connection lifetime (Go parity).
    let session = Arc::new(Session {
        self_id: AtomicI64::new(0),
        nickname: RwLock::new(String::new()),
        remote: remote.clone(),
        connected_at: chrono::Utc::now(),
        groups: RwLock::new(Vec::new()),
        tx: tx.clone(),
        pending: SyncMutex::new(HashMap::new()),
        closed: AtomicBool::new(false),
    });

    let reader_session = session.clone();
    let server_bg = server.clone();
    let dispatch_flag = dispatch_events.clone();
    let reader = tokio::spawn(async move {
        while let Some(Ok(msg)) = stream.next().await {
            if reader_session.is_closed() {
                break;
            }
            let data = match msg {
                Message::Text(t) => t.as_bytes().to_vec(),
                Message::Binary(b) => b.to_vec(),
                Message::Close(_) => break,
                _ => continue,
            };
            let probe: Value = match serde_json::from_slice(&data) {
                Ok(v) => v,
                Err(_) => continue,
            };
            let echo = probe.get("echo").and_then(|v| v.as_str()).unwrap_or("");
            let status = probe.get("status").and_then(|v| v.as_str()).unwrap_or("");
            if !echo.is_empty()
                && !status.is_empty()
                && let Ok(resp) = serde_json::from_value::<ApiResponse>(probe.clone())
            {
                if let Some(waiter) = reader_session.pending.lock().remove(echo) {
                    let _ = waiter.send(resp);
                }
                continue;
            }

            let identified = reader_session.self_id.load(Ordering::SeqCst);
            let event = if identified != 0 {
                ensure_self_id(probe, identified)
            } else {
                probe
            };
            if dispatch_flag.load(Ordering::Relaxed)
                && let Some(handler) = server_bg.handler.read().clone()
            {
                handler(event);
            }
        }
    });

    let login = match call_raw(
        &session,
        "get_login_info",
        Value::Null,
        Some(server.stats.clone()),
    )
    .await
    {
        Ok(r) => r,
        Err(err) => {
            warn!(error = %err, "get_login_info failed");
            session.close("login failed");
            write_task.abort();
            reader.abort();
            return;
        }
    };
    let user_id = json_i64(&login.data, "user_id");
    let nickname = login
        .data
        .get("nickname")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if user_id == 0 {
        warn!("invalid login info");
        session.close("invalid login info");
        write_task.abort();
        reader.abort();
        return;
    }

    // Publish identity immediately so ensure_self_id and pending routing work
    // for the rest of the connection (including get_group_list + later CallOneBot).
    session.self_id.store(user_id, Ordering::SeqCst);
    *session.nickname.write() = nickname.clone();

    let cfg = server.store.get();
    if !cfg.bot_access.allowed(user_id) {
        warn!(self_id = user_id, "bot rejected by access control");
        // Stop dispatching events (Go cancelReadLoop / ignore keeps socket).
        dispatch_events.store(false, Ordering::Relaxed);
        if cfg.bot_access.reject_behavior == "ignore" {
            // Keep connection alive without registering the bot.
            let _ = reader.await;
            write_task.abort();
            return;
        }
        let _ = tx.send(Message::Close(Some(CloseFrame {
            code: 1008, // policy violation
            reason: "bot access denied".into(),
        })));
        // Allow write task to flush close frame.
        tokio::time::sleep(Duration::from_millis(50)).await;
        session.close("bot access denied");
        write_task.abort();
        reader.abort();
        return;
    }

    let mut groups = Vec::new();
    if let Ok(resp) = call_raw(
        &session,
        "get_group_list",
        Value::Null,
        Some(server.stats.clone()),
    )
    .await
        && let Some(arr) = resp.data.as_array()
    {
        for g in arr {
            groups.push(Group {
                group_id: json_i64(g, "group_id"),
                group_name: g
                    .get("group_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                member_count: json_i64(g, "member_count"),
                max_member_count: json_i64(g, "max_member_count"),
            });
        }
    }
    *session.groups.write() = groups;

    // Register session; replace old connection for same self_id (Go parity).
    let old = {
        let mut map = server.sessions.write();
        map.insert(user_id, session.clone())
    };
    if let Some(old) = old {
        info!(
            self_id = user_id,
            old_remote = %old.remote,
            "replacing old session"
        );
        old.close("replaced by new connection");
    }
    info!(self_id = user_id, %nickname, "bot identified");

    let _ = reader.await;
    write_task.abort();
    session.close("connection closed");

    // Only clear map entry if we are still the current session (Go pointer check).
    {
        let mut map = server.sessions.write();
        let should_remove = map
            .get(&user_id)
            .map(|cur| Arc::ptr_eq(cur, &session))
            .unwrap_or(false);
        if should_remove {
            map.remove(&user_id);
        }
    }
    info!(self_id = user_id, "bot disconnected");
}

async fn call_raw(
    session: &Session,
    action: &str,
    params: Value,
    stats: Option<Arc<Stats>>,
) -> Result<ApiResponse> {
    if session.is_closed() {
        bail!("session closed");
    }
    let echo = Uuid::new_v4().to_string();
    let (tx, rx) = oneshot::channel();
    session.pending.lock().insert(echo.clone(), tx);
    let req = ApiRequest {
        action: action.to_string(),
        params: if params.is_null() { None } else { Some(params) },
        echo: Some(echo.clone()),
    };
    if session
        .tx
        .send(Message::Text(serde_json::to_string(&req)?.into()))
        .is_err()
    {
        session.pending.lock().remove(&echo);
        bail!("ws send failed");
    }
    // Go callWithSession: IncSent on every successful write.
    if let Some(stats) = &stats {
        stats.inc_sent();
    }
    match tokio::time::timeout(Duration::from_secs(30), rx).await {
        Ok(Ok(resp)) => {
            // Go: successful send_* counts again.
            if let Some(stats) = &stats
                && resp.status == "ok"
                && matches!(action, "send_group_msg" | "send_private_msg" | "send_msg")
            {
                stats.inc_sent();
            }
            Ok(resp)
        }
        Ok(Err(_)) => bail!("canceled"),
        Err(_) => {
            session.pending.lock().remove(&echo);
            bail!("timeout")
        }
    }
}

fn json_i64(v: &Value, key: &str) -> i64 {
    v.get(key).map(value_as_i64).unwrap_or(0)
}

fn value_as_i64(v: &Value) -> i64 {
    v.as_i64()
        .or_else(|| v.as_u64().map(|n| n as i64))
        .or_else(|| v.as_f64().map(|n| n as i64))
        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
        .unwrap_or(0)
}

#[cfg(test)]
fn event_self_id(event: &Value) -> Option<i64> {
    let n = json_i64(event, "self_id");
    if n == 0 { None } else { Some(n) }
}

/// Apply Go ensureSelfID: when connection is identified, always overwrite self_id.
fn ensure_self_id(mut event: Value, self_id: i64) -> Value {
    if self_id != 0
        && let Some(obj) = event.as_object_mut()
    {
        obj.insert("self_id".into(), json!(self_id));
    }
    event
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_string_ids() {
        assert_eq!(json_i64(&json!({"user_id": "12345"}), "user_id"), 12345);
        assert_eq!(json_i64(&json!({"group_id": 9}), "group_id"), 9);
        assert_eq!(event_self_id(&json!({"self_id": "42"})), Some(42));
        assert_eq!(event_self_id(&json!({"self_id": 0})), None);
    }

    #[test]
    fn ensure_self_id_overwrites_nonzero() {
        let ev = ensure_self_id(json!({"self_id": 1, "post_type": "message"}), 99);
        assert_eq!(ev["self_id"], 99);
        assert_eq!(ev["post_type"], "message");
    }

    #[test]
    fn access_token_empty_disables_check() {
        let headers = HeaderMap::new();
        assert!(check_access_token("", &headers, None).is_ok());
        assert!(check_access_token("   ", &headers, None).is_ok());
    }

    #[test]
    fn access_token_via_bearer_header() {
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, "Bearer s3cret".parse().unwrap());
        assert!(check_access_token("s3cret", &headers, None).is_ok());
        // scheme 大小写不敏感
        headers.insert(AUTHORIZATION, "bearer s3cret".parse().unwrap());
        assert!(check_access_token("s3cret", &headers, None).is_ok());
        // 错误令牌
        headers.insert(AUTHORIZATION, "Bearer wrong".parse().unwrap());
        assert!(check_access_token("s3cret", &headers, None).is_err());
    }

    #[test]
    fn access_token_via_query_param() {
        // 直接命中
        assert!(
            check_access_token("s3cret", &HeaderMap::new(), Some("access_token=s3cret")).is_ok()
        );
        // 与其他参数混排
        assert!(
            check_access_token(
                "s3cret",
                &HeaderMap::new(),
                Some("foo=1&access_token=s3cret")
            )
            .is_ok()
        );
        // 百分号编码
        assert!(check_access_token("a b", &HeaderMap::new(), Some("access_token=a%20b")).is_ok());
        // 错误令牌
        assert!(
            check_access_token("s3cret", &HeaderMap::new(), Some("access_token=nope")).is_err()
        );
        // 完全没有凭据
        assert!(check_access_token("s3cret", &HeaderMap::new(), None).is_err());
    }

    #[test]
    fn percent_decode_basics() {
        assert_eq!(percent_decode("plain"), "plain");
        assert_eq!(percent_decode("a%20b"), "a b");
        assert_eq!(percent_decode("a+b"), "a b");
        assert_eq!(percent_decode("%E4%B8%AD"), "中");
        // 非法转义原样保留
        assert_eq!(percent_decode("%zz"), "%zz");
        assert_eq!(percent_decode("trailing%"), "trailing%");
        // 末尾正好是完整转义
        assert_eq!(percent_decode("x%41"), "xA");
        assert_eq!(percent_decode("%41"), "A");
    }

    #[test]
    fn access_token_rejects_non_bearer_scheme() {
        let mut headers = HeaderMap::new();
        // Basic 认证不应被当成合法令牌
        headers.insert(AUTHORIZATION, "Basic s3cret".parse().unwrap());
        assert!(check_access_token("s3cret", &headers, None).is_err());

        // 没有 scheme 的裸令牌同样拒绝
        headers.insert(AUTHORIZATION, "s3cret".parse().unwrap());
        assert!(check_access_token("s3cret", &headers, None).is_err());
    }

    #[test]
    fn access_token_tolerates_surrounding_whitespace() {
        let mut headers = HeaderMap::new();
        // 部分实现会在令牌前后带空格，两侧都应 trim
        headers.insert(AUTHORIZATION, "Bearer   s3cret  ".parse().unwrap());
        assert!(check_access_token("  s3cret  ", &headers, None).is_ok());
    }

    #[test]
    fn access_token_query_picks_the_matching_pair() {
        // 同名参数先给错的、再给对的：应能命中后者
        assert!(
            check_access_token(
                "s3cret",
                &HeaderMap::new(),
                Some("access_token=wrong&access_token=s3cret")
            )
            .is_ok()
        );
        // 只有错的就应拒绝
        assert!(
            check_access_token("s3cret", &HeaderMap::new(), Some("access_token=wrong")).is_err()
        );
    }

    #[test]
    fn access_token_ignores_unrelated_query_keys() {
        assert!(
            check_access_token(
                "s3cret",
                &HeaderMap::new(),
                Some("access_token=s3cret&foo=bar")
            )
            .is_ok()
        );
        // 键名相近但不是 access_token 不应误命中
        assert!(
            check_access_token("s3cret", &HeaderMap::new(), Some("access_tokens=s3cret")).is_err()
        );
    }
}
