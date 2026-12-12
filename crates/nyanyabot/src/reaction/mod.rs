//! Per-command message emoji reactions via NapCat `set_msg_emoji_like`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tracing::warn;

use crate::config::{CommandReactionConfig, Store};
use crate::pluginhost::host_service::CallOneBotFn;

#[derive(Debug, Clone)]
pub struct CommandReactionContext {
    pub plugin_id: String,
    pub listener_id: String,
    pub self_id: i64,
    pub message_id: Value,
    pub effective: bool,
    pub start_sent: bool,
}

#[derive(Clone, Default)]
pub struct CommandReactionTracker {
    inner: Arc<Mutex<HashMap<String, CommandReactionContext>>>,
}

impl CommandReactionTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn begin(&self, trace_id: &str, ctx: CommandReactionContext) {
        if trace_id.trim().is_empty() {
            return;
        }
        self.inner
            .lock()
            .expect("reaction lock")
            .insert(trace_id.to_string(), ctx);
    }

    pub fn mark_effective(&self, trace_id: &str) -> bool {
        let mut map = self.inner.lock().expect("reaction lock");
        if let Some(ctx) = map.get_mut(trace_id) {
            ctx.effective = true;
            return true;
        }
        false
    }

    /// Mark effective only when the in-flight context belongs to `plugin_id`.
    pub fn mark_effective_for_plugin(&self, trace_id: &str, plugin_id: &str) -> bool {
        let mut map = self.inner.lock().expect("reaction lock");
        let Some(ctx) = map.get_mut(trace_id) else {
            return false;
        };
        if ctx.plugin_id != plugin_id {
            return false;
        }
        ctx.effective = true;
        true
    }

    pub fn take(&self, trace_id: &str) -> Option<CommandReactionContext> {
        self.inner.lock().expect("reaction lock").remove(trace_id)
    }

    pub fn with_mut<R>(
        &self,
        trace_id: &str,
        f: impl FnOnce(&mut CommandReactionContext) -> R,
    ) -> Option<R> {
        let mut map = self.inner.lock().expect("reaction lock");
        map.get_mut(trace_id).map(f)
    }

    /// Claim start slot if effective and not yet sent. Returns snapshot to send, or None.
    pub fn claim_start_send(&self, trace_id: &str) -> Option<CommandReactionContext> {
        let mut map = self.inner.lock().expect("reaction lock");
        let ctx = map.get_mut(trace_id)?;
        if !ctx.effective || ctx.start_sent {
            return None;
        }
        // Optimistic claim to avoid concurrent double-send.
        ctx.start_sent = true;
        Some(ctx.clone())
    }

    pub fn clear_start_sent(&self, trace_id: &str) {
        let _ = self.with_mut(trace_id, |ctx| {
            ctx.start_sent = false;
        });
    }
}

pub fn reaction_config(
    store: &Store,
    plugin_id: &str,
    listener_id: &str,
) -> Option<CommandReactionConfig> {
    let cfg = store.get();
    cfg.plugin_controls
        .get(plugin_id)
        .and_then(|c| c.command_reactions.get(listener_id))
        .cloned()
        .filter(|c| c.enabled)
}

pub async fn maybe_send_start(
    call_onebot: &CallOneBotFn,
    store: &Store,
    tracker: &CommandReactionTracker,
    trace_id: &str,
) {
    let Some(snapshot) = tracker.with_mut(trace_id, |ctx| ctx.clone()) else {
        return;
    };
    if !snapshot.effective || snapshot.start_sent {
        return;
    }
    let Some(rcfg) = reaction_config(store, &snapshot.plugin_id, &snapshot.listener_id) else {
        return;
    };
    if !rcfg.start_enabled || rcfg.start_emoji_id.trim().is_empty() {
        return;
    }
    // Re-check and claim under lock.
    let Some(claimed) = tracker.claim_start_send(trace_id) else {
        return;
    };
    let ok = send_emoji_like(
        call_onebot,
        claimed.self_id,
        &claimed.message_id,
        rcfg.start_emoji_id.trim(),
        trace_id,
    )
    .await;
    if !ok {
        tracker.clear_start_sent(trace_id);
    }
}

pub async fn finish_reactions(
    call_onebot: &CallOneBotFn,
    store: &Store,
    tracker: &CommandReactionTracker,
    trace_id: &str,
    handled_flag: bool,
) {
    let Some(mut ctx) = tracker.take(trace_id) else {
        return;
    };
    if handled_flag {
        ctx.effective = true;
    }
    // Premature mark alone (no successful start, final ignored) must not react.
    if !handled_flag && !ctx.start_sent {
        return;
    }
    let Some(rcfg) = reaction_config(store, &ctx.plugin_id, &ctx.listener_id) else {
        return;
    };

    // Ensure start was attempted if enabled (plugins that only set handled=true at end).
    if handled_flag
        && rcfg.start_enabled
        && !rcfg.start_emoji_id.trim().is_empty()
        && !ctx.start_sent
    {
        let ok = send_emoji_like(
            call_onebot,
            ctx.self_id,
            &ctx.message_id,
            rcfg.start_emoji_id.trim(),
            trace_id,
        )
        .await;
        if ok {
            ctx.start_sent = true;
        }
    }

    if rcfg.end_enabled && !rcfg.end_emoji_id.trim().is_empty() {
        // End when we actually started, or when handle completed successfully.
        if ctx.start_sent || handled_flag {
            let _ = send_emoji_like(
                call_onebot,
                ctx.self_id,
                &ctx.message_id,
                rcfg.end_emoji_id.trim(),
                trace_id,
            )
            .await;
        }
    }
}

fn message_id_is_invalid(message_id: &Value) -> bool {
    match message_id {
        Value::Null => true,
        Value::String(s) => s.trim().is_empty() || s.trim() == "0",
        Value::Number(n) => n.as_i64() == Some(0) || n.as_u64() == Some(0),
        _ => false,
    }
}

/// OneBot success: retcode == 0 or status == "ok" (case-insensitive).
pub fn onebot_action_ok(retcode: i64, status: &str) -> bool {
    retcode == 0 || status.eq_ignore_ascii_case("ok")
}

async fn send_emoji_like(
    call_onebot: &CallOneBotFn,
    self_id: i64,
    message_id: &Value,
    emoji_id: &str,
    trace_id: &str,
) -> bool {
    if message_id_is_invalid(message_id) {
        warn!(trace_id = %trace_id, "skip set_msg_emoji_like: empty message_id");
        return false;
    }
    let params = json!({
        "message_id": message_id,
        "emoji_id": emoji_id,
        "set": true,
    });
    // Empty trace_id: host-driven side effect must not inflate plugin_sent stats.
    match (call_onebot)(
        "set_msg_emoji_like".to_string(),
        params,
        self_id,
        String::new(),
    )
    .await
    {
        Ok(resp) => {
            if !onebot_action_ok(resp.retcode, &resp.status) {
                warn!(
                    trace_id = %trace_id,
                    retcode = resp.retcode,
                    status = %resp.status,
                    msg = %resp.msg,
                    "set_msg_emoji_like failed"
                );
                return false;
            }
            true
        }
        Err(err) => {
            warn!(trace_id = %trace_id, error = %err, "set_msg_emoji_like error");
            false
        }
    }
}

/// Extract OneBot message id for emoji like (prefer message_id, else real_seq).
pub fn extract_message_id(event: &Value) -> Value {
    if let Some(v) = event.get("message_id") {
        if let Some(n) = v.as_i64() {
            if n == 0 {
                // fall through to real_seq
            } else {
                return json!(n);
            }
        } else if let Some(n) = v.as_u64() {
            if n == 0 {
                // fall through
            } else {
                return json!(n);
            }
        } else if let Some(s) = v.as_str() {
            let s = s.trim();
            if !s.is_empty() && s != "0" {
                if let Ok(n) = s.parse::<i64>() {
                    if n != 0 {
                        return json!(n);
                    }
                } else {
                    return json!(s);
                }
            }
        }
    }
    match event.get("real_seq") {
        Some(Value::String(s)) => {
            let s = s.trim();
            if s.is_empty() || s == "0" {
                Value::Null
            } else if let Ok(n) = s.parse::<i64>() {
                if n == 0 { Value::Null } else { json!(n) }
            } else {
                json!(s)
            }
        }
        Some(Value::Number(n)) => {
            if n.as_i64() == Some(0) || n.as_u64() == Some(0) {
                Value::Null
            } else {
                Value::Number(n.clone())
            }
        }
        _ => Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::onebot::ob11::ApiResponse;
    use serde_json::json;

    #[test]
    fn extract_prefers_message_id() {
        let ev = json!({"message_id": 42, "real_seq": "99"});
        assert_eq!(extract_message_id(&ev), json!(42));
        let ev = json!({"real_seq": "99"});
        assert_eq!(extract_message_id(&ev), json!(99));
        let ev = json!({"message_id": 0, "real_seq": "99"});
        assert_eq!(extract_message_id(&ev), json!(99));
    }

    #[test]
    fn message_id_invalid() {
        assert!(message_id_is_invalid(&Value::Null));
        assert!(message_id_is_invalid(&json!(0)));
        assert!(message_id_is_invalid(&json!("0")));
        assert!(message_id_is_invalid(&json!("")));
        assert!(!message_id_is_invalid(&json!(42)));
    }

    #[test]
    fn onebot_ok_logic() {
        assert!(onebot_action_ok(0, "failed"));
        assert!(onebot_action_ok(1, "ok"));
        assert!(onebot_action_ok(0, "ok"));
        assert!(!onebot_action_ok(1, "failed"));
        assert!(!onebot_action_ok(1400, "error"));
    }

    #[test]
    fn tracker_effective_and_take() {
        let t = CommandReactionTracker::new();
        t.begin(
            "t1",
            CommandReactionContext {
                plugin_id: "p".into(),
                listener_id: "c".into(),
                self_id: 1,
                message_id: json!(1),
                effective: false,
                start_sent: false,
            },
        );
        assert!(!t.mark_effective_for_plugin("t1", "other"));
        assert!(t.mark_effective_for_plugin("t1", "p"));
        let ctx = t.take("t1").unwrap();
        assert!(ctx.effective);
        assert!(t.take("t1").is_none());
    }

    #[test]
    fn claim_start_requires_effective() {
        let t = CommandReactionTracker::new();
        t.begin(
            "t1",
            CommandReactionContext {
                plugin_id: "p".into(),
                listener_id: "c".into(),
                self_id: 1,
                message_id: json!(1),
                effective: false,
                start_sent: false,
            },
        );
        assert!(t.claim_start_send("t1").is_none());
        assert!(t.mark_effective("t1"));
        assert!(t.claim_start_send("t1").is_some());
        assert!(t.claim_start_send("t1").is_none());
    }

    #[test]
    fn finish_gate_premature_mark_only() {
        // Documented contract tested via pure flags:
        // handled=false && start_sent=false => skip (even if effective).
        let handled_flag = false;
        let start_sent = false;
        let should = handled_flag || start_sent;
        assert!(!should);
        let should2 = true || false; // handled
        assert!(should2);
        let should3 = false || true; // start_sent
        assert!(should3);
    }

    // ==================== 夹具 ====================

    #[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
    enum Outcome {
        #[default]
        Ok,
        /// 对端返回一个业务失败响应（retcode != 0 且 status != ok）
        Failed,
        /// 调用本身失败（传输层异常）
        Err,
    }

    /// 出站调用记录器。**锁内只 clone**，绝不持锁回调生产函数（自死锁陷阱）。
    #[derive(Default)]
    struct Recorder {
        calls: Mutex<Vec<(String, Value, i64, String)>>,
        outcomes: Mutex<std::collections::VecDeque<Outcome>>,
    }

    impl Recorder {
        fn queue(&self, outcome: Outcome) {
            self.outcomes.lock().expect("outcomes").push_back(outcome);
        }

        fn next_outcome(&self) -> Outcome {
            let mut q = self.outcomes.lock().expect("outcomes");
            q.pop_front().unwrap_or_default()
        }

        fn seen(&self) -> Vec<(String, Value, i64, String)> {
            self.calls.lock().expect("calls").clone()
        }

        fn actions(&self) -> Vec<String> {
            self.seen().into_iter().map(|c| c.0).collect()
        }
    }

    fn fake_call(rec: Arc<Recorder>) -> CallOneBotFn {
        Arc::new(move |action, params, self_id, trace_id| {
            let rec = Arc::clone(&rec);
            Box::pin(async move {
                rec.calls
                    .lock()
                    .expect("calls")
                    .push((action, params, self_id, trace_id));
                match rec.next_outcome() {
                    Outcome::Ok => Ok(ApiResponse {
                        status: "ok".into(),
                        retcode: 0,
                        ..Default::default()
                    }),
                    Outcome::Failed => Ok(ApiResponse {
                        status: "failed".into(),
                        retcode: 1400,
                        msg: "internal error".into(),
                        ..Default::default()
                    }),
                    Outcome::Err => Err(anyhow::anyhow!("upstream down")),
                }
            })
        })
    }

    fn ctx(plugin_id: &str, message_id: Value) -> CommandReactionContext {
        CommandReactionContext {
            plugin_id: plugin_id.into(),
            listener_id: "cmd".into(),
            self_id: 7,
            message_id,
            effective: false,
            start_sent: false,
        }
    }

    /// 配置 `p`/`cmd` 这条命令的表情回应。返回的 TempDir 必须被调用方持有。
    fn store_with_reaction(
        enabled: bool,
        start_enabled: bool,
        end_enabled: bool,
        start_emoji: &str,
        end_emoji: &str,
    ) -> (Arc<Store>, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::new(dir.path()).expect("store");
        store
            .update(|cfg| {
                cfg.plugin_controls
                    .entry("p".to_string())
                    .or_default()
                    .command_reactions
                    .insert(
                        "cmd".to_string(),
                        CommandReactionConfig {
                            enabled,
                            start_enabled,
                            end_enabled,
                            start_emoji_id: start_emoji.to_string(),
                            end_emoji_id: end_emoji.to_string(),
                        },
                    );
            })
            .expect("写入配置");
        (store, dir)
    }

    /// emoji 两侧故意带空格：发送处必须 trim，配置读取处不 trim。
    fn started_store() -> (Arc<Store>, tempfile::TempDir) {
        store_with_reaction(true, true, true, " 100 ", " 200 ")
    }

    // ==================== tracker 语义 ====================

    #[test]
    fn blank_trace_id_never_enters_the_tracker() {
        // trace_id 是 map 的键：空键会让所有「无 trace」的调用互相覆盖，
        // 并且永远无法按 trace 清理。这里锁死「空白 trace 不入表」。
        let t = CommandReactionTracker::new();
        for blank in ["", "   ", "\t"] {
            t.begin(blank, ctx("p", json!(1)));
            assert!(t.take(blank).is_none(), "空白 trace_id {blank:?} 不该入表");
            assert!(t.with_mut(blank, |c| c.effective).is_none());
        }
    }

    #[test]
    fn begin_overwrites_the_previous_context_for_the_same_trace() {
        let t = CommandReactionTracker::new();
        t.begin("t1", ctx("p", json!(1)));
        t.begin("t1", ctx("q", json!(2)));
        let got = t.take("t1").expect("应有上下文");
        assert_eq!(got.plugin_id, "q", "同一 trace 后写覆盖前写");
        assert_eq!(got.message_id, json!(2));
        assert!(t.take("t1").is_none(), "take 必须是消费式的");
    }

    #[test]
    fn mark_effective_is_scoped_to_the_owning_plugin() {
        let t = CommandReactionTracker::new();
        t.begin("t1", ctx("p", json!(1)));
        // 别的插件不能替这条 trace 宣告「我已处理」——否则 A 会让 B 的表情被点亮
        assert!(!t.mark_effective_for_plugin("t1", "other"));
        assert!(
            !t.take("t1").expect("标记失败不该消费上下文").effective,
            "认领失败的一方不得改动上下文"
        );
        let t = CommandReactionTracker::new();
        t.begin("t1", ctx("p", json!(1)));
        assert!(t.mark_effective_for_plugin("t1", "p"));
        assert!(t.take("t1").expect("上下文仍在").effective);
        // 不存在的 trace 一律 false，不 panic
        assert!(!t.mark_effective_for_plugin("nope", "p"));
        assert!(!t.mark_effective("nope"));
    }

    #[test]
    fn with_mut_reads_and_writes_in_place() {
        let t = CommandReactionTracker::new();
        t.begin("t1", ctx("p", json!(1)));
        assert_eq!(t.with_mut("t1", |c| c.start_sent), Some(false));
        let renamed = t.with_mut("t1", |c| {
            c.self_id = 99;
            c.listener_id.clone()
        });
        assert_eq!(renamed, Some("cmd".to_string()));
        assert_eq!(t.take("t1").expect("仍在").self_id, 99);
        assert!(t.with_mut("missing", |_| ()).is_none());
    }

    #[test]
    fn claim_start_send_is_single_use_until_cleared() {
        let t = CommandReactionTracker::new();
        t.begin("t1", ctx("p", json!(42)));
        assert!(t.mark_effective("t1"));

        let first = t.claim_start_send("t1").expect("首次认领应成功");
        assert_eq!(first.message_id, json!(42), "返回的是认领瞬间的快照");
        assert!(first.start_sent, "快照里已标记为已发，供调用方判断");
        assert!(t.claim_start_send("t1").is_none(), "并发第二个认领必须失败");

        // 发送失败后允许重试（maybe_send_start 会走这一步）
        t.clear_start_sent("t1");
        assert!(t.claim_start_send("t1").is_some(), "清零后应可重新认领");
        // 不存在的 trace：静默无操作
        t.clear_start_sent("missing");
        assert!(t.claim_start_send("missing").is_none());
    }

    // ==================== message_id 判定 ====================

    #[test]
    fn extract_message_id_matrix() {
        // 数字：0 视为缺失并回落到 real_seq
        assert_eq!(extract_message_id(&json!({"message_id": 7})), json!(7));
        assert_eq!(extract_message_id(&json!({"message_id": 0})), Value::Null);
        assert_eq!(
            extract_message_id(&json!({"message_id": 0, "real_seq": "9"})),
            json!(9),
            "0 必须回落到 real_seq，且回落结果归一成数字"
        );
        // 字符串数字：解析成功后**改写成数字**再发出（NapCat 两种都吃，统一成数字）
        assert_eq!(
            extract_message_id(&json!({"message_id": " 55 "})),
            json!(55)
        );
        assert_eq!(extract_message_id(&json!({"message_id": "0"})), Value::Null);
        assert_eq!(extract_message_id(&json!({"message_id": ""})), Value::Null);
        // 非数字字符串（频道类 id）原样保留，不做数字解析
        assert_eq!(
            extract_message_id(&json!({"message_id": "<msg_1>"})),
            json!("<msg_1>")
        );
        // 负数不会被当成缺失（只有 0 是哨兵值）
        assert_eq!(extract_message_id(&json!({"message_id": -3})), json!(-3));
        // 浮点 message_id：既不是 i64/u64 也不是字符串 → 当成缺失
        // （真实实现不会发浮点 id，这里是防御性降级而不是崩溃）
        assert_eq!(extract_message_id(&json!({"message_id": 1.5})), Value::Null);
        assert_eq!(
            extract_message_id(&json!({"message_id": true})),
            Value::Null
        );
        // 非字符串/数字的 real_seq 一律当作缺失
        assert_eq!(extract_message_id(&json!({"real_seq": true})), Value::Null);
        assert_eq!(extract_message_id(&json!({"real_seq": 0})), Value::Null);
        assert_eq!(extract_message_id(&json!({"real_seq": "007"})), json!(7));
        assert_eq!(
            extract_message_id(&json!({"real_seq": "abc"})),
            json!("abc"),
            "real_seq 非数字时按字符串保留"
        );
        assert_eq!(extract_message_id(&json!({})), Value::Null);
        assert_eq!(extract_message_id(&Value::Null), Value::Null);
    }

    #[test]
    fn message_id_invalid_covers_the_whitespace_and_zero_forms() {
        assert!(message_id_is_invalid(&Value::Null));
        assert!(message_id_is_invalid(&json!("")));
        assert!(message_id_is_invalid(&json!("   ")));
        assert!(message_id_is_invalid(&json!("0")));
        assert!(message_id_is_invalid(&json!(" 0 ")));
        assert!(message_id_is_invalid(&json!(0)));
        // 已知边界：只认「恰好 0」，"00" 与浮点 0.0 都会被判为有效并原样发出
        assert!(!message_id_is_invalid(&json!("00")));
        assert!(!message_id_is_invalid(&json!(0.0)));
        // 容器类型没有分支覆盖 → 视为有效（extract_message_id 不会产出这种值）
        assert!(!message_id_is_invalid(&json!({})));
        assert!(!message_id_is_invalid(&json!([1])));
    }

    #[test]
    fn onebot_action_ok_treats_retcode_zero_as_authoritative() {
        // retcode==0 优先于 status：即使 status 写着 failed 也算成功。
        // 这是为了兼容不填 status 的 OneBot 实现，但代价是
        // 「响应里没有 retcode」会被 serde 默认成 0，从而被当成成功。
        assert!(onebot_action_ok(0, ""));
        assert!(onebot_action_ok(0, "failed"));
        assert!(onebot_action_ok(1, "OK"));
        assert!(onebot_action_ok(-1, "ok"));
        assert!(!onebot_action_ok(1, ""));
        assert!(!onebot_action_ok(1400, "async"));
    }

    // ==================== send_emoji_like ====================

    #[tokio::test]
    async fn send_emoji_like_skips_invalid_ids_without_touching_the_transport() {
        let rec = Arc::new(Recorder::default());
        let call = fake_call(Arc::clone(&rec));
        for bad in [Value::Null, json!(0), json!(""), json!(" 0 ")] {
            assert!(
                !send_emoji_like(&call, 7, &bad, "100", "t1").await,
                "{bad} 应被判为无效 id"
            );
        }
        assert!(
            rec.seen().is_empty(),
            "无效 message_id 必须在发出之前就拦住，不能浪费一次出站调用"
        );
    }

    #[tokio::test]
    async fn send_emoji_like_params_and_empty_trace_id() {
        let rec = Arc::new(Recorder::default());
        let call = fake_call(Arc::clone(&rec));
        assert!(send_emoji_like(&call, 7, &json!(42), " 100 ", "t1").await);
        let calls = rec.seen();
        assert_eq!(calls.len(), 1);
        let (action, params, self_id, trace_id) = &calls[0];
        assert_eq!(action, "set_msg_emoji_like");
        assert_eq!(self_id, &7);
        assert_eq!(params["message_id"], json!(42));
        // 实测：send_emoji_like **不** trim，emoji_id 原样透传；
        // 去空格发生在调用方（maybe_send_start / finish_reactions 传
        // `rcfg.start_emoji_id.trim()`），由
        // `maybe_send_start_sends_exactly_once_per_trace` 锁住那条路径。
        // 也就是说：任何新增调用点都必须自己 trim，否则会发出带空白的 emoji_id。
        assert_eq!(params["emoji_id"], json!(" 100 "));
        assert_eq!(params["set"], json!(true), "set:true 表示点亮");
        // 关键：宿主自己的副作用不能带 trace_id，否则会被计入插件的发送统计
        assert_eq!(
            trace_id, "",
            "必须以空 trace_id 发出，避免污染 plugin_sent 统计"
        );
    }

    #[tokio::test]
    async fn send_emoji_like_maps_every_failure_shape_to_false() {
        // 响应业务失败（retcode!=0 且 status!=ok）
        let rec = Arc::new(Recorder::default());
        rec.queue(Outcome::Failed);
        let call = fake_call(Arc::clone(&rec));
        assert!(!send_emoji_like(&call, 7, &json!(1), "100", "t1").await);

        // 传输异常
        let rec = Arc::new(Recorder::default());
        rec.queue(Outcome::Err);
        let call = fake_call(Arc::clone(&rec));
        assert!(!send_emoji_like(&call, 7, &json!(1), "100", "t1").await);

        // 两种失败都必须已经发出过（失败发生在对端，不是被拦住）
        assert_eq!(rec.actions(), vec!["set_msg_emoji_like"]);
    }

    // ==================== maybe_send_start ====================

    #[tokio::test]
    async fn maybe_send_start_needs_an_effective_context_and_a_usable_config() {
        let (store, _dir) = started_store();
        let rec = Arc::new(Recorder::default());
        let call = fake_call(Arc::clone(&rec));
        let t = CommandReactionTracker::new();

        // 1) 没有 trace 就没有反应
        maybe_send_start(&call, &store, &t, "missing").await;
        assert!(rec.seen().is_empty());

        // 2) 有上下文但还没 effective
        t.begin("t1", ctx("p", json!(1)));
        maybe_send_start(&call, &store, &t, "t1").await;
        assert!(rec.seen().is_empty(), "命令没被命中时不能点亮表情");

        // 3) 已 effective 但配置里没有这个插件/命令
        t.mark_effective("t1");
        maybe_send_start(&call, &store, &t, "t1").await;
        assert_eq!(rec.actions().len(), 1, "配置齐全时应点亮");

        let (store2, _dir2) = started_store();
        let t2 = CommandReactionTracker::new();
        t2.begin("t2", ctx("no-such-plugin", json!(1)));
        t2.mark_effective("t2");
        maybe_send_start(&call, &store2, &t2, "t2").await;
        assert_eq!(
            rec.actions().len(),
            1,
            "配置缺失时必须静默跳过，不能拿默认值点亮"
        );
    }

    #[tokio::test]
    async fn maybe_send_start_sends_exactly_once_per_trace() {
        let (store, _dir) = started_store();
        let rec = Arc::new(Recorder::default());
        let call = fake_call(Arc::clone(&rec));
        let t = CommandReactionTracker::new();
        t.begin("t1", ctx("p", json!(1)));
        t.mark_effective("t1");

        maybe_send_start(&call, &store, &t, "t1").await;
        maybe_send_start(&call, &store, &t, "t1").await;
        maybe_send_start(&call, &store, &t, "t1").await;

        assert_eq!(
            rec.actions(),
            vec!["set_msg_emoji_like"],
            "同一 trace 重复调用只应点亮一次"
        );
        let calls = rec.seen();
        assert_eq!(calls[0].1["emoji_id"], json!("100"));
        assert_eq!(calls[0].2, 7);
    }

    #[tokio::test]
    async fn maybe_send_start_allows_a_retry_after_a_failed_send() {
        let (store, _dir) = started_store();
        let rec = Arc::new(Recorder::default());
        rec.queue(Outcome::Err); // 第一次失败
        let call = fake_call(Arc::clone(&rec));
        let t = CommandReactionTracker::new();
        t.begin("t1", ctx("p", json!(1)));
        t.mark_effective("t1");

        maybe_send_start(&call, &store, &t, "t1").await;
        assert_eq!(rec.actions().len(), 1);
        maybe_send_start(&call, &store, &t, "t1").await;
        assert_eq!(
            rec.actions().len(),
            2,
            "认领后发送失败必须回滚 start_sent，否则表情永久丢失"
        );
    }

    #[tokio::test]
    async fn maybe_send_start_respects_the_switches_and_blank_emoji() {
        for (enabled, start_enabled, emoji, expect_call) in [
            (false, true, "100", false),
            (true, false, "100", false),
            (true, true, "", false),
            (true, true, "   ", false),
            (true, true, "100", true),
        ] {
            let (store, _dir) = store_with_reaction(enabled, start_enabled, true, emoji, "200");
            let rec = Arc::new(Recorder::default());
            let call = fake_call(Arc::clone(&rec));
            let t = CommandReactionTracker::new();
            t.begin("t1", ctx("p", json!(1)));
            t.mark_effective("t1");
            maybe_send_start(&call, &store, &t, "t1").await;
            assert_eq!(
                rec.seen().len() == 1,
                expect_call,
                "enabled={enabled} start_enabled={start_enabled} emoji={emoji:?} 的点亮结果不符"
            );
        }
    }

    // ==================== finish_reactions ====================

    #[tokio::test]
    async fn finish_without_handled_or_start_sends_nothing() {
        let (store, _dir) = started_store();
        let rec = Arc::new(Recorder::default());
        let call = fake_call(Arc::clone(&rec));
        let t = CommandReactionTracker::new();
        t.begin("t1", ctx("p", json!(1)));
        t.mark_effective("t1"); // 过早 mark：既没 handled 也没发出 start

        finish_reactions(&call, &store, &t, "t1", false).await;
        assert!(rec.seen().is_empty(), "只标记未落地时不该点亮任何表情");
        assert!(
            t.take("t1").is_none(),
            "finish 必须先 take 掉上下文，重复调用不能重复点亮"
        );
    }

    #[tokio::test]
    async fn finish_after_a_started_send_lights_the_end_emoji() {
        let (store, _dir) = started_store();
        let rec = Arc::new(Recorder::default());
        let call = fake_call(Arc::clone(&rec));
        let t = CommandReactionTracker::new();
        t.begin("t1", ctx("p", json!(1)));
        t.mark_effective("t1");
        maybe_send_start(&call, &store, &t, "t1").await;
        assert_eq!(rec.actions().len(), 1);

        finish_reactions(&call, &store, &t, "t1", false).await;
        let calls = rec.seen();
        assert_eq!(calls.len(), 2, "已点亮的表情必须撤掉（end）");
        assert_eq!(calls[0].1["emoji_id"], json!("100"));
        assert_eq!(calls[1].1["emoji_id"], json!("200"));
    }

    #[tokio::test]
    async fn finish_with_handled_backfills_the_start_then_end() {
        // 只在结尾才 handled=true 的插件：start 也要补发，顺序 start → end
        let (store, _dir) = started_store();
        let rec = Arc::new(Recorder::default());
        let call = fake_call(Arc::clone(&rec));
        let t = CommandReactionTracker::new();
        t.begin("t1", ctx("p", json!(1)));

        finish_reactions(&call, &store, &t, "t1", true).await;
        let emoji: Vec<Value> = rec.seen().iter().map(|c| c.1["emoji_id"].clone()).collect();
        assert_eq!(
            emoji,
            vec![json!("100"), json!("200")],
            "补发顺序必须 start 先于 end"
        );
    }

    #[tokio::test]
    async fn finish_end_only_config_skips_the_start_backfill() {
        let (store, _dir) = store_with_reaction(true, false, true, "100", "200");
        let rec = Arc::new(Recorder::default());
        let call = fake_call(Arc::clone(&rec));
        let t = CommandReactionTracker::new();
        t.begin("t1", ctx("p", json!(1)));

        finish_reactions(&call, &store, &t, "t1", true).await;
        let emoji: Vec<Value> = rec.seen().iter().map(|c| c.1["emoji_id"].clone()).collect();
        assert_eq!(
            emoji,
            vec![json!("200")],
            "start_enabled=false 时不得补点 start"
        );
    }

    #[tokio::test]
    async fn finish_uses_the_message_id_captured_at_begin() {
        // 表情必须打在触发命令的那条消息上，而不是别的会话的消息
        let (store, _dir) = started_store();
        let rec = Arc::new(Recorder::default());
        let call = fake_call(Arc::clone(&rec));
        let t = CommandReactionTracker::new();
        t.begin("t1", ctx("p", json!("9007199254740993")));

        finish_reactions(&call, &store, &t, "t1", true).await;
        let calls = rec.seen();
        assert_eq!(calls.len(), 2);
        for one in &calls {
            assert_eq!(one.1["message_id"], json!("9007199254740993"));
            assert_eq!(one.2, 7, "self_id 必须用触发命令那个 bot 的");
            assert_eq!(one.3, "", "表情调用不得带 trace_id");
        }
    }

    #[tokio::test]
    async fn finish_is_a_noop_when_the_config_is_missing_or_disabled() {
        let (store, _dir) = store_with_reaction(false, true, true, "100", "200");
        let rec = Arc::new(Recorder::default());
        let call = fake_call(Arc::clone(&rec));
        let t = CommandReactionTracker::new();
        t.begin("t1", ctx("p", json!(1)));

        finish_reactions(&call, &store, &t, "t1", true).await;
        assert!(
            rec.seen().is_empty(),
            "master switch 关闭时不该有任何出站调用"
        );
        // 上下文已被 take：即使配置后来打开也不会补发
        assert!(t.take("t1").is_none());
    }

    #[tokio::test]
    async fn finish_survives_a_failing_end_send() {
        // end 表情失败不能 panic、也不能改变已 take 的事实
        let (store, _dir) = started_store();
        let rec = Arc::new(Recorder::default());
        rec.queue(Outcome::Ok);
        rec.queue(Outcome::Err);
        let call = fake_call(Arc::clone(&rec));
        let t = CommandReactionTracker::new();
        t.begin("t1", ctx("p", json!(1)));
        t.mark_effective("t1");
        maybe_send_start(&call, &store, &t, "t1").await;

        finish_reactions(&call, &store, &t, "t1", false).await;
        assert_eq!(rec.actions().len(), 2);
        assert!(t.take("t1").is_none());
    }

    #[test]
    fn reaction_config_only_surfaces_enabled_entries() {
        let (store, _dir) = store_with_reaction(false, true, true, "100", "200");
        assert!(
            reaction_config(&store, "p", "cmd").is_none(),
            "enabled:false 必须被过滤掉"
        );
        assert!(reaction_config(&store, "nope", "cmd").is_none());
        assert!(reaction_config(&store, "p", "nope").is_none());

        let (store2, _dir2) = started_store();
        let got = reaction_config(&store2, "p", "cmd").expect("启用后应能读到");
        assert!(got.enabled);
        assert!(got.start_enabled);
        assert!(got.end_enabled);
        // 注意：reaction_config 不 trim emoji，trim 只发生在发送处
        assert_eq!(got.start_emoji_id, " 100 ");
    }
}

/// 第十三轮定点补测：`finish_reactions` 里三条从未被走到的跳过分支。
///
/// 既有 `mod tests` 的夹具把所有 `end_enabled` 硬编码成 `true`、把所有 emoji 都配成
/// 非空白值，因此「用户关掉结束表情开关」「emoji 是空白串」「trace_id 是孤儿」这三条
/// 守卫的 false 分支一次都没执行过。本模块自带夹具（`mod tests` 的私有项在兄弟模块
/// 不可见），只补这三条，每个用例都带一组控制用例以证明断言不是空跑。
#[cfg(test)]
mod finish_guard_tests {
    use super::*;
    use crate::onebot::ob11::ApiResponse;
    use serde_json::json;

    /// 出站调用记录器。锁内只 push，绝不持锁回调生产函数（自死锁陷阱）。
    #[derive(Default)]
    struct Spy {
        calls: Mutex<Vec<(String, Value, i64, String)>>,
    }

    impl Spy {
        fn seen(&self) -> Vec<(String, Value, i64, String)> {
            self.calls.lock().expect("calls").clone()
        }

        fn emoji_ids(&self) -> Vec<Value> {
            self.seen()
                .into_iter()
                .map(|c| c.1["emoji_id"].clone())
                .collect()
        }

        fn count(&self) -> usize {
            self.seen().len()
        }
    }

    /// 一律返回 retcode=0/status=ok：本模块只关心「有没有发、发的是什么」，
    /// 发送失败的分支已由既有 `tests::finish_survives_a_failing_end_send` 覆盖。
    fn spy_call(spy: Arc<Spy>) -> CallOneBotFn {
        Arc::new(move |action, params, self_id, trace_id| {
            let spy = Arc::clone(&spy);
            Box::pin(async move {
                spy.calls
                    .lock()
                    .expect("calls")
                    .push((action, params, self_id, trace_id));
                Ok(ApiResponse {
                    status: "ok".into(),
                    retcode: 0,
                    ..Default::default()
                })
            })
        })
    }

    fn reaction_ctx() -> CommandReactionContext {
        CommandReactionContext {
            plugin_id: "p".into(),
            listener_id: "cmd".into(),
            self_id: 7,
            message_id: json!(1),
            effective: false,
            start_sent: false,
        }
    }

    /// master switch 与 start switch 固定打开，只让被测的那一个守卫变化。
    /// 返回的 TempDir 必须被调用方持有。
    fn store_with(
        end_enabled: bool,
        start_emoji: &str,
        end_emoji: &str,
    ) -> (Arc<Store>, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::new(dir.path()).expect("store");
        store
            .update(|cfg| {
                cfg.plugin_controls
                    .entry("p".to_string())
                    .or_default()
                    .command_reactions
                    .insert(
                        "cmd".to_string(),
                        CommandReactionConfig {
                            enabled: true,
                            start_enabled: true,
                            end_enabled,
                            start_emoji_id: start_emoji.to_string(),
                            end_emoji_id: end_emoji.to_string(),
                        },
                    );
            })
            .expect("写入配置");
        (store, dir)
    }

    #[tokio::test]
    async fn finish_skips_end_emoji_when_the_end_switch_is_off() {
        // 探针：用户关掉了结束表情开关。handled=true 只允许补发 start，
        // 绝不能再点亮 end——否则用户明确关闭的表情常驻在消息上。
        let (store, _dir) = store_with(false, "100", "200");
        let spy = Arc::new(Spy::default());
        let call = spy_call(Arc::clone(&spy));
        let t = CommandReactionTracker::new();
        t.begin("t1", reaction_ctx());

        finish_reactions(&call, &store, &t, "t1", true).await;

        assert_eq!(
            spy.emoji_ids(),
            vec![json!("100")],
            "end_enabled=false 时 finish 只能补发 start，不得发出 end 表情"
        );

        // 控制组：同一套夹具只把开关打开，end 必须点亮，证明上一条不是空跑。
        let (store_on, _dir_on) = store_with(true, "100", "200");
        let spy_on = Arc::new(Spy::default());
        let call_on = spy_call(Arc::clone(&spy_on));
        let t_on = CommandReactionTracker::new();
        t_on.begin("t1", reaction_ctx());

        finish_reactions(&call_on, &store_on, &t_on, "t1", true).await;

        assert_eq!(
            spy_on.emoji_ids(),
            vec![json!("100"), json!("200")],
            "控制组：end_enabled=true 时必须 start → end 两次"
        );
    }

    #[tokio::test]
    async fn finish_skips_end_emoji_when_the_end_emoji_id_is_blank() {
        // 探针：开关是开的，但 end emoji 是空白串（配置里手输空格/被清空）。
        // 空白 emoji 发给 NapCat 会得到 retcode 1400，表情既没点上也不会有任何提示。
        for blank in ["", "   ", "\t"] {
            let (store, _dir) = store_with(true, "100", blank);
            let spy = Arc::new(Spy::default());
            let call = spy_call(Arc::clone(&spy));
            let t = CommandReactionTracker::new();
            t.begin("t1", reaction_ctx());

            finish_reactions(&call, &store, &t, "t1", true).await;

            assert_eq!(
                spy.emoji_ids(),
                vec![json!("100")],
                "end_emoji_id={blank:?} 属空白，finish 不得向 IM 发出该表情"
            );
        }

        // 控制组：emoji 两侧带空格时必须被 trim 后正常发出（证明空白判定不是「一律不发」）。
        let (store_ok, _dir_ok) = store_with(true, "100", " 200 ");
        let spy_ok = Arc::new(Spy::default());
        let call_ok = spy_call(Arc::clone(&spy_ok));
        let t_ok = CommandReactionTracker::new();
        t_ok.begin("t1", reaction_ctx());

        finish_reactions(&call_ok, &store_ok, &t_ok, "t1", true).await;

        assert_eq!(
            spy_ok.emoji_ids(),
            vec![json!("100"), json!("200")],
            "控制组：\" 200 \" 应 trim 成 \"200\" 并正常点亮"
        );
    }

    #[tokio::test]
    async fn finish_skips_the_start_backfill_when_the_start_emoji_id_is_blank() {
        // 探针：只在结尾 handled=true 的插件会走 start 补发路径。该路径的空白校验
        // 此前只在 maybe_send_start 一侧测过，finish 侧完全没覆盖。
        for blank in ["", "   ", "\t"] {
            let (store, _dir) = store_with(true, blank, "200");
            let spy = Arc::new(Spy::default());
            let call = spy_call(Arc::clone(&spy));
            let t = CommandReactionTracker::new();
            t.begin("t1", reaction_ctx());

            finish_reactions(&call, &store, &t, "t1", true).await;

            assert_eq!(
                spy.emoji_ids(),
                vec![json!("200")],
                "start_emoji_id={blank:?} 属空白，finish 不得补发 start，只能发 end"
            );
            for one in spy.seen() {
                let sent = one.1["emoji_id"].as_str().unwrap_or_default();
                assert_eq!(
                    sent.trim(),
                    sent,
                    "出站 emoji_id 必须是已 trim 的干净值，实际 {sent:?}"
                );
                assert!(!sent.is_empty(), "不得向 IM 发出空 emoji_id");
            }
        }

        // 控制组：start emoji 合法时补发必须发生，顺序 start → end。
        let (store_ok, _dir_ok) = store_with(true, " 100 ", "200");
        let spy_ok = Arc::new(Spy::default());
        let call_ok = spy_call(Arc::clone(&spy_ok));
        let t_ok = CommandReactionTracker::new();
        t_ok.begin("t1", reaction_ctx());

        finish_reactions(&call_ok, &store_ok, &t_ok, "t1", true).await;

        assert_eq!(
            spy_ok.emoji_ids(),
            vec![json!("100"), json!("200")],
            "控制组：合法的 \" 100 \" 应补发成功且排在 end 之前"
        );
    }

    #[tokio::test]
    async fn finish_with_an_unknown_trace_id_never_reaches_the_transport() {
        // 探针：tracker 里根本没有这条 trace（孤儿 trace_id / 已被前一次 finish take 走）。
        // 既有测试只在调用之后断言 tracker 为空，从未在调用之前传一个不存在的 trace。
        // 这条早退分支一旦被改成 unwrap()，panic 会沿 dispatch_inner（L315 的直接 .await）
        // 打穿整条消息处理链，所以必须用具体期望值锁住「零出站」。
        let (store, _dir) = store_with(true, "100", "200");
        let spy = Arc::new(Spy::default());
        let call = spy_call(Arc::clone(&spy));
        let t = CommandReactionTracker::new();

        for orphan in ["never-begun", "   ", ""] {
            finish_reactions(&call, &store, &t, orphan, true).await;
            assert_eq!(spy.count(), 0, "孤儿 trace {orphan:?} 必须零出站调用");
            assert!(
                t.take(orphan).is_none(),
                "孤儿 trace {orphan:?} 不得在 tracker 里留下任何条目"
            );
        }

        // 非空跑证明：同一个 tracker / store / call 处理一条真实 trace 必须正常两次点亮。
        t.begin("real", reaction_ctx());
        finish_reactions(&call, &store, &t, "real", true).await;
        assert_eq!(
            spy.emoji_ids(),
            vec![json!("100"), json!("200")],
            "同一夹具处理真实 trace 必须 start → end，证明前面的零出站来自守卫而非夹具失效"
        );

        // 重复 finish 同一条 trace 等价于孤儿（上下文已被 take 掉），同样必须静默。
        finish_reactions(&call, &store, &t, "real", true).await;
        assert_eq!(spy.count(), 2, "同一条 trace 第二次 finish 不得重复点亮");
    }
}
