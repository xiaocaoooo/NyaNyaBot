//! 场景组 K·命令表情端到端（`set_msg_emoji_like`）
//!
//! 补的缺口：`set_msg_emoji_like` 此前只出现在 `fake_im.rs` 的 canned 响应表里，
//! **没有任何场景断言「宿主在命令生命周期里真的向 IM 发了表情」**。
//! 本组从 IM 侧的记录面反推宿主行为（黑盒），覆盖：
//!
//! K1 总开关开启：
//! - 命令有效结束时 end 表情发一次；start 表情发一次且**严格早于** end
//! - 插件对同一 trace 连报两次 `effective` 进度，start 表情**不得重复发**
//! - 插件完全不报进度、只在末尾 `handled=true` 时，宿主补发一次 start（且只补一次）
//! - `start_enabled=false` 的命令只发 end，一个 start 都不发
//! - 没有表情配置的命令、以及非命令消息：一个表情都不发（表情按 listener 粒度生效）
//! - 表情参数：`message_id` 必须绑定到触发命令的那条消息，`set=true`；
//!   事件不带 `message_id`（只有 `real_seq`）时宿主必须退用 `real_seq`，
//!   且绝不把无效 id 直接发给 IM
//!
//! K2 总开关关闭（`enabled=false`，也是 `CommandReactionConfig` 的默认值）：
//! - 命令照常执行（回显可见），但表情一个都不发
//!
//! 两个阶段各起一台宿主（配置互斥），阶段之间互不影响：即使 K1 失败，K2 照样跑。

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::rig::{self, Rig};

const REACT_CMD: &str = "cmd.full.react";
const CAP_CMD: &str = "cmd.full.cap";
const START: &str = "react_start_e2e";
const END: &str = "react_end_e2e";
const CAP_END: &str = "cap_end_only";
/// `start_enabled=false` 时配了这个 id，也必须一次都不发。
const CAP_START_FORBIDDEN: &str = "cap_start_must_not_send";

pub async fn command_reactions() -> Result<()> {
    let ws_port = crate::alloc_port();
    let cfg_on = rig::host_config(ws_port, crate::alloc_port(), controls_enabled(), None);
    let enabled = rig::run(
        "k_reactions",
        ws_port,
        cfg_on,
        rig::E2EFULL_BINS,
        body_enabled,
    )
    .await;

    let ws_port2 = crate::alloc_port();
    let cfg_off = rig::host_config(ws_port2, crate::alloc_port(), controls_disabled(), None);
    let disabled = rig::run(
        "k_reactions_off",
        ws_port2,
        cfg_off,
        rig::E2EFULL_BINS,
        body_disabled,
    )
    .await;

    enabled.context("K1（表情配置开启）失败")?;
    disabled.context("K2（表情总开关关闭）失败")?;
    Ok(())
}

/// K1 的 plugin_controls：两个命令两种开关组合。
fn controls_enabled() -> Value {
    json!({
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
                CAP_CMD: {
                    "enabled": true,
                    // 关掉 start，只留 end
                    "start_enabled": false,
                    "end_enabled": true,
                    "start_emoji_id": CAP_START_FORBIDDEN,
                    "end_emoji_id": CAP_END,
                },
            },
        },
    })
}

fn controls_disabled() -> Value {
    json!({
        "external.configdump": {"enabled": true},
        "external.e2efull": {
            "enabled": true,
            "command_reactions": {
                REACT_CMD: {
                    // 总开关默认就是 false：其余字段全开也不该发
                    "enabled": false,
                    "start_enabled": true,
                    "end_enabled": true,
                    "start_emoji_id": START,
                    "end_emoji_id": END,
                },
            },
        },
    })
}

// ---------------------------------------------------------------------------
// K1
// ---------------------------------------------------------------------------

async fn body_enabled(rig: Rig) -> Result<()> {
    // 1) report 模式：探针 handler 内连报两次 effective（start 去重断言的主体）
    let m1 = rig.push_group(30001, "/full_react").await?;
    rig.wait_reply("full|react|report").await?;
    let start_at = rig.wait_emoji(m1, START).await?;
    let end_at = rig.wait_emoji(m1, END).await?;
    anyhow::ensure!(
        start_at < end_at,
        "start 表情（IM 记录序号 {start_at}）没有早于 end 表情（{end_at}）：生命周期顺序反了"
    );
    anyhow::ensure!(
        rig.count_emoji(m1, START) == 1,
        "重复上报 effective 后 start 表情发了 {} 次（应为 1）",
        rig.count_emoji(m1, START)
    );
    // 证明「去重」这条断言不是空转：start 早于 handler 自己的回显，说明它是
    // **进度上报**（report_command_effective）触发的那条路径发出的；若上报 RPC
    // 没送到宿主，start 只能等收尾补发、必然晚于回显，这里就会红。
    //
    // 比较的是**序号**不是时间戳：start_at 与 reply1 都取自同一条 IM 调用记录
    // （append-only Vec）的下标，代表 FakeIM 收帧顺序，没有跨线程比毫秒的问题。
    // 详见 rig::EmojiCall::index 的注释。
    let reply1 = rig
        .reply_index("full|react|report")
        .context("IM 记录里找不到 m1 的回显")?;
    anyhow::ensure!(
        start_at < reply1,
        "start 表情（序号 {start_at}）没有早于 handler 回显（{reply1}）：\
         它不是进度上报触发的，说明 report_command_effective 未送达宿主，\
         「重复上报只发一次」的断言将失去意义"
    );

    // 2) silent 模式：插件完全不报进度，只靠 handled=true 收尾
    //    宿主必须在结束时补发一次 start（且只补一次）+ 一次 end
    let m2 = rig.push_group(30002, "/full_react silent").await?;
    rig.wait_reply("full|react|silent").await?;
    let start2 = rig.wait_emoji(m2, START).await?;
    let end2 = rig.wait_emoji(m2, END).await?;
    anyhow::ensure!(
        start2 < end2,
        "silent 模式下补发的 start（{start2}）没有早于 end（{end2}）"
    );
    // 与 m1 相反的时序：没有任何进度上报，start 只能来自宿主侧收尾补发
    let reply2 = rig
        .reply_index("full|react|silent")
        .context("IM 记录里找不到 m2 的回显")?;
    anyhow::ensure!(
        reply2 < start2,
        "silent 模式的 start（{start2}）没有晚于回显（{reply2}）：\
         宿主收尾补发路径（只置 handled=true 的命令）未被覆盖"
    );

    // 3) start_enabled=false 的命令：只该有 end
    let m3 = rig.push_group(30003, "/full_cap").await?;
    rig.wait_reply("full|cap|ok|").await?;
    rig.wait_emoji(m3, CAP_END).await?;

    // 4) 没有表情配置的命令（cmd.full.native）：一个都不发。
    //    它的回显同时是「宿主已处理到这里」的屏障。
    let m4 = rig
        .push_group(
            30004,
            r#"/full_native native:onebot.get_login_info 0 {"probe":"no_reaction_cmd"}"#,
        )
        .await?;
    rig.wait_reply("full|native|").await?;

    // 5) 非命令消息（不匹配任何命令）
    let m5 = rig.push_group(30005, "随便聊聊 不是命令").await?;

    // 6) 第二条开启表情的命令：证明表情是**逐命令**追踪的，
    //    而不是全局一次性闩锁（前一条发过之后，后一条照样要发）
    let m6 = rig.push_group(30006, "/full_react 第二条").await?;
    let start6 = rig.wait_emoji(m6, START).await?;
    rig.wait_reply("full|react|第二条").await?;
    rig.wait_emoji(m6, END).await?;
    let reply6 = rig
        .reply_index("full|react|第二条")
        .context("IM 记录里找不到 m6 的回显")?;
    anyhow::ensure!(
        start6 < reply6,
        "第二条命令的 start（{start6}）没有早于它的回显（{reply6}）：\
         表情追踪疑似退化成了全局一次性闩锁"
    );

    // 7) 事件不带 message_id、只带 real_seq：宿主必须退用 real_seq 当表情目标。
    //    `extract_message_id` 的这条兜底分支决定「某些只给 real_seq 的 IM」到底
    //    发不发得出表情——不覆盖就等于没验过那半边生产部署。
    let seq7: i64 = 778001;
    let mut e7 = crate::fake_im::ev::group_message_with_seq(
        rig::SELF_ID,
        rig::GROUP,
        30007,
        "/full_react realseq",
        seq7,
    );
    e7["message_id"] = Value::Null;
    rig.link.push(e7).await?;
    rig.wait_reply("full|react|realseq").await?;
    let start7 = rig.wait_emoji(seq7, START).await?;
    let end7 = rig.wait_emoji(seq7, END).await?;
    anyhow::ensure!(
        start7 < end7,
        "real_seq 兜底下 start（{start7}）没有早于 end（{end7}）"
    );

    // 屏障齐了：七条消息都已处理完毕，此刻才谈「没出现的不会再冒出来」
    rig.settle().await;

    // --- 逐条精确计数 ---
    let expect = |mid: i64, emoji: &str, want: usize, what: &str| -> Result<()> {
        let got = rig.count_emoji(mid, emoji);
        anyhow::ensure!(
            got == want,
            "{what}：message_id={mid} 上的 {emoji} 发了 {got} 次（应为 {want}）"
        );
        Ok(())
    };
    expect(m1, START, 1, "report 模式 start 去重")?;
    expect(m1, END, 1, "report 模式 end")?;
    expect(m2, START, 1, "silent 模式宿主补发 start")?;
    expect(m2, END, 1, "silent 模式 end")?;
    expect(m3, CAP_END, 1, "start_enabled=false 的 end")?;
    expect(
        m3,
        CAP_START_FORBIDDEN,
        0,
        "start_enabled=false 不该发 start",
    )?;
    expect(m4, START, 0, "未配置表情的命令不该发 start")?;
    expect(m4, END, 0, "未配置表情的命令不该发 end")?;
    expect(m5, START, 0, "非命令消息不该发表情")?;
    expect(m5, END, 0, "非命令消息不该发表情")?;
    expect(m6, START, 1, "第二条命令的 start 仍要发（非一次性闩锁）")?;
    expect(m6, END, 1, "第二条命令的 end 仍要发")?;
    expect(seq7, START, 1, "事件只有 real_seq 时应退用它发 start")?;
    expect(seq7, END, 1, "事件只有 real_seq 时 end 也要发")?;

    // --- 全局面：总数与参数正确性 ---
    let all = rig.emoji_calls();
    // 留一行可审计的实测证据（--nocapture 下能直接看到宿主发了哪些表情）
    eprintln!(
        "[K1] IM 侧 set_msg_emoji_like 记录（共 {} 条）：",
        all.len()
    );
    for c in &all {
        eprintln!(
            "[K1]   #{} emoji_id={} message_id={} set={}",
            c.index, c.emoji_id, c.message_id, c.set
        );
    }
    anyhow::ensure!(
        all.len() == 9,
        "表情调用总数 {} 条（预期 9：四条 react 各 start+end，cap 只 end）：{all:?}",
        all.len()
    );
    for c in &all {
        anyhow::ensure!(
            c.set == json!(true),
            "表情调用 {} 的 set 字段应为 true，实际 {:?}",
            c.emoji_id,
            c.set
        );
        // 兜底生效的另一半证据：绝不该出现 message_id 为 null 的表情调用
        //（那意味着宿主把无效 id 直接发给了 IM）
        anyhow::ensure!(
            c.message_id != Value::Null,
            "发出了 message_id=null 的表情调用（应被 message_id_is_invalid 拦下）：{c:?}"
        );
    }
    for mid in [m1, m2, m6, seq7] {
        let s: Vec<usize> = all
            .iter()
            .filter(|c| c.message_id == json!(mid) && c.emoji_id == START)
            .map(|c| c.index)
            .collect();
        let e: Vec<usize> = all
            .iter()
            .filter(|c| c.message_id == json!(mid) && c.emoji_id == END)
            .map(|c| c.index)
            .collect();
        anyhow::ensure!(
            s.len() == 1 && e.len() == 1 && s[0] < e[0],
            "message_id={mid} 的表情顺序/次数异常：start={s:?} end={e:?}"
        );
    }
    // 表情只落在被配置过的那条命令的消息上（message_id 绑定正确性的反面检查：
    // m4/m5 上没有任何表情，已在上面按 id 计数为 0 覆盖）

    Ok(())
}

// ---------------------------------------------------------------------------
// K2
// ---------------------------------------------------------------------------

async fn body_disabled(rig: Rig) -> Result<()> {
    let mid = rig.push_group(30011, "/full_react").await?;
    // 命令本身必须照常执行——否则「没发表情」只是因为什么都没发生
    let reply = rig.wait_reply("full|react|report").await?;
    anyhow::ensure!(
        reply.contains("full|react|report"),
        "总开关关闭时命令未执行，回显异常：{reply}"
    );
    rig.settle().await;

    let all = rig.emoji_calls();
    anyhow::ensure!(
        all.is_empty(),
        "总开关 enabled=false 仍发了 {} 个表情（应 0）：{all:?}",
        all.len()
    );
    anyhow::ensure!(
        rig.count_emoji(mid, START) == 0 && rig.count_emoji(mid, END) == 0,
        "enabled=false 时 message_id={mid} 上出现了表情"
    );

    // 交叉验证：IM 确实收到了调用（排除「IM 侧一片空白」造成的假通过）
    anyhow::ensure!(
        rig.saw_action("send_group_msg"),
        "IM 侧没有任何 send_group_msg 记录，场景失去观测意义"
    );
    Ok(())
}
