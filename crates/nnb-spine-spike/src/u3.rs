//! U3 实验：同一进程内一个插件 panic，会不会带走其他插件。
//!
//! 这个子命令**自带客户端**（客户端在被测进程内不影响本项结论，因为这里量的是
//! 行为不是内存），一次跑完全部断言并打印可粘贴的原始记录。
//!
//! 覆盖三条问题（对应任务书 U3 的 a/b/c）：
//! - (a) panic 后其他插件是否仍可正常响应
//! - (b) 主进程是否存活
//! - (c) panic 发生在持有 `parking_lot::RwLock` / `tokio::sync::RwLock` /
//!       `std::sync::RwLock` 写锁期间时，后续请求能否再次取锁、是否读到半更新状态
//!
//! 另外附送两条：
//! - per-plugin `host` 槽与 `plugin_id` 是否互相污染（§2.2 的"关键正确性点"）
//! - panic 的爆炸半径到底停在哪一层（同连接 / 新连接 / 该插件的监听任务）

use std::time::Duration;

use nyanyabot_proto::{HostClient, generate_token};
use tokio::time::timeout;

use crate::client::{self, status_str};
use crate::fakehost::bind_fake_host;
use crate::plugin::LockKind;
use crate::{BoxError, serve_in_current_runtime};

const CALL_TIMEOUT: Duration = Duration::from_secs(5);

/// 所有远程调用都包一层超时：panic 之后如果某条连接被静默打死而客户端收不到
/// 错误，那本身就是结论，绝不能表现成本实验挂死。
macro_rules! attempt {
    ($e:expr) => {
        match timeout(CALL_TIMEOUT, $e).await {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(s)) => Err(format!("status={}", status_str(&s))),
            Err(_) => Err("TIMEOUT-5s".to_string()),
        }
    };
}

fn ok(label: &str, outcome: Result<(), String>) {
    match outcome {
        Ok(()) => println!("U3 {label} => OK"),
        Err(e) => println!("U3 {label} => FAIL {e}"),
    }
}

fn val<T: std::fmt::Debug>(label: &str, outcome: Result<T, String>) {
    match outcome {
        Ok(v) => println!("U3 {label} => OK {v:?}"),
        Err(e) => println!("U3 {label} => FAIL {e}"),
    }
}

/// `HostClient::get_stats` 返回 `Result<_, StructuredError>`（不是 `tonic::Status`），
/// 所以单独包一层，不复用 `attempt!`。
async fn stats(h: &mut HostClient) -> Result<(i64, i64), String> {
    match timeout(CALL_TIMEOUT, h.get_stats()).await {
        Ok(Ok(s)) => Ok((s.recv_count, s.sent_count)),
        Ok(Err(e)) => Err(format!("onebot_recv/sent: {e}")),
        Err(_) => Err("TIMEOUT-5s".to_string()),
    }
}

pub async fn run() -> Result<(), BoxError> {
    let started = std::time::Instant::now();
    println!(
        "U3 === panic isolation experiment start (pid={}) ===",
        std::process::id()
    );

    let host_addr = bind_fake_host().await?;
    let host_addr_s = host_addr.to_string();
    let host_token = generate_token();
    let mut hstats = HostClient::connect(&host_addr_s, &host_token).await?;

    // 6 个插件服务，全部在同一个进程、同一个 tokio runtime 内
    let a = serve_in_current_runtime(0, "spike.A".into(), Some("BOOM-A".into()), LockKind::None).await?;
    let b = serve_in_current_runtime(1, "spike.B".into(), None, LockKind::None).await?;
    let c = serve_in_current_runtime(2, "spike.C".into(), None, LockKind::None).await?;
    let lp = serve_in_current_runtime(3, "spike.LP".into(), Some("BOOM-LP".into()), LockKind::Parking).await?;
    let lt = serve_in_current_runtime(4, "spike.LT".into(), Some("BOOM-LT".into()), LockKind::Tokio).await?;
    let ls = serve_in_current_runtime(5, "spike.LS".into(), Some("BOOM-LS".into()), LockKind::Std).await?;
    println!("U3 served=6 plugins in ONE process: A(panic) B C LP(parking_lot) LT(tokio) LS(std)");

    let mut ca1 = client::connect(&a.addr.to_string(), &a.token).await?;
    let mut cb1 = client::connect(&b.addr.to_string(), &b.token).await?;
    let mut cc1 = client::connect(&c.addr.to_string(), &c.token).await?;

    // ── 0. 前置：三者都能正常 Describe / Handle ────────────────────────────
    println!("U3 -- step 0: baseline --");
    ok("0.Describe-A", attempt!(client::describe(&mut ca1)).map(|_| ()));
    ok("0.Describe-B", attempt!(client::describe(&mut cb1)).map(|_| ()));
    ok("0.Describe-C", attempt!(client::describe(&mut cc1)).map(|_| ()));
    val("0.Handle-B.pre", attempt!(client::handle(&mut cb1, 64, false, "b-pre")));

    // ── 1. host 槽隔离：只给 A 挂宿主 ─────────────────────────────────────
    println!("U3 -- step 1: per-plugin host slot isolation --");
    ok("1.AttachHost-A", attempt!(client::attach_host(&mut ca1, &host_addr_s, &host_token, "spike.A")));
    val("1.stats.after-attach-A", stats(&mut hstats).await);
    val("1.Handle-A.normal", attempt!(client::handle(&mut ca1, 64, false, "a-normal")));
    val("1.stats.after-Handle-A", stats(&mut hstats).await);
    println!("U3    expected: 上一步 onebot_recv/progress 各 +1（A 已挂宿主）");
    val("1.Handle-B.normal", attempt!(client::handle(&mut cb1, 64, false, "b-normal")));
    val("1.Handle-C.normal", attempt!(client::handle(&mut cc1, 64, false, "c-normal")));
    val("1.stats.after-Handle-B-and-C", stats(&mut hstats).await);
    println!("U3    expected: 与 after-Handle-A 完全相同 —— B/C 的 host 槽仍是 None，未被 A 污染");
    // 正向对照：B 的槽不是"永远不能用"，挂上之后就该产生自己的往返
    ok("1.AttachHost-B", attempt!(client::attach_host(&mut cb1, &host_addr_s, &host_token, "spike.B")));
    val("1.Handle-B.after-attach-B", attempt!(client::handle(&mut cb1, 64, false, "b-attached")));
    val("1.Handle-C.still-unattached", attempt!(client::handle(&mut cc1, 64, false, "c-still-none")));
    val("1.stats.after-attach-B", stats(&mut hstats).await);
    println!("U3    expected: 只 +1（来自 B 自己），证明 host 槽是 per-plugin 而非共享");

    // ── 2. 注入 panic：A 的 handle() 里 panic! ─────────────────────────────
    println!("U3 -- step 2: inject panic into A.handle() --");
    val("2.Handle-A.PANIC", attempt!(client::handle(&mut ca1, 64, false, "BOOM-A")));

    // ── 3. (a) 其他插件是否仍可响应 ───────────────────────────────────────
    println!("U3 -- step 3: (a) other plugins after the panic --");
    val("3.Handle-B.same-connection", attempt!(client::handle(&mut cb1, 64, false, "b-after")));
    val("3.Handle-C.same-connection", attempt!(client::handle(&mut cc1, 64, false, "c-after")));
    ok("3.Describe-B.same-connection", attempt!(client::describe(&mut cb1)).map(|_| ()));
    match client::connect(&b.addr.to_string(), &b.token).await {
        Ok(mut cb2) => val("3.Handle-B.NEW-connection", attempt!(client::handle(&mut cb2, 64, false, "b-after-new"))),
        Err(e) => println!("U3 3.Handle-B.NEW-connection => FAIL connect {e}"),
    }

    // ── 4. 爆炸半径：A 自己还剩什么 ───────────────────────────────────────
    println!("U3 -- step 4: blast radius inside A --");
    val("4.Handle-A.same-connection", attempt!(client::handle(&mut ca1, 64, false, "a-after-same")));
    match client::connect(&a.addr.to_string(), &a.token).await {
        Ok(mut ca2) => {
            ok("4.Describe-A.NEW-connection", attempt!(client::describe(&mut ca2)).map(|_| ()));
            val("4.Handle-A.NEW-connection", attempt!(client::handle(&mut ca2, 64, false, "a-after-new")));
        }
        Err(e) => println!("U4 4.*.NEW-connection => FAIL connect {e}"),
    }

    // ── 5. plugin_id 归因未被污染 ────────────────────────────────────────
    println!("U3 -- step 5: plugin_id attribution after the panic --");
    for (name, s) in [("A", &a), ("B", &b), ("C", &c)] {
        match client::connect(&s.addr.to_string(), &s.token).await {
            Ok(mut cl) => {
                let out = attempt!(client::describe_raw(&mut cl)).and_then(|bytes| {
                    let v: serde_json::Value =
                        serde_json::from_slice(&bytes).map_err(|e| format!("parse: {e}"))?;
                    Ok(v.get("plugin_id").and_then(|p| p.as_str()).unwrap_or("?").to_string())
                });
                val(&format!("5.Describe-{name}.plugin_id"), out);
            }
            Err(e) => println!("U3 5.Describe-{name} => FAIL connect {e}"),
        }
    }

    // ── 6. (c) 三类写锁在 panic 之后的行为 ───────────────────────────────
    println!("U3 -- step 6: (c) RwLock behaviour after a panic held across two writes --");
    println!("U3    invariant under test: Pair.left == Pair.right always; a panic between the two");
    println!("U3    writes (guard still held) must leave left=gen, right=gen-1 if it is observable.");
    for (label, s, boom) in [
        ("LP/parking_lot", &lp, "BOOM-LP"),
        ("LT/tokio", &lt, "BOOM-LT"),
        ("LS/std", &ls, "BOOM-LS"),
    ] {
        match client::connect(&s.addr.to_string(), &s.token).await {
            Ok(mut cl) => {
                val(&format!("6.{label}.PANIC"), attempt!(client::handle(&mut cl, 16, false, boom)));
                val(&format!("6.{label}.STATUS.after-panic"), attempt!(client::status(&mut cl)));
                val(
                    &format!("6.{label}.Handle.normal(re-acquire same lock)"),
                    attempt!(client::handle(&mut cl, 16, false, "after-lock-probe")),
                );
                // 第二次 panic：验证"不中毒"是可重复的，而不是一次性巧合
                val(&format!("6.{label}.PANIC(second)"), attempt!(client::handle(&mut cl, 16, false, boom)));
                val(&format!("6.{label}.STATUS.after-2nd-panic"), attempt!(client::status(&mut cl)));
            }
            Err(e) => println!("U3 6.{label} => FAIL connect {e}"),
        }
    }

    // ── 7. (b) 主进程存活 + 各插件计数 ───────────────────────────────────
    println!("U3 -- step 7: (b) process liveness and per-plugin counters --");
    for (name, s) in [("A", &a), ("B", &b), ("C", &c), ("LP", &lp), ("LT", &lt), ("LS", &ls)] {
        match client::connect(&s.addr.to_string(), &s.token).await {
            Ok(mut cl) => val(&format!("7.Status-{name}"), attempt!(client::status(&mut cl))),
            Err(e) => println!("U3 7.Status-{name} => FAIL connect {e}"),
        }
    }
    val("7.fake-host.stats", stats(&mut hstats).await);
    println!(
        "U3 PROCESS-ALIVE pid={} elapsed_ms={} -- 进程未因任一 panic 退出",
        std::process::id(),
        started.elapsed().as_millis()
    );
    println!("U3 === end ===");
    Ok(())
}
