//! Scenario group Q · inbound event routing: what is allowed to reach a plugin.
//!
//! `dispatch` derives one routing key per inbound packet
//! (`post_type` + the type discriminator) and uses it both to pick listeners
//! and to decide whether the packet is a message at all. Plugins subscribe with
//! exact keys (`message.group`, `notice.notify`, `meta_event.lifecycle`), so
//! that key derivation is the **contract between an IM implementation and every
//! plugin in the ecosystem** -- and until now it was only covered by unit tests
//! over the key helper itself, never through a real host + real plugin.
//!
//! Q1 a numeric `post_type` (some IM builds emit `5` instead of `"request"`)
//!    must not be treated as a message. Positive control: the otherwise
//!    identical packet with a string `post_type` *is* handled, so a red test
//!    here is about the type discriminant and nothing else. If this regresses, a
//!    malformed packet becomes plugin-visible content -- an injection surface,
//!    not just a lost event.
//! Q2 `request` packets are not forwarded to plugins at all (no plugin can
//!    subscribe to them today).
//! Q3 routing is by key, not by `post_type`: `notice.notify` (a poke) is
//!    delivered while `notice.group_recall` -- same `post_type`, nobody
//!    subscribed -- is not.
//! Q4 the anti-loop guard, including *where* it sits: a group message whose
//!    **sender** is one of the host's own bot ids must never reach a command
//!    listener (that is the echo loop that makes a bot talk to itself), yet it
//!    must still reach *event* listeners, and it must be counted. The counter is
//!    read over **real HTTP from the WebUI API**, because the plugin-facing
//!    `GetStatsResponse` does not carry it at all -- so this is also the only
//!    black-box proof that the guard's number is observable by an operator.
//! Q5 `meta_event` with a numeric `meta_event_type` is inert, while
//!    `meta_event_type: "lifecycle"` reaches the `meta_event.lifecycle`
//!    subscriber. No scenario in this suite asserted that a plugin receives a
//!    lifecycle event at all, even though `e2efull` registers one.
//!
//! Every phase carries a unique `user_id` / text marker, so "nothing was
//! dispatched" is a countable statement about that marker rather than a
//! "no error happened" style assertion.

use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::fake_im::ev;
use crate::rig::{self, Rig};
use crate::scenario_fault_isolation as fi;

/// Markers. `user_id` shows up in `e2efull`'s event echo
/// (`fullev|<tag>|<sub>|<user>`) and the text markers show up in `echo`'s reply,
/// so a listener hit and a command hit are both observable without extra
/// plugins.
const U_POKE: i64 = 777_001;
const U_RECALL: i64 = 777_002;
const U_REQUEST: i64 = 777_003;
const U_MSG_NUM_PT: i64 = 777_004;
const U_MSG_STR_PT: i64 = 777_005;
const U_META_NUM: i64 = 777_008;
const U_LIFECYCLE: i64 = 777_009;
const U_SELF_ID_MSG: i64 = 777_010;
/// A bot account this host never identified and never configured, i.e. exactly
/// what a second account on the same reverse WS looks like to the registry.
const FOREIGN_BOT_SENDER: i64 = 88_888;

/// Monotonic `real_seq` source.
///
/// `dispatch` fills a missing `real_seq` with the **wall-clock second**, and
/// dedup keys on `(group_id, real_seq)` -- several events in one second in one
/// group therefore look like re-deliveries of each other and all but the first
/// are dropped. Every packet in this group carries an explicit unique seq so a
/// red test means a routing bug, not the dedup guard.
fn next_seq() -> i64 {
    use std::sync::atomic::{AtomicI64, Ordering};
    static SEQ: AtomicI64 = AtomicI64::new(880_000);
    SEQ.fetch_add(1, Ordering::SeqCst)
}

pub async fn event_routing() -> Result<()> {
    let ws_port = crate::alloc_port();
    let web_port = crate::alloc_port();
    let cfg = fi::drive_cfg_web(ws_port, web_port, None);
    rig::run("q_routing", ws_port, cfg, fi::PROBE_BINS, move |rig| {
        body_routing(rig, web_port)
    })
    .await
}

/// Wait until the marker shows up at the IM (i.e. some plugin was reached).
async fn assert_delivered(rig: &Rig, marker: &str, why: &str) -> Result<Value> {
    let call = crate::eventually(
        &format!("IM 侧出现含 {marker} 的外发"),
        Duration::from_secs(45),
        Duration::from_millis(300),
        || {
            rig.handle
                .record_snapshot()
                .calls
                .iter()
                .find(|c| c.params.to_string().contains(marker))
                .cloned()
        },
    )
    .await
    .with_context(|| format!("{why}（IM 侧从未出现 {marker:?}）"))?;
    Ok(json!({"action": call.action, "params": call.params}))
}

/// Assert nothing carrying `marker` was ever sent to the IM.
///
/// Preceded by a delivered-marker barrier (the previous phase) plus
/// `rig::settle()`, which is the documented pattern for absence assertions in
/// this suite (see `rig::SETTLE`).
async fn assert_not_delivered(rig: &Rig, marker: &str, why: &str) -> Result<()> {
    rig.settle().await;
    ensure!(
        fi::count_matching(&rig.handle, marker) == 0,
        "{why}（IM 侧出现了含 {marker:?} 的外发）"
    );
    Ok(())
}

/// One counter from the running host's WebUI `/api/stats`, over real HTTP.
/// The endpoint answers with the snapshot object itself (flat keys), not nested
/// under a `stats` field.
///
/// Deliberately obtained from the dashboard API and not from the plugin's
/// `get_stats`: `GetStatsResponse`
/// (`crates/nyanyabot/src/pluginhost/host_service.rs`) carries only
/// `recv_count` / `sent_count` / `start_time` / `uptime`, so an operator can see
/// the filter counter **only** through `/api/stats`
/// (`crates/nyanyabot/src/web/mod.rs`). Reading it there is therefore both the
/// assertion this scenario needs and the only cross-process proof that the
/// counter is surfaced at all.
async fn web_stat_num(web_port: u16, key: &str) -> Result<i64> {
    let login = json!({"password": fi::WEB_PASS}).to_string();
    let (status, body, cookie) =
        raw_request(web_port, "POST", "/api/auth/login", Some(&login), None).await?;
    ensure!(status == 200, "webui 登录应 200，实际 {status}：{body}");
    ensure!(
        !cookie.is_empty(),
        "webui 登录必须下发 session cookie（没有它 /api/stats 会是 401）：{body}"
    );
    let (status, stats, _) =
        raw_request(web_port, "GET", "/api/stats", None, Some(&cookie)).await?;
    ensure!(
        status == 200,
        "登录后 /api/stats 应 200，实际 {status}：{stats}"
    );
    let v: Value = serde_json::from_str(&stats)
        .with_context(|| format!("/api/stats 响应不是合法 JSON：{stats}"))?;
    v[key]
        .as_i64()
        .with_context(|| format!("/api/stats 里没有 {key}：{v}"))
}

/// Minimal HTTP/1.1 request/response over a real socket.
async fn raw_request(
    port: u16,
    method: &str,
    path: &str,
    body: Option<&str>,
    cookie: Option<&str>,
) -> Result<(u16, String, String)> {
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .with_context(|| format!("connect webui :{port}"))?;
    let payload = body.unwrap_or_default();
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        payload.len()
    );
    if let Some(c) = cookie {
        req.push_str(&format!("Cookie: {c}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(payload);
    stream.write_all(req.as_bytes()).await?;
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await?;
    let text = String::from_utf8_lossy(&buf).to_string();
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse::<u16>().ok())
        .unwrap_or(0);
    let (head, rest) = text.split_once("\r\n\r\n").unwrap_or(("", ""));
    let set_cookie = head
        .lines()
        .find(|l| l.to_ascii_lowercase().starts_with("set-cookie:"))
        .and_then(|l| l.split_once(':').map(|x| x.1.trim().to_string()))
        .unwrap_or_default();
    let pair = set_cookie
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_string();
    Ok((status, rest.to_string(), pair))
}

async fn body_routing(rig: Rig, web_port: u16) -> Result<()> {
    // -----------------------------------------------------------------------
    // Q3 positive control: a three-segment notice key IS delivered.
    // `e2efull` subscribes `notice.notify`; a poke is post_type=notice /
    // notice_type=notify / sub_type=poke, whose full key is exactly
    // `notice.notify` (sub_type does not participate in the key).
    // -----------------------------------------------------------------------
    rig.link
        .push(json!({
            "post_type": "notice",
            "notice_type": "notify",
            "sub_type": "poke",
            "user_id": U_POKE,
            "group_id": fi::OB_GROUP,
            "self_id": fi::OB_SELF,
            "time": 1700000000,
        }))
        .await?;
    let poke =
        assert_delivered(&rig, &U_POKE.to_string(), "poke 应命中 notice.notify 订阅").await?;
    ensure!(
        poke["action"] == json!("send_group_msg"),
        "poke 命中监听后探针应经 send_group_msg 回探针群，实际：{poke}"
    );
    let poke_text = poke["params"]["message"].as_str().unwrap_or_default();
    ensure!(
        poke_text.starts_with("fullev|poke|poke|"),
        "poke 探针回文的 key / 子类型形态不对（事件路由与表情都靠这套 key）：{poke_text}"
    );

    // -----------------------------------------------------------------------
    // Q3 negative control: same post_type, a key nobody subscribed to.
    // group_recall's full key is `notice.group_recall`, so it must not reach the
    // `notice.notify` listener.
    // -----------------------------------------------------------------------
    rig.link
        .push(ev::group_recall(
            fi::OB_SELF,
            fi::OB_GROUP,
            U_RECALL,
            424_242,
        ))
        .await?;
    assert_not_delivered(
        &rig,
        &U_RECALL.to_string(),
        "没人订阅的 notice.group_recall 被投给了插件（路由退化成「凡是 notice 都发」）",
    )
    .await?;

    // -----------------------------------------------------------------------
    // Q2: a friend request must not be forwarded to plugins at all.
    // -----------------------------------------------------------------------
    rig.link
        .push(ev::friend_request(fi::OB_SELF, U_REQUEST, "flag-e2e-1"))
        .await?;
    assert_not_delivered(
        &rig,
        &U_REQUEST.to_string(),
        "request.friend 被当成插件可见事件外发了（探针没有任何 request 订阅）",
    )
    .await?;

    // -----------------------------------------------------------------------
    // Q1: numeric `post_type`. Identical packet to the positive control below,
    // only the discriminant's JSON type differs.
    // -----------------------------------------------------------------------
    let mut num_pt = ev::group_message_with_seq(
        fi::OB_SELF,
        fi::OB_GROUP,
        U_MSG_NUM_PT,
        "/echo E2E-POSTTYPE-NUM",
        next_seq(),
    );
    num_pt["post_type"] = json!(5);
    rig.link.push(num_pt).await?;
    assert_not_delivered(
        &rig,
        "E2E-POSTTYPE-NUM",
        "post_type 是数字 5 的包被当成消息派发了：异构 IM 的畸形包会变成插件可见内容",
    )
    .await?;

    // Positive control for Q1: same shape, string post_type.
    rig.push_group(U_MSG_STR_PT, "/echo E2E-POSTTYPE-STR")
        .await?;
    assert_delivered(
        &rig,
        "E2E-POSTTYPE-STR",
        "字符串 post_type 的正常消息必须被处理",
    )
    .await?;

    // -----------------------------------------------------------------------
    // Q4: the anti-loop guard, and the order it runs in.
    //
    // What the guard compares is the **sender** (`user_id`) against every bot id
    // the registry knows -- not `self_id`. A group message sent by this very bot
    // is the bot's own outgoing message being handed back; if it reaches a
    // command handler the bot answers itself forever. Three things have to hold
    // together, and they are three different lines of the same function:
    //   * `recv_count` still moves (the packet arrived, it was not lost),
    //   * `filtered_self_count` moves by exactly one (an operator can tell
    //     "filtered" from "dropped"),
    //   * the event listeners still saw it, the command listener did not.
    // -----------------------------------------------------------------------
    let base_recv = web_stat_num(web_port, "recv_count").await?;
    let base_filtered = web_stat_num(web_port, "filtered_self_count").await?;

    rig.link
        .push(ev::group_message_with_seq(
            fi::OB_SELF,
            fi::OB_GROUP,
            fi::OB_SELF,
            "/echo E2E-BOT-SELF-LOOP",
            next_seq(),
        ))
        .await?;
    assert_not_delivered(
        &rig,
        "E2E-BOT-SELF-LOOP",
        "机器人自己发的消息被当成命令执行了（回环风险）",
    )
    .await?;
    ensure!(
        rig.handle.record_snapshot().calls.iter().any(|c| {
            c.params
                .get("message")
                .and_then(Value::as_str)
                .is_some_and(|m| m.contains("fullev|msggroup|normal|10001"))
        }),
        "自机消息被整体丢弃了：命令守卫顺带屏蔽了事件监听（审计类插件全靠 message.group）"
    );

    let after_recv = web_stat_num(web_port, "recv_count").await?;
    let after_filtered = web_stat_num(web_port, "filtered_self_count").await?;
    ensure!(
        after_recv == base_recv + 1,
        "自机消息没有被计入 recv_count（{base_recv} → {after_recv}，应 +1）：\
         它到底是没到达宿主、还是到了被过滤，运维无从区分"
    );
    ensure!(
        after_filtered == base_filtered + 1,
        "自机消息被丢弃但没计数（filtered_self_count {base_filtered} → {after_filtered}，应 +1）"
    );

    // Control for the same guard: `self_id` is **not** part of it, so a message
    // from a human addressed to a bot id this host does not own is still
    // dispatched (that id only selects who answers). Asserted so anyone who
    // widens the guard to self_id hits this line and decides on purpose.
    rig.link
        .push(ev::group_message_with_seq(
            88_888,
            fi::OB_GROUP,
            U_SELF_ID_MSG,
            "/echo E2E-SELFID-NOT-OWNER",
            next_seq(),
        ))
        .await?;
    // Verified, not assumed. This packet arrives with `self_id=88888`, an id this
    // host does not own, and the reply still goes out on our only live
    // connection: the probe captured
    // `send_group_msg {"group_id":20001,"message":"e2e: E2E-SELFID-NOT-OWNER"}`.
    // Mechanism (read, then confirmed by the timing -- the reply landed ~15ms
    // after the event, far inside the 2s "bot not connected" wait window):
    // `reversews::ensure_self_id` (`crates/nyanyabot/src/onebot/reversews/mod.rs:569`)
    // **overwrites** the inbound `self_id` with the connection's own identified
    // bot id (deliberate, matching Go's `ensureSelfID`). So dispatch never even
    // sees 88888, the loop guard at `dispatch/mod.rs:190` (which correctly keys
    // on the *sender*, not `self_id`) cannot help, and on a multi-account IM
    // endpoint sharing one reverse WS this bot silently absorbs and answers
    // traffic belonging to another account. Ownership/routing issue -- report F4.
    let owned = assert_delivered(
        &rig,
        "E2E-SELFID-NOT-OWNER",
        "self_id 不参与过滤，人类用户发的消息必须照常处理",
    )
    .await?;
    ensure!(
        owned["params"]["group_id"] == json!(fi::OB_GROUP),
        "self_id=88888 的消息的回信必须真的落到在线那条连接的群里（F4 的可观察后果），实际：{owned}"
    );

    // Q4b -- the guard's real blind spot is **what the registry knows**, not
    // which field it reads. `all_bot_ids()` only ever contains bots this host
    // identified (`get_login_info` per connection) or configured. A second
    // account living on the same reverse WS is therefore unknown to it, and a
    // message *sent by that other bot* passes the guard as if it were a human:
    // the reply below proves the bot answered another account's message, and the
    // unchanged counter proves the guard never fired.
    rig.link
        .push(ev::group_message_with_seq(
            fi::OB_SELF,
            fi::OB_GROUP,
            FOREIGN_BOT_SENDER,
            "/echo E2E-FOREIGN-BOT-SENDER",
            next_seq(),
        ))
        .await?;
    assert_delivered(
        &rig,
        "E2E-FOREIGN-BOT-SENDER",
        "注册表不知道的 bot 账号发出的消息会被当普通用户处理（守卫只认聚合集合里的 id）",
    )
    .await?;
    let foreign_filtered = web_stat_num(web_port, "filtered_self_count").await?;
    ensure!(
        foreign_filtered == after_filtered,
        "预期注册表不含 {FOREIGN_BOT_SENDER}、守卫不该触发；实际 filtered_self_count \
         {after_filtered} → {foreign_filtered}（若守卫改成按内容/其它字段判定，这里要一起重写）"
    );

    // -----------------------------------------------------------------------
    // -----------------------------------------------------------------------
    rig.link
        .push(json!({
            "post_type": "meta_event",
            "meta_event_type": 3,
            "self_id": fi::OB_SELF,
            "time": 1700000000,
            "user_id": U_META_NUM,
        }))
        .await?;
    // The marker is the bare user id: if that packet were routed at all the
    // probe's echo would carry it, whatever key it was mapped to.
    assert_not_delivered(
        &rig,
        &U_META_NUM.to_string(),
        "数字型 meta_event_type 的 meta_event 被投给了插件（类型判别必须按字符串比较）",
    )
    .await?;

    rig.link
        .push(json!({
            "post_type": "meta_event",
            "meta_event_type": "lifecycle",
            "detail": "connect",
            "self_id": fi::OB_SELF,
            "time": 1700000000,
            "user_id": U_LIFECYCLE,
            "group_id": fi::OB_GROUP,
        }))
        .await?;
    // Probe echo shape is `fullev|<tag>|<sub_type|notice_type|meta_event_type>|<user>`,
    // so a lifecycle packet lands as `fullev|lifecycle|lifecycle|<user>`.
    let lc = assert_delivered(
        &rig,
        &format!("fullev|lifecycle|lifecycle|{U_LIFECYCLE}"),
        "IM 推的 meta_event.lifecycle 必须到达订阅了该 key 的插件",
    )
    .await?;
    ensure!(
        lc["action"] == json!("send_group_msg"),
        "lifecycle 探针的回显必须是 send_group_msg，实际：{lc}"
    );
    ensure!(
        rig.handle
            .record_snapshot()
            .calls
            .iter()
            .filter(|c| c.params.to_string().contains("fullev|lifecycle"))
            .count()
            == 1,
        "lifecycle 事件被重复投递（数字型 meta_event_type 那次也算进来了）"
    );

    Ok(())
}
