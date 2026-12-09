//! 黑盒 E2E 编排器：Fake IM 模拟器 + 全家桶进程拉起 + 场景驱动断言。
//!
//! 设计目标：**像生产环境一样**跑完整链路，而不是局部组件拼装。
//!
//! ```text
//! 场景 A（宿主直连）：
//!   FakeIM(reverse ws) ══> nyanyabot(宿主进程) ──> echo 插件(真二进制)
//!        ^                                              │
//!        └────────────── 插件回显消息原路返回 ←──────────┘
//!
//! 场景 B（Connect 全链）：
//!   FakeIM ──> nyanyabot-connect(Noise 加密) ══> nyanyabot ──> 插件
//!   （宿主作为 WS server，Connect 作为受 Noise 保护的客户端桥）
//! ```
//!
//! 所有组件都是**真实编译的二进制**（`cargo build -p` 产物），编排器只负责：
//! 分配临时目录与端口 → 生成各组件配置 → spawn 进程 → 等健康 → 驱动场景 →
//! 断言可观察行为 → 全部退出（失败时 dump 各进程 stdout/stderr）。
//!
//! 与既有单组件 e2e 的区别：那些测试在进程内调用库函数；本文件连进程边界、
//! 配置文件落盘、真实 socket、子进程崩溃语义都按生产形态覆盖。

#![allow(dead_code)]

mod fake_im;
mod host;
mod rig;
mod scenario_concurrent_fanout;
mod scenario_connect;
mod scenario_edge;
mod scenario_event_routing;
mod scenario_events;
mod scenario_fault_isolation;
mod scenario_host_api;
mod scenario_host_call_surface;
mod scenario_lifecycle;
mod scenario_messages;
mod scenario_persist;
mod scenario_personas;
mod scenario_platform_ops;
mod scenario_plugin_ecosystem;
mod scenario_protocols;
mod scenario_reactions;
mod scenario_reversews;
mod scenario_transports;
mod scenario_webui_api;

pub use host::HostProc;

/// e2e 场景全局串行锁。每个场景要拉起真实宿主 + 插件子进程（生产形态），
/// 并行会互相抢端口探测与 CPU；用户已确认 CI 速度不敏感，稳定优先。
static E2E_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// 串行化执行一个场景（panic/Err 全路径都保证锁释放）。
pub async fn serial<F, T>(f: F) -> T
where
    F: std::future::Future<Output = T>,
{
    let _guard = E2E_SERIAL.lock().await;
    f.await
}

use std::net::{TcpListener as StdTcpListener, TcpStream};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

// ---------------------------------------------------------------------------
// 端口分配（测试间互不冲突；从随机基数起，避开常用端口）
// ---------------------------------------------------------------------------

static NEXT_PORT: AtomicU16 = AtomicU16::new(24000);

/// 请求一个空闲 TCP 端口（先 bind 再释放，避免用到已占用端口）。
pub fn alloc_port() -> u16 {
    loop {
        let port = NEXT_PORT.fetch_add(1, Ordering::SeqCst);
        if port >= 25000 {
            // 循环区间用尽，重头再来（连续 1000 个场景才会发生）
            NEXT_PORT.store(24000, Ordering::SeqCst);
        }
        if StdTcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
}

/// 等待本地端口可连接（组件就绪探针）。
pub async fn wait_port(port: u16, what: &str, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return Ok(());
        }
        if Instant::now() > deadline {
            bail!("等待 {what}（端口 {port}）就绪超时（{timeout:?}）");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

// ---------------------------------------------------------------------------
// 工作区（每个场景独立的沙盒目录）
// ---------------------------------------------------------------------------

pub struct Workspace {
    pub root: PathBuf,
    pub host_data: PathBuf,
    pub bin_dir: PathBuf,
}

impl Workspace {
    pub fn new(tag: &str) -> Result<Self> {
        let base = std::env::temp_dir().join(format!(
            "nyana-e2e-{}-{}-{}",
            tag,
            std::process::id(),
            chrono_like_ts()
        ));
        std::fs::create_dir_all(&base).with_context(|| format!("mkdir {}", base.display()))?;
        let host_data = base.join("host-data");
        std::fs::create_dir_all(&host_data)?;
        Ok(Self {
            root: base,
            host_data,
            bin_dir: workspace_target_dir(),
        })
    }

    pub fn write_json(&self, name: &str, body: &serde_json::Value) -> Result<PathBuf> {
        let p = self.root.join(name);
        std::fs::write(&p, serde_json::to_vec_pretty(body)?)?;
        Ok(p)
    }
}

fn chrono_like_ts() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// workspace 的 target/debug 目录（各二进制构建产物所在地）。
fn workspace_target_dir() -> PathBuf {
    // tests 的 CargoManifestDir = crates/nyanyabot/target 已经由 workspace 合并
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("target")
        .join("debug")
}

// ---------------------------------------------------------------------------
// 受管进程（统一 spawn / 停止 / 日志落盘）
// ---------------------------------------------------------------------------

pub struct ManagedProc {
    pub name: String,
    pub stdout_path: PathBuf,
    pub stderr_path: PathBuf,
    child: Option<Child>,
}

impl ManagedProc {
    /// spawn 一个进程，stdout/stderr 重定向到工作区日志文件（失败时 dump 用）。
    pub fn spawn(
        ws: &Workspace,
        name: &str,
        bin: &Path,
        args: &[&str],
        cwd: Option<&Path>,
        envs: &[(&str, &str)],
    ) -> Result<Self> {
        let stdout_path = ws.root.join(format!("{name}.stdout.log"));
        let stderr_path = ws.root.join(format!("{name}.stderr.log"));
        let out = std::fs::File::create(&stdout_path)?;
        let err = std::fs::File::create(&stderr_path)?;
        let mut cmd = Command::new(bin);
        cmd.args(args)
            .stdout(Stdio::from(out))
            .stderr(Stdio::from(err))
            // 每个受管进程自成一个进程组：`stop()` 才能用 `kill -9 -<pgid>`
            // 把它**拉起的子进程**（宿主的插件们）一起收掉。
            // 不加这行的后果（实测）：插件继承整轮 cargo test 的进程组，
            // `child.kill()` 只杀宿主，插件被 reparent 到 launchd 永久驻留——
            // 机器上积累过 1801 个孤儿插件 / 约 5GB RSS，跑一遍全套漏约 900MB。
            .process_group(0);
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let child = cmd
            .spawn()
            .with_context(|| format!("spawn {} ({})", name, bin.display()))?;
        Ok(Self {
            name: name.into(),
            stdout_path,
            stderr_path,
            child: Some(child),
        })
    }

    pub fn try_wait(&mut self) -> Result<Option<std::process::ExitStatus>> {
        Ok(self
            .child
            .as_mut()
            .context("process already taken")?
            .try_wait()?)
    }

    pub fn is_alive(&mut self) -> bool {
        matches!(self.try_wait(), Ok(None))
    }

    /// 温和停止（SIGTERM → 等待 → kill），测试结束时统一调用。
    ///
    /// 实际做的是**组杀**：`spawn` 给了子进程独立进程组，这里 `kill -9 -<pgid>`
    /// 一次带走「该进程 + 它拉起的全部后代」，宿主的插件不会再变成孤儿驻留。
    /// 再补杀一遍「宿主存活期间登记到的直接子进程」，防未来某版宿主自己 setsid
    /// 逃出组杀。
    pub async fn stop(&mut self) -> Result<()> {
        let Some(mut child) = self.child.take() else {
            return Ok(());
        };
        let pid = child.id();
        // 必须趁它还没死的时候采，否则 ppid 已变 1、无法归因
        let kids = child_pids(pid);
        kill_group(pid);
        for k in kids {
            kill_one(k);
        }
        let _ = child.kill();
        let _ = child.wait();
        Ok(())
    }

    /// 失败诊断：把日志尾部打进测试输出（开发者能看到，CI 日志里也有）。
    pub fn dump_tail(&self, lines: usize) {
        eprintln!("===== [{}] stdout 尾部 =====", self.name);
        dump_lines(&self.stdout_path, lines);
        eprintln!("===== [{}] stderr 尾部 =====", self.name);
        dump_lines(&self.stderr_path, lines);
    }
}

/// 杀整个进程组（`/bin/kill` 的负数 pid＝进程组）。组已空时 ESRCH，忽略即可。
/// 走外部命令而不是引 `libc` 依赖：测试夹具不值得为一次 kill 加编译依赖。
pub fn kill_group(pgid: u32) {
    let _ = Command::new("/bin/kill")
        .args(["-9", &format!("-{pgid}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// 杀单个进程（组杀的兜底补充）。已退出时报 ESRCH，忽略。
pub fn kill_one(pid: u32) {
    let _ = Command::new("/bin/kill")
        .args(["-9", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// 列出某父进程当前的直接子进程 pid（只读 `ps`）。
/// 只能在父进程**还活着**时调用，否则它们已被 reparent 到 launchd、无法归因。
pub fn child_pids(parent: u32) -> Vec<u32> {
    let Ok(out) = Command::new("ps").args(["-Ao", "pid=,ppid="]).output() else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut it = line.split_whitespace();
            let pid = it.next()?.parse::<u32>().ok()?;
            let ppid = it.next()?.parse::<u32>().ok()?;
            (ppid == parent).then_some(pid)
        })
        .collect()
}

fn dump_lines(path: &Path, want: usize) {
    use std::io::BufRead;
    if let Ok(f) = std::fs::File::open(path) {
        let buf: Vec<String> = std::io::BufReader::new(f)
            .lines()
            .map_while(Result::ok)
            .collect();
        let start = buf.len().saturating_sub(want);
        for line in &buf[start..] {
            eprintln!("{line}");
        }
    } else {
        eprintln!("（日志不存在：{}）", path.display());
    }
}

// ---------------------------------------------------------------------------
// 二进制构建（不存在则构建；存在则直接用，CI 缓存友好）
// ---------------------------------------------------------------------------

pub fn ensure_bin(name: &str) -> Result<PathBuf> {
    let bin = workspace_target_dir().join(name);
    if !bin.exists() {
        let status = Command::new(env!("CARGO"))
            .args(["build", "-p", name])
            .current_dir(workspace_root())
            .status()
            .context("cargo build")?;
        if !status.success() {
            bail!("构建 {name} 失败：{:?}", status.code());
        }
    }
    if !bin.exists() {
        // cargo build 成功但产物不在预期位置（如 target-dir 被覆盖）
        bail!(
            "二进制 {name} 构建成功但未出现在 {}",
            workspace_target_dir().display()
        );
    }
    Ok(bin)
}

/// 外部仓库的二进制（如 nyanyabot-connect 是独立仓库）：
/// 位置 = `CONNECT_DIR`（CI 由 workflow 提供）或宿主兄弟目录（本地布局）。
/// **每次都跑 cargo build**：外部仓库不在宿主 workspace，宿主构建不会带动它，
/// 旧二进制会静默跑旧逻辑（e2e 调试时踩过：日志修复不生效）。
pub fn ensure_external_bin(repo_dir: &str, bin_name: &str) -> Result<PathBuf> {
    let dir = std::env::var("CONNECT_DIR")
        .ok()
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace_root().parent().unwrap().join(repo_dir));
    anyhow::ensure!(
        dir.join("Cargo.toml").exists(),
        "外部仓库不存在：{}",
        dir.display()
    );
    // 用 --message-format=json 拿「真实产物路径」——cargo 可能因环境里的
    // CARGO_TARGET_DIR / workspaces 布局把产物放到别处，猜路径在 CI 上
    // 翻过车（构建成功但预期路径没有文件）。
    let out = Command::new(env!("CARGO"))
        .args(["build", "--bin", bin_name, "--message-format=json"])
        .current_dir(&dir)
        .output()
        .with_context(|| format!("cargo build in {}", dir.display()))?;
    if !out.status.success() {
        bail!(
            "构建 {bin_name} 失败（{}）：{}",
            dir.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    // JSON lines 里找 compiler-artifact 的 executable 字段
    let mut found: Option<PathBuf> = None;
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if v.get("reason").and_then(|r| r.as_str()) == Some("compiler-artifact")
            && v.get("target")
                .and_then(|t| t.get("name"))
                .and_then(|n| n.as_str())
                == Some(bin_name)
            && let Some(exe) = v.get("executable").and_then(|e| e.as_str())
        {
            found = Some(PathBuf::from(exe));
            break;
        }
    }
    let bin = found.unwrap_or_else(|| dir.join("target").join("debug").join(bin_name));
    anyhow::ensure!(bin.exists(), "二进制未出现在 {}", bin.display());
    Ok(bin)
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

// ---------------------------------------------------------------------------
// 公共等待工具
// ---------------------------------------------------------------------------

pub async fn eventually<T>(
    what: &str,
    timeout: Duration,
    interval: Duration,
    mut probe: impl FnMut() -> Option<T>,
) -> Result<T> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(v) = probe() {
            return Ok(v);
        }
        if Instant::now() > deadline {
            bail!("等待 {what} 超时（{timeout:?}）");
        }
        tokio::time::sleep(interval).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario_reverse_ws_full_chain() {
    if let Err(e) = serial(scenario_reversews::run()).await {
        eprintln!("\n[scenario_reverse_ws_full_chain] 失败：{e:#}");
        panic!("反向WS全链场景失败：{e:#}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario_forward_ws_full_chain() {
    if let Err(e) = serial(scenario_transports::forward_ws()).await {
        eprintln!("\n[scenario_forward_ws_full_chain] 失败：{e:#}");
        panic!("正向WS全链场景失败：{e:#}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario_http_api_webhook_full_chain() {
    if let Err(e) = serial(scenario_transports::http_api()).await {
        eprintln!("\n[scenario_http_api_webhook_full_chain] 失败：{e:#}");
        panic!("HTTP API+Webhook 全链场景失败：{e:#}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario_connect_noise_full_chain() {
    if let Err(e) = serial(scenario_connect::run()).await {
        eprintln!("\n[scenario_connect_noise_full_chain] 失败：{e:#}");
        panic!("Connect Noise 全链场景失败：{e:#}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario_lifecycle_wrong_token() {
    if let Err(e) = serial(scenario_lifecycle::wrong_token_rejected()).await {
        eprintln!("\n[scenario_lifecycle_wrong_token] 失败：{e:#}");
        panic!("错误token拒绝场景失败：{e:#}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario_lifecycle_reconnect() {
    if let Err(e) = serial(scenario_lifecycle::reconnect_after_drop()).await {
        eprintln!("\n[scenario_lifecycle_reconnect] 失败：{e:#}");
        panic!("断线重连场景失败：{e:#}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario_lifecycle_dual_bots() {
    if let Err(e) = serial(scenario_lifecycle::dual_bots()).await {
        eprintln!("\n[scenario_lifecycle_dual_bots] 失败：{e:#}");
        panic!("双bot共存场景失败：{e:#}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario_lifecycle_heartbeat_timeout() {
    if let Err(e) = serial(scenario_lifecycle::heartbeat_timeout()).await {
        eprintln!("\n[scenario_lifecycle_heartbeat_timeout] 失败：{e:#}");
        panic!("心跳超时断链场景失败：{e:#}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario_personas_five_platforms() {
    if let Err(e) = serial(scenario_personas::run()).await {
        eprintln!("\n[scenario_personas_five_platforms] 失败：{e:#}");
        panic!("5平台人格场景失败：{e:#}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario_message_shapes() {
    if let Err(e) = serial(scenario_messages::run()).await {
        eprintln!("\n[scenario_message_shapes] 失败：{e:#}");
        panic!("消息形态场景失败：{e:#}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario_persist_postgres() {
    if let Err(e) = serial(scenario_persist::persist_pg()).await {
        eprintln!("\n[scenario_persist_postgres] 失败：{e:#}");
        panic!("PG 落库场景失败：{e:#}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario_throughput_1000() {
    if let Err(e) = serial(scenario_persist::throughput_1000()).await {
        eprintln!("\n[scenario_throughput_1000] 失败：{e:#}");
        panic!("千条吞吐场景失败：{e:#}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario_plugin_ecosystem() {
    if let Err(e) = serial(scenario_plugin_ecosystem::run()).await {
        eprintln!("\n[scenario_plugin_ecosystem] 失败：{e:#}");
        panic!("插件生态场景组失败：{e:#}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario_plugin_cron() {
    if let Err(e) = serial(scenario_plugin_ecosystem::cron_registered()).await {
        eprintln!("\n[scenario_plugin_cron] 失败：{e:#}");
        panic!("cron 注册场景失败：{e:#}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario_webui_api() {
    if let Err(e) = serial(scenario_webui_api::run()).await {
        eprintln!("\n[scenario_webui_api] 失败：{e:#}");
        panic!("WebUI API 场景组失败：{e:#}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario_events_dispatch() {
    if let Err(e) = serial(scenario_events::run()).await {
        eprintln!("\n[scenario_events_dispatch] 失败：{e:#}");
        panic!("事件分发场景组失败：{e:#}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario_access_control() {
    if let Err(e) = serial(scenario_platform_ops::access_control()).await {
        eprintln!("\n[scenario_access_control] 失败：{e:#}");
        panic!("权限与覆盖场景失败：{e:#}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario_dual_persona() {
    if let Err(e) = serial(scenario_platform_ops::dual_persona()).await {
        eprintln!("\n[scenario_dual_persona] 失败：{e:#}");
        panic!("双bot人格场景失败：{e:#}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario_ops_resilience() {
    if let Err(e) = serial(scenario_platform_ops::ops_resilience()).await {
        eprintln!("\n[scenario_ops_resilience] 失败：{e:#}");
        panic!("运维韧性场景失败：{e:#}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario_milky_full_chain() {
    if let Err(e) = serial(scenario_protocols::milky_full_chain()).await {
        eprintln!("\n[scenario_milky_full_chain] 失败：{e:#}");
        panic!("Milky 协议全链场景失败：{e:#}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario_satori_full_chain() {
    if let Err(e) = serial(scenario_protocols::satori_full_chain()).await {
        eprintln!("\n[scenario_satori_full_chain] 失败：{e:#}");
        panic!("Satori 协议全链场景失败：{e:#}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario_long_message() {
    if let Err(e) = serial(scenario_edge::long_message()).await {
        eprintln!("\n[scenario_long_message] 失败：{e:#}");
        panic!("长消息边界场景失败：{e:#}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario_cold_start() {
    if let Err(e) = serial(scenario_edge::cold_start_message()).await {
        eprintln!("\n[scenario_cold_start] 失败：{e:#}");
        panic!("冷启动竞态场景失败：{e:#}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario_dedup() {
    if let Err(e) = serial(scenario_edge::dedup_same_seq()).await {
        eprintln!("\n[scenario_dedup] 失败：{e:#}");
        panic!("去重场景失败：{e:#}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario_stats_increment() {
    if let Err(e) = serial(scenario_edge::stats_increment()).await {
        eprintln!("\n[scenario_stats_increment] 失败：{e:#}");
        panic!("stats 递增场景失败：{e:#}");
    }
}

// ---------------------------------------------------------------------------
// K/L/M 组：命令表情、内建动作 get_capabilities、native: 逃生门
// （三个零覆盖缺口的补齐，夹具见 rig.rs）
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario_command_reactions() {
    if let Err(e) = serial(scenario_reactions::command_reactions()).await {
        eprintln!("\n[scenario_command_reactions] 失败：{e:#}");
        panic!("命令表情端到端场景失败：{e:#}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario_get_capabilities() {
    if let Err(e) = serial(scenario_host_api::get_capabilities()).await {
        eprintln!("\n[scenario_get_capabilities] 失败：{e:#}");
        panic!("get_capabilities 内建动作场景失败：{e:#}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario_native_escape() {
    if let Err(e) = serial(scenario_host_api::native_escape()).await {
        eprintln!("\n[scenario_native_escape] 失败：{e:#}");
        panic!("native: 逃生门场景失败：{e:#}");
    }
}

// ---------------------------------------------------------------------------
// Group N: upstream faults on an already-healthy adapter must degrade (and stay
// inside that adapter). See scenario_fault_isolation.rs.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario_satori_fault_isolated_from_onebot() {
    if let Err(e) = serial(scenario_fault_isolation::satori_fault_isolation()).await {
        eprintln!("\n[scenario_satori_fault_isolated_from_onebot] 失败：{e:#}");
        panic!("Satori 上游故障隔离场景失败：{e:#}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario_milky_upstream_fault_degrades() {
    if let Err(e) = serial(scenario_fault_isolation::milky_fault_degrades()).await {
        eprintln!("\n[scenario_milky_upstream_fault_degrades] 失败：{e:#}");
        panic!("Milky 上游故障退化场景失败：{e:#}");
    }
}

// ---------------------------------------------------------------------------
// Group P: host API call surface -- routing refusals and failure fidelity as
// one plugin actually sees them. See scenario_host_call_surface.rs.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario_host_call_errors_reach_plugin_verbatim() {
    let r = serial(scenario_host_call_surface::call_routing_errors()).await;
    if let Err(e) = r {
        eprintln!("\n[scenario_host_call_errors_reach_plugin_verbatim] 失败：{e:#}");
        panic!("宿主调用面错误语义场景失败：{e:#}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario_ambiguous_self_id_is_refused_not_guessed() {
    let r = serial(scenario_host_call_surface::ambiguous_self_id_refused()).await;
    if let Err(e) = r {
        eprintln!("\n[scenario_ambiguous_self_id_is_refused_not_guessed] 失败：{e:#}");
        panic!("歧义 self_id 必须被拒绝的场景失败：{e:#}");
    }
}

// ---------------------------------------------------------------------------
// Group Q: which inbound packets a plugin is allowed to see at all.
// See scenario_event_routing.rs.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario_inbound_event_routing_keys_and_self_id() {
    let r = serial(scenario_event_routing::event_routing()).await;
    if let Err(e) = r {
        eprintln!("\n[scenario_inbound_event_routing_keys_and_self_id] 失败：{e:#}");
        panic!("入站事件路由场景失败：{e:#}");
    }
}

// ---------------------------------------------------------------------------
// Group R: a burst of events in one group (completeness + per-message emoji
// bookkeeping + no starvation). See scenario_concurrent_fanout.rs.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario_concurrent_events_and_reaction_fanout() {
    let r = serial(scenario_concurrent_fanout::concurrent_fanout()).await;
    if let Err(e) = r {
        eprintln!("\n[scenario_concurrent_events_and_reaction_fanout] 失败：{e:#}");
        panic!("并发事件与表情场景失败：{e:#}");
    }
}
