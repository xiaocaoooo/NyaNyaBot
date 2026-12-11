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

    // ---- event_ws_url：错误信息要能指到具体病因 ----

    #[test]
    fn ws_url_error_messages_distinguish_the_causes() {
        // 已有测试只断言 is_err()；这里锁定**错误文案**，
        // 因为这三种病因的修法完全不同（填错 scheme vs 漏写 host vs 整栏留空）。
        let empty = event_ws_url("", "").expect_err("空 endpoint 必须报错");
        assert_eq!(empty.to_string(), "milky endpoint is empty");
        // 只有空白的 endpoint 经 trim 后同样算空，不能走到 scheme 判断去报「scheme 不对」
        let blank = event_ws_url("   ", "").expect_err("纯空白等同空");
        assert_eq!(blank.to_string(), "milky endpoint is empty");

        let scheme = event_ws_url("ws://host:8080", "").expect_err("ws:// 不是合法输入");
        assert!(
            scheme
                .to_string()
                .contains("must start with http:// or https://"),
            "应提示该填 http(s)://，实际：{scheme}"
        );
        // 大小写敏感：HTTP:// 不会被认出来（配置里手滑大写要能报错而不是静默连错）
        assert!(
            event_ws_url("HTTP://host", "").is_err(),
            "scheme 比较是大小写敏感的"
        );

        // 实测发现：`https://` 报的是 **scheme** 错，不是「缺 host」。
        // 原因是 `trim_end_matches('/')` 先把三个斜杠全吃掉，剩下 `"https:"`
        // 就再也匹配不上 `"https://"` 前缀了。
        // 因此实现里的 `if host.is_empty()` 分支**永远进不去**（本文件已按此锁定现行行为，
        // 真正的修复要在生产码里调整 trim 的顺序，已记入「需改生产码」清单）。
        let host = event_ws_url("https://", "").expect_err("https:// 后没有 host");
        assert_eq!(
            host.to_string(),
            "milky endpoint 'https:' must start with http:// or https://",
            "斜杠被 trim 掉后前缀已不匹配，报的是 scheme 错"
        );
        // 同一条路径对所有「只有 scheme 没有 host」的输入都成立
        assert!(event_ws_url("http://", "").is_err());
        assert!(event_ws_url("http", "").is_err());
    }

    #[test]
    fn ws_url_does_not_validate_host_content() {
        // 实测发现（行为锁定）：host 只做了「是否非空」这一项检查，
        // 而那个检查还因为前面的斜杠 trim 顺序而永远不为真。
        // 推演 "https:///␠/"（␠=空格）：
        //   trim()          → 末字符是 '/'，不动
        //   trim_end_matches('/') → 只去掉末尾那一个斜杠 → "https:///␠"
        //   strip_prefix("https://") → host = "␠"（前面还留着一个 '/'）
        // 拼出来是 wss://<斜杠+空格>/event —— 一个非法 host 被原样放行。
        //
        // 也就是说**配置打错成空白/多打一个斜杠不会在解析期被拦下**，
        // 要等到真去连的时候才失败（表现为连接错误而不是一条配置错误）。
        // 已记入「需改生产码」清单：host 应做可解析/非空白校验。
        let url = event_ws_url("https:/// /", "").expect("当前实现不校验 host 内容");
        assert_eq!(url, "wss:/// /event", "非法 host 被原样拼进 URL");
        // 同理，带空白、带问号的内容也不拦——它只关心前缀与是否为空
        assert_eq!(
            event_ws_url("http://a b", "").expect("ok"),
            "ws://a b/event",
            "host 里的空格同样不校验"
        );
        assert_eq!(
            event_ws_url("http://h?x=1", "").expect("ok"),
            "ws://h?x=1/event",
            "endpoint 里的 query 留在 host 段，/event 被挂到 query 后面（畸形但被放行）"
        );
    }

    #[test]
    fn ws_url_trims_whitespace_and_all_trailing_slashes() {
        // trim 后再 trim_end_matches('/')：多个斜杠要**全部**去掉，
        // 否则会拼出 ws://host//event 这种对端可能 404 的路径。
        assert_eq!(
            event_ws_url("  http://host:8080  ", "").expect("ok"),
            "ws://host:8080/event"
        );
        assert_eq!(
            event_ws_url("http://host:8080/", "").expect("ok"),
            "ws://host:8080/event"
        );
        assert_eq!(
            event_ws_url("https://host:443///", "").expect("ok"),
            "wss://host:443/event",
            "连续多个尾斜杠必须一次清干净"
        );
    }

    #[test]
    fn ws_url_keeps_endpoint_path_and_appends_event() {
        // 契约（按实现锁定）：endpoint 里的**路径前缀被保留**，只在末尾接 /event。
        // 也就是配 `https://milky.example.com/api` 得到的是 `wss://…/api/event`，
        // 而不是把 /api 丢掉。反向代理把 Milky 挂在子路径下时靠的就是这个行为。
        assert_eq!(
            event_ws_url("https://milky.example.com/api", "").expect("ok"),
            "wss://milky.example.com/api/event"
        );
        assert_eq!(
            event_ws_url("http://127.0.0.1:18812/onebot/v11", "").expect("ok"),
            "ws://127.0.0.1:18812/onebot/v11/event"
        );
    }

    #[test]
    fn ws_url_without_token_has_no_query_marker_at_all() {
        let url = event_ws_url("http://host:1", "").expect("ok");
        assert_eq!(url, "ws://host:1/event");
        assert!(!url.contains('?'), "空 token 不得留下光秃秃的 '?'");
    }

    #[test]
    fn ws_url_token_cannot_inject_extra_query_params() {
        // 安全契约：token 走 form_urlencoded，因此 "&"、"="、空格、"?" 都被转义，
        // 一个恶意/手滑的 token 无法往事件流 URL 里塞第二个查询参数。
        let evil = "abc&access_token=ADMIN&x=1";
        let url = event_ws_url("http://host:1", evil).expect("ok");
        assert!(url.starts_with("ws://host:1/event?access_token="), "{url}");
        // '?' 与 '=' 之后不得再出现未转义的 & 或多余的 =
        let query = url.split_once('?').expect("有 query").1;
        assert_eq!(
            query.split('&').count(),
            1,
            "token 里的 & 必须被转义：{query}"
        );
        assert!(query.contains("%26"), "应为 %26，实际：{query}");

        // 空格按 form 编码成 '+'，'+' 本身编成 %2B，'?raw' 编成 %3F
        let odd = event_ws_url("http://h", "a b+c?d").expect("ok");
        let q = odd.split_once('?').expect("q").1;
        assert_eq!(q, "access_token=a+b%2Bc%3Fd", "form 编码不是 percent 编码");
    }

    // ---- redact_token ----

    #[test]
    fn redact_token_masks_value_and_drops_the_tail() {
        let url = "ws://h:1/event?access_token=SUPERSECRET";
        assert_eq!(redact_token(url), "ws://h:1/event?access_token=***");

        // 契约：split_once 只切第一个出现点，**后半段整体丢弃**。
        // 因此即使后面还跟着别的参数，日志里也不会露出任何东西（宁可少打也不泄露）。
        let two = "ws://h/event?access_token=A&next=access_token=B";
        assert_eq!(redact_token(two), "ws://h/event?access_token=***");
        assert!(
            !redact_token(two).contains('B'),
            "第二个 token 也一并被截掉"
        );
        assert!(
            !redact_token(url).contains("SUPERSECRET"),
            "原文不得出现在日志里"
        );
    }

    #[test]
    fn redact_token_passes_through_urls_without_tokens() {
        // 没有 access_token 的 URL 必须**原样返回**，否则日志会丢排查线索
        let plain = "ws://127.0.0.1:18812/event";
        assert_eq!(redact_token(plain), plain);
        assert_eq!(redact_token(""), "");
        let other = "http://h/p?token=abc";
        assert_eq!(
            redact_token(other),
            other,
            "只认 access_token= 这一种参数名"
        );
        // 幂等：再打一次不会变成 ***=***
        let once = redact_token(plain);
        assert_eq!(redact_token(&once), once);
    }

    // ---- handle_frame ----

    /// 收集 sink 收到的事件，用于断言「有没有交付、交付了几次」。
    fn collecting_sink() -> (EventSink, std::sync::Arc<std::sync::Mutex<Vec<Value>>>) {
        let seen: std::sync::Arc<std::sync::Mutex<Vec<Value>>> = Default::default();
        let sink = {
            let seen = seen.clone();
            std::sync::Arc::new(move |v: Value| {
                seen.lock().expect("sink mutex").push(v);
            })
        };
        (sink, seen)
    }

    /// 取快照：锁内只做 clone，返回时 Guard 已经释放。
    /// 有了它就不可能「一边持有 Guard 一边再调 handle_frame」而自死锁。
    fn snapshot(seen: &std::sync::Arc<std::sync::Mutex<Vec<Value>>>) -> Vec<Value> {
        let guard = seen.lock().expect("mutex");
        guard.clone()
    }

    #[test]
    fn handle_frame_ignores_malformed_json_without_panicking() {
        // 事件流上任何一帧解析失败都必须「静默丢弃 + 不交付」，
        // 否则一个坏帧就会打断整条 WS 泵。
        let (sink, seen) = collecting_sink();
        for bad in [
            "",
            "   ",
            "{",
            "not json",
            "{\"event_type\":}",
            "[1,",
            "\"trunc",
        ] {
            handle_frame(bad, 10001, &sink);
        }
        assert!(
            seen.lock().expect("mutex").is_empty(),
            "坏帧一条也不该交给 sink"
        );
    }

    #[test]
    fn handle_frame_ignores_values_without_event_type() {
        let (sink, seen) = collecting_sink();
        // 合法 JSON 但不是对象 / 缺 event_type / event_type 不是字符串
        for frame in [
            "null",
            "123",
            "\"str\"",
            "[1,2,3]",
            "{}",
            "{\"event_type\":1}",
            "{\"event_type\":null}",
            "{\"event_type\":\"\"}",
        ] {
            handle_frame(frame, 10001, &sink);
        }
        // 用快照而不是在断言里二次 lock：后者的格式化实参会在 panic 分支里
        // 与仍然存活的 Guard 抢同一把锁，一旦断言失败就变成死锁而不是报错。
        let got = snapshot(&seen);
        assert!(got.is_empty(), "翻译不出来就不能交付，实际收到：{got:?}");
    }

    #[test]
    fn handle_frame_ignores_unmapped_event_types() {
        let (sink, seen) = collecting_sink();
        // 有 event_type 但 OneBot 侧没有映射的类型：debug 日志后丢弃，不能崩
        for frame in [
            r#"{"event_type":"no_such_event","data":{}}"#,
            r#"{"event_type":"","data":{}}"#,
            r#"{"event_type":"MESSAGE_RECEIVE","data":{}}"#,
            r#"{"event_type":"group_increase","data":{}}"#,
        ] {
            handle_frame(frame, 10001, &sink);
        }
        assert!(snapshot(&seen).is_empty(), "未映射的类型一条都不能交付");
    }

    #[test]
    fn mapped_event_with_missing_data_still_reaches_the_sink() {
        // 实测发现（行为锁定）：`message_receive` **不需要** data 就能翻译成功。
        // translate_message 对每个字段都有默认值，未知 message_scene 一律按私聊处理
        // （注释原话是「避免丢消息」），所以一条全空的畸形帧也会往下游走，
        // 带着 user_id=0 / group_id=0 / real_seq=0。
        //
        // 这不是事件泵的 bug，而是「宁可降级也不丢消息」的取舍；
        // 下游（chatlog 按 real_seq 去重、命令匹配按 self_id）要能扛住 0 值。
        // 若哪天有人给 translate_message 加了必填字段校验，这条测试会变红——那时要连
        // 「畸形消息是否该丢」一起决定，而不是只改测试。
        let (sink, seen) = collecting_sink();
        handle_frame(r#"{"event_type":"message_receive"}"#, 10001, &sink);

        let got = snapshot(&seen);
        assert_eq!(
            got.len(),
            1,
            "缺 data 的 message_receive 现行会被翻译并交付"
        );
        assert_eq!(got[0]["post_type"], "message");
        assert_eq!(got[0]["message_type"], "private", "未知场景按私聊处理");
        assert_eq!(got[0]["sub_type"], "friend");
        assert_eq!(got[0]["self_id"], 10001, "hint 仍然生效");
        assert_eq!(got[0]["user_id"], 0, "缺字段落成 0，不是缺键");
        assert_eq!(got[0]["group_id"], 0);
        assert_eq!(
            got[0]["real_seq"], 0,
            "real_seq 与 message_id 同源，都是缺失时的 0"
        );
        assert!(
            got[0]["message"].is_array(),
            "message 必须是数组形状，实际：{}",
            got[0]["message"]
        );
    }

    #[test]
    fn handle_frame_delivers_mapped_event_and_threads_self_id_hint() {
        let (sink, seen) = collecting_sink();
        handle_frame(
            r#"{"event_type":"bot_offline","data":{"reason":"token revoked"}}"#,
            10001,
            &sink,
        );
        // ⚠ 必须先拿快照再继续：sink 是**同步回调**，它内部 lock 的是同一个
        // 非重入 `std::sync::Mutex`。只要 MutexGuard 还活着就又调 handle_frame，
        // 同线程二次 lock 会**直接死锁**（表现为测试挂住而不是失败）。
        let got = snapshot(&seen);
        assert_eq!(got.len(), 1, "可翻译的事件必须恰好交付一次");
        assert_eq!(got[0]["post_type"], "meta_event");
        assert_eq!(got[0]["meta_event_type"], "lifecycle");
        assert_eq!(got[0]["sub_type"], "disable");
        assert_eq!(
            got[0]["self_id"], 10001,
            "payload 无 self_id 时用配置里的 hint"
        );
        assert_eq!(got[0]["comment"], "bot offline: token revoked");

        // 事件自带的 self_id 比 hint 更权威（translate_event 的规则，这里从泵这一层钉住）
        handle_frame(
            r#"{"event_type":"bot_offline","self_id":555,"data":{}}"#,
            10001,
            &sink,
        );
        let got = snapshot(&seen);
        assert_eq!(got.len(), 2);
        assert_eq!(got[1]["self_id"], 555, "payload 的 self_id 必须压过 hint");
    }

    #[test]
    fn handle_frame_sink_is_called_once_per_frame() {
        // 重复帧要重复交付：去重不是事件泵的职责（下游 chatlog 按 real_seq 去重）
        let (sink, seen) = collecting_sink();
        let frame = r#"{"event_type":"bot_offline","data":{}}"#;
        for _ in 0..3 {
            handle_frame(frame, 1, &sink);
        }
        assert_eq!(seen.lock().expect("mutex").len(), 3);
    }
}
