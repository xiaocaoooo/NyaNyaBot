//! Scenario group N · upstream fault isolation (blast radius).
//!
//! What is different from every other group here: the protocol endpoint is
//! already **healthy and identified** when it starts misbehaving. Unit tests
//! cover the pure normalizers (`satori::api::normalize_response`,
//! `milky::api::normalize_response`), and the transport groups cover "endpoint
//! dead at boot". Nobody covered the production shape:
//!
//! ```text
//! plugin ──gRPC──> host ──> adapter ──HTTP──> upstream that suddenly
//!                                               answers 500 / an HTML page / 401
//! ```
//!
//! Two contracts are asserted across that whole chain:
//!
//! N1 **Degrade, do not propagate.** A protocol-level business failure must
//!    reach the plugin as a structured OneBot-shaped response
//!    (`status`/`retcode`/`msg`), not as a gRPC error. That is the documented
//!    reason `ProtocolAdapter::call` returns `Ok(ApiResponse)` for business
//!    failures (`crates/nyanyabot/src/protocol/mod.rs`): a plugin must not be
//!    able to tell which protocol it runs on from the *shape* of a failure.
//!    The per-protocol retcode conventions are asserted verbatim, because they
//!    differ on purpose: Milky keeps HTTP codes negative (`-401`), Satori
//!    passes the HTTP status through as a positive `retcode`.
//!
//! N2 **Blast radius.** While one protocol's upstream is answering garbage,
//!    everything else must keep working: the built-in action
//!    (`get_capabilities`), an OneBot-routed action that goes to a *different*
//!    upstream, and the inbound dispatch path (a group message still reaches
//!    the plugin and its reply still reaches the IM). A regression here looks
//!    like a shared mutex/registry poisoning, a poisoned global HTTP client, or
//!    a panic that takes the process down -- all of which would otherwise only
//!    show up as "the bot stopped answering" in production.
//!
//! N3 **Malformed inbound frames are inert, not lethal.** A single bad frame on
//!    the event stream must (a) not fabricate any outbound call and (b) not kill
//!    the pump. (b) is the expensive half: if the pump task dies on an
//!    `expect`/`unwrap` the host process stays perfectly alive, so every other
//!    assertion in the suite would still pass while that protocol had gone deaf.
//!    A well-formed event behind the garbage is the deterministic barrier that
//!    proves the pump consumed the bad frames and survived.
//!
//! N4 **Recovery.** After the upstream starts answering properly again the same
//!    call must succeed: the adapters may not latch "upstream is broken".
//!
//! Helpers in this file (`count_action`, `wait_call_with`, `nth_reply`,
//! `native_payload`, ...) are shared with the other round-5 groups on purpose --
//! they are generic FakeIM observation helpers, and `scenario_` prefixed names
//! are reserved for the `#[tokio::test]` entry points in `main.rs`.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use crate::fake_im::{ActionCall, Chaos, ImHandle, MilkyFake, SatoriFake};
use crate::rig::{self, Rig};

/// Self id of the driving OneBot reverse WS.
pub const OB_SELF: i64 = 10001;
pub const OB_GROUP: i64 = 20001;
/// Satori / Milky self ids differ from `OB_SELF` on purpose: every routing
/// decision below must be provably made by self_id, never by "there was only
/// one connection left".
pub const SATORI_SELF: i64 = 10002;
pub const MILKY_SELF: i64 = 10003;

/// `e2efull` drives and observes the host API surface; `echo` turns "an inbound
/// event really reached dispatch" into an outbound call the protocol fake can
/// record. `rig::E2EFULL_BINS` does not load echo, and changing it would move
/// three already-green scenarios, so this group brings its own list.
pub const PROBE_BINS: &[&str] = &[
    "nyanyabot-plugin-configdump",
    "nyanyabot-plugin-echo",
    "nyanyabot-plugin-e2efull",
];

/// WebUI password used by every host in this group (also what the round-5
/// scenarios log in with to read `/api/stats`, see `scenario_event_routing`).
pub const WEB_PASS: &str = "e2e-round5-pass";

/// Same as [`drive_cfg_web`] with a freshly allocated WebUI port.
pub fn drive_cfg(ws_port: u16, protocols: Option<Value>) -> Value {
    drive_cfg_web(ws_port, crate::alloc_port(), protocols)
}

/// `drive_cfg` with an explicit WebUI port, for scenarios that also talk to the
/// dashboard API and therefore have to know where it is.
pub fn drive_cfg_web(ws_port: u16, web_port: u16, protocols: Option<Value>) -> Value {
    drive_cfg_controls(ws_port, web_port, protocols, default_controls())
}

/// Plugin switches every scenario in this group starts from.
pub fn default_controls() -> Value {
    json!({
        "external.echo": {"enabled": true},
        "external.configdump": {"enabled": true},
        "external.e2efull": {"enabled": true},
    })
}

/// Full form: the plugin-control map is a parameter because the concurrency
/// group needs per-command emoji reactions switched on, which changes
/// `plugin_controls.external.e2efull.command_reactions` and nothing else.
pub fn drive_cfg_controls(
    ws_port: u16,
    web_port: u16,
    protocols: Option<Value>,
    controls: Value,
) -> Value {
    let mut cfg = json!({
        "onebot": {
            "reverse_ws": {
                "listen_addr": format!("127.0.0.1:{ws_port}"),
                "access_token": rig::TOKEN,
            }
        },
        "webui": {"listen_addr": format!("127.0.0.1:{web_port}"), "password": WEB_PASS},
        "plugins": {
            "external.echo": {"prefix": "e2e: "},
            "external.e2efull": {},
        },
        "plugin_controls": controls,
    });
    if let Some(p) = protocols {
        cfg["protocols"] = p;
    }
    cfg
}

pub fn satori_protocols(port: u16) -> Value {
    json!({
        "satori": {
            "enabled": true,
            "endpoint": format!("http://127.0.0.1:{port}"),
            "access_token": "",
            "platform": "qq",
            "self_id": SATORI_SELF.to_string(),
        },
    })
}

pub fn milky_protocols(port: u16) -> Value {
    json!({
        "milky": {
            "enabled": true,
            "endpoint": format!("http://127.0.0.1:{port}"),
            "access_token": "",
            "self_id": MILKY_SELF,
        },
    })
}

// ---------------------------------------------------------------------------
// Observation helpers (shared with the other round-5 scenario files)
// ---------------------------------------------------------------------------

/// How many calls a fake recorded in total. Used only as a slice start for
/// diagnostics ("what did this phase produce"); never as an assertion by itself
/// -- other plugins' listeners legitimately add calls.
pub fn total_calls(handle: &ImHandle) -> usize {
    handle.record_snapshot().calls.len()
}

/// How many times a fake recorded a call whose action **or** params contain
/// `needle` (the "did this event ever produce an outbound message" metric).
pub fn count_matching(handle: &ImHandle, needle: &str) -> usize {
    handle
        .record_snapshot()
        .calls
        .iter()
        .filter(|c| c.action.contains(needle) || c.params.to_string().contains(needle))
        .count()
}

/// How many times a fake recorded exactly this action name.
pub fn count_action(handle: &ImHandle, action: &str) -> usize {
    handle
        .record_snapshot()
        .calls
        .iter()
        .filter(|c| c.action == action)
        .count()
}

/// Wait until the fake records a call whose serialized params contain `needle`.
///
/// Matching the whole params blob (instead of a field name) keeps one helper
/// usable for all three protocols: OneBot uses `message`, Satori `content`,
/// Milky a `segments` array.
pub async fn wait_call_with(handle: &ImHandle, needle: &str) -> Result<ActionCall> {
    let h = handle.clone();
    let want = needle.to_string();
    crate::eventually(
        &format!("协议端收到含 {want} 的调用"),
        Duration::from_secs(45),
        Duration::from_millis(300),
        move || {
            h.record_snapshot()
                .calls
                .iter()
                .find(|c| c.action.contains(&want) || c.params.to_string().contains(&want))
                .cloned()
        },
    )
    .await
    .with_context(|| format!("协议端从未收到含 {needle:?} 的调用"))
}

/// The n-th (1-based) IM reply containing `marker`.
///
/// Callers **must** drive one command at a time and wait for its reply before
/// sending the next, otherwise "the n-th" is not defined: several plugin
/// handlers may answer concurrently, and the order the replies land in is the
/// order FakeIM received them, not the order the commands were pushed.
/// FakeIM's call log is an append-only `Vec`, so once the n-th entry exists its
/// content can no longer shift.
pub async fn nth_reply(rig: &Rig, marker: &str, n: usize) -> Result<String> {
    let r = rig.clone();
    let want = marker.to_string();
    crate::eventually(
        &format!("第 {n} 条含 {want} 的回显"),
        Duration::from_secs(60),
        Duration::from_millis(300),
        move || {
            let all = r.replies_containing(&want);
            (all.len() >= n).then(|| all[n - 1].clone())
        },
    )
    .await
    .with_context(|| {
        format!(
            "只等到 {} 条含 {marker:?} 的回显（需要 {n} 条）",
            rig.replies_containing(marker).len()
        )
    })
}

/// Peel the host response out of `full|native|ok|<action>|<json>`.
pub fn native_payload(reply: &str, action: &str) -> Result<Value> {
    let marker = format!("full|native|ok|{action}|");
    let tail = reply
        .split_once(marker.as_str())
        .with_context(|| format!("回显里没有前缀 {marker:?}：{reply}"))?
        .1;
    serde_json::from_str::<Value>(tail.trim())
        .with_context(|| format!("应答载荷不是合法 JSON：{tail}"))
}

/// The raw tail of `full|native|err|<action>|...` (the plugin prints the
/// `Debug` of the gRPC error, so assertions go against text, not JSON).
pub fn native_err_tail(reply: &str, action: &str) -> Result<String> {
    let marker = format!("full|native|err|{action}|");
    let (_, tail) = reply
        .split_once(marker.as_str())
        .with_context(|| format!("回显里没有错误前缀 {marker:?}：{reply}"))?;
    Ok(tail.to_string())
}

/// `/full_native <action> <self_id> <params>` -- the only black-box lever that
/// lets a scenario call the host API surface with an *arbitrary* self_id.
pub async fn call_native(
    rig: &Rig,
    user_id: i64,
    action: &str,
    self_id: i64,
    params: &Value,
) -> Result<()> {
    let cmd = format!("/full_native {action} {self_id} {params}");
    rig.push_group(user_id, &cmd).await?;
    Ok(())
}

/// Milky group event with an explicit `message_seq`.
///
/// `milky_ev::group_message` hardcodes one seq, and dedup keys on
/// (group_id, real_seq): two events sharing it make the second disappear
/// **before** dispatch, which is indistinguishable from "the event pump died"
/// (it cost this scenario a debugging round; the same trap applies to
/// `satori_ev`'s hardcoded `sn`).
pub fn milky_group(seq: i64, user_id: i64, text: &str) -> Value {
    let mut ev = crate::fake_im::milky_ev::group_message(MILKY_SELF, 21001, user_id, text);
    ev["data"]["message_seq"] = json!(seq);
    ev
}

// ---------------------------------------------------------------------------
// N(Satori) · HTTP fault on a live Satori adapter, OneBot chain unaffected
// ---------------------------------------------------------------------------

pub async fn satori_fault_isolation() -> Result<()> {
    let fake = crate::fake_im::serve_satori(SATORI_SELF).await?;
    let satori_port = fake.port;
    let ws_port = crate::alloc_port();
    let cfg = drive_cfg(ws_port, Some(satori_protocols(satori_port)));
    rig::run(
        "n_satori_fault",
        ws_port,
        cfg,
        PROBE_BINS,
        move |rig| async move { body_satori(rig, fake).await },
    )
    .await
}

async fn body_satori(rig: Rig, fake: Arc<SatoriFake>) -> Result<()> {
    let fc = fake.clone();
    crate::eventually(
        "宿主连入 Satori /v1/events",
        Duration::from_secs(30),
        Duration::from_millis(300),
        move || fc.has_client().then_some(()),
    )
    .await
    .context("宿主未连入 Satori /v1/events，后面的「故障隔离」断言会失去意义")?;

    // --- baseline: the Satori semantic path works, so a later failure is a
    //     regression and not a fixture that never came up.
    call_native(
        &rig,
        31001,
        "get_msg",
        SATORI_SELF,
        &json!({"message_id": 123}),
    )
    .await?;
    let base = native_payload(
        &nth_reply(&rig, "full|native|ok|get_msg|", 1).await?,
        "get_msg",
    )?;
    ensure!(
        base["status"] == json!("ok") && base["retcode"] == json!(0),
        "基线：Satori 语义口径就该成功，实际：{base}"
    );

    // --- N3 malformed inbound frames, then one good frame as the barrier.
    //
    // The good frame needs a **numeric** `self_id`: `satori_translate` reads
    // `ev["self_id"].as_i64()` and falls back to 0, and on a two-adapter host
    // self_id 0 is ambiguous ("multiple protocols configured"), so the fixture
    // helper's string self_id would make the barrier reply undeliverable for a
    // reason that has nothing to do with what this scenario is testing.
    //
    // What is asserted here is that no broken frame produces an **outbound**
    // message. It is *not* asserted that broken frames are dropped: the host log
    // shows two of the frames below do reach dispatch, zero-filled
    // (`message received group_id=0 user_name= user_id=0  real_seq=0`); they are
    // inert only because their content ended up empty, so no command matched.
    // See finding F1 in `.agents/docs/testing-round-5-e2e.md`.
    let garbage: Vec<Value> = vec![
        json!("E2E-GARBAGE-PLAIN-STRING"),
        json!([1, 2, 3]),
        json!({"type": "message-created"}),
        json!({"id": "evt-x", "type": 12345, "content": null}),
        // Half-malformed but command-bearing: this is the one shape that would
        // turn a broken frame into a real outbound message if it were tolerated.
        json!({"type": "message-created", "self_id": SATORI_SELF, "content": "/echo E2E-GARBAGE-MUST-NOT-RUN"}),
    ];
    // Deterministic barrier, then a silence window for the "nothing was
    // fabricated" half of the assertion (see `rig::SETTLE`'s contract).
    let before_garbage = total_calls(&fake.handle);
    for g in &garbage {
        fake.push_satori(g.clone())?;
    }
    let mut alive = crate::fake_im::satori_ev::group_message(
        SATORI_SELF,
        "21001",
        "31002",
        "/echo E2E-SATORI-ALIVE",
    );
    alive["self_id"] = json!(SATORI_SELF);
    // Unique `message.id`: that is what `satori_translate` publishes as
    // `real_seq` (hashed), and the fixture hardcodes "m-1" -- two satori group
    // messages sharing it look like a re-delivery and the second is dropped
    // before dispatch (`sn` is not the dedup key; overriding it does nothing).
    alive["message"]["id"] = json!("m-e2e-satori-alive");
    fake.push_satori(alive)?;
    let echo = wait_call_with(&fake.handle, "E2E-SATORI-ALIVE").await?;
    ensure!(
        echo.action == "v1/message.create",
        "Satori 侧的回显应经语义口径落到 v1/message.create，实际 action={}：\
         事件翻译或出站映射被动过",
        echo.action
    );
    rig.settle().await;
    let new_calls = fake.handle.record_snapshot().calls[before_garbage..].to_vec();
    ensure!(
        count_matching(&fake.handle, "E2E-GARBAGE-MUST-NOT-RUN") == 0,
        "缺字段的畸形事件被当成真消息派发了（外发内容里带出了它的正文）。本阶段全部外发：{:?}",
        new_calls
            .iter()
            .map(|c| c.action.clone())
            .collect::<Vec<_>>()
    );
    ensure!(
        count_matching(&fake.handle, "E2E-SATORI-ALIVE") == 1,
        "屏障事件的回显必须恰好一次（0 = 翻译链断在回显上，>1 = 畸形帧触发了重投递）。\
         本阶段全部外发：{:?}",
        new_calls
            .iter()
            .map(|c| c.action.clone())
            .collect::<Vec<_>>()
    );

    // --- N1+R1: 500 with a non-JSON body. The adapter must normalize it into a
    //     structured failure and the plugin must receive JSON, not an exception.
    fake.chaos.set(Chaos::SERVER_ERROR);
    let get_msg_before = count_action(&fake.handle, "v1/message.get");
    call_native(
        &rig,
        31003,
        "get_msg",
        SATORI_SELF,
        &json!({"message_id": 999}),
    )
    .await?;
    let failed = native_payload(
        &nth_reply(&rig, "full|native|ok|get_msg|", 2).await?,
        "get_msg",
    )?;
    ensure!(
        failed["status"] == json!("failed"),
        "Satori 上游 500 必须归一化成 status=failed（业务失败不许变成 gRPC 异常）：{failed}"
    );
    ensure!(
        failed["retcode"] == json!(500),
        "Satori 的 retcode 契约是「HTTP 状态码原值」，实际：{failed}"
    );
    let msg = failed["msg"].as_str().unwrap_or_default();
    ensure!(
        msg.contains("E2E-CHAOS-500"),
        "上游的错误正文必须原样进 msg（运维要靠它定位），实际：{failed}"
    );
    ensure!(
        failed["data"].is_null(),
        "失败响应不许被 shape_onebot_data 造成 0 值（插件会把 0 当成功）：{failed}"
    );
    ensure!(
        count_action(&fake.handle, "v1/message.get") == get_msg_before + 1,
        "上游 500 时宿主该只发一次请求，不该就地重试放大；v1/message.get \
         {get_msg_before} → {}",
        count_action(&fake.handle, "v1/message.get")
    );

    // --- N2 blast radius, three independent faces of "the host is fine".
    // (a) built-in action: answered by the registry, no adapter involved.
    rig.push_group(31004, "/full_cap").await?;
    let caps_reply = nth_reply(&rig, "full|cap|ok|", 1).await?;
    let caps = caps_payload(&caps_reply)?;
    let arr = caps["data"]
        .as_array()
        .with_context(|| format!("capabilities data 不是数组：{caps}"))?;
    let has = |name: &str| arr.iter().any(|c| c["protocol"] == json!(name));
    ensure!(
        arr.len() == 2 && has("onebot") && has("satori"),
        "Satori 上游 500 期间，宿主注册的适配器集合必须还是 2 个（不许把坏协议摘掉）：{arr:?}"
    );

    // (b) an action routed to the *other* protocol, by self_id.
    let ob_login_before = count_action(&rig.handle, "get_login_info");
    call_native(&rig, 31005, "get_login_info", OB_SELF, &json!({})).await?;
    let ob = native_payload(
        &nth_reply(&rig, "full|native|ok|get_login_info|", 1).await?,
        "get_login_info",
    )?;
    ensure!(
        ob["status"] == json!("ok") && ob["data"]["user_id"] == json!(OB_SELF),
        "Satori 故障期间 OneBot 的语义调用必须照常直达 IM 并原样返回：{ob}"
    );
    ensure!(
        count_action(&rig.handle, "get_login_info") == ob_login_before + 1,
        "OneBot 侧 get_login_info 应恰好多 1 次（实际 {ob_login_before} → {}）：\
         要么没直达，要么被重试放大",
        count_action(&rig.handle, "get_login_info")
    );

    // (c) the inbound path: dispatch must still hand events to the plugin and
    //     the reply must still reach the IM.
    rig.push_group(31006, "/echo E2E-OB-ALIVE-AFTER-FAULT")
        .await?;
    let alive_echo = wait_call_with(&rig.handle, "E2E-OB-ALIVE-AFTER-FAULT").await?;
    ensure!(
        alive_echo.action == "send_group_msg",
        "OneBot 回显必须是 send_group_msg，实际 {}：出站语义映射被动过",
        alive_echo.action
    );

    // --- N4 recovery: same command, same shape, must be ok again.
    fake.chaos.set(Chaos::OFF);
    call_native(
        &rig,
        31007,
        "get_msg",
        SATORI_SELF,
        &json!({"message_id": 124}),
    )
    .await?;
    let back = native_payload(
        &nth_reply(&rig, "full|native|ok|get_msg|", 3).await?,
        "get_msg",
    )?;
    ensure!(
        back["status"] == json!("ok") && back["retcode"] == json!(0),
        "上游恢复后同一条调用必须重新成功（适配器不许把「上游坏了」记成永久状态）：{back}"
    );

    Ok(())
}

// ---------------------------------------------------------------------------
// N(Milky) · HTTP fault on a live Milky adapter
// ---------------------------------------------------------------------------

pub async fn milky_fault_degrades() -> Result<()> {
    let fake = crate::fake_im::serve_milky(MILKY_SELF).await?;
    let milky_port = fake.port;
    let ws_port = crate::alloc_port();
    let cfg = drive_cfg(ws_port, Some(milky_protocols(milky_port)));
    rig::run(
        "n_milky_fault",
        ws_port,
        cfg,
        PROBE_BINS,
        move |rig| async move { body_milky(rig, fake).await },
    )
    .await
}

async fn body_milky(rig: Rig, fake: Arc<MilkyFake>) -> Result<()> {
    let fc = fake.clone();
    crate::eventually(
        "宿主连入 Milky /event",
        Duration::from_secs(30),
        Duration::from_millis(300),
        move || fc.has_client().then_some(()),
    )
    .await
    .context("宿主未连入 Milky /event")?;

    // --- baseline inbound round trip (milky event -> dispatch -> echo -> milky API)
    //
    // Counted by marker, not by "total new calls": this host also has e2efull
    // loaded, and its `message.group` listener legitimately answers the same
    // event with a `fullev|msggroup|...` post.
    fake.push_milky(crate::fake_im::milky_ev::group_message(
        MILKY_SELF,
        21001,
        41001,
        "/echo E2E-MILKY-BASELINE",
    ))?;
    let base_echo = wait_call_with(&fake.handle, "E2E-MILKY-BASELINE").await?;
    ensure!(
        base_echo.action.starts_with("api/"),
        "Milky 出站调用必须走 /api/<method>，实际 action={}：出站路径被动过",
        base_echo.action
    );
    rig.settle().await;
    ensure!(
        count_matching(&fake.handle, "E2E-MILKY-BASELINE") == 1,
        "Milky 基线回显必须恰好一次"
    );

    // --- N3: malformed inbound frames must not kill the event pump.
    //
    // Deliberate scope note (filed as report finding F1, **not** asserted): the
    // command-bearing frame below lacks `peer_id`/`sender_id`/`message_seq`, and
    // Milky's translator fills every missing id with 0
    // (`protocol/milky/translate.rs::i64_field`), so it is dispatched as a real
    // group message -- `message received group_id=0 user_name= user_id=0
    // /echo E2E-MILKY-GARBAGE-NOSEQ real_seq=0` followed by
    // `command matched plugin_id=external.echo`, i.e. the bot answered a frame
    // that names no group and no sender, and dedup cannot help because it needs
    // `group_id > 0 && real_seq > 0`. Satori zero-fills the same way but loses
    // the content, which is why its half-broken frames stay inert
    // (see [`body_satori`]'s comment). Locking either side into a test would
    // freeze a suspected bug, so what is asserted here is the half that must
    // hold either way: the stream is still alive behind the garbage, and one
    // broken frame never produces more than one outbound message.
    let garbage: Vec<Value> = vec![
        json!("E2E-MILKY-GARBAGE-STRING"),
        json!(null),
        json!({"event_type": "message_receive"}),
        json!({
            "event_type": "message_receive",
            "self_id": MILKY_SELF,
            "data": {
                "message_scene": "group",
                "segments": [{"type": "text", "data": {"text": "/echo E2E-MILKY-GARBAGE-NOSEQ"}}]
            }
        }),
    ];
    for g in &garbage {
        fake.push_milky(g.clone())?;
    }
    fake.push_milky(milky_group(45102, 41002, "/echo E2E-MILKY-ALIVE"))?;
    let alive = wait_call_with(&fake.handle, "E2E-MILKY-ALIVE").await?;
    rig.settle().await;
    ensure!(
        count_matching(&fake.handle, "E2E-MILKY-ALIVE") == 1,
        "Milky 屏障事件的回显必须恰好一次（0 = 事件泵被畸形帧打死，>1 = 重投递），\
         实际 action={}",
        alive.action
    );
    // The garbage frame is answered at worst once (see finding F1); what must
    // never happen is a storm of retries for the same broken frame.
    ensure!(
        count_matching(&fake.handle, "E2E-MILKY-GARBAGE-NOSEQ") <= 1,
        "一条畸形事件引发了重投递/风暴（外发次数 {}）",
        count_matching(&fake.handle, "E2E-MILKY-GARBAGE-NOSEQ")
    );

    // --- N1: HTTP 200 whose body is not JSON at all.
    fake.chaos.set(Chaos::NOT_JSON);
    call_native(&rig, 41003, "get_login_info", MILKY_SELF, &json!({})).await?;
    let not_json = native_payload(
        &nth_reply(&rig, "full|native|ok|get_login_info|", 1).await?,
        "get_login_info",
    )?;
    ensure!(
        not_json["status"] == json!("failed") && not_json["retcode"] == json!(-1),
        "Milky 对「200 + 非 JSON」的契约是 status=failed / retcode=-1（负数代表协议层错误），\
         实际：{not_json}"
    );
    ensure!(
        not_json["msg"]
            .as_str()
            .unwrap_or_default()
            .contains("non-JSON body"),
        "非 JSON 响应必须在 msg 里说清原因，实际：{not_json}"
    );

    // --- N1: 401. Milky reserves negative retcodes for transport-ish faults and
    //     adds an operator-facing hint; both are part of its published shape.
    fake.chaos.set(Chaos::UNAUTHORIZED);
    call_native(&rig, 41004, "get_group_list", MILKY_SELF, &json!({})).await?;
    let denied = native_payload(
        &nth_reply(&rig, "full|native|ok|get_group_list|", 1).await?,
        "get_group_list",
    )?;
    ensure!(
        denied["retcode"] == json!(-401) && denied["status"] == json!("failed"),
        "Milky 的 HTTP 401 必须归一化成 retcode=-401（不许和业务的 1400 之类混在一起）：{denied}"
    );
    ensure!(
        denied["wording"]
            .as_str()
            .unwrap_or_default()
            .starts_with("unauthorized"),
        "HTTP 层错误必须带排查提示 wording（运维只看这一栏），实际：{denied}"
    );
    ensure!(
        denied["msg"]
            .as_str()
            .unwrap_or_default()
            .contains("returned HTTP 401"),
        "msg 要写清是哪个 HTTP 状态码，实际：{denied}"
    );

    // --- N2 blast radius: OneBot still fully served while Milky is broken.
    rig.push_group(41005, "/full_cap").await?;
    let caps = caps_payload(&nth_reply(&rig, "full|cap|ok|", 1).await?)?;
    let arr = caps["data"].as_array().cloned().unwrap_or_default();
    ensure!(
        arr.len() == 2 && arr.iter().any(|c| c["protocol"] == json!("milky")),
        "Milky 上游 401 期间适配器集合必须仍是 2 个且含 milky：{arr:?}"
    );
    rig.push_group(41006, "/echo E2E-OB-ALIVE-AFTER-MILKY-FAULT")
        .await?;
    wait_call_with(&rig.handle, "E2E-OB-ALIVE-AFTER-MILKY-FAULT").await?;

    // --- N4 recovery.
    fake.chaos.set(Chaos::OFF);
    call_native(&rig, 41007, "get_group_list", MILKY_SELF, &json!({})).await?;
    let back = native_payload(
        &nth_reply(&rig, "full|native|ok|get_group_list|", 2).await?,
        "get_group_list",
    )?;
    ensure!(
        back["status"] == json!("ok") && back["retcode"] == json!(0),
        "Milky 上游恢复后必须重新成功：{back}"
    );

    Ok(())
}

/// `full|cap|ok|<json>` -> the built-in action's response.
fn caps_payload(reply: &str) -> Result<Value> {
    let tail = reply
        .split_once("full|cap|ok|")
        .with_context(|| format!("回显里没有 cap 前缀：{reply}"))?
        .1;
    serde_json::from_str::<Value>(tail.trim())
        .with_context(|| format!("cap 载荷不是合法 JSON：{tail}"))
}
