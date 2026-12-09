//! 场景组 L·内建动作 `get_capabilities` + 场景组 M·`native:` 逃生门
//!
//! 两个缺口的共同点：宿主 `ProtocolRegistry::call` 在**进入任何传输路由之前**
//! 拦了两类特殊 action（见 `crates/nyanyabot/src/protocol/mod.rs`）：
//!
//! - `get_capabilities`：直接返回已注册适配器的能力列表，**不外发**给 IM；
//! - `native:<proto>.<action>`：跳过 OneBot 语义翻译，按第一个 `.` 切出协议名，
//!   把剩下的部分（Satori 的 action 自身带点号命名空间）原样交给该协议的原生 API。
//!
//! 这两条此前在 `tests/e2e_full/*.rs` 里零命中——单元测试覆盖了纯函数
//! `parse_native_action`，但「插件真调得到、IM 真收得到」这条端到端链没人验过。
//!
//! L1 单协议（OneBot）下取能力：非空数组、protocol=onebot、features 齐全，
//!    且 IM 侧**看不到** `get_capabilities` 这个 action（证明是宿主内建，不是转发）
//! L2 重复调用结果一致（内建动作不该有副作用/抖动）
//! M1 逃生门口径 vs OneBot 语义口径的**成对**对比（同一台双协议宿主）：
//!
//! - `native:satori.message.create` → IM 收到 `v1/message.create`（只在第一个
//!   点号切分），且 body 原样透传（自定义键存活、字段不被改名）
//! - 同名 action 走语义口径 → IM 收到的是翻译产物 `v1/message.get`，
//!   body 被重建（自定义键被丢、数字被字符串化）
//! - `native:satori.e2e.native.probe`（OneBot 语义里根本不存在的动作）：
//!   逃生门能打通，语义口径只能拿到 retcode 1404「该协议不支持此动作」
//!
//! M2 顺带断言双协议宿主下 `get_capabilities` 列出**两个**适配器（复数），
//! 且各自的 features 是各协议自己声明的（satori 有 guild、没有 forward）

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::fake_im::SatoriFake;
use crate::rig::{self, Rig};

/// Satori 侧机器人 id：刻意与 OneBot 反向 WS 的 10001 不同，
/// 这样「命令回显走 OneBot」与「语义口径调用走 Satori」两条路由都是确定的，
/// 不会撞上 `resolve()` 的多适配器歧义分支。
const SATORI_SELF_ID: &str = "10002";

fn controls_plain() -> Value {
    json!({
        "external.configdump": {"enabled": true},
        "external.e2efull": {"enabled": true},
    })
}

// ---------------------------------------------------------------------------
// L：get_capabilities
// ---------------------------------------------------------------------------

pub async fn get_capabilities() -> Result<()> {
    let ws_port = crate::alloc_port();
    let cfg = rig::host_config(ws_port, crate::alloc_port(), controls_plain(), None);
    rig::run(
        "l_capabilities",
        ws_port,
        cfg,
        rig::E2EFULL_BINS,
        body_capabilities,
    )
    .await
}

async fn body_capabilities(rig: Rig) -> Result<()> {
    let _mid = rig.push_group(30021, "/full_cap").await?;
    let reply = rig.wait_reply("full|cap|ok|").await?;
    let resp = payload_after(&reply, "full|cap|ok|")?;

    anyhow::ensure!(
        resp["status"] == json!("ok") && resp["retcode"] == json!(0),
        "get_capabilities 应答非 ok：{resp}"
    );
    let arr = resp["data"]
        .as_array()
        .with_context(|| format!("data 不是数组：{resp}"))?;
    anyhow::ensure!(
        !arr.is_empty(),
        "已注册适配器的能力列表为空（至少应有 OneBot 适配器）：{resp}"
    );

    let onebot = arr
        .iter()
        .find(|c| c["protocol"] == json!("onebot"))
        .with_context(|| format!("列表里没有 onebot 适配器：{arr:?}"))?;
    let feats = onebot["features"]
        .as_array()
        .with_context(|| format!("onebot 条目缺 features：{onebot}"))?;
    let has = |want: &str| feats.iter().any(|f| *f == json!(want));
    for want in ["group", "private", "reaction", "native_api", "cq_code"] {
        anyhow::ensure!(has(want), "onebot 能力列表缺少特征 {want}：{feats:?}");
    }

    // 决定性断言：这是**宿主内建**动作，绝不能被当成普通 action 外发给 IM。
    // 一旦哪天有人把拦截点挪到路由之后，IM 侧就会出现这个 action。
    anyhow::ensure!(
        !rig.saw_action("get_capabilities"),
        "get_capabilities 被当成普通 action 发给了 IM（内建动作拦截点失守）"
    );

    // L2：重复调用结果必须一致（无副作用、无抖动）
    rig.push_group(30022, "/full_cap").await?;
    let second = crate::eventually(
        "第二次 get_capabilities 回显",
        Duration::from_secs(45),
        Duration::from_millis(300),
        || {
            let all = rig.replies_containing("full|cap|ok|");
            (all.len() >= 2).then(|| all[1].clone())
        },
    )
    .await
    .context("第二次 /full_cap 未回显")?;
    anyhow::ensure!(
        second == reply,
        "两次 get_capabilities 结果不一致：\n 第一次：{reply}\n 第二次：{second}"
    );

    Ok(())
}

// ---------------------------------------------------------------------------
// M：native: 逃生门
// ---------------------------------------------------------------------------

pub async fn native_escape() -> Result<()> {
    // 1) Satori 形态的模拟端（宿主把它当原生 API 直连）
    let fake = crate::fake_im::serve_satori(SATORI_SELF_ID.parse::<i64>()?).await?;
    let satori_port = fake.port;

    // 2) 双协议宿主：反向 WS（驱动命令）+ Satori（被直调的原生 API）
    let ws_port = crate::alloc_port();
    let protocols = json!({
        "satori": {
            "enabled": true,
            "endpoint": format!("http://127.0.0.1:{satori_port}"),
            "access_token": "",
            "platform": "qq",
            "self_id": SATORI_SELF_ID,
        },
    });
    let cfg = rig::host_config(
        ws_port,
        crate::alloc_port(),
        controls_plain(),
        Some(protocols),
    );

    // 3) 逃生门断言需要读 Satori 侧记录，把 fake 移进 body
    rig::run(
        "m_native_escape",
        ws_port,
        cfg,
        rig::E2EFULL_BINS,
        move |rig| async move { body_native(rig, fake).await },
    )
    .await
}

async fn body_native(rig: Rig, fake: Arc<SatoriFake>) -> Result<()> {
    // 协议必须先活起来（宿主连上 /v1/events），否则「没收到调用」失去意义
    let fc = fake.clone();
    crate::eventually(
        "宿主连入 Satori /v1/events",
        Duration::from_secs(30),
        Duration::from_millis(300),
        move || fc.has_client().then_some(()),
    )
    .await
    .context("宿主未连入 Satori /v1/events")?;

    // --- M1a：带点号命名空间的 action，只在第一个点号切分 ---
    // 若按最后一个点号切，协议名会变成 "satori.message"（不可识别），
    // 逃生门就退化成普通 action 路由 —— Satori 侧将永远收不到 v1/message.create。
    rig.push_group(
        30031,
        r#"/full_native native:satori.message.create 0 {"channel_id":"777","content":"NATIVE-DOT-SPLIT-OK","extra_probe_key":"KEEPME"}"#,
    )
    .await?;
    let reply = rig
        .wait_reply("full|native|ok|native:satori.message.create")
        .await?;
    let resp = payload_after(&reply, "full|native|ok|native:satori.message.create|")?;
    anyhow::ensure!(
        resp["status"] == json!("ok"),
        "原生调用应成功，实际应答：{resp}"
    );
    let call = wait_api_call(&fake, "v1/message.create", "NATIVE-DOT-SPLIT-OK").await?;
    anyhow::ensure!(
        call["params"]["channel_id"] == json!("777"),
        "逃生门的 body 被改写了（channel_id 不原样）：{}",
        call["params"]
    );
    anyhow::ensure!(
        call["params"]["content"] == json!("NATIVE-DOT-SPLIT-OK"),
        "逃生门的 body 被改写了（content 不原样）：{}",
        call["params"]
    );
    // 自定义键存活 = body 没被翻译层重建（翻译层是逐字段构造的）
    anyhow::ensure!(
        call["params"]["extra_probe_key"] == json!("KEEPME"),
        "逃生门把未识别的参数键丢掉了（说明经过了语义翻译）：{}",
        call["params"]
    );

    // --- M1b：成对对比。同一语义动作走 OneBot 口径 → 名字与 body 都被翻译层重写 ---
    let before_get_msg = count_api_call(&fake, "v1/get_msg", "");
    rig.push_group(
        30032,
        r#"/full_native get_msg 10002 {"message_id":123,"extra_probe_key":"DROPME"}"#,
    )
    .await?;
    let reply2 = rig.wait_reply("full|native|ok|get_msg|").await?;
    let resp2 = payload_after(&reply2, "full|native|ok|get_msg|")?;
    anyhow::ensure!(
        resp2["status"] == json!("ok"),
        "语义口径的 get_msg 也应成功（走翻译）：{resp2}"
    );
    let translated = wait_api_call(&fake, "v1/message.get", "123").await?;
    anyhow::ensure!(
        translated["params"]["message_id"] == json!("123"),
        "翻译层应把 message_id 字符串化，实际：{}",
        translated["params"]
    );
    anyhow::ensure!(
        translated["params"].get("extra_probe_key").is_none(),
        "翻译层不该保留未识别键，实际：{}",
        translated["params"]
    );
    anyhow::ensure!(
        count_api_call(&fake, "v1/get_msg", "") == before_get_msg,
        "语义口径下不该出现原生 action 名 v1/get_msg"
    );

    // --- M1c：OneBot 语义里根本不存在的动作 ---
    // 逃生门口径（且 action 含两个点号）必须原样直达
    rig.push_group(
        30033,
        r#"/full_native native:satori.e2e.native.probe 0 {"probe":"N1"}"#,
    )
    .await?;
    let reply3 = rig
        .wait_reply("full|native|ok|native:satori.e2e.native.probe")
        .await?;
    let resp3 = payload_after(&reply3, "full|native|ok|native:satori.e2e.native.probe|")?;
    anyhow::ensure!(
        resp3["status"] == json!("ok"),
        "逃生门应能直达 OneBot 语义之外的原生动作：{resp3}"
    );
    let probe = wait_api_call(&fake, "v1/e2e.native.probe", "N1").await?;
    anyhow::ensure!(
        probe["params"] == json!({"probe": "N1"}),
        "多段点号 action 的尾巴没被切掉/改写：{}",
        probe["params"]
    );
    let probe_count = count_api_call(&fake, "v1/e2e.native.probe", "");

    // 同一个名字走 OneBot 语义口径 → 只能得到「该协议不支持此动作」（1404），
    // 且 IM 侧不会因此多出一次调用（对比上一条：逃生门才是唯一通路）
    rig.push_group(
        30034,
        r#"/full_native e2e.native.probe 10002 {"probe":"N1"}"#,
    )
    .await?;
    let reply4 = rig.wait_reply("full|native|ok|e2e.native.probe|").await?;
    let resp4 = payload_after(&reply4, "full|native|ok|e2e.native.probe|")?;
    anyhow::ensure!(
        resp4["retcode"] == json!(1404) && resp4["status"] == json!("failed"),
        "语义口径下未知动作必须归一化成 1404 结构化失败，实际：{resp4}"
    );
    rig.settle().await;
    anyhow::ensure!(
        count_api_call(&fake, "v1/e2e.native.probe", "") == probe_count,
        "语义口径不该把未知动作原样发给 IM（逃生门之外的通路）"
    );

    // --- M2：双协议宿主下 get_capabilities 列出两个适配器 ---
    rig.push_group(30035, "/full_cap").await?;
    let reply5 = rig.wait_reply("full|cap|ok|").await?;
    let caps = payload_after(&reply5, "full|cap|ok|")?;
    let arr = caps["data"]
        .as_array()
        .with_context(|| format!("capabilities data 不是数组：{caps}"))?;
    let find = |name: &str| arr.iter().find(|c| c["protocol"] == json!(name));
    let ob = find("onebot").with_context(|| format!("少了 onebot 适配器：{arr:?}"))?;
    let st = find("satori").with_context(|| format!("少了 satori 适配器：{arr:?}"))?;
    anyhow::ensure!(arr.len() == 2, "应恰好列出 2 个适配器：{arr:?}");
    // 各协议声明自己的特征，而不是合并成一坨：satori 有 guild、没有 forward
    let st_feats = st["features"].as_array().cloned().unwrap_or_default();
    let ob_feats = ob["features"].as_array().cloned().unwrap_or_default();
    anyhow::ensure!(
        st_feats.contains(&json!("guild")),
        "satori 能力应含 guild：{st_feats:?}"
    );
    anyhow::ensure!(
        !st_feats.contains(&json!("forward")),
        "satori 不存在 forward 能力，不该出现在它的列表里：{st_feats:?}"
    );
    anyhow::ensure!(
        ob_feats.contains(&json!("forward")),
        "onebot 能力应含 forward：{ob_feats:?}"
    );

    Ok(())
}

// ---------------------------------------------------------------------------
// 小工具
// ---------------------------------------------------------------------------

/// 从 `full|cap|ok|<json>` / `full|native|ok|<action>|<json>` 里剥出应答 JSON。
fn payload_after(reply: &str, marker: &str) -> Result<Value> {
    let tail = reply
        .split_once(marker)
        .with_context(|| format!("回显里没有前缀 {marker:?}：{reply}"))?
        .1;
    serde_json::from_str::<Value>(tail.trim())
        .with_context(|| format!("回显载荷不是合法 JSON：{tail}"))
}

/// Satori 模拟端上某个 action（记录形态是 `v1/<method>`）被调了几次。
/// `needle` 非空时再按 params 子串过滤。
fn count_api_call(fake: &Arc<SatoriFake>, action: &str, needle: &str) -> usize {
    fake.handle
        .record_snapshot()
        .calls
        .iter()
        .filter(|c| c.action == action)
        .filter(|c| needle.is_empty() || c.params.to_string().contains(needle))
        .count()
}

/// 等 Satori 模拟端收到某个 action，返回那条记录（`{action, params}`）。
///
/// `needle` 非空时用来在同名 action 上挑出我们要的那一次：宿主起机阶段探针的
/// `configure()` 回调也会经 `message.create` 往探针群发一条 `fullreconf|...`，
/// 只按 action 名匹配会挑到它（实测踩过）。
async fn wait_api_call(fake: &Arc<SatoriFake>, action: &str, needle: &str) -> Result<Value> {
    let h = fake.handle.clone();
    let want = action.to_string();
    let filter = needle.to_string();
    crate::eventually(
        &format!("Satori 侧收到 {want}"),
        Duration::from_secs(45),
        Duration::from_millis(300),
        move || {
            h.record_snapshot().calls.iter().find_map(|c| {
                if c.action != want {
                    return None;
                }
                if !filter.is_empty() && !c.params.to_string().contains(&filter) {
                    return None;
                }
                Some(json!({"action": c.action, "params": c.params}))
            })
        },
    )
    .await
    .with_context(|| format!("Satori 模拟端从未收到 action {action}（needle={needle:?}）"))
}
