//! nnb-spine-spike —— 「一插件一二进制」合并方案的实测 PoC（非生产实现）
//!
//! 目的只有一个：把 `design-single-plugin-binary-host.md` §1.5 里留空的
//! **U2（单进程 N 插件的内存曲线）** 与 **U3（一个插件 panic 是否带走其他插件）**
//! 变成可复现的实测数字。
//!
//! ## 形态声明（重要）
//! 本 spike 用的是 §2.2 档 3 / §2.4 所说的"半吊子"形态：**N 个插件服务在同一个进程、
//! 同一个 tokio runtime 里，但每个仍然各自 bind 一个 `127.0.0.1:0` 端口、
//! 各自一份 tonic `Server`**。它**不验证**单端口多路复用（§2.2 档 1）形态，
//! 因为 U2/U3 要回答的是「多插件共进程的成本与故障隔离」，与是否复用端口无关。
//!
//! ## 对生产码的零侵入
//! 只用 `nyanyabot-proto` 已导出的公开 API：`Plugin` / `PluginServerState` /
//! `PluginServiceServer` / `HostService(Server)` / `generate_token` / `Readiness` /
//! `run_plugin_with_host` / `HostClient` / `TokenInterceptor`。
//! 未修改 `../nyanyabot-proto/` 与任何 `crates/nyanyabot*/src/**`。
//!
//! ## 子命令
//! - `proc`   单插件一进程（走生产入口 `run_plugin_with_host`，作为 U2 的对照组）
//! - `host N` 单进程内起 N 个插件服务（U2 的测量组）
//! - `fakehost` 起一个最小 HostService（让 handle 走完整带内往返）
//! - `bench`  外部负载发生器
//! - `u3`     自包含的 panic 隔离实验
//! - `smoke`  自检：证明两类形态都能被真实 gRPC 客户端驱动

mod client;
mod fakehost;
mod plugin;
mod u3;

use std::sync::Arc;
use std::time::Duration;

use nyanyabot_proto::pb::{
    DescribeRequest, HandleRequest, StatusRequest, CommandMatch as PbCommandMatch,
};
use nyanyabot_proto::{
    HostClient, PluginServiceClient, PluginServiceServer, PluginServerState, Readiness,
    TokenInterceptor, generate_token, run_plugin_with_host,
};
use tokio::sync::RwLock;

use plugin::{LockKind, SpikePlugin};

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// 与 `run_plugin_with_host`（`plugin_runtime.rs:254-277`）逐行同构的胶水。
/// 只有两处差别，且都与被测性质无关：
/// 1. 不往 stdout 写 readiness（`host` 模式自己打印清单，避免冒充生产握手协议）；
/// 2. `serve_with_incoming` 放进 `tokio::spawn`，因此可以在同一个 runtime 上调用 N 次。
pub struct Served {
    pub index: usize,
    pub plugin_id: String,
    pub addr: std::net::SocketAddr,
    pub token: String,
}

pub async fn serve_in_current_runtime(
    index: usize,
    plugin_id: String,
    panic_on: Option<String>,
    lock: LockKind,
) -> Result<Served, BoxError> {
    let host = Arc::new(RwLock::new(None));
    let plugin = Arc::new(
        SpikePlugin::new(plugin_id.clone(), host.clone()).with_panic(panic_on.clone(), lock),
    );
    let token = generate_token();
    let state = PluginServerState::new_with_host(plugin, token.clone(), host);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
    tokio::spawn(async move {
        let _ = tonic::transport::Server::builder()
            .add_service(PluginServiceServer::new(state))
            .serve_with_incoming(incoming)
            .await;
    });
    Ok(Served {
        index,
        plugin_id,
        addr,
        token,
    })
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn has(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

fn num(args: &[String], name: &str, default: usize) -> usize {
    flag(args, name).and_then(|v| v.parse().ok()).unwrap_or(default)
}

fn init_tracing() {
    // 与 6 个生产插件的 main() 完全同构：EnvFilter + stderr writer。
    // 单进程形态下这是「N 份 registry 变 1 份」的那一项开销来源，必须留着。
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

fn runtime_note() {
    // 记录 worker 线程数：多进程形态是 N × workers，单进程是 1 × workers。
    eprintln!(
        "SPIKE runtime workers={} (num_cpus={})",
        tokio::runtime::Handle::current().metrics().num_workers(),
        std::thread::available_parallelism().map(|n| n.get()).unwrap_or(0)
    );
}

const USAGE: &str = "usage:
  nnb-spine-spike proc [--id ID] [--panic-on TRACE] [--lock none|parking_lot|tokio|std]
  nnb-spine-spike host N
  nnb-spine-spike fakehost
  nnb-spine-spike bench --manifest FILE [--calls N] [--payload BYTES] [--with-match]
                        [--hold SECS] [--host-addr ADDR --host-token TOK]
  nnb-spine-spike u3
  nnb-spine-spike smoke N
  nnb-spine-spike call --addr ADDR --token TOK --method describe|handle|status|attach
                       [--trace TID] [--payload BYTES] [--with-match]
";

#[tokio::main]
async fn main() -> Result<(), BoxError> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = args.first().map(String::as_str).unwrap_or("");
    // 无参数时 args.len()==0，`&args[1..]` 会直接 panic（第一次裸跑就撞上了）
    let rest: &[String] = if args.len() > 1 { &args[1..] } else { &[] };
    init_tracing();

    match mode {
        // ── 对照组：一个插件一个进程，入口与生产插件逐字相同 ─────────────────
        "proc" => {
            let id = flag(rest, "--id").unwrap_or_else(|| "spike.proc".to_string());
            let panic_on = flag(rest, "--panic-on");
            let lock = LockKind::parse(&flag(rest, "--lock").unwrap_or_default());
            let host = Arc::new(RwLock::new(None));
            let plugin = Arc::new(
                SpikePlugin::new(id.clone(), host.clone()).with_panic(panic_on.clone(), lock),
            );
            runtime_note();
            eprintln!("SPIKE proc id={id} lock={}", lock.as_str());
            // 生产入口：bind 127.0.0.1:0 → stdout 一行 readiness → serve
            run_plugin_with_host(plugin, host).await?;
            Ok(())
        }

        // ── 测量组：同一进程、同一 runtime 内 N 个插件服务 ──────────────────
        "host" => {
            let n = num(rest, "--count", args.get(1).and_then(|v| v.parse().ok()).unwrap_or(1));
            runtime_note();
            let mut served = Vec::with_capacity(n);
            for i in 0..n {
                let served_one =
                    serve_in_current_runtime(i, format!("spike.{i}"), None, LockKind::None).await?;
                served.push(served_one);
            }
            for s in &served {
                // 刻意不用生产的 Readiness 结构：本清单不是插件握手协议。
                let line = serde_json::json!({
                    "index": s.index,
                    "plugin_id": s.plugin_id,
                    "addr": s.addr.to_string(),
                    "token": s.token
                });
                println!("HOST-READY {line}");
            }
            println!("HOST-READY-ALL count={n}");
            // println! 走 Rust 标准库的 LineWriter，每行即刷新，外层脚本可以边读边等。
            let _ = tokio::signal::ctrl_c().await;
            Ok(())
        }

        "fakehost" => {
            let addr = fakehost::bind_fake_host().await?;
            let token = generate_token();
            let r = Readiness::new(addr.to_string(), token.clone());
            r.validate().map_err(|e| -> BoxError { e.into() })?;
            println!(
                "FAKE-HOST-READY {}",
                serde_json::json!({"addr": addr.to_string(), "token": token})
            );
            tokio::io::AsyncWriteExt::flush(&mut tokio::io::stdout())
                .await
                .ok();
            let _ = tokio::signal::ctrl_c().await;
            Ok(())
        }

        "bench" => {
            let manifest_path = flag(rest, "--manifest").ok_or("bench needs --manifest")?;
            let text = std::fs::read_to_string(&manifest_path)?;
            let targets = client::parse_manifest(&text);
            if targets.is_empty() {
                return Err("manifest has no targets".into());
            }
            let host = match (flag(rest, "--host-addr"), flag(rest, "--host-token")) {
                (Some(a), Some(t)) => Some((a, t)),
                _ => None,
            };
            client::bench_all(
                targets,
                num(rest, "--calls", 20),
                num(rest, "--payload", 0),
                has(rest, "--with-match"),
                Duration::from_secs(num(rest, "--hold", 0) as u64),
                host,
            )
            .await
        }

        // ── 单发调用：给外部脚本用来打指定 trace_id（对照组需要精确触发 panic）──
        "call" => {
            let addr = flag(rest, "--addr").ok_or("call needs --addr")?;
            let token = flag(rest, "--token").ok_or("call needs --token")?;
            let method = flag(rest, "--method").unwrap_or_else(|| "describe".to_string());
            let trace = flag(rest, "--trace").unwrap_or_else(|| "call".to_string());
            let mut c = client::connect(&addr, &token).await?;
            match method.as_str() {
                "describe" => {
                    let n = client::describe(&mut c).await.map_err(|e| e.to_string())?;
                    println!("CALL describe bytes={n}");
                }
                "status" => {
                    let s = client::status(&mut c).await.map_err(|e| e.to_string())?;
                    println!("CALL status {s}");
                }
                "attach" => {
                    let ha = flag(rest, "--host-addr").ok_or("attach needs --host-addr")?;
                    let ht = flag(rest, "--host-token").ok_or("attach needs --host-token")?;
                    client::attach_host(&mut c, &ha, &ht, &trace)
                        .await
                        .map_err(|e| e.to_string())?;
                    println!("CALL attach ok");
                }
                _ => {
                    let n = client::handle(
                        &mut c,
                        num(rest, "--payload", 32),
                        has(rest, "--with-match"),
                        &trace,
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                    println!("CALL handle result_bytes={n}");
                }
            }
            println!("CALL OK method={method} trace={trace}");
            Ok(())
        }

        "u3" => u3::run().await,

        // ── 自检：两类形态都能被真实 gRPC 客户端驱动，才谈得上数据有效 ────────
        "smoke" => {
            let n = num(rest, "--count", args.get(1).and_then(|v| v.parse().ok()).unwrap_or(3));
            let host_addr = fakehost::bind_fake_host().await?;
            let host_token = generate_token();
            let mut served = Vec::new();
            for i in 0..n {
                served.push(serve_in_current_runtime(i, format!("spike.{i}"), None, LockKind::None).await?);
            }
            for s in &served {
                let mut c = PluginServiceClient::with_interceptor(
                    tonic::transport::Channel::from_shared(format!("http://{}", s.addr))?
                        .connect()
                        .await?,
                    TokenInterceptor::new(s.token.clone()),
                );
                let d = c.describe(DescribeRequest {}).await?.into_inner();
                let desc: serde_json::Value = serde_json::from_slice(&d.descriptor_json)?;
                // 鉴权探针：用错误的插件 token 打同一个服务，必须被 `require_token` 拒掉。
                // 这条证明 spike 的服务端和生产插件走的是同一个鉴权实现。
                let auth_probe = {
                    let mut wrong = PluginServiceClient::with_interceptor(
                        tonic::transport::Channel::from_shared(format!("http://{}", s.addr))?
                            .connect()
                            .await?,
                        TokenInterceptor::new("0".repeat(64)),
                    );
                    match wrong.describe(DescribeRequest {}).await {
                        Ok(_) => "ACCEPTED-BAD-TOKEN".to_string(),
                        Err(e) => format!("{:?}", e.code()),
                    }
                };
                client::attach_host(&mut c, &host_addr.to_string(), &host_token, &s.plugin_id)
                    .await
                    .map_err(|e| -> BoxError { format!("attach_host: {}", e).into() })?;
                let h = c
                    .handle(HandleRequest {
                        listener_id: "spike.cmd".into(),
                        event_raw_json: serde_json::to_vec(&serde_json::json!({
                            "message_type": "private", "user_id": 1, "self_id": 2,
                            "content": "/spike hello"
                        }))?,
                        r#match: Some(PbCommandMatch { full: "/spike hello".into(), groups: vec![] }),
                        trace_id: "smoke".into(),
                    })
                    .await?
                    .into_inner();
                let st = c.status(StatusRequest {}).await?.into_inner().status;
                println!(
                    "SMOKE plugin={} describe_bytes={} plugin_id_in_desc={} auth_probe={} handle_result={} status_len={}",
                    s.plugin_id,
                    d.descriptor_json.len(),
                    desc.get("plugin_id").and_then(|v| v.as_str()).unwrap_or("?"),
                    auth_probe,
                    String::from_utf8_lossy(&h.result_json),
                    st.len()
                );
            }
            let mut hc = HostClient::connect(&host_addr.to_string(), &host_token).await?;
            let stats = hc.get_stats().await?;
            println!(
                "SMOKE fake-host onebot_recv={} progress_recv={}",
                stats.recv_count, stats.sent_count
            );
            println!("SMOKE OK");
            Ok(())
        }

        other => {
            eprintln!("unknown mode: {other:?}\n{USAGE}");
            Err("bad usage".into())
        }
    }
}
