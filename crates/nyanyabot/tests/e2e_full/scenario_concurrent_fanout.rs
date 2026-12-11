//! Scenario group R · concurrent inbound: completeness, isolation, per-message
//! reaction bookkeeping.
//!
//! The other groups drive one event at a time and wait. That shape cannot see
//! the three failure modes this group is about, and all three are production
//! failures (a burst of chatter in one group, not a scripted single message):
//!
//! R1 **Completeness under concurrency.** 24 events pushed back to back must
//!    produce 24 replies carrying exactly their own payload. A dropped event, a
//!    swallowed reply, or -- the nasty one -- two events replying with each
//!    other's payload (state shared across handler invocations) all fail here.
//! R2 **Per-message reaction bookkeeping.** The reaction module has extensive
//!    unit tests, but every one of them exercises a single in-flight command.
//!    Black-box, with 8 commands in flight at once, the start/end emoji must
//!    still be exactly one pair **per triggering message**, in order. If the
//!    "already sent start" claim were keyed per plugin / per emoji instead of
//!    per message, one busy group would silence the progress emoji for
//!    everybody else -- invisible to every existing test.
//! R3 **No starvation.** A built-in action issued while the burst is still
//!    being drained must be answered; the action path and the event path must
//!    not queue behind each other.
//!
//! No fixed sleep is used to *wait for* anything: every wait polls a condition
//! (`crate::eventually`) and the only silence window is the documented
//! `rig::SETTLE` before an exact-total assertion, so an over-eager duplicate is
//! still caught rather than averaged away.

use std::time::Duration;

use anyhow::{Result, ensure};
use serde_json::{Value, json};

use crate::rig::{self, Rig};
use crate::scenario_fault_isolation as fi;

const REACT_CMD: &str = "cmd.full.react";
const START: &str = "conc_start_e2e";
const END: &str = "conc_end_e2e";

/// Concurrent `/full_react` invocations in flight at once.
const REACT_FANOUT: usize = 8;
/// Concurrent `/echo` invocations in flight at once.
const ECHO_FANOUT: usize = 24;

/// Reactions on for the probe command only, both phases of the lifecycle.
fn controls_react() -> Value {
    json!({
        "external.echo": {"enabled": true},
        "external.configdump": {"enabled": true},
        "external.e2efull": {
            "enabled": true,
            "command_reactions": {
                REACT_CMD: {
                    "enabled": true,
                    "start_enabled": true,
                    "end_enabled": true,
                    "start_emoji_id": START,
                    "end_emoji_id": END,
                },
            },
        },
    })
}

pub async fn concurrent_fanout() -> Result<()> {
    let ws_port = crate::alloc_port();
    let cfg = fi::drive_cfg_controls(ws_port, crate::alloc_port(), None, controls_react());
    rig::run("r_fanout", ws_port, cfg, fi::PROBE_BINS, body_fanout).await
}

async fn body_fanout(rig: Rig) -> Result<()> {
    // -----------------------------------------------------------------------
    // R1: 24 commands at once, each with its own payload marker.
    // -----------------------------------------------------------------------
    let mut tokens = Vec::with_capacity(ECHO_FANOUT);
    for i in 0..ECHO_FANOUT {
        let token = format!("CTOK-{i:02}");
        tokens.push(token.clone());
        // Distinct senders: same-user events in one group would additionally be
        // subject to the (group, real_seq) dedup guard and muddy R1's signal.
        rig.push_group(40_000 + i as i64, &format!("/echo {token}"))
            .await?;
    }
    // R3: a built-in action thrown into the same window. It must be answered
    // even while the burst is still draining.
    rig.push_group(41_000, "/full_cap").await?;

    crate::eventually(
        &format!("{ECHO_FANOUT} 条并发回显全部到达"),
        Duration::from_secs(60),
        Duration::from_millis(300),
        || {
            let got = tokens
                .iter()
                .filter(|t| !rig.replies_containing(t).is_empty())
                .count();
            (got == ECHO_FANOUT).then_some(got)
        },
    )
    .await?;

    for token in &tokens {
        let hits = rig.replies_containing(token);
        ensure!(
            hits.len() == 1,
            "并发下 {token} 的回显出现 {} 次（应恰好 1 次）：{hits:?}",
            hits.len()
        );
    }
    let sends = rig.handle.record_snapshot().send_params;
    let group_wrong: Vec<&Value> = sends
        .iter()
        .filter(|p| {
            let text = p.get("message").and_then(Value::as_str).unwrap_or_default();
            text.starts_with("e2e: CTOK-") && p.get("group_id") != Some(&json!(fi::OB_GROUP))
        })
        .collect();
    ensure!(
        group_wrong.is_empty(),
        "并发下回显发到了错误的群（handler 之间共享了会话状态）：{group_wrong:?}"
    );

    let caps = rig.replies_containing("full|cap|ok|");
    ensure!(
        caps.len() == 1,
        "事件洪峰中的内建动作必须也被应答（1 次），实际 {} 次",
        caps.len()
    );

    // -----------------------------------------------------------------------
    // R2: 8 commands with reactions in flight at once.
    // -----------------------------------------------------------------------
    let mut ids = Vec::with_capacity(REACT_FANOUT);
    for i in 0..REACT_FANOUT {
        ids.push(rig.push_group(42_000 + i as i64, "/full_react").await?);
    }
    crate::eventually(
        &format!("{REACT_FANOUT} 条 /full_react 全部回显"),
        Duration::from_secs(60),
        Duration::from_millis(300),
        || (rig.replies_containing("full|react|report").len() >= REACT_FANOUT).then_some(()),
    )
    .await?;

    // Each in-flight command owes exactly one start + one end emoji.
    crate::eventually(
        &format!("{} 对表情全部到达", REACT_FANOUT),
        Duration::from_secs(60),
        Duration::from_millis(300),
        || (rig.emoji_calls().len() >= REACT_FANOUT * 2).then_some(()),
    )
    .await?;
    rig.settle().await;
    let all = rig.emoji_calls();
    ensure!(
        all.len() == REACT_FANOUT * 2,
        "并发命令共发了 {} 次表情（应恰好 {} 次：每条消息 start+end 各一）：\
         去重键不再是「每条消息」",
        all.len(),
        REACT_FANOUT * 2
    );
    for mid in &ids {
        let starts: Vec<usize> = all
            .iter()
            .filter(|c| c.message_id == json!(*mid) && c.emoji_id == START)
            .map(|c| c.index)
            .collect();
        let ends: Vec<usize> = all
            .iter()
            .filter(|c| c.message_id == json!(*mid) && c.emoji_id == END)
            .map(|c| c.index)
            .collect();
        ensure!(
            starts.len() == 1 && ends.len() == 1,
            "message_id={mid} 的表情不成对（start {} 次 / end {} 次）：并发下生命周期串了",
            starts.len(),
            ends.len()
        );
        ensure!(
            starts[0] < ends[0],
            "message_id={mid} 的 start 表情（序号 {}）没有早于 end（{}）",
            starts[0],
            ends[0]
        );
    }

    Ok(())
}
