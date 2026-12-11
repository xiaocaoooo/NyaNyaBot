//! Scenario group P · host API call routing: refuse, never guess.
//!
//! Every outbound plugin call funnels through `ProtocolRegistry::call`, which
//! picks an adapter from `self_id` alone. Three of those branches have no
//! black-box coverage:
//!
//! P1 `self_id` of a bot that is **not connected** (single adapter host) must
//!    fail with the adapter's own "bot not connected" error and must not be
//!    served by whichever bot happens to be online. A regression here is a
//!    cross-account leak: user 1 asks bot A for something and gets bot B's
//!    answer (or, worse, bot B sends the message).
//! P2 `native:<proto>.` for a protocol that is not configured must fail. The
//!    danger is not the error, it is the fallback: `ProtocolKind::parse`
//!    returning `None` makes `parse_native_action` return `None`, and the
//!    request then degrades into an ordinary action whose *name* still carries
//!    the `native:` prefix -- which would be forwarded verbatim to whichever IM
//!    is connected. Asserted by proving the IM never sees that action name.
//! P3 ambiguous `self_id` (0, or an id nobody owns) on a host with two
//!    connected protocols must be refused rather than guessed, and the refusal
//!    must reach the plugin as an error (not as one adapter's answer).
//! P4 repeat semantics: N invocations of one action produce N upstream calls
//!    with byte-identical params. Nothing may coalesce, cache, or reorder them
//!    ("no caching at the adapter layer" is undocumented but assumed by every
//!    plugin that polls for changed data).
//! P5 an upstream **business** failure (`retcode != 0` over a healthy
//!    transport) must reach the plugin verbatim -- and must not be remembered:
//!    the next identical call has to be attempted again.
//!
//! All assertions are on observable external behavior: what the FakeIMs were
//! asked to do, and the exact JSON/error text the plugin got back.

use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use crate::rig::{self, Rig};
use crate::scenario_fault_isolation as fi;

/// A bot id that is configured nowhere and never connects.
const GHOST_BOT: i64 = 99999;

// ---------------------------------------------------------------------------
// P1 / P2 / P4 / P5 -- single adapter host (OneBot reverse WS only)
// ---------------------------------------------------------------------------

pub async fn call_routing_errors() -> Result<()> {
    let ws_port = crate::alloc_port();
    let cfg = fi::drive_cfg(ws_port, None);
    rig::run(
        "p_routing",
        ws_port,
        cfg,
        fi::PROBE_BINS,
        body_routing_errors,
    )
    .await
}

async fn body_routing_errors(rig: Rig) -> Result<()> {
    // --- baseline: the plumbing works, so every failure below is a routing
    //     decision and not a broken fixture.
    fi::call_native(&rig, 32001, "get_login_info", fi::OB_SELF, &json!({})).await?;
    let ok = fi::native_payload(
        &fi::nth_reply(&rig, "full|native|ok|get_login_info|", 1).await?,
        "get_login_info",
    )?;
    ensure!(
        ok["status"] == json!("ok") && ok["data"]["user_id"] == json!(fi::OB_SELF),
        "基线：调用已连上的 self_id=10001 必须成功，实际：{ok}"
    );
    let login_calls = fi::count_action(&rig.handle, "get_login_info");

    // --- P1a: a self_id that never connected.
    fi::call_native(&rig, 32002, "get_login_info", GHOST_BOT, &json!({})).await?;
    let err = fi::native_err_tail(
        &fi::nth_reply(&rig, "full|native|err|get_login_info|", 1).await?,
        "get_login_info",
    )?;
    ensure!(
        err.contains("bot not connected"),
        "未连上的 self_id={GHOST_BOT} 必须报「bot not connected」，实际：{err}"
    );
    ensure!(
        fi::count_action(&rig.handle, "get_login_info") == login_calls,
        "未连上的 self_id 的调用被**在线的那个 bot** 代答了：get_login_info \
         {login_calls} → {}（跨账号泄漏）",
        fi::count_action(&rig.handle, "get_login_info")
    );

    // --- P1b: same, for an action with side effects. The message must never
    //     reach the IM, no matter which bot is online.
    fi::call_native(
        &rig,
        32003,
        "send_group_msg",
        GHOST_BOT,
        &json!({"group_id": fi::OB_GROUP, "message": "E2E-MUST-NOT-BE-SENT"}),
    )
    .await?;
    let send_err = fi::native_err_tail(
        &fi::nth_reply(&rig, "full|native|err|send_group_msg|", 1).await?,
        "send_group_msg",
    )?;
    ensure!(
        send_err.contains("bot not connected"),
        "ghost bot 的 send_group_msg 必须失败，实际：{send_err}"
    );
    rig.settle().await;
    ensure!(
        fi::count_matching(&rig.handle, "E2E-MUST-NOT-BE-SENT") == 0,
        "ghost bot 的消息被发出去了（IM 侧收到了 E2E-MUST-NOT-BE-SENT）"
    );

    // --- P2: escape hatch naming a protocol this host does not run.
    fi::call_native(&rig, 32004, "native:milky.get_login_info", 0, &json!({})).await?;
    let nat_err = fi::native_err_tail(
        &fi::nth_reply(&rig, "full|native|err|native:milky.get_login_info|", 1).await?,
        "native:milky.get_login_info",
    )?;
    ensure!(
        nat_err.contains("not configured"),
        "未配置协议的逃生门必须明确报「protocol 'milky' is not configured」，实际：{nat_err}"
    );
    ensure!(
        !rig.saw_action("native:milky.get_login_info"),
        "逃生门名字没被识别，退化成普通动作**原样**发给了 IM（ProtocolKind::parse 漏一项）"
    );

    // --- P4: three identical invocations = three identical upstream calls.
    let params = json!({"group_id": fi::OB_GROUP, "user_id": 32099});
    let member_before = fi::count_action(&rig.handle, "get_group_member_info");
    let mut replies = Vec::new();
    for i in 0..3usize {
        fi::call_native(
            &rig,
            32010 + i as i64,
            "get_group_member_info",
            fi::OB_SELF,
            &params,
        )
        .await?;
        replies.push(fi::nth_reply(&rig, "full|native|ok|get_group_member_info|", i + 1).await?);
    }
    ensure!(
        fi::count_action(&rig.handle, "get_group_member_info") == member_before + 3,
        "3 次调用应产生 3 次上游请求，实际 {} 次（合并/缓存会让插件读不到变化中的数据）",
        fi::count_action(&rig.handle, "get_group_member_info") - member_before
    );
    let seen: Vec<Value> = {
        let all = rig.handle.record_snapshot().calls;
        all.iter()
            .skip(member_before)
            .filter(|c| c.action == "get_group_member_info")
            .map(|c| c.params.clone())
            .collect()
    };
    ensure!(
        seen.len() == 3 && seen.iter().all(|p| *p == seen[0]),
        "上游收到的参数发生了漂移（同一命令的参数被改写/串号）：{seen:?}"
    );
    ensure!(
        seen[0] == params,
        "上游收到的参数必须与插件给的完全一致，实际 {} vs 期望 {params}",
        seen[0]
    );
    // Byte-equality of the raw reply text is *not* the contract: the host stamps
    // every outbound call with its own correlation id (`echo`), so the three
    // texts legitimately differ there. Compare everything except that field,
    // and separately require the three correlation ids to be distinct -- which
    // is what proves the three calls really were three separate round trips
    // rather than one answer served from a cache.
    let payloads: Vec<Value> = replies
        .iter()
        .map(|r| fi::native_payload(r, "get_group_member_info"))
        .collect::<Result<_>>()?;
    let stripped: Vec<Value> = payloads
        .iter()
        .map(|p| {
            let mut v = p.clone();
            if let Some(o) = v.as_object_mut() {
                o.remove("echo");
            }
            v
        })
        .collect();
    ensure!(
        stripped.iter().all(|p| *p == stripped[0]),
        "同一命令的三次应答内容必须一致（宿主在中间改了东西）：{stripped:?}"
    );
    let echoes: Vec<&str> = payloads
        .iter()
        .map(|p| p["echo"].as_str().unwrap_or_default())
        .collect();
    ensure!(
        echoes.iter().all(|e| !e.is_empty())
            && echoes[0] != echoes[1]
            && echoes[0] != echoes[2]
            && echoes[1] != echoes[2],
        "三次调用必须各自带独立的 echo 关联号（相同即两次调用被合并）：{echoes:?}"
    );

    // --- P5: upstream business failure on a healthy transport.
    rig.handle
        .fail_next_actions("get_group_member_info", 1400, "E2E-UPSTREAM-BAD-PARAM", 1);
    fi::call_native(&rig, 32014, "get_group_member_info", fi::OB_SELF, &params).await?;
    let failed = fi::native_payload(
        &fi::nth_reply(&rig, "full|native|ok|get_group_member_info|", 4).await?,
        "get_group_member_info",
    )?;
    ensure!(
        failed["status"] == json!("failed") && failed["retcode"] == json!(1400),
        "IM 的业务失败必须原样透出成 status=failed/retcode=1400（不许变成 gRPC 异常，\
         也不许被当成成功）：{failed}"
    );
    ensure!(
        failed["msg"]
            .as_str()
            .unwrap_or_default()
            .contains("E2E-UPSTREAM-BAD-PARAM"),
        "IM 给的错误正文必须透出来，插件要靠它区分「参数错」和「没权限」：{failed}"
    );
    // And it must not be remembered.
    fi::call_native(&rig, 32015, "get_group_member_info", fi::OB_SELF, &params).await?;
    let again = fi::native_payload(
        &fi::nth_reply(&rig, "full|native|ok|get_group_member_info|", 5).await?,
        "get_group_member_info",
    )?;
    ensure!(
        again["status"] == json!("ok") && again["retcode"] == json!(0),
        "一次业务失败之后同一条调用必须重新发起并成功（失败结果不许被缓存）：{again}"
    );

    Ok(())
}

// ---------------------------------------------------------------------------
// P3 -- two connected protocols: ambiguous self_id must be refused
// ---------------------------------------------------------------------------

pub async fn ambiguous_self_id_refused() -> Result<()> {
    let fake = crate::fake_im::serve_satori(fi::SATORI_SELF).await?;
    let ws_port = crate::alloc_port();
    let cfg = fi::drive_cfg(ws_port, Some(fi::satori_protocols(fake.port)));
    rig::run(
        "p_ambiguous",
        ws_port,
        cfg,
        fi::PROBE_BINS,
        move |rig| async move { body_ambiguous(rig, fake).await },
    )
    .await
}

async fn body_ambiguous(rig: Rig, fake: std::sync::Arc<crate::fake_im::SatoriFake>) -> Result<()> {
    let fc = fake.clone();
    crate::eventually(
        "宿主连入 Satori /v1/events",
        Duration::from_secs(30),
        Duration::from_millis(300),
        move || fc.has_client().then_some(()),
    )
    .await
    .context("Satori 未连接，P3 的「两台协议端都在线」前提不成立")?;

    // Positive control first: with an explicit self_id the very same call works,
    // so the two refusals below can only be about routing ambiguity.
    let params = json!({"message_id": 555});
    fi::call_native(&rig, 32021, "get_msg", fi::SATORI_SELF, &params).await?;
    let ok = fi::native_payload(
        &fi::nth_reply(&rig, "full|native|ok|get_msg|", 1).await?,
        "get_msg",
    )?;
    ensure!(
        ok["status"] == json!("ok"),
        "显式 self_id 的语义调用应成功（前提不成立，后面的拒绝断言无意义）：{ok}"
    );

    let ob_get_msg = fi::count_action(&rig.handle, "get_msg");
    let st_get_msg = fi::count_action(&fake.handle, "v1/message.get");

    // --- P3a: self_id = 0 with two connected protocols.
    fi::call_native(&rig, 32022, "get_msg", 0, &params).await?;
    let amb = fi::native_err_tail(
        &fi::nth_reply(&rig, "full|native|err|get_msg|", 1).await?,
        "get_msg",
    )?;
    ensure!(
        amb.contains("multiple protocols"),
        "双协议宿主下 self_id=0 必须拒绝并解释「multiple protocols configured」，实际：{amb}"
    );

    // --- P3b: a non-zero id that belongs to neither protocol. Same refusal --
    //     and it must *not* silently pick one of them.
    fi::call_native(&rig, 32023, "get_msg", GHOST_BOT, &params).await?;
    let ghost = fi::native_err_tail(
        &fi::nth_reply(&rig, "full|native|err|get_msg|", 2).await?,
        "get_msg",
    )?;
    ensure!(
        ghost.contains("multiple protocols"),
        "谁都不拥有的 self_id={GHOST_BOT} 也必须拒绝（不许随机挑一条链路），实际：{ghost}"
    );

    rig.settle().await;
    ensure!(
        fi::count_action(&rig.handle, "get_msg") == ob_get_msg,
        "歧义调用被 OneBot 侧代答了：IM 的 get_msg {} → {}",
        ob_get_msg,
        fi::count_action(&rig.handle, "get_msg")
    );
    ensure!(
        fi::count_action(&fake.handle, "v1/message.get") == st_get_msg,
        "歧义调用被 Satori 侧代答了：v1/message.get {} → {}",
        st_get_msg,
        fi::count_action(&fake.handle, "v1/message.get")
    );

    Ok(())
}
