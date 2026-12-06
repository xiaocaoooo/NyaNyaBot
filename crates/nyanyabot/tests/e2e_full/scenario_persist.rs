//! 落库与吞吐场景：生产数据面的大批量行为。
//!
//! 1. **Postgres 落库**：宿主配 chat_log → 推 N 条群消息 → 直查数据库断言行数
//!    （唯一键 group_id+real_seq，所以 seq 递增）。PG 不可达时**优雅跳过**
//!    （与 postgres_logs.rs 同语义；CI 有 Postgres service 时真跑）。
//! 2. **千条吞吐**：1000 条非命令消息连发（不触发插件回显，纯事件链压力）
//!    → 两面断言：宿主进程始终存活 + dispatch 层全部接收
//!    （数宿主日志的 "message received" 行——观测面即生产日志）。

use std::time::Duration;

use anyhow::{Context, bail};
use serde_json::json;

use crate::fake_im::ev;

/// PG 连接串：优先测试环境变量（CI workflow 注入），缺省本地默认。
fn pg_uri() -> String {
    std::env::var("NYANYABOT_TEST_DATABASE_URI")
        .ok()
        .unwrap_or_else(|| "postgres://amiabot:amiabot_password@127.0.0.1:5432/amiabot".into())
}

async fn pg_available(uri: &str) -> bool {
    sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(2))
        .connect(uri)
        .await
        .is_ok()
}

/// 去 ANSI 颜色码（tracing 的彩色输出会把字段与值用色码夹开，
/// 纯文本 contains("group_id=9528") 永远不成立——先剥色码再匹配）。
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            // 吃掉 ESC [ ... 终止符（字母）
            for c2 in chars.by_ref() {
                if c2.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// 1) Postgres 落库
// ---------------------------------------------------------------------------

pub async fn persist_pg() -> anyhow::Result<()> {
    let uri = pg_uri();
    if !pg_available(&uri).await {
        eprintln!("[scenario_persist] 本地 PG 不可达（{uri}）——落库场景跳过（CI 会真跑）");
        return Ok(());
    }

    let group_id = 9527i64; // 独立群号，避免脏数据干扰断言
    let n = 200usize;

    let ws_port = crate::alloc_port();
    let web_port = crate::alloc_port();
    let ws = crate::Workspace::new("persist")?;
    let data_dir = ws.root.join("data");
    std::fs::create_dir_all(&data_dir)?;
    let cfg = json!({
        "onebot": {"reverse_ws": {"listen_addr": format!("127.0.0.1:{ws_port}"), "access_token": "e2e-rev-token"}},
        "webui": {"listen_addr": format!("127.0.0.1:{web_port}"), "password": "e2e-pass"},
        "plugins": {},
        "plugin_controls": {"external.echo": {"enabled": true}, "external.configdump": {"enabled": true}},
        "chat_log": {
            "database_uri": uri,
            "queue": {"size": 500},
        },
    });
    std::fs::write(
        data_dir.join("config.json"),
        serde_json::to_vec_pretty(&cfg)?,
    )?;
    let plugins_dir = ws.root.join("plugins");
    std::fs::create_dir_all(&plugins_dir)?;
    for name in ["nyanyabot-plugin-echo", "nyanyabot-plugin-configdump"] {
        let bin = crate::ensure_bin(name)?;
        let link = plugins_dir.join(name);
        if !link.exists() {
            std::os::unix::fs::symlink(&bin, &link)?;
        }
    }
    // 独立数据库避免并发场景互踩：amiabot 库内用独立群号即可（唯一键含 group_id）
    let db_uri = uri.clone();

    let host_bin = crate::ensure_bin("nyanyabot")?;
    let mut host = crate::ManagedProc::spawn(
        &ws,
        "nyanyabot",
        &host_bin,
        &[],
        Some(&ws.root),
        &[("RUST_LOG", "nyanyabot=info")],
    )?;
    crate::wait_port(ws_port, "宿主反向WS端口", Duration::from_secs(30)).await?;

    let handle = crate::fake_im::ImHandle::for_reverse(10001);
    let url = format!("ws://127.0.0.1:{ws_port}/onebot/v11/ws?access_token=e2e-rev-token");
    let link = crate::fake_im::rev_ws_pump(&url, handle.clone()).await?;

    // 连接就绪稍等 dispatch 落定
    tokio::time::sleep(Duration::from_millis(400)).await;

    // 发 n 条纯文本（非命令）群消息，seq 递增
    for i in 0..n as i64 {
        link.push(ev::group_message_with_seq(
            10001,
            group_id,
            30001,
            &format!("persist msg {i}"),
            700_000 + i,
        ))
        .await?;
    }

    // 直查数据库：行数到达 n（带超时等待——chatlog 是异步入库）
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect(&db_uri)
        .await
        .context("测试进程连 PG")?;
    let row: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM group_message_logs WHERE group_id = $1")
        .bind(group_id)
        .fetch_one(&pool)
        .await
        .context("COUNT 查询")?;
    if row.0 < n as i64 {
        // 异步入库可能没写完——异步轮询等待（chatlog 是队列异步写盘）
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            let r: (i64,) =
                sqlx::query_as("SELECT COUNT(*) FROM group_message_logs WHERE group_id = $1")
                    .bind(group_id)
                    .fetch_one(&pool)
                    .await?;
            if r.0 >= n as i64 || std::time::Instant::now() > deadline {
                anyhow::ensure!(r.0 >= n as i64, "落库不足（30s 等待后）：{}/{n}", r.0);
                break;
            }
            tokio::time::sleep(Duration::from_millis(800)).await;
        }
    }

    // 抽查内容完整性：最后一条的 raw_message 正确
    let sample: Option<(String,)> = sqlx::query_as(
        "SELECT raw_message FROM group_message_logs WHERE group_id = $1 AND real_seq = $2",
    )
    .bind(group_id)
    // 事件 seq 是 700_000 + i（见上方连发循环）——绑定点曾错绑 i 本身，
    // 本地 PG 跳过时永远不会暴露（CI 真跑 PG 才现形）。
    .bind((700_000 + (n as i64 - 1)).to_string())
    .fetch_optional(&pool)
    .await?;
    anyhow::ensure!(
        sample.as_ref().map(|(m,)| m.as_str()) == Some(format!("persist msg {}", n - 1).as_str()),
        "末条内容不符：{sample:?}"
    );

    link.close().await;
    let _ = host.stop().await;
    Ok(())
}

// ---------------------------------------------------------------------------
// 2) 千条吞吐
// ---------------------------------------------------------------------------

pub async fn throughput_1000() -> anyhow::Result<()> {
    const N: usize = 1000;
    let group_id = 9528i64;

    let ws_port = crate::alloc_port();
    let web_port = crate::alloc_port();

    let mut host = crate::host::launch(ws_port, web_port, "e2e-rev-token", 10001)?;
    host.wait_ready().await.context("宿主就绪")?;

    let handle = crate::fake_im::ImHandle::for_reverse(10001);
    let url = format!("ws://127.0.0.1:{ws_port}/onebot/v11/ws?access_token=e2e-rev-token");
    let link = crate::fake_im::rev_ws_pump(&url, handle.clone()).await?;
    tokio::time::sleep(Duration::from_millis(400)).await;

    // 千条连发：纯文本（非命令），seq 递增（真实 IM 的连续消息形态）
    for i in 0..N as i64 {
        link.push(ev::group_message_with_seq(
            10001,
            group_id,
            30001,
            &format!("tp {i}"),
            800_000 + i,
        ))
        .await?;
    }

    // 断言 A：宿主全程存活（压不垮）
    tokio::time::sleep(Duration::from_millis(500)).await;
    anyhow::ensure!(host.proc.is_alive(), "千条并发后宿主死亡");

    // 断言 B：dispatch 全部接收——数宿主日志的 "message received" 行
    // （观测面 = 生产日志；该群号独立，只统计本场景的行）
    let log_path = host.proc.stdout_path.clone();
    let counted = crate::eventually(
        "千条消息全部到达 dispatch",
        Duration::from_secs(60),
        Duration::from_millis(1000),
        || {
            std::fs::read_to_string(&log_path).ok().and_then(|s| {
                let hits = s
                    .lines()
                    .filter(|l| {
                        let plain = strip_ansi(l);
                        plain.contains("message received") && plain.contains("group_id=9528")
                    })
                    .count();
                (hits >= N).then_some(hits)
            })
        },
    )
    .await;

    if counted.is_err() {
        // 打出实际收到多少，帮助定位丢失
        let got = std::fs::read_to_string(&log_path)
            .map(|s| {
                s.lines()
                    .filter(|l| {
                        let plain = strip_ansi(l);
                        plain.contains("message received") && plain.contains("group_id=9528")
                    })
                    .count()
            })
            .unwrap_or(0);
        bail!("千条吞吐丢消息：dispatch 只收到 {got}/{N}");
    }

    link.close().await;
    let _ = host.proc.stop().await;
    Ok(())
}
