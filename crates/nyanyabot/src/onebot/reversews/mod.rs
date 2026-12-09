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

    // ==================== 测试夹具 ====================

    /// 手工搭一条「已建立但还没识别」的会话，写通道交给调用方扮演 IM 端。
    ///
    /// `handle_socket` 里 Session 是自己造的；这里绕过 WS 直接构造，
    /// 于是 `call_raw` / 路由 / 统计这些纯逻辑分支可以在内存里确定性地测。
    fn new_session(remote: &str) -> (Arc<Session>, mpsc::UnboundedReceiver<Message>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let session = Arc::new(Session {
            self_id: AtomicI64::new(0),
            nickname: RwLock::new(String::new()),
            remote: remote.to_string(),
            connected_at: chrono::Utc::now(),
            groups: RwLock::new(Vec::new()),
            tx,
            pending: SyncMutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
        });
        (session, rx)
    }

    /// Store 需要一个目录（配置里的 access_token / bot_access 从这里读）。
    /// 返回 TempDir 是为了让调用方持有它，避免目录被提前删除。
    fn test_server() -> (Arc<Server>, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = Server::new(Store::new(dir.path()).expect("store"), Stats::new());
        (server, dir)
    }

    fn ok_resp(data: Value) -> ApiResponse {
        ApiResponse {
            status: "ok".to_string(),
            retcode: 0,
            data,
            ..Default::default()
        }
    }

    /// 取出宿主写出的下一个请求帧，并按帧里的 echo 投递响应。
    ///
    /// 返回解析后的请求，测试因此能同时断言「发出去的形状」和「收回来的数据」。
    async fn answer_next(
        session: &Session,
        rx: &mut mpsc::UnboundedReceiver<Message>,
        resp: ApiResponse,
    ) -> Value {
        let frame = rx.recv().await.expect("宿主应写出一个请求帧");
        let Message::Text(text) = frame else {
            panic!("宿主写出的必须的是文本帧");
        };
        let req: Value = serde_json::from_str(text.as_str()).expect("请求帧必须是合法 JSON");
        let echo = req
            .get("echo")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let waiter = session.pending.lock().remove(&echo);
        let waiter = waiter.expect("请求帧的 echo 必须在 pending 里有等待者");
        let _ = waiter.send(ApiResponse {
            echo: echo.clone(),
            ..resp
        });
        req
    }

    /// 常驻应答器：每个请求都用 `reply` 生成的响应回，模拟连着的 IM 端。
    fn spawn_answerer(
        session: Arc<Session>,
        mut rx: mpsc::UnboundedReceiver<Message>,
        reply: impl Fn(&Value) -> ApiResponse + Send + 'static,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            while let Some(frame) = rx.recv().await {
                let Message::Text(text) = frame else {
                    continue;
                };
                let Ok(req) = serde_json::from_str::<Value>(text.as_str()) else {
                    continue;
                };
                let echo = req
                    .get("echo")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let resp = ApiResponse {
                    echo: echo.clone(),
                    ..reply(&req)
                };
                let waiter = session.pending.lock().remove(&echo);
                if let Some(waiter) = waiter {
                    let _ = waiter.send(resp);
                }
            }
        })
    }

    // ==================== Session::close / info ====================

    #[test]
    fn session_close_is_idempotent_and_emits_exactly_one_close_frame() {
        let (session, mut rx) = new_session("10.0.0.1:5000");
        assert!(!session.is_closed());

        session.close("first");
        assert!(session.is_closed(), "close 后必须立刻可见地进入已关闭态");

        // 入队是同步的（unbounded channel），try_recv 即可取到，不需要 await
        let frame = rx.try_recv().expect("第一次 close 应同步写出 Close 帧");
        let Message::Close(Some(frame)) = frame else {
            panic!("close 必须写出带原因的 Close 帧");
        };
        assert_eq!(frame.code, 1000);
        assert_eq!(&*frame.reason, "first");

        // 二次 close 直接被 swap 短路：不得再写一帧，否则对端会看到两次关闭。
        session.close("second");
        assert!(
            rx.try_recv().is_err(),
            "重复 close 不该再发出第二个 Close 帧"
        );
    }

    #[test]
    fn session_close_drops_pending_waiters_and_clears_the_map() {
        let (session, _rx) = new_session("10.0.0.1:5000");
        let (tx, mut waiter_rx) = oneshot::channel::<ApiResponse>();
        session.pending.lock().insert("e1".to_string(), tx);

        session.close("gone");

        assert!(
            session.pending.lock().is_empty(),
            "close 必须清空 pending，让等待方立刻失败而不是干等 30s"
        );
        // Sender 被 drop 必须是 **Closed**：`Empty`（还没人回）与 `Disconnected`
        // 都算 is_err()，只有精确到变体才能真正证明「等待方立刻失败」。
        assert!(
            matches!(
                waiter_rx.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Closed)
            ),
            "close 必须 drop 掉 Sender（→ Closed），而不是 merely 没人回（Empty）"
        );
    }

    #[test]
    fn session_info_reflects_live_identity_and_group_cache() {
        let (session, _rx) = new_session("10.0.0.1:5000");
        let fresh = session.info();
        assert_eq!(fresh.self_id, 0);
        assert_eq!(fresh.nickname, "");
        assert_eq!(fresh.remote_addr, "10.0.0.1:5000");
        assert_eq!(fresh.group_count, 0);
        assert!(fresh.groups.is_empty());

        session.self_id.store(777, Ordering::SeqCst);
        *session.nickname.write() = "奈亚子".to_string();
        *session.groups.write() = vec![
            Group {
                group_id: 1,
                group_name: "a".to_string(),
                member_count: 2,
                max_member_count: 3,
            },
            Group {
                group_id: 2,
                group_name: "b".to_string(),
                member_count: 4,
                max_member_count: 5,
            },
        ];

        let info = session.info();
        assert_eq!(info.self_id, 777);
        assert_eq!(info.nickname, "奈亚子");
        assert_eq!(
            info.group_count,
            info.groups.len(),
            "group_count 必须与 groups 长度同源，WebUI 两处展示不能矛盾"
        );
        assert_eq!(info.group_count, 2);
        assert_eq!(info.groups[1].group_name, "b");
        // connected_at 建连即定，不随身份变化漂移
        assert_eq!(info.connected_at, fresh.connected_at);
    }

    // ==================== Server 只读聚合 ====================

    #[test]
    fn bot_ids_are_sorted_even_though_the_map_is_not_ordered() {
        let (server, _dir) = test_server();
        assert!(server.get_bot_ids().is_empty());

        // HashMap 迭代顺序随机；排序是 get_bot_ids 对上层（/api/bots、call 的
        // 单 bot 判定）提供的唯一稳定契约。
        for id in [900_i64, 10, 50000, 7] {
            let (session, _rx) = new_session("127.0.0.1:1");
            session.self_id.store(id, Ordering::SeqCst);
            server.sessions.write().insert(id, session);
        }
        assert_eq!(server.get_bot_ids(), vec![7, 10, 900, 50000]);
        let bots = server.get_bots();
        assert_eq!(bots.len(), 4);
        assert_eq!(
            bots.iter().filter(|b| b.self_id == 50000).count(),
            1,
            "get_bots 必须一会话一条，不重复不遗漏"
        );
    }

    #[test]
    fn lookup_group_name_guards_the_id_boundary_and_trims() {
        let (server, _dir) = test_server();
        let (session, _rx) = new_session("127.0.0.1:1");
        *session.groups.write() = vec![
            Group {
                group_id: 100,
                group_name: "  正式群  ".to_string(),
                member_count: 0,
                max_member_count: 0,
            },
            Group {
                group_id: 200,
                group_name: "   ".to_string(),
                member_count: 0,
                max_member_count: 0,
            },
            Group {
                group_id: 300,
                group_name: String::new(),
                member_count: 0,
                max_member_count: 0,
            },
        ];
        server.sessions.write().insert(1, session);

        // 边界：0 与负数直接短路，连 map 都不该查
        assert_eq!(server.lookup_group_name(0), None);
        assert_eq!(server.lookup_group_name(-1), None);
        assert_eq!(server.lookup_group_name(i64::MIN), None);

        assert_eq!(
            server.lookup_group_name(100).as_deref(),
            Some("正式群"),
            "群名两端空白必须 trim 后再返回"
        );
        // 空白群名等于没有名字：不能把 "  " 当成群名喂给模板
        assert_eq!(server.lookup_group_name(200), None);
        assert_eq!(server.lookup_group_name(300), None);
        assert_eq!(server.lookup_group_name(999), None);
    }

    // ==================== Server::call 路由 ====================

    #[tokio::test]
    async fn call_without_any_connection_reports_no_connection() {
        let (server, _dir) = test_server();
        let err = server
            .call("get_login_info", Value::Null)
            .await
            .expect_err("零连接必须报错");
        assert_eq!(err.to_string(), "no onebot connection");
    }

    #[tokio::test]
    async fn call_with_several_bots_refuses_to_guess() {
        let (server, _dir) = test_server();
        for id in [11_i64, 22] {
            let (session, _rx) = new_session("127.0.0.1:1");
            server.sessions.write().insert(id, session);
        }
        let err = server
            .call("send_msg", json!({}))
            .await
            .expect_err("多 bot 时不得随机挑一个发出去");
        assert!(
            err.to_string()
                .contains("multiple bots connected, use CallWithBot"),
            "报错要指名出路，实际 {err}"
        );
    }

    #[tokio::test]
    async fn call_forwards_action_and_params_to_the_single_bot() {
        let (server, _dir) = test_server();
        let (session, mut rx) = new_session("127.0.0.1:1");
        server.sessions.write().insert(11, session.clone());

        let caller = {
            let server = server.clone();
            tokio::spawn(async move {
                server
                    .call("get_group_member_list", json!({"group_id": 7}))
                    .await
            })
        };
        let req = answer_next(&session, &mut rx, ok_resp(json!([{"uid": "1"}]))).await;
        assert_eq!(req["action"], "get_group_member_list");
        assert_eq!(req["params"], json!({"group_id": 7}));

        let resp = caller.await.unwrap().expect("单 bot 时 call 应直接路由");
        assert_eq!(resp.status, "ok");
        assert_eq!(resp.data[0]["uid"], json!("1"));
    }

    #[tokio::test(start_paused = true)]
    async fn call_with_bot_waits_out_the_identify_window_instead_of_failing_fast() {
        // 生产事故复刻：入站事件在 get_login_info→get_group_list 完成前就触发出站，
        // 旧实现立即 bail("bot not connected") 让回显静默丢失。
        // 这里用虚拟时间把「识别 300ms 后才完成」确定性地喂进去。
        let (server, _dir) = test_server();
        let late = {
            let server = server.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                let (session, rx) = new_session("127.0.0.1:1");
                session.self_id.store(4242, Ordering::SeqCst);
                spawn_answerer(session.clone(), rx, |req| {
                    ok_resp(json!({"echoed": req["action"]}))
                });
                server.sessions.write().insert(4242, session);
            })
        };

        let resp = server
            .call_with_bot(4242, "send_group_msg", json!({"msg": "hi"}))
            .await
            .expect("识别在 2s 窗口内完成时不得报错");
        assert_eq!(resp.data["echoed"], json!("send_group_msg"));
        late.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn call_with_bot_gives_up_after_the_full_identify_window() {
        let (server, _dir) = test_server();
        let started = tokio::time::Instant::now();
        let err = server
            .call_with_bot(4242, "get_login_info", Value::Null)
            .await
            .expect_err("始终没连上就必须失败");
        let waited = started.elapsed();

        assert_eq!(err.to_string(), "bot not connected: 4242");
        // 窗口长度是那次竞态修复的一部分：缩短到几百毫秒会让竞态重新出现。
        assert!(
            waited >= Duration::from_millis(2_000) && waited < Duration::from_millis(2_200),
            "应等满 2s 识别窗口再失败，实际 {waited:?}"
        );
    }

    // ==================== call_raw ====================

    #[tokio::test]
    async fn call_raw_refuses_a_closed_session_without_writing() {
        let (session, mut rx) = new_session("10.0.0.1:5000");
        session.close("bye");
        // close() 自己会写一帧 Close，先把它取走，之后通道里只可能剩 call_raw 的产物
        let Message::Close(_) = rx.try_recv().expect("close 应写出 Close 帧") else {
            panic!("close 写出的应是 Close 帧");
        };

        let err = call_raw(&session, "get_login_info", Value::Null, None)
            .await
            .expect_err("已关闭的会话不该再发请求");
        assert_eq!(err.to_string(), "session closed");
        assert!(
            rx.try_recv().is_err(),
            "closed 检查必须在写通道之前，否则会给对端发野请求"
        );
        assert!(
            session.pending.lock().is_empty(),
            "closed 检查提前返回时不该留下等待者"
        );
    }

    #[tokio::test]
    async fn call_raw_reports_send_failure_and_leaves_no_orphan_waiter() {
        let (session, rx) = new_session("10.0.0.1:5000");
        drop(rx); // 写通道另一端的接收者消失

        let err = call_raw(&session, "get_login_info", json!({}), None)
            .await
            .expect_err("发送失败必须报错而不是挂住");
        assert_eq!(err.to_string(), "ws send failed");
        assert!(
            session.pending.lock().is_empty(),
            "发送失败时必须回滚 pending，否则每失败一次就泄漏一个 oneshot"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn call_raw_times_out_after_thirty_seconds_and_cleans_up() {
        let (session, _rx) = new_session("10.0.0.1:5000");
        // 不启动应答器：对端沉默。虚拟时钟让 30s 超时瞬间发生。
        let stats = Stats::new();
        let err = call_raw(&session, "get_login_info", Value::Null, Some(stats.clone()))
            .await
            .expect_err("对端沉默必须超时");
        assert_eq!(err.to_string(), "timeout");
        assert!(
            session.pending.lock().is_empty(),
            "超时后必须摘掉等待者，否则重连同一 self_id 时旧 echo 还能被投递"
        );
        // 语义：sent 统计的是「写出去了多少请求」，超时也计一次。
        assert_eq!(stats.snapshot().sent_count, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn call_raw_is_canceled_when_the_waiter_is_evicted() {
        let (session, mut rx) = new_session("10.0.0.1:5000");
        let caller = {
            let session = session.clone();
            tokio::spawn(
                async move { call_raw(&session, "get_login_info", Value::Null, None).await },
            )
        };
        let frame = rx.recv().await.expect("请求应已写出");
        let Message::Text(_) = frame else {
            panic!("应为文本帧");
        };
        // 模拟另一次 close() 抢占：pending 被清空 → Sender drop → 等待方 canceled
        session.pending.lock().clear();

        let err = caller.await.unwrap().expect_err("被摘掉等待者必须报错");
        assert_eq!(err.to_string(), "canceled");
    }

    #[tokio::test]
    async fn wire_request_omits_null_params_and_carries_a_unique_uuid_echo() {
        let (session, mut rx) = new_session("10.0.0.1:5000");
        let first = {
            let session = session.clone();
            tokio::spawn(async move { call_raw(&session, "get_status", Value::Null, None).await })
        };
        let req = answer_next(&session, &mut rx, ok_resp(json!({"online": true}))).await;
        assert_eq!(req["action"], "get_status");
        assert!(
            req.get("params").is_none(),
            "params 为 null 时整个字段必须省略；OneBot 实现看到 \"params\":null 会当成对象解析"
        );
        let echo1 = req["echo"].as_str().expect("echo 必须是字符串").to_string();
        assert!(
            Uuid::parse_str(&echo1).is_ok(),
            "echo 必须是 uuid，实际 {echo1}"
        );
        first.await.unwrap().expect("第一次调用应成功");

        let second = {
            let session = session.clone();
            tokio::spawn(
                async move { call_raw(&session, "get_status", json!({"foo": 1}), None).await },
            )
        };
        let req2 = answer_next(&session, &mut rx, ok_resp(json!({}))).await;
        assert_eq!(req2["params"], json!({"foo": 1}));
        let echo2 = req2["echo"]
            .as_str()
            .expect("echo 必须是字符串")
            .to_string();
        assert_ne!(echo1, echo2, "echo 必须逐请求唯一，否则并发响应会串号");
        second.await.unwrap().expect("第二次调用应成功");
    }

    #[tokio::test(start_paused = true)]
    async fn send_actions_are_counted_twice_on_ok_only() {
        // Go 的 callWithSession 语义：每次成功写 +1，send_* 且 status==ok 再 +1。
        // 计数口径会直接体现在 /api/stats 上，属对外契约。
        for (action, status, want) in [
            ("send_group_msg", "ok", 2),
            ("send_private_msg", "ok", 2),
            ("send_msg", "ok", 2),
            ("send_group_msg", "failed", 1),
            ("send_forward_msg", "ok", 1),
            ("get_group_info", "ok", 1),
        ] {
            let (session, rx) = new_session("10.0.0.1:5000");
            spawn_answerer(session.clone(), rx, move |_| ApiResponse {
                status: status.to_string(),
                ..Default::default()
            });
            let stats = Stats::new();
            call_raw(&session, action, json!({}), Some(stats.clone()))
                .await
                .expect("调用应成功");
            assert_eq!(
                stats.snapshot().sent_count,
                want,
                "action={action} status={status} 的 sent 计数不符"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn call_raw_without_stats_still_works() {
        // handle_socket 之外的调用方可能传 None；统计缺失不能影响调用本身。
        let (session, rx) = new_session("10.0.0.1:5000");
        spawn_answerer(session.clone(), rx, |_| ok_resp(json!({"ok": 1})));
        let resp = call_raw(&session, "get_login_info", Value::Null, None)
            .await
            .expect("stats 为空不应影响调用");
        assert_eq!(resp.data, json!({"ok": 1}));
        assert_eq!(resp.status, "ok");
    }

    // ==================== 数值与形状的边界 ====================

    #[test]
    fn value_as_i64_coercion_matrix() {
        // 字符串允许两侧空白
        assert_eq!(value_as_i64(&json!(" 12 ")), 12);
        // 浮点向零截断（不是四舍五入）
        assert_eq!(value_as_i64(&json!(12.9)), 12);
        assert_eq!(value_as_i64(&json!(-3.7)), -3);
        // 非十进制字符串不解析：科学计数法会被当成 0，而不是 1000
        assert_eq!(value_as_i64(&json!("1e3")), 0);
        assert_eq!(value_as_i64(&json!("0x10")), 0);
        // 布尔/空/容器一律 0
        for v in [json!(true), Value::Null, json!([]), json!({}), json!("")] {
            assert_eq!(value_as_i64(&v), 0, "{v} 应降级为 0");
        }
        // 超出 i64 的字符串解析失败 → 0
        assert_eq!(value_as_i64(&json!("99999999999999999999")), 0);
        // 已知危险边界：JSON 里的 u64 走 `as i64` 回绕，不是报错。
        // 超过 i64::MAX 的 id 在下游会变成负数（OneBot id 实际不会这么大）。
        assert_eq!(value_as_i64(&json!(u64::MAX)), -1);
        assert_eq!(value_as_i64(&json!(i64::MAX)), i64::MAX);
    }

    #[test]
    fn json_i64_missing_key_is_zero() {
        assert_eq!(json_i64(&json!({"a": 1}), "b"), 0);
        assert_eq!(json_i64(&Value::Null, "a"), 0);
        assert_eq!(json_i64(&json!({"a": null}), "a"), 0);
    }

    #[test]
    fn event_self_id_only_reports_a_real_id() {
        assert_eq!(event_self_id(&json!({"self_id": 5})), Some(5));
        assert_eq!(event_self_id(&json!({"self_id": "5"})), Some(5));
        // 0 视为「未知」，与 None 同义（上层用它判断是否需要补 self_id）
        assert_eq!(event_self_id(&json!({})), None);
        assert_eq!(event_self_id(&json!({"self_id": "0"})), None);
        assert_eq!(event_self_id(&json!({"self_id": false})), None);
        assert_eq!(event_self_id(&Value::Null), None);
    }

    #[test]
    fn ensure_self_id_rewrites_only_the_top_level_key() {
        // 已识别连接上收到的事件一律以连接身份为准：
        // 伪造 self_id 的事件不能被拿去冒充另一个 bot 的路由。
        let ev = ensure_self_id(
            json!({
                "self_id": 1,
                "post_type": "message",
                "detail_body": {"self_id": 999},
            }),
            55,
        );
        assert_eq!(ev["self_id"], json!(55));
        assert_eq!(
            ev["detail_body"]["self_id"],
            json!(999),
            "只覆盖顶层 self_id，嵌套的转发原文必须原样保留"
        );
        assert_eq!(ev["post_type"], json!("message"));

        // 没有该字段时补上
        let ev = ensure_self_id(json!({"post_type": "notice"}), 55);
        assert_eq!(ev["self_id"], json!(55));

        // 连接未识别（self_id==0）时不注入 0，保留事件自带身份
        let untouched = json!({"self_id": 7, "post_type": "message"});
        assert_eq!(ensure_self_id(untouched.clone(), 0), untouched);

        // 非对象事件（畸形输入）不得 panic，也不得改形状
        assert_eq!(ensure_self_id(json!([1, 2]), 55), json!([1, 2]));
        assert_eq!(ensure_self_id(Value::Null, 55), Value::Null);
        assert_eq!(ensure_self_id(json!("x"), 55), json!("x"));
    }

    #[test]
    fn percent_decode_is_single_pass_and_lossy_on_invalid_utf8() {
        // 只解一层：`%2541` 解成 `%41` 而不是 `A`，避免二次解码把
        // 上游已经转义过的令牌拆成别的东西。
        assert_eq!(percent_decode("%2541"), "%41");
        // `+` 是空格的表单编码，`%2B` 才是真正的加号
        assert_eq!(percent_decode("%2B"), "+");
        assert_eq!(percent_decode("a+b+c"), "a b c");
        // 截断的转义原样保留（末尾 1~2 字节都不能被吞掉）
        assert_eq!(percent_decode("%"), "%");
        assert_eq!(percent_decode("%4"), "%4");
        assert_eq!(percent_decode("a%4"), "a%4");
        // 非法十六进制
        assert_eq!(percent_decode("%4g"), "%4g");
        assert_eq!(percent_decode("%%%"), "%%%");
        // 大小写十六进制等价
        assert_eq!(percent_decode("%c3%a9"), percent_decode("%C3%A9"));
        assert_eq!(percent_decode("%C3%A9"), "é");
        // 非法 UTF-8 字节序列用替换字符兜底，绝不 panic
        assert_eq!(percent_decode("%FF"), "\u{FFFD}");
        // 空串
        assert_eq!(percent_decode(""), "");
    }

    #[test]
    fn access_token_edge_cases_never_panic_and_never_default_to_allow() {
        // 查询串里给了空的 access_token，不能把空串当有效凭据
        assert!(check_access_token("s3cret", &HeaderMap::new(), Some("access_token=")).is_err());
        // 期望值非空时，空查询串/只含分隔符都不放行
        assert!(check_access_token("s3cret", &HeaderMap::new(), Some("")).is_err());
        assert!(check_access_token("s3cret", &HeaderMap::new(), Some("&&&")).is_err());
        // 键名区分大小写：`Access_Token` 不算
        assert!(
            check_access_token("s3cret", &HeaderMap::new(), Some("Access_Token=s3cret")).is_err()
        );
        // 多字节令牌必须按解码后的字节比较
        assert!(
            check_access_token("é", &HeaderMap::new(), Some("access_token=%C3%A9")).is_ok(),
            "百分号编码的多字节令牌应能通过"
        );
        assert!(check_access_token("é", &HeaderMap::new(), Some("access_token=e")).is_err());
        // 非 UTF-8 的 Authorization 头：to_str 失败要静默跳过，不能 panic，
        // 也不能因为「读不出令牌」就放行。
        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            axum::http::HeaderValue::from_bytes(&[b"Bearer s3cr".as_slice(), &[0xFF]].concat())
                .expect("字节头应能构造"),
        );
        assert!(check_access_token("s3cret", &headers, None).is_err());
        // 只有 scheme 没有 token（分隔符后为空）
        headers.insert(AUTHORIZATION, "Bearer ".parse().unwrap());
        assert!(check_access_token("s3cret", &headers, None).is_err());
        // 制表符分隔不是合法的分隔方式（实现只认第一个空格）
        headers.insert(AUTHORIZATION, "Bearer\ts3cret".parse().unwrap());
        assert!(check_access_token("s3cret", &headers, None).is_err());
    }
}

/// `handle_socket` / `ws_upgrade` 需要真 WebSocket，单独放一个文件走内存链路。
/// 声明必须在这里：未声明的 .rs 文件完全不参与编译。
#[cfg(test)]
mod socket_tests;
