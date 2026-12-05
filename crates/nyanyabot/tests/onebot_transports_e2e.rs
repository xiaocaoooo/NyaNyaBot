//! OneBot 三种「非反向 WS」传输的端到端连通验证。
//!
//! 每个测试都起一个**真实的 mock 协议端**（axum / WS 服务端），走真实的
//! HTTP/WS 网络路径，而不是只在内存里直接调内部函数。
//!
//! 覆盖：
//! - `http_api`：我们 POST → mock 回 JSON → 归一化成 ApiResponse
//! - `http_webhook`：mock 协议端 POST 事件 → 我们的服务端收下 → sink 收到
//! - `forward_ws`：mock WS 服务端 → 我们连上 → call 经 echo 关联拿到 reply

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::response::IntoResponse;
use axum::routing::post;
use nyanyabot::config::{ForwardWSConfig, HttpApiConfig, HttpWebhookConfig};
use nyanyabot::onebot::forwardws::ForwardWs;
use nyanyabot::onebot::httpapi::HttpApi;
use nyanyabot::onebot::httpwebhook::HttpWebhook;
use nyanyabot::onebot::transport::OneBotTransport;
use nyanyabot::protocol::EventSink;
use serde_json::{Value, json};

/// 取一个空闲端口：绑 0 拿系统分配的端口后立刻释放。
async fn free_port() -> u16 {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    l.local_addr().expect("addr").port()
}

// ---------------- http_api ----------------

#[tokio::test]
async fn http_api_calls_mock_server() {
    // mock 协议端：POST /get_status → {"status":"ok","retcode":0,"data":{"online":true}}
    async fn handler() -> impl IntoResponse {
        axum::Json(json!({"status": "ok", "retcode": 0, "data": {"online": true}}))
    }

    let port = free_port().await;
    let app = Router::new().route("/get_status", post(handler));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .expect("listen");
    tokio::spawn(async move {
        axum::serve(listener, app).await.ok();
    });

    let api = HttpApi::new(&HttpApiConfig {
        base_url: format!("http://127.0.0.1:{port}"),
        access_token: String::new(),
        timeout_secs: 5,
    });

    let resp = api
        .call(0, "get_status", Value::Null)
        .await
        .expect("http api call");
    assert_eq!(resp.status, "ok");
    assert_eq!(resp.retcode, 0);
    assert_eq!(resp.data["online"], json!(true));
}

#[tokio::test]
async fn http_api_propagates_business_failure() {
    async fn handler() -> impl IntoResponse {
        axum::Json(json!({"status": "failed", "retcode": -403, "msg": "not logged in"}))
    }

    let port = free_port().await;
    let app = Router::new().route("/send_msg", post(handler));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .expect("listen");
    tokio::spawn(async move {
        axum::serve(listener, app).await.ok();
    });

    let api = HttpApi::new(&HttpApiConfig {
        base_url: format!("http://127.0.0.1:{port}"),
        access_token: String::new(),
        timeout_secs: 5,
    });

    let resp = api
        .call(0, "send_msg", json!({"message": "hi"}))
        .await
        .expect("call");
    // 业务失败不是传输错误：必须正常返回，让插件自己判断
    assert_eq!(resp.status, "failed");
    assert_eq!(resp.retcode, -403);
}

// ---------------- http_webhook ----------------

#[tokio::test]
async fn http_webhook_receives_event() {
    let port = free_port().await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let sink: EventSink = {
        let tx = tx.clone();
        Arc::new(move |v: Value| {
            let _ = tx.send(v);
        })
    };

    let webhook = Arc::new(HttpWebhook::new(&HttpWebhookConfig {
        listen_addr: format!("127.0.0.1:{port}"),
        secret: "s3cret".to_string(),
        path: "/hook".to_string(),
    }));
    let _handle = webhook.clone().spawn(sink).expect("spawn webhook");

    // 等服务端起来
    tokio::time::sleep(Duration::from_millis(200)).await;

    let body = json!({
        "post_type": "message",
        "message_type": "group",
        "self_id": 10001,
        "group_id": 42,
        "user_id": 7,
        "raw_message": "[CQ:at,qq=10001] hi",
        "real_seq": 5
    });

    let client = reqwest_like_post(port, "/hook", "s3cret", body).await;
    assert_eq!(client, 204, "webhook should answer 204 No Content");

    let got = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("event timeout")
        .expect("channel closed");
    assert_eq!(got["raw_message"], json!("[CQ:at,qq=10001] hi"));
    assert_eq!(got["real_seq"], json!(5));

    // self_id 应被收集，供自机过滤使用
    assert_eq!(webhook.bot_ids(), vec![10001]);
}

#[tokio::test]
async fn http_webhook_rejects_bad_token() {
    let port = free_port().await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let sink: EventSink = Arc::new(move |v: Value| {
        let _ = tx.send(v);
    });

    let webhook = Arc::new(HttpWebhook::new(&HttpWebhookConfig {
        listen_addr: format!("127.0.0.1:{port}"),
        secret: "s3cret".to_string(),
        path: "/hook".to_string(),
    }));
    let _h = webhook.clone().spawn(sink).expect("spawn");
    tokio::time::sleep(Duration::from_millis(200)).await;

    let code = reqwest_like_post(port, "/hook", "wrong", json!({"self_id": 1})).await;
    assert_eq!(code, 401, "bad token must be rejected");
}

/// 手搓一个极简 HTTP POST（避免为测试引入 reqwest）。
async fn reqwest_like_post(port: u16, path: &str, token: &str, body: Value) -> u16 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect");
    let payload = body.to_string();
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    stream.write_all(req.as_bytes()).await.expect("write");
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.expect("read");
    let text = String::from_utf8_lossy(&buf);
    // 状态行形如 "HTTP/1.1 204 No Content"
    text.split_whitespace()
        .nth(1)
        .and_then(|c| c.parse::<u16>().ok())
        .unwrap_or(0)
}

// ---------------- forward_ws ----------------

#[tokio::test]
async fn forward_ws_round_trips_call_via_echo() {
    use futures_util::StreamExt;

    let port = free_port().await;

    // mock WS 协议端：收 ApiRequest，按 echo 回 ApiResponse
    let app = Router::new().route(
        "/",
        axum::routing::get(|ws: axum::extract::WebSocketUpgrade| async move {
            ws.on_upgrade(|mut socket| async move {
                while let Some(Ok(axum::extract::ws::Message::Text(text))) = socket.next().await {
                    let Ok(req) = serde_json::from_str::<Value>(&text) else {
                        continue;
                    };
                    let echo = req.get("echo").cloned().unwrap_or(Value::Null);
                    let action = req.get("action").and_then(|v| v.as_str()).unwrap_or("");
                    let resp = json!({
                        "status": "ok",
                        "retcode": 0,
                        "data": {"echoed_action": action},
                        "echo": echo
                    });
                    if socket
                        .send(axum::extract::ws::Message::Text(resp.to_string().into()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            })
        }),
    );
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .expect("listen");
    tokio::spawn(async move {
        axum::serve(listener, app).await.ok();
    });

    let sink: EventSink = Arc::new(|_| {});
    let fw = Arc::new(ForwardWs::new(&ForwardWSConfig {
        url: format!("ws://127.0.0.1:{port}"),
        access_token: String::new(),
        reconnect_backoff_start_secs: 1,
        reconnect_backoff_max_secs: 2,
    }));
    let _handle = fw.clone().spawn(sink);

    // 等连接建立（含 get_login_info 往返）
    tokio::time::sleep(Duration::from_millis(400)).await;

    let resp = tokio::time::timeout(
        Duration::from_secs(3),
        fw.call(0, "get_status", Value::Null),
    )
    .await
    .expect("call timeout")
    .expect("call failed");

    assert_eq!(resp.status, "ok");
    assert_eq!(resp.data["echoed_action"], json!("get_status"));
}
