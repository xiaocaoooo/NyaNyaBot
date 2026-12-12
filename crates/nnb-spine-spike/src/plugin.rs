//! Spike plugin implementation.
//!
//! 这份实现是 `crates/nyanyabot-plugin-echo/src/main.rs` 的**等价替身**，不是复制：
//! 它同样持有 `Arc<RwLock<Option<HostClient>>>`（tokio）+ `parking_lot::RwLock<Config>`，
//! 同样在 `handle()` 里逐次 `regex::Regex::new()`（echo `main.rs:150-155` 就是这么写的），
//! 同样在有 host 槽时走 `report_command_effective` + `call_onebot` 往返。
//!
//! 之所以要自己写一份：6 个插件 crate 都是 **bin-only**（`[[bin]]`，无 `[lib]`），
//! 外部 crate 无法链接它们的插件类型。本文件的存在就是「不改 `nyanyabot-proto`、
//! 不改任何插件 `src/main.rs`」这条硬约束的代价，见报告 §2.1。
//!
//! 额外能力（仅 spike 需要，生产插件没有）：
//! - `panic_on`：`handle()` 命中指定 `trace_id` 时 `panic!`，用于 U3 故障隔离实测。
//! - `lock`：panic 时**正持有哪一类写锁**，用于实测 §3.4 提到的「两类锁不中毒」。
//! - `status()`：返回一份 JSON 自检报告，把三类锁的可用性/中毒状态与
//!   `Pair { left, right }` 不变式（两个字段必须相等）从进程外读出来。

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use nyanyabot_proto::{
    CommandListener, CommandMatch, ConfigSpec, Descriptor, EventListener, ExportSpec, HandleResult,
    HostClient, Plugin, StructuredError,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::RwLock;

/// panic 消息里的固定标记，便于在日志/报告里 grep 出「这条 panic 是注入的」。
pub const PANIC_TAG: &str = "NNB-SPIKE-PANIC";

#[derive(Debug, Clone, Deserialize)]
struct SpikeConfig {
    #[serde(default = "default_prefix")]
    prefix: String,
}

fn default_prefix() -> String {
    String::new()
}

impl Default for SpikeConfig {
    fn default() -> Self {
        Self {
            prefix: default_prefix(),
        }
    }
}

/// 不变式：`left == right`。panic 若发生在两次写入之间且当时持有写锁，
/// 事后就能观察到 `left != right` 的半更新状态。
#[derive(Debug, Default, Clone, Copy)]
struct Pair {
    left: u64,
    right: u64,
}

impl Pair {
    fn consistent(&self) -> bool {
        self.left == self.right
    }
}

/// 被注入 panic 时正持有的写锁种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockKind {
    None,
    Parking,
    Tokio,
    Std,
}

impl LockKind {
    pub fn parse(s: &str) -> Self {
        match s {
            "parking_lot" => Self::Parking,
            "tokio" => Self::Tokio,
            "std" => Self::Std,
            _ => Self::None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Parking => "parking_lot",
            Self::Tokio => "tokio",
            Self::Std => "std",
        }
    }
}

pub struct SpikePlugin {
    id: String,
    host: Arc<RwLock<Option<HostClient>>>,
    config: parking_lot::RwLock<SpikeConfig>,
    panic_on: Option<String>,
    lock: LockKind,
    /// 成功完成的 handle 次数。
    handles_ok: AtomicU64,
    /// 注入 panic 的次数（在 panic 之前自增，所以 panic 后仍能从 status 看到）。
    panics_raised: AtomicU64,
    /// 每成功处理一次就 +1，用作 Pair 的"版本号"，以便看出停在半更新。
    generation: AtomicU64,
    pl_pair: parking_lot::RwLock<Pair>,
    tk_pair: RwLock<Pair>,
    std_pair: std::sync::RwLock<Pair>,
}

impl SpikePlugin {
    pub fn new(id: impl Into<String>, host: Arc<RwLock<Option<HostClient>>>) -> Self {
        Self {
            id: id.into(),
            host,
            config: parking_lot::RwLock::new(SpikeConfig::default()),
            panic_on: None,
            lock: LockKind::None,
            handles_ok: AtomicU64::new(0),
            panics_raised: AtomicU64::new(0),
            generation: AtomicU64::new(0),
            pl_pair: parking_lot::RwLock::new(Pair::default()),
            tk_pair: RwLock::new(Pair::default()),
            std_pair: std::sync::RwLock::new(Pair::default()),
        }
    }

    pub fn with_panic(mut self, trace_id: Option<String>, lock: LockKind) -> Self {
        self.panic_on = trace_id;
        self.lock = lock;
        self
    }

    fn should_panic(&self, trace_id: &str) -> bool {
        self.panic_on.as_deref() == Some(trace_id)
    }

    /// 在**持有写锁期间**、两次写入之间 panic。
    ///
    /// `if self.panic_on.is_some()` 是运行时判断，因此第二次写入（`g.right = gen`）
    /// 在静态上是可达的 —— 否则编译器会把"panic 之后还有写入"这件事优化成死代码，
    /// 实测也就无从观察到半更新状态。
    async fn panic_while_holding(&self) -> ! {
        let round = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let msg =
            format!("{PANIC_TAG} plugin={} lock={} gen={round}", self.id, self.lock.as_str());
        match self.lock {
            LockKind::None => panic!("{msg}"),
            LockKind::Parking => {
                let mut guard = self.pl_pair.write();
                guard.left = round;
                if self.panic_on.is_some() {
                    panic!("{msg}");
                }
                guard.right = round;
            }
            LockKind::Tokio => {
                let mut guard = self.tk_pair.write().await;
                guard.left = round;
                if self.panic_on.is_some() {
                    panic!("{msg}");
                }
                guard.right = round;
            }
            LockKind::Std => {
                // 第一次 panic 前锁未中毒，`expect` 只在"重复注入"时才会自己炸，
                // 那本身就是答案的一部分（std 锁中毒后无法再用 unwrap 取得）。
                let mut guard = self
                    .std_pair
                    .write()
                    .unwrap_or_else(|p| p.into_inner());
                guard.left = round;
                if self.panic_on.is_some() {
                    // 不显式 drop：守卫在 unwind 期间才离开作用域，
                    // 这样「中毒」与「半更新」两件事同时发生，可分别观测。
                    panic!("{msg}");
                }
                guard.right = round;
            }
        }
        unreachable!("panic_while_holding 必须在持有守卫时 panic");
    }

    /// 三类锁的自检 + 不变式快照。用 `Status` RPC 从进程外读出。
    fn lock_report(&self) -> Value {
        // parking_lot：read() 不可能失败（无中毒概念）。能取到守卫本身就是结论。
        let pl = *self.pl_pair.read();
        // tokio：read().await 同样不可能失败。
        // 注意本函数是同步的，tokio 守卫只能在 async 上下文取；这里用 try_read 避免 async。
        let tk = self
            .tk_pair
            .try_read()
            .map(|g| *g)
            .ok();
        // std：Result，中毒时返回 Err —— 生产代码里 `write().unwrap()`（宿主
        // `process.rs:192` 的 begin_trace 正是这个形状）在这种状态下会直接 panic。
        let std_read = match self.std_pair.read() {
            Ok(g) => {
                let p = *g;
                drop(g);
                Ok(p)
            }
            Err(_) => Err("poisoned"),
        };
        let std_write = match self.std_pair.write() {
            Ok(_g) => "acquire-ok",
            Err(_) => "poisoned-err",
        };
        json!({
            "parking_lot": {
                "acquire": "ok",
                "pair": { "left": pl.left, "right": pl.right },
                "consistent": pl.consistent()
            },
            "tokio": {
                "acquire": if tk.is_some() { "ok" } else { "busy" },
                "pair": tk.map(|p| json!({ "left": p.left, "right": p.right })),
                "consistent": tk.map(|p| p.consistent())
            },
            "std": {
                "read": match std_read {
                    Ok(p) => json!({ "acquire": "ok", "left": p.left, "right": p.right,
                                     "consistent": p.consistent() }),
                    Err(w) => json!({ "acquire": w }),
                },
                "write_probe": std_write
            }
        })
    }
}

#[async_trait]
impl Plugin for SpikePlugin {
    async fn descriptor(&self) -> Result<Descriptor, StructuredError> {
        Ok(Descriptor {
            name: "Spike".into(),
            plugin_id: self.id.clone(),
            version: "0.0.0-spike".into(),
            author: "nnb-spine-spike".into(),
            description: "内存/故障隔离实测用插件替身".into(),
            config: Some(ConfigSpec {
                version: Some("1".into()),
                description: Some("Spike plugin config".into()),
                schema: Some(json!({
                    "type": "object",
                    "properties": {
                        "prefix": {"type": "string", "default": "", "description": "回复前缀"}
                    },
                    "additionalProperties": true
                })),
                default: Some(json!({"prefix": ""})),
            }),
            dependencies: vec![],
            exports: vec![ExportSpec {
                name: "spike.ping".into(),
                description: "returns pong".into(),
                params_schema: json!({"type": "object", "properties": {}}),
                result_schema: json!({"type": "object"}),
            }],
            commands: vec![
                CommandListener {
                    name: "spike".into(),
                    id: "spike.cmd".into(),
                    description: "echo back".into(),
                    pattern: r"^/spike\s+(.+)$".into(),
                    match_raw: false,
                    handler: "handle_spike".into(),
                },
                CommandListener {
                    name: "spike-status".into(),
                    id: "spike.status.cmd".into(),
                    description: "self status".into(),
                    pattern: r"^/spike-status(?:\s+(.*))?$".into(),
                    match_raw: false,
                    handler: "handle_spike_status".into(),
                },
            ],
            events: vec![EventListener {
                name: "spike-message".into(),
                id: "spike.event.message".into(),
                description: "message event probe".into(),
                event: "message".into(),
                handler: "handle_spike".into(),
            }],
            crons: vec![],
        })
    }

    async fn configure(&self, config: Value) -> Result<(), StructuredError> {
        let cfg: SpikeConfig = serde_json::from_value(config)
            .map_err(|e| StructuredError::invalid_params(e.to_string()))?;
        *self.config.write() = cfg;
        Ok(())
    }

    async fn invoke(
        &self,
        method: &str,
        params: Value,
        caller_plugin_id: &str,
    ) -> Result<Value, StructuredError> {
        if method != "spike.ping" {
            return Err(StructuredError::not_found(format!(
                "unknown method: {method}"
            )));
        }
        Ok(json!({
            "pong": true,
            "plugin_id": self.id,
            "caller": caller_plugin_id,
            "echo": params
        }))
    }

    async fn handle(
        &self,
        _listener_id: &str,
        event_raw: Value,
        match_data: Option<CommandMatch>,
        trace_id: &str,
    ) -> Result<HandleResult, StructuredError> {
        if self.should_panic(trace_id) {
            self.panics_raised.fetch_add(1, Ordering::SeqCst);
            self.panic_while_holding().await;
        }
        self.handles_ok.fetch_add(1, Ordering::SeqCst);

        // 以下路径刻意对齐 echo 的 handle：先从 match 取，再从 content 用
        // 每次重新编译的正则取（echo main.rs:150-155 就是 per-call Regex::new）。
        let mut text = match_data
            .as_ref()
            .map(|m| m.full.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_default();
        if text.is_empty()
            && let Some(content) = event_raw.get("content").and_then(|v| v.as_str())
            && let Ok(re) = regex::Regex::new(r"^/?spike\s+(.+)$")
            && let Some(caps) = re.captures(content)
            && let Some(g) = caps.get(1)
        {
            text = g.as_str().to_string();
        }
        if text.is_empty() {
            return Ok(HandleResult::ignored());
        }
        let prefix = self.config.read().prefix.clone();
        let reply = format!("{prefix}{text}");
        if let Some(mut host) = self.host.read().await.clone() {
            let _ = host.report_command_effective(trace_id).await;
            let msg_type = event_raw
                .get("message_type")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let (action, params) = if msg_type == "group" {
                (
                    "send_group_msg",
                    json!({"group_id": event_raw.get("group_id").cloned().unwrap_or(Value::Null),
                           "message": reply}),
                )
            } else {
                (
                    "send_private_msg",
                    json!({"user_id": event_raw.get("user_id").cloned().unwrap_or(Value::Null),
                           "message": reply}),
                )
            };
            let self_id = event_raw.get("self_id").and_then(|v| v.as_i64()).unwrap_or(0);
            let _ = host.call_onebot(action, &params, self_id, trace_id).await;
        }
        Ok(HandleResult::handled())
    }

    async fn status(&self) -> Result<String, StructuredError> {
        let report = json!({
            "plugin_id": self.id,
            "lock": self.lock.as_str(),
            "panic_on_configured": self.panic_on.is_some(),
            "handles_ok": self.handles_ok.load(Ordering::SeqCst),
            "panics_raised": self.panics_raised.load(Ordering::SeqCst),
            "generation": self.generation.load(Ordering::SeqCst),
            "locks": self.lock_report()
        });
        serde_json::to_string(&report).map_err(|e| StructuredError::internal(e.to_string()))
    }

    async fn shutdown(&self) -> Result<(), StructuredError> {
        Ok(())
    }
}
