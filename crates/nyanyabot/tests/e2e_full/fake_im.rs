//! Fake IM 模拟器：把 OneBot v11 端点模拟成一个「真实」IM 提供端进程。
//!
//! 生产中这一侧是 NapCat / Lagrange / LuckyLillia 等。本模拟器实现
//! **通用 OneBot v11 人格**（5 平台 quirks 差异由 `nyanyabot_connect::platform`
//! 的 provider 表描述，模拟器后续版本可加载同一张表模拟各平台——首期先通用）。
//!
//! 行为特征（模拟「真的 IM」）：
//! - 收到 `send_msg` 返回**递增的 message_id**（不是固定 42）
//! - 主动按间隔推心跳事件（lifecycle）
//! - 查询类 action（get_login_info / get_version_info）返回合理结构
//! - 支持反向 WS（作为 client 连宿主）与正向 WS（作为 server 等宿主连）
//! - 会话记录：全部收到的事件与 action 调用都留档，供编排器断言
//!
//! 以库形式提供（由 e2e 测试进程内启动一个模拟器实例监听独立端口，
//! 或 spawn 独立进程——两种模式共用本实现）。

#![allow(dead_code)]

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::ws::{Message, WebSocket};
use axum::extract::{State, WebSocketUpgrade};
use axum::response::IntoResponse as _;
use axum::routing::{get, post};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::mpsc;

// ---------------------------------------------------------------------------
// 会话记录（黑盒断言的观测面）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct ActionCall {
    pub action: String,
    pub params: Value,
    pub echo: Value,
}

#[derive(Debug, Default)]
pub struct ImRecord {
    pub calls: Vec<ActionCall>,
    pub send_params: Vec<Value>,
}

/// One queued upstream business failure (transport stays healthy).
///
/// `remaining` lets a scenario fail the same action N times without touching
/// anything that comes after it.
#[derive(Debug, Clone)]
struct InjectedFailure {
    action: String,
    retcode: i64,
    msg: String,
    remaining: usize,
}

/// Pop one queued failure for `action`, if any is left.
///
/// Matching is on the exact action name: a scenario that injects a failure for
/// `send_group_msg` must not accidentally break `get_login_info` and turn an
/// unrelated assertion into a false red.
fn take_injected_failure(
    queue: &Arc<Mutex<Vec<InjectedFailure>>>,
    action: &str,
) -> Option<(i64, String)> {
    let mut q = queue.lock().unwrap();
    let idx = q
        .iter()
        .position(|f| f.action == action && f.remaining > 0)?;
    q[idx].remaining -= 1;
    let hit = (q[idx].retcode, q[idx].msg.clone());
    if q[idx].remaining == 0 {
        q.remove(idx);
    }
    Some(hit)
}

/// 模拟器的观测句柄：测试拿它断言「宿主/插件最终对 IM 做了什么」。
#[derive(Clone)]
pub struct ImHandle {
    record: Arc<Mutex<ImRecord>>,
    pub next_message_id: Arc<AtomicI64>,
    /// 心跳控制：true = 主动推 lifecycle 心跳。
    pub heartbeat: Arc<std::sync::atomic::AtomicBool>,
    pub self_id: i64,
    /// 正向 WS server 的已连 client 计数（实例级，测试并行不互相污染）。
    pub forward_clients: Arc<std::sync::atomic::AtomicUsize>,
    /// 正向 WS 的事件广播通道（实例级）。
    pub forward_event_tx: Arc<Mutex<Option<mpsc::UnboundedSender<Value>>>>,
    /// 平台人格：get_version_info 应答时用的 app_name（默认 "FakeIM"）。
    /// 5 平台人格场景用它模拟 NapCat/Lagrange 等各家的版本指纹。
    pub persona_app_name: Arc<Mutex<String>>,
    /// Queued upstream business failures (see [`ImHandle::fail_next_actions`]).
    failures: Arc<Mutex<Vec<InjectedFailure>>>,
}

impl ImHandle {
    /// 换上平台人格：后续 get_version_info 的应答 app_name 换成指定平台。
    pub fn set_persona_app_name(&self, name: &str) {
        *self.persona_app_name.lock().unwrap() = name.to_string();
    }

    /// 让接下来 `times` 次 `<action>` 调用返回**业务失败**（transport 仍然健康）。
    ///
    /// 真实 IM 会在链路正常的情况下对单个 action 报 `retcode != 0`（未登录、
    /// 参数非法、目标不存在）。宿主的契约是把它**原样**透出成
    /// `status="failed"` 的结构化应答，而不是退化成传输层 `Err`——
    /// 本方法就是这个契约的注入面。
    pub fn fail_next_actions(&self, action: &str, retcode: i64, msg: &str, times: usize) {
        self.failures.lock().unwrap().push(InjectedFailure {
            action: action.to_string(),
            retcode,
            msg: msg.to_string(),
            remaining: times,
        });
    }

    pub fn record_snapshot(&self) -> ImRecord {
        let g = self.record.lock().unwrap();
        ImRecord {
            calls: g.calls.clone(),
            send_params: g.send_params.clone(),
        }
    }

    pub fn send_snapshot(&self) -> Vec<Value> {
        self.record.lock().unwrap().send_params.clone()
    }

    pub fn next_msg_id(&self) -> i64 {
        self.next_message_id.fetch_add(1, Ordering::SeqCst) + 1000
    }

    /// 反向形态构造（FakeIM 作为 client 连宿主）：无 forward 计数/广播态。
    pub fn for_reverse(self_id: i64) -> Self {
        Self {
            record: Arc::new(Mutex::new(ImRecord::default())),
            next_message_id: Arc::new(AtomicI64::new(0)),
            heartbeat: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            self_id,
            forward_clients: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            forward_event_tx: Arc::new(Mutex::new(None)),
            persona_app_name: Arc::new(Mutex::new("FakeIM".to_string())),
            failures: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// 正向形态专用构造：带实例级的 client 计数与广播通道
    /// （每个 FakeIM 实例独立，多场景并行不互相污染）。
    pub fn for_forward(self_id: i64) -> Self {
        Self {
            record: Arc::new(Mutex::new(ImRecord::default())),
            next_message_id: Arc::new(AtomicI64::new(0)),
            heartbeat: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            self_id,
            forward_clients: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            forward_event_tx: Arc::new(Mutex::new(None)),
            persona_app_name: Arc::new(Mutex::new("FakeIM".to_string())),
            failures: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// 是否已有 client 连上我们的 WS server（宿主/Connect connect 的信号）。
    pub fn has_ws_client(&self) -> bool {
        self.forward_clients.load(Ordering::SeqCst) > 0
    }

    /// 向连着的宿主广播事件（server→client 推送语义，实例级通道）。
    pub fn broadcast(&self, event: Value) -> anyhow::Result<()> {
        let tx = self.forward_event_tx.lock().unwrap().clone();
        let Some(tx) = tx else {
            anyhow::bail!("没有宿主连上模拟器正向 WS");
        };
        tx.send(event)
            .map_err(|e| anyhow::anyhow!("broadcast send: {e}"))?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// 中途故障注入：协议端的 HTTP 面（畸形/失败响应，不是起机就坏）
// ---------------------------------------------------------------------------

/// HTTP 面的故障开关，**实例级**（每个 `serve_*` 一个）。
///
/// 为什么需要它：`protocols.<x>.endpoint` 在起机时就写死了，指向死端口只能验
/// 「一开始就连不上」；真实故障是跑着跑着协议端开始返回网关页 / 5xx / 401，
/// 而宿主必须**退化**（结构化失败）而不是 panic、挂死或把另一条协议链路带崩。
/// 场景据此在链路已就绪之后再切换应答形态。
///
/// 两个协议模拟器共用同一张表，这样它们归一化结果的差异（milky 用负 retcode、
/// satori 用 HTTP 码原值）可证明是**宿主的契约差异**，而非模拟器实现差异。
#[derive(Clone, Default)]
pub struct Chaos(Arc<std::sync::atomic::AtomicUsize>);

impl Chaos {
    /// 正常应答。
    pub const OFF: usize = 0;
    /// 500 + 非 JSON 文本（上游崩溃 / 反代错误页）。
    pub const SERVER_ERROR: usize = 1;
    /// 200 + 根本不是 JSON 的响应体（被门户/CDN 劫持）。
    pub const NOT_JSON: usize = 2;
    /// 401（token 被上游拒了）。
    pub const UNAUTHORIZED: usize = 3;

    pub fn set(&self, mode: usize) {
        self.0.store(mode, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn mode(&self) -> usize {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// 故障态下协议端该怎么答；[`Chaos::OFF`] 时返回 `None`（走正常人格）。
///
/// 与正常人格一样**先记账再答**：断言「上游确实被联系过、只是答得烂」才有依据。
fn chaos_answer(
    chaos: &Chaos,
    handle: &ImHandle,
    action: &str,
    params: Value,
) -> Option<(axum::http::StatusCode, String)> {
    let mode = chaos.mode();
    if mode == Chaos::OFF {
        return None;
    }
    handle.record.lock().unwrap().calls.push(ActionCall {
        action: action.to_string(),
        params,
        echo: Value::Null,
    });
    let (status, body) = match mode {
        m if m == Chaos::SERVER_ERROR => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "E2E-CHAOS-500 upstream exploded".to_string(),
        ),
        m if m == Chaos::NOT_JSON => (
            axum::http::StatusCode::OK,
            "<html>E2E-CHAOS-NOT-JSON gateway page</html>".to_string(),
        ),
        m if m == Chaos::UNAUTHORIZED => (
            axum::http::StatusCode::UNAUTHORIZED,
            "E2E-CHAOS-401 token rejected".to_string(),
        ),
        other => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            format!("E2E-CHAOS-UNKNOWN mode {other}"),
        ),
    };
    Some((status, body))
}

// ---------------------------------------------------------------------------
// 通用 OneBot v11 人格
// ---------------------------------------------------------------------------

pub fn generic_version_info() -> Value {
    json!({
        "app_name": "FakeIM",
        "app_version": "1.0.0",
        "protocol_version": "v11",
        "impl": "fake-im-simulator",
    })
}

pub fn persona_dispatch(msg: Value, handle: &ImHandle) -> Value {
    let persona = handle.persona_app_name.lock().unwrap().clone();
    let action = msg
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let echo = msg.get("echo").cloned().unwrap_or(Value::Null);
    handle.record.lock().unwrap().calls.push(ActionCall {
        action: action.clone(),
        params: msg.get("params").cloned().unwrap_or(json!({})),
        echo: echo.clone(),
    });

    // Injected upstream business failure: the call is recorded (the upstream was
    // genuinely contacted) but answered with a non-zero retcode.
    if let Some((failed_retcode, failed_msg)) = take_injected_failure(&handle.failures, &action) {
        return json!({
            "status": "failed",
            "retcode": failed_retcode,
            "msg": failed_msg,
            "wording": failed_msg,
            "data": Value::Null,
            "echo": echo,
        });
    }

    let retcode = 0;
    let data: Value = match action.as_str() {
        "get_version_info" | "get_version" => {
            let mut v = generic_version_info();
            v["app_name"] = Value::String(persona);
            v
        }
        "get_login_info" | "get_login" => json!({"user_id": handle.self_id, "nickname": "FakeIM"}),
        "send_msg" | "send_private_msg" | "send_group_msg" => {
            let mid = handle.next_msg_id();
            handle
                .record
                .lock()
                .unwrap()
                .send_params
                .push(msg.get("params").cloned().unwrap_or(json!({})));
            json!({"message_id": mid})
        }
        "send_like"
        | "set_group_kick"
        | "set_group_ban"
        | "set_group_leave"
        | "set_friend_add_request"
        | "set_group_add_request" => json!({}),
        "get_msg" => json!({
            "message_id": 1234,
            "real_id": 1234,
            "sender": {"user_id": 2001, "nickname": "FakeUser", "card": ""},
            "time": 1700000000,
            "message": "hello",
            "raw_message": "hello",
        }),
        "delete_msg" | "set_msg_emoji_like" | "send_group_forward_msg" => json!({}),
        "get_image" => json!({"file": "fake.jpg", "url": "https://example.invalid/fake.jpg"}),
        _ => {
            // 允许未知 action（宿主的 provider 探测只走 get_version_info，这里兜底）
            json!({})
        }
    };
    json!({
        "status": "ok",
        "retcode": retcode,
        "data": data,
        "echo": echo,
    })
}

pub async fn answer_with(handle: &ImHandle, msg: Value) -> Value {
    persona_dispatch(msg, handle)
}

// ---------------------------------------------------------------------------
// 正向 WS：宿主作为 client 连模拟器（模拟器是 WS server）
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct SimState {
    pub handle: ImHandle,
}

pub async fn serve_forward_ws(handle: ImHandle) -> anyhow::Result<u16> {
    let port = crate::alloc_port();
    let state = SimState { handle };
    let app = Router::new()
        .route("/ws", get(ws_upgrade))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok(port)
}

async fn ws_upgrade(
    State(state): State<SimState>,
    ws: WebSocketUpgrade,
) -> axum::response::Response {
    ws.on_upgrade(move |socket| ws_session(socket, state.handle))
}

async fn ws_session(socket: WebSocket, handle: ImHandle) {
    let (mut sender, mut receiver) = socket.split();
    handle.forward_clients.fetch_add(1, Ordering::SeqCst);
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<Value>();
    *handle.forward_event_tx.lock().unwrap() = Some(ev_tx);
    // 心跳任务：每 30s 推 lifecycle（模拟真实 IM 的 keepalive）
    let (hb_tx, mut hb_rx) = mpsc::channel::<Value>(8);
    let hb_handle = handle.clone();
    tokio::spawn(async move {
        loop {
            if hb_handle.heartbeat.load(Ordering::SeqCst) {
                let _ = hb_tx
                    .send(json!({
                        "post_type": "meta_event",
                        "meta_event_type": "heartbeat",
                        "self_id": hb_handle.self_id,
                        "time": 1700000000,
                        "status": {"online": true, "good": true},
                    }))
                    .await;
            }
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
    });

    loop {
        tokio::select! {
            frame = receiver.next() => {
                let Some(Ok(msg)) = frame else { break };
                if let Message::Text(txt) = msg {
                    let Ok(v) = serde_json::from_str::<Value>(&txt) else { continue };
                    let reply = persona_dispatch(v, &handle);
                    if sender.send(Message::Text(reply.to_string().into())).await.is_err() {
                        break;
                    }
                }
            }
            hb = hb_rx.recv() => {
                let Some(ev) = hb else { break };
                if sender
                    .send(Message::Text(ev.to_string().into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            ev = ev_rx.recv() => {
                let Some(ev) = ev else { break };
                if sender
                    .send(Message::Text(ev.to_string().into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
    }
    handle.forward_clients.fetch_sub(1, Ordering::SeqCst);
}

// ---------------------------------------------------------------------------
// HTTP API 形态：宿主 HttpApi 主动 POST 到我们（模拟器是 HTTP server）
// 路由：POST {base}/<action>，body=params，回 {status,retcode,data,echo}
// ---------------------------------------------------------------------------

pub async fn serve_http_api(handle: ImHandle) -> anyhow::Result<(u16, ImHandle)> {
    let port = crate::alloc_port();
    let state = SimState {
        handle: handle.clone(),
    };
    let app = Router::new()
        .route("/{*action}", post(http_action))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok((port, handle))
}

async fn http_action(
    State(state): State<SimState>,
    axum::extract::Path(action): axum::extract::Path<String>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> axum::response::Json<Value> {
    // 鉴权语义与真实 IM 一致：Authorization: Bearer <token>
    // （token 由宿主配置决定；模拟器不校验值——那是宿主的职责，
    //  这里只需要确认宿主真的带头了）
    let has_auth = headers
        .get("authorization")
        .map(|v| {
            v.to_str()
                .map(|t| t.starts_with("Bearer "))
                .unwrap_or(false)
        })
        .unwrap_or(false);
    let params: Value = serde_json::from_slice(&body).unwrap_or(json!({}));
    let mut msg = json!({"action": action, "params": params});
    if has_auth {
        msg["echo"] = json!("http-e2e");
    }
    let reply = persona_dispatch(msg, &state.handle);
    axum::response::Json(reply)
}

// ---------------------------------------------------------------------------
// 反向 WS：模拟器作为 client 主动连宿主
// ---------------------------------------------------------------------------

/// 主动连接宿主的反向 WS 端点；返回一个可以随时发事件/断线的驱动句柄。
pub async fn connect_reverse_ws(
    url: &str,
    access_token: &str,
    self_id: i64,
) -> anyhow::Result<ReverseWsClient> {
    let (ws, _resp) = tokio_tungstenite::connect_async(url).await?;
    ReverseWsClient::new(ws, access_token, self_id).await
}

pub struct ReverseWsClient {
    pub ws: futures_util::stream::SplitSink<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        tokio_tungstenite::tungstenite::Message,
    >,
    pub rx: futures_util::stream::SplitStream<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    >,
    pub handle: ImHandle,
    /// 宿主 action 请求发到这个通道；由调用方决定怎么回答。
    pub inbox: mpsc::Receiver<Value>,
    inbox_tx: mpsc::Sender<Value>,
}

impl ReverseWsClient {
    pub async fn new(
        ws: tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        _access_token: &str,
        self_id: i64,
    ) -> anyhow::Result<Self> {
        let (ws_tx, ws_rx) = ws.split();
        let handle = ImHandle {
            record: Arc::new(Mutex::new(ImRecord::default())),
            next_message_id: Arc::new(AtomicI64::new(0)),
            heartbeat: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            self_id,
            forward_clients: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            forward_event_tx: Arc::new(Mutex::new(None)),
            persona_app_name: Arc::new(Mutex::new("FakeIM".to_string())),
            failures: Arc::new(Mutex::new(Vec::new())),
        };
        let (inbox_tx, inbox) = mpsc::channel(64);
        Ok(Self {
            ws: ws_tx,
            rx: ws_rx,
            handle,
            inbox,
            inbox_tx,
        })
    }

    /// 向宿主推一个 OneBot 事件。
    pub async fn push_event(&mut self, event: Value) -> anyhow::Result<()> {
        use futures_util::SinkExt;
        self.ws
            .send(tokio_tungstenite::tungstenite::Message::Text(
                event.to_string().into(),
            ))
            .await?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// 事件构造器（模拟「真实用户行为」的消息形态）
// ---------------------------------------------------------------------------

pub mod ev {
    use serde_json::{Value, json};

    pub fn group_message(self_id: i64, group_id: i64, user_id: i64, text: &str) -> Value {
        group_message_with_seq(self_id, group_id, user_id, text, rand_id())
    }

    /// 带 real_seq 的群消息（chatlog 落库的唯一键组分之一；吞吐场景
    /// 必须每条不同，否则被 UNIQUE(group_id, real_seq) 合并）。
    pub fn group_message_with_seq(
        self_id: i64,
        group_id: i64,
        user_id: i64,
        text: &str,
        real_seq: i64,
    ) -> Value {
        json!({
            "post_type": "message",
            "message_type": "group",
            "sub_type": "normal",
            "message_id": rand_id(),
            "real_seq": real_seq,
            "user_id": user_id,
            "group_id": group_id,
            "self_id": self_id,
            "time": 1700000000,
            "raw_message": text,
            "message": text,
            "sender": {
                "user_id": user_id,
                "nickname": format!("User{user_id}"),
                "card": "",
                "role": "member",
            },
        })
    }

    pub fn private_message(self_id: i64, user_id: i64, text: &str) -> Value {
        json!({
            "post_type": "message",
            "message_type": "private",
            "sub_type": "friend",
            "message_id": rand_id(),
            "user_id": user_id,
            "self_id": self_id,
            "time": 1700000000,
            "raw_message": text,
            "message": text,
            "sender": {"user_id": user_id, "nickname": format!("User{user_id}")},
        })
    }

    pub fn cq_group_message(self_id: i64, group_id: i64, user_id: i64, cq: &str) -> Value {
        let mut ev = group_message(self_id, group_id, user_id, cq);
        ev["raw_message"] = Value::String(cq.into());
        ev
    }

    pub fn group_recall(self_id: i64, group_id: i64, user_id: i64, message_id: i64) -> Value {
        json!({
            "post_type": "notice",
            "notice_type": "group_recall",
            "group_id": group_id,
            "user_id": user_id,
            "operator_id": user_id,
            "message_id": message_id,
            "self_id": self_id,
            "time": 1700000000,
        })
    }

    pub fn friend_request(self_id: i64, user_id: i64, flag: &str) -> Value {
        json!({
            "post_type": "request",
            "request_type": "friend",
            "user_id": user_id,
            "comment": "fake request",
            "flag": flag,
            "self_id": self_id,
            "time": 1700000000,
        })
    }

    fn rand_id() -> i64 {
        use std::sync::atomic::{AtomicI64, Ordering};
        static SEQ: AtomicI64 = AtomicI64::new(5000);
        SEQ.fetch_add(1, Ordering::SeqCst)
    }
}

// ---------------------------------------------------------------------------
// 共用泵：FakeIM 作为反向 WS client 连宿主（应答 action + 推事件）
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct RevWsLink {
    pub handle: ImHandle,
    push_tx: tokio::sync::mpsc::UnboundedSender<Value>,
    close_tx: tokio::sync::mpsc::UnboundedSender<()>,
}

/// 连上宿主反向 WS 并起应答泵；返回可推事件/主动关的驱动句柄。
pub async fn rev_ws_pump(url: &str, handle: ImHandle) -> anyhow::Result<RevWsLink> {
    let (ws, _resp) = tokio_tungstenite::connect_async(url).await?;
    let h = handle.clone();
    let (push_tx, mut push_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let (close_tx, mut close_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let (mut ws_tx, mut ws_rx) = ws.split();

    let h_in = h.clone();
    tokio::spawn(async move {
        use tokio_tungstenite::tungstenite::Message;
        loop {
            tokio::select! {
                frame = ws_rx.next() => {
                    let Some(Ok(Message::Text(txt))) = frame else { break };
                    let Ok(v) = serde_json::from_str::<Value>(&txt) else { continue };
                    let reply = crate::fake_im::answer_with(&h_in, v).await;
                    if ws_tx.send(Message::Text(reply.to_string().into())).await.is_err() {
                        break;
                    }
                }
                ev = push_rx.recv() => {
                    let Some(ev) = ev else { break };
                    if ws_tx.send(Message::Text(ev.to_string().into())).await.is_err() {
                        break;
                    }
                }
                _ = close_rx.recv() => {
                    let _ = ws_tx.close().await;
                    break;
                }
            }
        }
    });

    Ok(RevWsLink {
        handle,
        push_tx,
        close_tx,
    })
}

impl RevWsLink {
    /// 等宿主完成 bot identified（宿主发出 get_login_info 并收到应答）。
    ///
    /// 生产级竞态防护：宿主的出站 call 按 self_id 查连接表，而注册发生在
    /// identified 之后；识别未完时发起 call 会被静默丢弃（e2e 在 ubuntu
    /// 2 核上抓出：command matched 后 38ms 才 identified，echo 的
    /// send_group_msg 全丢）。生产中 IM 慢识别 + 用户立即发消息同样会踩。
    pub async fn wait_identified(&self) -> anyhow::Result<()> {
        let h = self.handle.clone();
        crate::eventually(
            "宿主 bot identified（get_login_info 已应答）",
            Duration::from_secs(20),
            Duration::from_millis(200),
            move || {
                h.record_snapshot()
                    .calls
                    .iter()
                    .any(|c| c.action == "get_login_info")
                    .then_some(())
            },
        )
        .await
        .map(|_| ())
        .map_err(|e| anyhow::anyhow!("{e}"))
    }

    pub async fn push(&self, event: Value) -> anyhow::Result<()> {
        self.push_tx.send(event).map_err(|e| anyhow::anyhow!("{e}"))
    }

    pub async fn close(&self) {
        let _ = self.close_tx.send(());
    }
}

// ===========================================================================
// Milky 形态：单端口双面（POST /<method> API + GET /event WS 事件流）
// ===========================================================================

/// Milky 模拟器。endpoint 指向本端口：宿主 POST 动作到 /<method>，
/// 同时以 WS client 连入 /event 接收事件（milky 真实部署同端口同布局）。
pub struct MilkyFake {
    pub port: u16,
    pub handle: ImHandle,
    /// HTTP 面的中途故障开关（见 [`Chaos`]）。
    pub chaos: Chaos,
    clients: Arc<std::sync::atomic::AtomicUsize>,
    event_tx: Arc<Mutex<Option<tokio::sync::mpsc::UnboundedSender<Value>>>>,
}

pub async fn serve_milky(self_id: i64) -> anyhow::Result<Arc<MilkyFake>> {
    let handle = ImHandle::for_reverse(self_id);
    let port = crate::alloc_port();
    let clients = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let chaos = Chaos::default();
    let (ev_tx, ev_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let event_tx = Arc::new(Mutex::new(Some(ev_tx)));
    // receiver 放在 Mutex 里，/event upgrade 时 take（宿主只有一个连接）
    let ev_rx_holder = Arc::new(tokio::sync::Mutex::new(Some(ev_rx)));

    let ws_clients = clients.clone();
    let rx_holder = ev_rx_holder.clone();

    let event_router = axum::Router::new().route(
        "/event",
        axum::routing::get(move |ws: axum::extract::ws::WebSocketUpgrade| async move {
            let clients_in = ws_clients.clone();
            let rx_holder_in = rx_holder.clone();
            ws.on_upgrade(move |mut socket| async move {
                // axum WebSocket 自带 send/recv——不需要 futures_util trait
                // 取 receiver（如已被占则本连接无事件可收——宿主单连接语义成立）
                // take：宿主单连接语义——第二个连接拿不到 receiver 只能空等
                let mut rx = match rx_holder_in.lock().await.take() {
                    Some(r) => r,
                    None => return,
                };
                clients_in.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                loop {
                    // 读侧维持（Milky 单向流但 ws 需要双向保活：宿主侧可能发 ping）
                    let Some(next_ev) = rx.recv().await else {
                        break;
                    };
                    let frame = axum::extract::ws::Message::Text(next_ev.to_string().into());
                    if socket.send(frame).await.is_err() {
                        break;
                    }
                    // 宿主可能发 ping：tungstenite 会自动回 pong，这里清收
                    while let Ok(Some(_)) =
                        tokio::time::timeout(std::time::Duration::from_millis(1), socket.next())
                            .await
                    {
                        // drain
                    }
                }
                clients_in.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            })
        }),
    );

    let api_handle = handle.clone();
    let api_chaos = chaos.clone();
    let api_router = axum::Router::new()
        .route(
            "/{*method}",
            axum::routing::post(
                move |axum::extract::State(h): axum::extract::State<ImHandle>,
                      axum::extract::Path(method): axum::extract::Path<String>,
                      body: axum::body::Bytes| async move {
                    let params: Value = serde_json::from_slice(&body).unwrap_or(json!({}));
                    if let Some((status, text)) =
                        chaos_answer(&api_chaos, &h, &method, params.clone())
                    {
                        return (status, text).into_response();
                    }
                    let msg = json!({"action": method, "params": params});
                    let reply = persona_dispatch(msg, &h);
                    axum::response::Json(reply).into_response()
                },
            ),
        )
        .with_state(api_handle);

    let router = event_router.merge(api_router);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    Ok(Arc::new(MilkyFake {
        port,
        handle,
        chaos,
        clients,
        event_tx,
    }))
}

impl MilkyFake {
    pub fn has_client(&self) -> bool {
        self.clients.load(std::sync::atomic::Ordering::SeqCst) > 0
    }

    pub fn push_milky(&self, event: Value) -> anyhow::Result<()> {
        let tx = self.event_tx.lock().unwrap().clone();
        let Some(tx) = tx else {
            anyhow::bail!("Milky /event 无客户端");
        };
        tx.send(event).map_err(|e| anyhow::anyhow!("{e}"))
    }
}

/// Milky 原生事件（测试用）。
pub mod milky_ev {
    use serde_json::{Value, json};

    pub fn group_message(self_id: i64, group_id: i64, user_id: i64, text: &str) -> Value {
        json!({
            "event_type": "message_receive",
            "time": 1700000000,
            "self_id": self_id,
            "data": {
                "message_scene": "group",
                "peer_id": group_id,
                "sender_id": user_id,
                "message_seq": 45001,
                "time": 1700000000,
                "segments": [{"type": "text", "data": {"text": text}}],
                "group_member": {
                    "user_id": user_id,
                    "nickname": format!("MilkyUser{user_id}"),
                    "card": "",
                    "role": "member"
                }
            }
        })
    }

    pub fn private_message(self_id: i64, user_id: i64, text: &str) -> Value {
        json!({
            "event_type": "message_receive",
            "time": 1700000000,
            "self_id": self_id,
            "data": {
                "message_scene": "friend",
                "peer_id": user_id,
                "sender_id": user_id,
                "message_seq": 45002,
                "time": 1700000000,
                "segments": [{"type": "text", "data": {"text": text}}]
            }
        })
    }
}

// ===========================================================================
// Satori 形态：/v1/events WS（宿主作为 client 连入 + IDENTIFY 握手）
// 帧格式 {"op": N, "body": {...}}；op: 0=EVENT 1=PING 2=PONG 3=IDENTIFY 4=READY
// ===========================================================================

pub struct SatoriFake {
    pub port: u16,
    pub handle: ImHandle,
    /// HTTP 面的中途故障开关（见 [`Chaos`]）。
    pub chaos: Chaos,
    clients: Arc<std::sync::atomic::AtomicUsize>,
    event_tx: Arc<Mutex<Option<tokio::sync::mpsc::UnboundedSender<Value>>>>,
}

pub async fn serve_satori(self_id: i64) -> anyhow::Result<Arc<SatoriFake>> {
    let handle = ImHandle::for_reverse(self_id);
    let port = crate::alloc_port();
    let clients = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let chaos = Chaos::default();
    let (ev_tx, ev_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let event_tx = Arc::new(Mutex::new(Some(ev_tx)));
    let ev_rx_holder = Arc::new(tokio::sync::Mutex::new(Some(ev_rx)));

    let ws_clients = clients.clone();
    let rx_holder = ev_rx_holder.clone();
    let satori_chaos = chaos.clone();

    let router = axum::Router::new().route(
        "/v1/events",
        axum::routing::get(move |ws: axum::extract::ws::WebSocketUpgrade| async move {
            let clients_in = ws_clients.clone();
            let rx_holder_in = rx_holder.clone();
            ws.on_upgrade(move |mut socket| async move {
                // axum WebSocket 自带 send/recv——不需要 futures_util trait
                let mut rx = match rx_holder_in.lock().await.take() {
                    Some(r) => r,
                    None => return,
                };
                clients_in.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                // 读宿主发来 IDENTIFY / PING 帧，回 READY / PONG
                loop {
                    tokio::select! {
                        frame = socket.next() => {
                            let Some(Ok(axum::extract::ws::Message::Text(txt))) = frame else { break };
                            let Ok(v) = serde_json::from_str::<Value>(&txt) else { continue };
                            let op = v.get("op").and_then(Value::as_i64).unwrap_or(-1);
                            let body = v.get("body").cloned().unwrap_or(Value::Null);
                            match op {
                                3 => {
                                    // IDENTIFY → READY（空 logins：模拟端无账号概念）
                                    let ready = json!({"op": 4, "body": {"logins": []}});
                                    if socket
                                        .send(axum::extract::ws::Message::Text(
                                            ready.to_string().into(),
                                        ))
                                        .await
                                        .is_err()
                                    {
                                        break;
                                    }
                                }
                                1 => {
                                    // PING → PONG
                                    let pong = json!({"op": 2, "body": body});
                                    if socket
                                        .send(axum::extract::ws::Message::Text(
                                            pong.to_string().into(),
                                        ))
                                        .await
                                        .is_err()
                                    {
                                        break;
                                    }
                                }
                                _ => {}
                            }
                        }
                        ev = rx.recv() => {
                            // 事件帧（调用方构造完整 Satori 事件对象）
                            let Some(ev) = ev else { break };
                            let frame = json!({"op": 0, "body": ev});
                            if socket
                                .send(axum::extract::ws::Message::Text(
                                    frame.to_string().into(),
                                ))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                }
                clients_in.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            })
        }),
    )
    // Satori API 面：宿主把 OneBot action 翻译成 /v1/<method> POST
    // （message.create 等）。记录进 handle 并回 ok——e2efull 等插件的
    // 回显 call 的落点即此。
    .route(
        "/{*full_path}",
        axum::routing::post(
            move |axum::extract::State(h): axum::extract::State<ImHandle>,
             axum::extract::Path(method): axum::extract::Path<String>,
             body: axum::body::Bytes| async move {
                let params: Value = serde_json::from_slice(&body).unwrap_or(json!({}));
                if let Some((status, text)) =
                    chaos_answer(&satori_chaos, &h, &method, params.clone())
                {
                    return (status, text).into_response();
                }
                let msg = json!({"action": method, "params": params});
                let reply = persona_dispatch(msg, &h);
                axum::response::Json(reply).into_response()
            },
        ),
    )
    .with_state(handle.clone());
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    Ok(Arc::new(SatoriFake {
        port,
        handle,
        chaos,
        clients,
        event_tx,
    }))
}

impl SatoriFake {
    pub fn has_client(&self) -> bool {
        self.clients.load(std::sync::atomic::Ordering::SeqCst) > 0
    }

    /// 推一条 Satori 事件（body 直接是 satori event 对象）。
    pub fn push_satori(&self, event: Value) -> anyhow::Result<()> {
        let tx = self.event_tx.lock().unwrap().clone();
        let Some(tx) = tx else {
            anyhow::bail!("Satori /v1/events 无客户端");
        };
        tx.send(event).map_err(|e| anyhow::anyhow!("{e}"))
    }
}

/// Satori 原生事件构造器。type 用线上值（message-created 等别名
/// 见 satori_translate 的 classify 表——本构造器只造最常用的）。
pub mod satori_ev {
    use serde_json::{Value, json};

    /// Satori 群频道的 message-created（text 仅 content）。
    pub fn group_message(self_id: i64, channel_id: &str, user_id: &str, text: &str) -> Value {
        json!({
            "id": format!("evt-{self_id}-1"),
            "type": "message-created",
            "self_id": user_id.to_string(),
            "platform": "qq",
            "user": {"id": user_id, "name": format!("SatoriUser{user_id}"), "is_bot": false},
            "channel": {"id": channel_id, "type": 0, "name": "e2e-g"},
            "guild": {"id": "g-1", "name": "e2e-guild"},
            "member": {"user": {"id": user_id}, "nick": "", "roles": []},
            "content": text,
            "message": {
                "id": "m-1",
                "content": text,
                "channel": {"id": channel_id, "type": 0},
            },
            "sn": 91001
        })
    }

    /// 未知类型（验证 meta_event 兜底不丢弃）。
    pub fn unknown_type(self_id: i64) -> Value {
        json!({
            "id": format!("evt-{self_id}-2"),
            "type": "totally-unknown-event",
            "self_id": "10001",
            "platform": "qq",
            "sn": 91002
        })
    }
}
