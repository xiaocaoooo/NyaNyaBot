//! `handle_socket` / `ws_upgrade` 的内存链路测试。
//!
//! 这两个函数需要一个真正的 `axum::extract::ws::WebSocket`，而它只能由 hyper
//! 完成 101 升级后构造（`inner` 字段私有，测试无法手工拼）。这里用
//! [`tokio::io::duplex`] 当网线：一侧挂 hyper + 与 `Server::start` 相同的路由，
//! 另一侧用 tungstenite 客户端，**不 bind 端口、不起监听、不等固定时序**。
//!
//! 走的是和线上完全一样的升级与帧编解码路径，因此能覆盖 mock 拿不到的分支：
//! 握手期鉴权、get_login_info→get_group_list 的识别时序、bot_access 拒绝、
//! 同 self_id 重连顶号、以及 reader 循环面对畸形帧的存活行为。

use super::*;
use axum::Router;
use axum::extract::ConnectInfo;
use axum::http::Request;
use axum::routing::get;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper_util::rt::TokioIo;
use hyper_util::service::TowerToHyperService;
use std::net::SocketAddr;
use std::task::{Context, Poll};
use tokio::io::DuplexStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::error::ProtocolError;

const REMOTE: &str = "203.0.113.7:55555";

/// Store 需要一个目录来承载 access_token / bot_access；返回 TempDir 让调用方续命。
fn test_server() -> (Arc<Server>, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let server = Server::new(Store::new(dir.path()).expect("store"), Stats::new());
    (server, dir)
}

/// `ws_upgrade` 用 `ConnectInfo` 取远端地址；内存管道没有连接信息，
/// 所以在服务层注入一个固定的假对端地址（这正是它在被测路径里的唯一用途）。
#[derive(Clone)]
struct WithRemote<S> {
    inner: S,
    remote: SocketAddr,
}

impl<S> tower::Service<Request<Incoming>> for WithRemote<S>
where
    S: tower::Service<Request<Incoming>> + Clone,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request<Incoming>) -> Self::Future {
        let mut req = req;
        req.extensions_mut().insert(ConnectInfo(self.remote));
        self.inner.call(req)
    }
}

/// 完成一次真实的 WS 握手；`Err` 里是握手失败的文本（含被拒时的状态码）。
async fn ws_connect(
    server: Arc<Server>,
    path_and_query: &str,
) -> std::result::Result<WebSocketStream<DuplexStream>, String> {
    let remote: SocketAddr = REMOTE.parse().expect("常量地址");
    // 路由与 Server::start 保持一字不差，只是传输层换成了内存管道
    let app = Router::new()
        .route("/", get(ws_upgrade))
        .route("/onebot/v11/ws", get(ws_upgrade))
        .with_state(server);
    let service = WithRemote {
        inner: app.into_service::<Incoming>(),
        remote,
    };

    let (host_io, client_io) = tokio::io::duplex(1 << 20);
    tokio::spawn(async move {
        let conn = http1::Builder::new()
            .serve_connection(TokioIo::new(host_io), TowerToHyperService::new(service));
        // 升级发生后 hyper 把连接移交给 on_upgrade 回调，这里继续 poll 到收尾
        let _ = conn.with_upgrades().await;
    });

    let request = format!("ws://nyanyabot.test{path_and_query}")
        .into_client_request()
        .expect("客户端请求应能构造");
    match tokio_tungstenite::client_async(request, client_io).await {
        Ok((stream, _resp)) => Ok(stream),
        Err(err) => Err(err.to_string()),
    }
}

/// 硬上限而非等待条件：正常路径都是毫秒级，卡住时宁可报错也不要挂住整轮测试。
/// 注意在 `start_paused` 下它同样走虚拟时钟，必须大于被测的生产超时。
const HARD_CAP: Duration = Duration::from_secs(10);

/// 原始读结果：`None` 表示流结束，`Some(Err(..))` 表示协议层错误
/// （例如对端没走关闭握手就断开），测试要能区分这三种收尾。
async fn next_raw(
    ws: &mut WebSocketStream<DuplexStream>,
    cap: Duration,
) -> Option<std::result::Result<WsMessage, WsError>> {
    match tokio::time::timeout(cap, ws.next()).await {
        Ok(inner) => inner,
        Err(_) => panic!("超过上限 {cap:?} 仍未收到帧"),
    }
}

async fn recv_frame(ws: &mut WebSocketStream<DuplexStream>) -> WsMessage {
    next_raw(ws, HARD_CAP)
        .await
        .expect("连接不该提前结束")
        .expect("帧应能解析")
}

/// 读一帧并断言是文本 JSON，返回解析结果。
async fn recv_json(ws: &mut WebSocketStream<DuplexStream>) -> Value {
    match recv_frame(ws).await {
        WsMessage::Text(text) => serde_json::from_str(text.as_str()).expect("应是合法 JSON"),
        other => panic!("期望文本帧，实际 {other:?}"),
    }
}

/// 读一帧并断言是 Close，返回 (code, reason)。
async fn recv_close(ws: &mut WebSocketStream<DuplexStream>) -> (u16, String) {
    match recv_frame(ws).await {
        WsMessage::Close(Some(frame)) => (u16::from(frame.code), frame.reason.to_string()),
        other => panic!("期望 Close 帧，实际 {other:?}"),
    }
}

async fn send_json(ws: &mut WebSocketStream<DuplexStream>, payload: Value) {
    ws.send(WsMessage::Text(payload.to_string().into()))
        .await
        .expect("发送文本帧不该失败");
}

/// 按 OneBot 11 的约定回响应（echo 必须回带，否则宿主认不出这是响应）。
async fn answer(ws: &mut WebSocketStream<DuplexStream>, request: &Value, data: Value) {
    send_json(
        ws,
        json!({
            "status": "ok",
            "retcode": 0,
            "message": "",
            "wording": "",
            "data": data,
            "echo": request["echo"],
        }),
    )
    .await;
}

/// 走完「识别 + 群列表」引导，返回宿主请求过的 action 序列。
async fn identify(
    ws: &mut WebSocketStream<DuplexStream>,
    login: Value,
    groups: Value,
) -> Vec<String> {
    let mut actions = Vec::new();
    let login_req = recv_json(ws).await;
    actions.push(login_req["action"].as_str().unwrap_or("").to_string());
    answer(ws, &login_req, login).await;

    let groups_req = recv_json(ws).await;
    actions.push(groups_req["action"].as_str().unwrap_or("").to_string());
    answer(ws, &groups_req, groups).await;
    actions
}

/// 现状（缺陷，已登记在 `.agents/docs/testing-round-4.md`「需改生产码」清单第 1 条）：
/// `session.close()` 只把 Close 帧塞进写通道，两个引导失败分支紧接着
/// `write_task.abort()`，那一帧还没写出任务就死了 —— 对端看到的是
/// **ResetWithoutClosingHandshake**，而不是干净的 Close。
/// 对比 `bot access denied` 分支：那里 abort 前留了 50ms 冲刷窗口。
/// 本函数把「当前真实收尾形态」锁死；若生产码补上冲刷，这里会失败并提醒同步更新断言。
fn assert_reset_without_closing_handshake(
    raw: Option<std::result::Result<WsMessage, WsError>>,
    what: &str,
) {
    match raw {
        Some(Err(WsError::Protocol(ProtocolError::ResetWithoutClosingHandshake))) => (),
        other => panic!("期望 {what} 以无关闭握手的重置收尾，实际 {other:?}"),
    }
}

/// 等到条件成立；每次让出一小片时间让 IO 任务推进，超时上限只是失败兜底。
async fn eventually<F: FnMut() -> bool>(mut done: F, what: &str) {
    for _ in 0..2_000 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    panic!("等待超时：{what}");
}

// ==================== 握手与识别 ====================

#[tokio::test]
async fn identified_bot_is_registered_with_its_group_cache() {
    let (server, _dir) = test_server();

    let mut ws = ws_connect(server.clone(), "/onebot/v11/ws")
        .await
        .expect("默认无令牌时握手应放行");

    // 引导顺序是对外契约：先 get_login_info，再 get_group_list
    let actions = identify(
        &mut ws,
        // user_id 给字符串：NapCat / LLOneBot 常把 id 序列化成字符串
        json!({"user_id": "123456", "nickname": "小奶猫"}),
        json!([
            {"group_id": 1, "group_name": " 正式群 ", "member_count": "3", "max_member_count": 200},
            {"group_id": 2, "group_name": "", "member_count": 5},
        ]),
    )
    .await;
    assert_eq!(actions, vec!["get_login_info", "get_group_list"]);

    eventually(|| server.get_bot_ids() == vec![123456], "bot 注册").await;
    let bots = server.get_bots();
    assert_eq!(bots.len(), 1);
    assert_eq!(bots[0].nickname, "小奶猫");
    assert_eq!(bots[0].remote_addr, REMOTE, "远端地址来自 ConnectInfo");
    assert_eq!(bots[0].group_count, 2);
    assert_eq!(bots[0].groups[0].member_count, 3, "member_count 允许字符串");
    assert_eq!(bots[0].groups[0].max_member_count, 200);
    assert_eq!(bots[0].groups[1].member_count, 5);
    assert_eq!(
        bots[0].groups[1].max_member_count, 0,
        "缺字段降级为 0，不该让整份群列表作废"
    );
    assert_eq!(server.lookup_group_name(1).as_deref(), Some("正式群"));

    // 断开后必须从注册表摘掉，否则出站调用会打向死连接
    let _ = ws.send(WsMessage::Close(None)).await;
    eventually(|| server.get_bot_ids().is_empty(), "断连后摘除会话").await;
}

#[tokio::test]
async fn missing_user_id_in_login_info_closes_the_connection() {
    let (server, _dir) = test_server();
    let mut ws = ws_connect(server.clone(), "/")
        .await
        .expect("根路径同样接受升级");

    let login_req = recv_json(&mut ws).await;
    assert_eq!(login_req["action"], json!("get_login_info"));
    // 对端回了一个没有 user_id 的「成功」响应：不能注册出一个 self_id=0 的幽灵 bot
    answer(&mut ws, &login_req, json!({"nickname": "anon"})).await;

    // 实测行为见 `assert_reset_without_closing_handshake` 的注释。
    let raw = next_raw(&mut ws, HARD_CAP).await;
    assert_reset_without_closing_handshake(raw, "无效 user_id 的引导");
    assert!(server.get_bot_ids().is_empty(), "身份无效时不得进入注册表");
}

#[tokio::test(start_paused = true)]
async fn silent_peer_times_out_the_login_and_closes() {
    // 对端连上后一言不发：get_login_info 的 30s 超时把连接收掉，而不是永远占着一个槽位。
    // 用虚拟时钟，这个分支不需要真的等 30 秒。
    let (server, _dir) = test_server();
    let mut ws = ws_connect(server.clone(), "/").await.expect("握手应成功");
    let _login_req = recv_json(&mut ws).await;

    // 上限必须大于 call_raw 的 30s，否则虚拟时钟会先跳过测试自己的上限。
    // 收尾形态同 `missing_user_id_...`：Close 帧被 abort 吞掉，只剩重置。
    let raw = next_raw(&mut ws, Duration::from_secs(60)).await;
    assert_reset_without_closing_handshake(raw, "静默对端超时后的引导");
    assert!(server.get_bot_ids().is_empty());
}

// ==================== 入站事件处理 ====================

#[tokio::test]
async fn events_are_rewritten_to_the_connection_identity() {
    let (server, _dir) = test_server();
    let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
    server.set_handler(move |event| {
        let _ = tx.send(event);
    });

    let mut ws = ws_connect(server.clone(), "/").await.expect("握手应成功");
    identify(&mut ws, json!({"user_id": 5, "nickname": "n"}), json!([])).await;
    eventually(|| server.get_bot_ids() == vec![5], "bot 注册").await;

    // 引导期的响应不能被当成事件重复分发
    assert!(rx.try_recv().is_err(), "识别阶段的响应帧不该作为事件下发");

    // 伪造 self_id 必须以连接身份为准：否则多 bot 下会把事件路由给别的 bot
    send_json(
        &mut ws,
        json!({"post_type": "message", "self_id": 999, "message": "hi"}),
    )
    .await;
    let got = tokio::time::timeout(HARD_CAP, rx.recv())
        .await
        .expect("事件应被分发")
        .expect("分发通道不该关闭");
    assert_eq!(got["self_id"], json!(5));
    assert_eq!(got["message"], json!("hi"));

    // 畸形输入：非 JSON 文本必须被静默丢弃，且不能踢掉连接
    ws.send(WsMessage::Text("not json at all".into()))
        .await
        .expect("发送裸文本不该失败");
    send_json(&mut ws, json!({"post_type": "notice"})).await;
    let got = tokio::time::timeout(HARD_CAP, rx.recv())
        .await
        .expect("坏帧之后的事件仍应被分发")
        .expect("分发通道不该关闭");
    assert_eq!(got, json!({"post_type": "notice", "self_id": 5}));
    assert_eq!(server.get_bot_ids(), vec![5], "坏帧不该改变连接或注册状态");

    // 带 status + 未知 echo 的响应帧：reader 循环一旦认定它是响应就 `continue`，
    // **即使没有任何等待者也不会退化成事件**。
    // 语义：伪造一份「看起来像响应」的帧不能把它塞进插件的事件流。
    send_json(
        &mut ws,
        json!({"status": "ok", "retcode": 0, "data": {"post_type": "message"}, "echo": "stale-echo"}),
    )
    .await;
    let swallowed = tokio::time::timeout(Duration::from_millis(300), rx.recv()).await;
    assert!(
        swallowed.is_err(),
        "未知 echo 的响应帧必须被丢弃，不该作为事件下发，实际 {swallowed:?}"
    );

    // 被丢弃后连接与分发链路都必须照常
    send_json(&mut ws, json!({"post_type": "notice"})).await;
    let got = tokio::time::timeout(HARD_CAP, rx.recv())
        .await
        .expect("丢弃响应帧后的事件仍应被分发")
        .expect("通道不该关闭");
    assert_eq!(got, json!({"post_type": "notice", "self_id": 5}));
}

#[tokio::test]
async fn a_response_frame_without_status_is_not_matched_to_the_waiter() {
    // 引导期：宿主正等 get_group_list 的响应。只带 echo、不带 status 的帧
    // 不满足响应判定条件，必须继续等，而不是把等待者喂错数据。
    let (server, _dir) = test_server();
    let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
    server.set_handler(move |event| {
        let _ = tx.send(event);
    });

    let mut ws = ws_connect(server.clone(), "/").await.expect("握手应成功");
    let login_req = recv_json(&mut ws).await;
    answer(&mut ws, &login_req, json!({"user_id": 8, "nickname": "k"})).await;
    let groups_req = recv_json(&mut ws).await;
    assert_eq!(groups_req["action"], json!("get_group_list"));

    send_json(
        &mut ws,
        json!({"echo": groups_req["echo"], "data": [{"group_id": 1}]}),
    )
    .await;
    // 这帧被当成事件下发（此时连接已识别，self_id 会被改写）
    let got = tokio::time::timeout(HARD_CAP, rx.recv())
        .await
        .expect("缺 status 的帧应落到事件分发而不是被吞")
        .expect("通道不该关闭");
    assert_eq!(got["self_id"], json!(8));

    // 真正的响应到达后引导才完成
    answer(&mut ws, &groups_req, json!([])).await;
    eventually(
        || server.get_bot_ids() == vec![8],
        "补上 status 后引导应完成",
    )
    .await;
}

// ==================== 访问控制 ====================

#[tokio::test]
async fn wrong_access_token_is_rejected_before_the_upgrade() {
    let (server, _dir) = test_server();
    server
        .store
        .update(|cfg| cfg.onebot.reverse_ws.access_token = "s3cret".to_string())
        .expect("写入配置");

    // 没有凭据
    let err = ws_connect(server.clone(), "/onebot/v11/ws")
        .await
        .expect_err("缺令牌必须拒绝握手");
    assert!(err.contains("401"), "应返回 401，实际 {err}");
    // 错误令牌
    let err = ws_connect(server.clone(), "/onebot/v11/ws?access_token=nope")
        .await
        .expect_err("错令牌必须拒绝握手");
    assert!(err.contains("401"), "应返回 401，实际 {err}");
    assert!(
        server.get_bot_ids().is_empty(),
        "握手被拒时不该进入 handle_socket"
    );

    // 正确令牌（百分号编码）→ 放行，宿主随即发出 get_login_info
    let mut ws = ws_connect(server.clone(), "/onebot/v11/ws?access_token=s3%63ret")
        .await
        .expect("正确令牌应放行");
    let req = recv_json(&mut ws).await;
    assert_eq!(req["action"], json!("get_login_info"));
}

#[tokio::test]
async fn blacklisted_bot_is_closed_with_policy_violation() {
    let (server, _dir) = test_server();
    server
        .store
        .update(|cfg| cfg.bot_access.blacklist_bots = vec![4242])
        .expect("写入配置");

    let mut ws = ws_connect(server.clone(), "/").await.expect("握手应成功");
    // 引导两问都会得到响应，但身份命中黑名单后连接以 1008 关闭
    let login_req = recv_json(&mut ws).await;
    answer(
        &mut ws,
        &login_req,
        json!({"user_id": 4242, "nickname": "x"}),
    )
    .await;

    let (code, reason) = recv_close(&mut ws).await;
    assert_eq!(code, 1008, "策略拒绝应使用 1008");
    assert_eq!(reason, "bot access denied");
    assert!(
        server.get_bot_ids().is_empty(),
        "被拒绝的 bot 不得进入注册表"
    );
}

#[tokio::test]
async fn ignored_bot_keeps_the_socket_but_stops_receiving_events() {
    let (server, _dir) = test_server();
    server
        .store
        .update(|cfg| {
            cfg.bot_access.default_policy = "deny".to_string();
            cfg.bot_access.reject_behavior = "ignore".to_string();
        })
        .expect("写入配置");
    let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
    server.set_handler(move |event| {
        let _ = tx.send(event);
    });

    let mut ws = ws_connect(server.clone(), "/").await.expect("握手应成功");
    let login_req = recv_json(&mut ws).await;
    answer(&mut ws, &login_req, json!({"user_id": 77, "nickname": "x"})).await;

    // ignore 语义：不断连（保留 socket），但停止分发事件，也不注册 bot。
    // 这里用有界负向检查证明「没有 Close、没有事件」，而不是靠固定 sleep 猜。
    let probe = tokio::time::timeout(Duration::from_millis(300), ws.next()).await;
    assert!(
        probe.is_err(),
        "ignore 模式下不该收到 Close，实际 {:?}",
        probe.as_ref().ok()
    );
    send_json(&mut ws, json!({"post_type": "message", "message": "hi"})).await;
    let leaked = tokio::time::timeout(Duration::from_millis(300), rx.recv()).await;
    assert!(
        leaked.is_err(),
        "被 ignore 的 bot 的事件不得进入分发器，实际 {leaked:?}"
    );
    assert!(server.get_bot_ids().is_empty());
}

// ==================== 顶号 ====================

#[tokio::test]
async fn reconnecting_with_the_same_self_id_replaces_the_old_session() {
    let (server, _dir) = test_server();

    let mut old_ws = ws_connect(server.clone(), "/").await.expect("旧连接握手");
    identify(
        &mut old_ws,
        json!({"user_id": 900, "nickname": "old"}),
        json!([]),
    )
    .await;
    eventually(|| server.get_bot_ids() == vec![900], "旧连接注册").await;

    let mut new_ws = ws_connect(server.clone(), "/").await.expect("新连接握手");
    identify(
        &mut new_ws,
        json!({"user_id": 900, "nickname": "new"}),
        json!([]),
    )
    .await;
    eventually(
        || server.get_bots().len() == 1 && server.get_bots()[0].nickname == "new",
        "顶号",
    )
    .await;

    // 旧连接必须收到 Close，否则 IM 端以为还连着、继续往死连接推事件
    let (code, reason) = recv_close(&mut old_ws).await;
    assert_eq!(code, 1000);
    assert_eq!(reason, "replaced by new connection");

    // 关键竞态：旧连接随后退出时不得把**新**会话从表里摘掉（指针比对）。
    // 用一次经新连接的往返作为因果屏障：调用成功即证明表里仍是新会话。
    let _ = old_ws.send(WsMessage::Close(None)).await;
    drop(old_ws);
    let caller = {
        let server = server.clone();
        tokio::spawn(async move {
            server
                .call_with_bot(900, "get_group_info", json!({"group_id": 1}))
                .await
        })
    };
    let req = recv_json(&mut new_ws).await;
    assert_eq!(req["action"], json!("get_group_info"));
    answer(&mut new_ws, &req, json!({"group_id": 1, "group_name": "g"})).await;
    let resp = caller.await.unwrap().expect("新会话必须仍可调用");
    assert_eq!(resp.data["group_name"], json!("g"));
    assert_eq!(server.get_bot_ids(), vec![900], "旧连接清理不得误删新会话");
}
