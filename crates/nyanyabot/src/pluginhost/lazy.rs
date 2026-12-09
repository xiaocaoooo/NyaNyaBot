use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use nyanyabot_proto::{CommandMatch, Descriptor, HandleResult, StructuredError};
use serde_json::Value;
use std::sync::Mutex;
use tracing::{info, warn};

use crate::plugin::Plugin;

/// Wraps a plugin so it can be put to sleep after idle timeout and woken on demand.
/// Status strings follow Go LazyPlugin: Sleeping / Idle / Running / Crashed.
pub struct LazyPlugin {
    inner: Arc<dyn Plugin>,
    last_used: Mutex<Instant>,
    sleep_timeout_secs: AtomicI64,
    sleeping: Mutex<bool>,
    /// In-flight handle/invoke/configure calls (Go activeCalls).
    active_calls: AtomicU64,
    /// Unexpected process death observed by host watcher.
    crashed: Mutex<bool>,
    plugin_id: String,
}

impl LazyPlugin {
    pub fn new(plugin_id: String, inner: Arc<dyn Plugin>, sleep_timeout_secs: i64) -> Arc<Self> {
        Arc::new(Self {
            inner,
            last_used: Mutex::new(Instant::now()),
            sleep_timeout_secs: AtomicI64::new(sleep_timeout_secs),
            sleeping: Mutex::new(false),
            active_calls: AtomicU64::new(0),
            crashed: Mutex::new(false),
            plugin_id,
        })
    }

    pub fn touch(&self) {
        *self.last_used.lock().expect("lock") = Instant::now();
        *self.sleeping.lock().expect("lock") = false;
        *self.crashed.lock().expect("lock") = false;
    }

    pub fn set_sleep_timeout(&self, secs: i64) {
        self.sleep_timeout_secs.store(secs, Ordering::Relaxed);
    }

    pub fn mark_crashed(&self) {
        *self.crashed.lock().expect("lock") = true;
    }

    pub fn clear_crashed(&self) {
        *self.crashed.lock().expect("lock") = false;
    }

    pub fn maybe_sleep(&self) -> bool {
        let timeout = self.sleep_timeout_secs.load(Ordering::Relaxed);
        if timeout <= 0 {
            return false;
        }
        if self.active_calls.load(Ordering::Relaxed) > 0 {
            return false;
        }
        let idle = self.last_used.lock().expect("lock").elapsed();
        if idle >= Duration::from_secs(timeout as u64) {
            let mut sleeping = self.sleeping.lock().expect("lock");
            if !*sleeping {
                *sleeping = true;
                info!(
                    plugin_id = %self.plugin_id,
                    idle_secs = idle.as_secs(),
                    "plugin idle sleep marked"
                );
                return true;
            }
        }
        false
    }

    pub fn is_sleeping(&self) -> bool {
        *self.sleeping.lock().expect("lock")
    }

    pub fn inner(&self) -> Arc<dyn Plugin> {
        self.inner.clone()
    }

    fn begin_call(&self) {
        self.touch();
        self.active_calls.fetch_add(1, Ordering::Relaxed);
    }

    fn end_call(&self) {
        let prev = self.active_calls.fetch_sub(1, Ordering::Relaxed);
        if prev == 0 {
            // underflow guard
            self.active_calls.store(0, Ordering::Relaxed);
        }
    }
}

#[async_trait]
impl Plugin for LazyPlugin {
    async fn descriptor(&self) -> Result<Descriptor, StructuredError> {
        // Listing descriptors should not wake a sleeping plugin.
        self.inner.descriptor().await
    }

    async fn configure(&self, config: Value) -> Result<(), StructuredError> {
        self.begin_call();
        let res = self.inner.configure(config).await;
        self.end_call();
        res
    }

    async fn invoke(
        &self,
        method: &str,
        params: Value,
        caller_plugin_id: &str,
    ) -> Result<Value, StructuredError> {
        if self.is_sleeping() {
            warn!(plugin_id = %self.plugin_id, "invoke while sleeping; caller should ensure_awake");
        }
        self.begin_call();
        let res = self.inner.invoke(method, params, caller_plugin_id).await;
        self.end_call();
        res
    }

    async fn handle(
        &self,
        listener_id: &str,
        event_raw: Value,
        match_data: Option<CommandMatch>,
        trace_id: &str,
    ) -> Result<HandleResult, StructuredError> {
        if self.is_sleeping() {
            warn!(plugin_id = %self.plugin_id, "handle while sleeping; caller should ensure_awake");
        }
        self.begin_call();
        let res = self
            .inner
            .handle(listener_id, event_raw, match_data, trace_id)
            .await;
        self.end_call();
        res
    }

    async fn status(&self) -> Result<String, StructuredError> {
        // Do not touch/wake on status checks (Go parity).
        if self.is_sleeping() {
            return Ok("Sleeping".into());
        }
        if *self.crashed.lock().expect("lock") {
            return Ok("Crashed".into());
        }
        if self.active_calls.load(Ordering::Relaxed) == 0 {
            // Process may still be up; Go reports Idle when no active calls.
            return Ok("Idle".into());
        }
        match self.inner.status().await {
            Ok(s) if s.trim().is_empty() => Ok("Running".into()),
            Ok(s) => Ok(s),
            Err(_) => Ok("Crashed".into()),
        }
    }

    async fn shutdown(&self) -> Result<(), StructuredError> {
        self.inner.shutdown().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use nyanyabot_proto::{CommandMatch, Descriptor, HandleResult, StructuredError};
    use serde_json::Value;
    use std::sync::Arc;

    struct Dummy;
    #[async_trait]
    impl Plugin for Dummy {
        async fn descriptor(&self) -> Result<Descriptor, StructuredError> {
            Ok(Descriptor {
                plugin_id: "dummy".into(),
                ..Default::default()
            })
        }
        async fn configure(&self, _: Value) -> Result<(), StructuredError> {
            Ok(())
        }
        async fn invoke(&self, _: &str, _: Value, _: &str) -> Result<Value, StructuredError> {
            Ok(Value::Null)
        }
        async fn handle(
            &self,
            _: &str,
            _: Value,
            _: Option<CommandMatch>,
            _: &str,
        ) -> Result<HandleResult, StructuredError> {
            Ok(HandleResult::default())
        }
        async fn status(&self) -> Result<String, StructuredError> {
            Ok("Running".into())
        }
        async fn shutdown(&self) -> Result<(), StructuredError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn marks_sleep_after_timeout() {
        let lazy = LazyPlugin::new("dummy".into(), Arc::new(Dummy), 1);
        assert!(!lazy.maybe_sleep());
        *lazy.last_used.lock().unwrap() = Instant::now() - Duration::from_secs(5);
        assert!(lazy.maybe_sleep());
        assert!(lazy.is_sleeping());
        assert_eq!(lazy.status().await.unwrap(), "Sleeping");
        lazy.touch();
        assert!(!lazy.is_sleeping());
        assert_eq!(lazy.status().await.unwrap(), "Idle");
    }

    #[tokio::test]
    async fn status_idle_vs_crashed() {
        let lazy = LazyPlugin::new("dummy".into(), Arc::new(Dummy), 60);
        assert_eq!(lazy.status().await.unwrap(), "Idle");
        lazy.mark_crashed();
        assert_eq!(lazy.status().await.unwrap(), "Crashed");
        lazy.clear_crashed();
        lazy.begin_call();
        assert_eq!(lazy.status().await.unwrap(), "Running");
        lazy.end_call();
        assert_eq!(lazy.status().await.unwrap(), "Idle");
    }

    // ---- 以下为状态机补测：可编程假插件 + 生命周期断言 ----

    use nyanyabot_proto::ErrorCode;
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use tokio::sync::Semaphore;

    /// 可编程假插件：记录每个入口的调用次数与参数，`status()` 的结果由脚本决定。
    /// 之所以要记录 `status()` 的调用次数，是因为「查状态不该打扰插件进程」
    /// 是 LazyPlugin 的核心契约之一（Go parity），只能从侧面证明。
    #[derive(Default)]
    struct Spy {
        descriptor_calls: AtomicUsize,
        configure_calls: AtomicUsize,
        invoke_calls: AtomicUsize,
        handle_calls: AtomicUsize,
        status_calls: AtomicUsize,
        shutdown_calls: AtomicUsize,
        last_handle_listener: Mutex<String>,
        last_invoke: Mutex<(String, String)>,
        last_config: Mutex<Value>,
        /// `None` 表示 inner.status() 返回空串（进程活着但没消息）。
        status_answer: Mutex<Option<String>>,
        status_errors: AtomicBool,
        handle_errors: AtomicBool,
        /// 给了信号量就 handle 前先 acquire，用来把调用「卡在途中」。
        gate: Mutex<Option<Arc<Semaphore>>>,
    }

    impl Spy {
        fn with_status(answer: &str) -> Arc<Self> {
            let spy = Arc::new(Spy::default());
            *spy.status_answer.lock().expect("lock") = Some(answer.to_string());
            spy
        }

        fn gated(gate: Arc<Semaphore>) -> Arc<Self> {
            let spy = Arc::new(Spy::default());
            *spy.gate.lock().expect("lock") = Some(gate);
            spy
        }

        fn that_fails_handle() -> Arc<Self> {
            let spy = Arc::new(Spy::default());
            spy.handle_errors.store(true, Ordering::Relaxed);
            spy
        }

        fn that_fails_status() -> Arc<Self> {
            let spy = Arc::new(Spy::default());
            spy.status_errors.store(true, Ordering::Relaxed);
            spy
        }
    }

    #[async_trait]
    impl Plugin for Spy {
        async fn descriptor(&self) -> Result<Descriptor, StructuredError> {
            self.descriptor_calls.fetch_add(1, Ordering::Relaxed);
            Ok(Descriptor {
                plugin_id: "spy".into(),
                ..Default::default()
            })
        }

        async fn configure(&self, config: Value) -> Result<(), StructuredError> {
            self.configure_calls.fetch_add(1, Ordering::Relaxed);
            *self.last_config.lock().expect("lock") = config;
            Ok(())
        }

        async fn invoke(
            &self,
            method: &str,
            params: Value,
            caller_plugin_id: &str,
        ) -> Result<Value, StructuredError> {
            self.invoke_calls.fetch_add(1, Ordering::Relaxed);
            *self.last_invoke.lock().expect("lock") =
                (method.to_string(), caller_plugin_id.to_string());
            Ok(json!({"echo": params, "caller": caller_plugin_id}))
        }

        async fn handle(
            &self,
            listener_id: &str,
            _event_raw: Value,
            _match_data: Option<CommandMatch>,
            _trace_id: &str,
        ) -> Result<HandleResult, StructuredError> {
            self.handle_calls.fetch_add(1, Ordering::Relaxed);
            *self.last_handle_listener.lock().expect("lock") = listener_id.to_string();
            if self.handle_errors.load(Ordering::Relaxed) {
                return Err(StructuredError::new(ErrorCode::Internal, "handle boom"));
            }
            // 注意：先把 Arc 从 Mutex 里 clone 出来再 await，
            // 否则 MutexGuard 跨 await 会让 future 不满足 Send。
            let gate = self.gate.lock().expect("lock").clone();
            if let Some(gate) = gate {
                let _permit = gate.acquire_owned().await.expect("信号量不该被关闭");
            }
            Ok(HandleResult::handled())
        }

        async fn status(&self) -> Result<String, StructuredError> {
            self.status_calls.fetch_add(1, Ordering::Relaxed);
            if self.status_errors.load(Ordering::Relaxed) {
                return Err(StructuredError::new(ErrorCode::Internal, "process gone"));
            }
            Ok(self
                .status_answer
                .lock()
                .expect("lock")
                .clone()
                .unwrap_or_default())
        }

        async fn shutdown(&self) -> Result<(), StructuredError> {
            self.shutdown_calls.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    /// 把空闲时钟往前拨，等价于「真的闲置了 secs 秒」，避免测试里 sleep 等待。
    fn backdate_idle(lazy: &Arc<LazyPlugin>, secs: u64) {
        *lazy.last_used.lock().expect("lock") = Instant::now() - Duration::from_secs(secs);
    }

    #[tokio::test]
    async fn sleep_is_disabled_for_non_positive_timeouts() {
        for timeout in [0, -1, -3600] {
            let lazy = LazyPlugin::new("spy".into(), Spy::with_status("Working"), timeout);
            backdate_idle(&lazy, 86_400);
            assert!(
                !lazy.maybe_sleep(),
                "timeout={timeout} 表示不休眠，再久不活动也不该标记睡眠"
            );
            assert!(!lazy.is_sleeping());
            assert_eq!(lazy.status().await.unwrap(), "Idle");
        }
    }

    #[tokio::test]
    async fn maybe_sleep_waits_until_timeout_is_reached() {
        let lazy = LazyPlugin::new("spy".into(), Spy::with_status("Working"), 10);

        backdate_idle(&lazy, 3);
        assert!(!lazy.maybe_sleep(), "还没到 timeout 不该休眠");
        assert!(!lazy.is_sleeping());

        backdate_idle(&lazy, 12);
        assert!(lazy.maybe_sleep(), "超过 timeout 必须进入 Sleeping");
        assert!(lazy.is_sleeping());
    }

    #[tokio::test]
    async fn sleep_transition_is_reported_once_only() {
        // maybe_sleep 的返回值是「本次是否刚转入睡眠」，调度器据此决定要不要停进程；
        // 反复返回 true 会让它反复 kill 同一个插件。
        let lazy = LazyPlugin::new("spy".into(), Spy::with_status("Working"), 1);
        backdate_idle(&lazy, 30);
        assert!(lazy.maybe_sleep(), "第一次转入睡眠应返回 true");
        assert!(!lazy.maybe_sleep(), "已在睡眠中不该再返回 true");
        assert!(!lazy.maybe_sleep(), "第三次同样必须是 false");
        assert!(lazy.is_sleeping());
    }

    #[tokio::test]
    async fn in_flight_call_blocks_sleep_until_it_finishes() {
        let lazy = LazyPlugin::new("spy".into(), Spy::with_status("Working"), 1);
        lazy.begin_call();
        backdate_idle(&lazy, 600);

        assert!(
            !lazy.maybe_sleep(),
            "有调用在途时休眠会把正在跑的请求打断，必须返回 false"
        );
        assert!(!lazy.is_sleeping());

        lazy.end_call();
        assert!(lazy.maybe_sleep(), "在途调用结束后就该允许休眠");
        assert!(lazy.is_sleeping());
    }

    #[tokio::test]
    async fn unbalanced_end_call_is_clamped_and_keeps_sleep_working() {
        // active_calls 是 u64：若 end_call 在没有 begin_call 时下溢成 MAX，
        // 后果是这个插件永远算「有在途调用」，从此再也不休眠。
        let lazy = LazyPlugin::new("spy".into(), Spy::with_status("Working"), 1);
        lazy.end_call();
        lazy.end_call();

        assert_eq!(lazy.active_calls.load(Ordering::Relaxed), 0);
        assert_eq!(
            lazy.status().await.unwrap(),
            "Idle",
            "不该因下溢被判成 Running"
        );
        backdate_idle(&lazy, 600);
        assert!(lazy.maybe_sleep(), "不该因下溢永久失去休眠能力");
    }

    #[tokio::test]
    async fn touch_clears_sleeping_and_crashed_together() {
        let lazy = LazyPlugin::new("spy".into(), Spy::with_status("Working"), 1);
        lazy.mark_crashed();
        backdate_idle(&lazy, 600);
        assert!(lazy.maybe_sleep());
        assert_eq!(lazy.status().await.unwrap(), "Sleeping");

        lazy.touch();
        assert!(!lazy.is_sleeping(), "touch 必须解除睡眠标记");
        assert!(!lazy.maybe_sleep(), "touch 必须把空闲时钟拨回现在");
        assert_eq!(
            lazy.status().await.unwrap(),
            "Idle",
            "touch 也必须清掉 crashed 标记，否则活动状态永远回不来"
        );
    }

    #[tokio::test]
    async fn set_sleep_timeout_takes_effect_immediately() {
        let lazy = LazyPlugin::new("spy".into(), Spy::with_status("Working"), 3600);
        backdate_idle(&lazy, 120);
        assert!(!lazy.maybe_sleep(), "长 timeout 下 120s 空闲不该休眠");

        // 改小：现有空闲时长立刻满足新阈值，不需要重新计时。
        lazy.set_sleep_timeout(5);
        assert!(lazy.maybe_sleep(), "改小 timeout 必须立即生效");

        // 改到 0：彻底关闭休眠。
        lazy.set_sleep_timeout(0);
        lazy.touch();
        backdate_idle(&lazy, 999_999);
        assert!(!lazy.maybe_sleep(), "timeout=0 必须关闭休眠");
    }

    #[tokio::test]
    async fn sleeping_status_wins_over_crashed() {
        let spy = Spy::with_status("Working");
        let lazy = LazyPlugin::new("spy".into(), spy.clone(), 1);
        lazy.mark_crashed();
        backdate_idle(&lazy, 600);
        assert!(lazy.maybe_sleep());

        assert_eq!(
            lazy.status().await.unwrap(),
            "Sleeping",
            "休眠是预期状态，不该被 crashed 抢走显示"
        );
        assert_eq!(
            spy.status_calls.load(Ordering::Relaxed),
            0,
            "查状态不该打搅插件"
        );
    }

    #[tokio::test]
    async fn crashed_status_wins_over_running() {
        let spy = Spy::with_status("Working");
        let lazy = LazyPlugin::new("spy".into(), spy.clone(), 60);
        lazy.begin_call();
        lazy.mark_crashed();

        assert_eq!(
            lazy.status().await.unwrap(),
            "Crashed",
            "进程已崩就不能因为还有在途调用而显示 Running"
        );
        assert_eq!(spy.status_calls.load(Ordering::Relaxed), 0);
        lazy.end_call();
    }

    #[tokio::test]
    async fn idle_status_never_consults_the_plugin_process() {
        // WebUI 每个 refresh_interval 就会拉一次状态；Idle 分支必须本地短路，
        // 否则「查状态」本身会把休眠的插件唤醒。
        let spy = Spy::with_status("Working");
        let lazy = LazyPlugin::new("spy".into(), spy.clone(), 60);

        assert_eq!(lazy.status().await.unwrap(), "Idle");
        assert_eq!(spy.status_calls.load(Ordering::Relaxed), 0);

        lazy.mark_crashed();
        assert_eq!(lazy.status().await.unwrap(), "Crashed");
        assert_eq!(spy.status_calls.load(Ordering::Relaxed), 0);

        lazy.clear_crashed();
        backdate_idle(&lazy, 600);
        assert!(lazy.maybe_sleep());
        assert_eq!(lazy.status().await.unwrap(), "Sleeping");
        assert_eq!(spy.status_calls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn running_status_relays_the_inner_plugin_verbatim() {
        let spy = Spy::with_status("Working on 3 msgs");
        let lazy = LazyPlugin::new("spy".into(), spy.clone(), 60);
        lazy.begin_call();

        assert_eq!(lazy.status().await.unwrap(), "Working on 3 msgs");
        assert_eq!(spy.status_calls.load(Ordering::Relaxed), 1);
        lazy.end_call();
        assert_eq!(lazy.status().await.unwrap(), "Idle", "在途归零后回到 Idle");
    }

    #[tokio::test]
    async fn blank_inner_status_is_normalised_to_running() {
        for answer in ["", "   ", "\t\n"] {
            let spy = Spy::with_status(answer);
            let lazy = LazyPlugin::new("spy".into(), spy, 60);
            lazy.begin_call();
            assert_eq!(
                lazy.status().await.unwrap(),
                "Running",
                "inner 返回空白时必须归一成 Running，否则上层判空会退回 Unknown"
            );
            lazy.end_call();
        }
    }

    #[tokio::test]
    async fn inner_status_error_maps_to_crashed_without_latching() {
        // 契约：inner 报错必须以 Ok("Crashed") 上报（不能让 WebUI 拿到 gRPC 异常），
        // 但只是本次调用的映射，不该把 crashed 标记持久化下去。
        let spy = Spy::that_fails_status();
        let lazy = LazyPlugin::new("spy".into(), spy.clone(), 60);
        lazy.begin_call();
        assert_eq!(lazy.status().await.unwrap(), "Crashed");
        lazy.end_call();

        assert_eq!(
            lazy.status().await.unwrap(),
            "Idle",
            "瞬时故障不该把 crashed 锁存下来"
        );
        assert!(
            !*lazy.crashed.lock().expect("lock"),
            "status() 不该写 crashed 标记"
        );
    }

    #[tokio::test]
    async fn descriptor_lookup_never_wakes_a_sleeping_plugin() {
        // 插件列表（GET /api/plugins）会为每个插件拉 descriptor；
        // 若这里 touch/wake，列表页本身就会把所有休眠插件唤醒。
        let spy = Spy::with_status("Working");
        let lazy = LazyPlugin::new("spy".into(), spy.clone(), 1);
        backdate_idle(&lazy, 600);
        assert!(lazy.maybe_sleep());

        let desc = lazy.descriptor().await.expect("descriptor 必须透传");
        assert_eq!(desc.plugin_id, "spy");
        assert_eq!(spy.descriptor_calls.load(Ordering::Relaxed), 1);
        assert!(lazy.is_sleeping(), "拉 descriptor 不该解除睡眠");
        assert_eq!(lazy.active_calls.load(Ordering::Relaxed), 0);
        assert_eq!(lazy.status().await.unwrap(), "Sleeping");
    }

    #[tokio::test]
    async fn handle_wakes_the_plugin_and_releases_the_slot() {
        let spy = Spy::with_status("Working");
        let lazy = LazyPlugin::new("spy".into(), spy.clone(), 1);
        backdate_idle(&lazy, 600);
        assert!(lazy.maybe_sleep());

        let res = lazy
            .handle(
                "cmd.echo",
                json!({"post_type": "message"}),
                None,
                "trace-1",
            )
            .await
            .expect("handle 必须透传 inner 的成功结果");
        assert!(res.handled);

        assert_eq!(spy.handle_calls.load(Ordering::Relaxed), 1);
        assert_eq!(
            spy.last_handle_listener.lock().expect("lock").as_str(),
            "cmd.echo"
        );
        assert!(!lazy.is_sleeping(), "真实调用必须把睡眠标记清掉");
        assert_eq!(
            lazy.active_calls.load(Ordering::Relaxed),
            0,
            "调用结束后必须归还名额"
        );
        assert_eq!(lazy.status().await.unwrap(), "Idle");
    }

    #[tokio::test]
    async fn invoke_and_configure_delegate_arguments_and_release_their_slots() {
        let spy = Spy::with_status("Working");
        let lazy = LazyPlugin::new("spy".into(), spy.clone(), 60);

        let out = lazy
            .invoke("get_group_info", json!({"group_id": 42}), "other.plugin")
            .await
            .expect("invoke 必须透传 inner 结果");
        assert_eq!(out["caller"], json!("other.plugin"));
        assert_eq!(out["echo"], json!({"group_id": 42}));
        assert_eq!(
            *spy.last_invoke.lock().expect("lock"),
            ("get_group_info".to_string(), "other.plugin".to_string())
        );

        lazy.configure(json!({"k": "v"}))
            .await
            .expect("configure 必须透传 inner 结果");
        assert_eq!(*spy.last_config.lock().expect("lock"), json!({"k": "v"}));

        assert_eq!(spy.invoke_calls.load(Ordering::Relaxed), 1);
        assert_eq!(spy.configure_calls.load(Ordering::Relaxed), 1);
        assert_eq!(
            lazy.active_calls.load(Ordering::Relaxed),
            0,
            "两类入口都要成对 begin/end"
        );
    }

    #[tokio::test]
    async fn failing_inner_call_still_releases_the_active_slot() {
        // 若错误路径漏掉 end_call，active_calls 只增不减：插件永远算繁忙、永不休眠。
        let spy = Spy::that_fails_handle();
        let lazy = LazyPlugin::new("spy".into(), spy.clone(), 1);

        let err = lazy
            .handle("cmd.x", json!({}), None, "trace-2")
            .await
            .expect_err("inner 的错误必须原样上抛");
        assert!(err.message.contains("handle boom"));

        assert_eq!(
            lazy.active_calls.load(Ordering::Relaxed),
            0,
            "失败路径也必须归还名额"
        );
        assert_eq!(lazy.status().await.unwrap(), "Idle");
        backdate_idle(&lazy, 600);
        assert!(lazy.maybe_sleep(), "失败过一次不该让插件从此不休眠");
    }

    #[tokio::test]
    async fn concurrent_in_flight_calls_are_all_counted() {
        let gate = Arc::new(Semaphore::new(0));
        let spy = Spy::gated(gate.clone());
        let lazy = LazyPlugin::new("spy".into(), spy.clone(), 1);

        let mut joiners = Vec::new();
        for _ in 0..2 {
            let lazy = lazy.clone();
            joiners.push(tokio::spawn(async move {
                lazy.handle("cmd.slow", json!({}), None, "trace")
                    .await
                    .expect("放行后应成功")
            }));
        }

        // 等两个调用真的进入 inner（在途计数已加）。
        for _ in 0..200 {
            if spy.handle_calls.load(Ordering::Relaxed) == 2 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(spy.handle_calls.load(Ordering::Relaxed), 2);
        assert_eq!(lazy.active_calls.load(Ordering::Relaxed), 2);

        backdate_idle(&lazy, 600);
        assert!(
            !lazy.maybe_sleep(),
            "只要有任一调用在途就不能休眠，否则另一个会被打断"
        );
        assert_eq!(lazy.status().await.unwrap(), "Running");

        gate.add_permits(2);
        for j in joiners {
            assert!(j.await.expect("task").handled);
        }

        assert_eq!(lazy.active_calls.load(Ordering::Relaxed), 0);
        assert_eq!(lazy.status().await.unwrap(), "Idle");
        assert!(lazy.maybe_sleep(), "两个调用都结束后才允许休眠");
    }

    #[tokio::test]
    async fn shutdown_delegates_without_resurrecting_the_plugin() {
        let spy = Spy::with_status("Working");
        let lazy = LazyPlugin::new("spy".into(), spy.clone(), 1);
        backdate_idle(&lazy, 600);
        assert!(lazy.maybe_sleep());

        lazy.shutdown().await.expect("shutdown 必须透传");
        assert_eq!(spy.shutdown_calls.load(Ordering::Relaxed), 1);
        assert!(
            lazy.is_sleeping(),
            "shutdown 只是转发给 inner，不该改宿主侧的生命周期标记"
        );
        assert_eq!(lazy.status().await.unwrap(), "Sleeping");
    }

    #[tokio::test]
    async fn inner_handle_exposes_the_original_plugin_instance() {
        // host 侧在 idle-stop 后会用 inner() 复用同一个插件句柄；
        // inner() 必须返回同一个实例，而不是再新建一层包装。
        let spy = Spy::with_status("Working");
        let lazy = LazyPlugin::new("spy".into(), spy.clone(), 60);
        let inner = lazy.inner();
        let spy_as_dyn: Arc<dyn Plugin> = spy;
        assert!(Arc::ptr_eq(&spy_as_dyn, &inner));
    }
}
