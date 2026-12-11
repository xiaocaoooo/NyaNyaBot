use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;

use chrono::Utc;
use cron::Schedule;
use parking_lot::RwLock;
use serde_json::json;
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::config::Store;
use crate::plugin::Manager;
use crate::pluginhost::PluginHost;

struct CronTask {
    handle: JoinHandle<()>,
}

pub struct Scheduler {
    pm: Arc<Manager>,
    store: Arc<Store>,
    host: Arc<PluginHost>,
    tasks: RwLock<HashMap<String, CronTask>>,
    running: RwLock<bool>,
}

impl Scheduler {
    pub fn new(pm: Arc<Manager>, store: Arc<Store>, host: Arc<PluginHost>) -> Arc<Self> {
        Arc::new(Self {
            pm,
            store,
            host,
            tasks: RwLock::new(HashMap::new()),
            running: RwLock::new(false),
        })
    }

    pub async fn register_all_plugins(self: &Arc<Self>) {
        let entries = self.pm.entries().await;
        for (pid, desc, _) in entries {
            self.register_plugin(&pid, &desc).await;
        }
    }

    pub async fn register_plugin(
        self: &Arc<Self>,
        plugin_id: &str,
        desc: &nyanyabot_proto::Descriptor,
    ) {
        self.unregister_plugin(plugin_id).await;
        if !*self.running.read() {
            // Tasks are created on start(); remember by re-scan.
            return;
        }
        for cron_item in &desc.crons {
            self.spawn_cron(plugin_id, cron_item).await;
        }
    }

    pub async fn unregister_plugin(&self, plugin_id: &str) {
        let keys: Vec<String> = self
            .tasks
            .read()
            .keys()
            .filter(|k| k.starts_with(&format!("{plugin_id}\0")))
            .cloned()
            .collect();
        let mut tasks = self.tasks.write();
        for key in keys {
            if let Some(t) = tasks.remove(&key) {
                t.handle.abort();
            }
        }
    }

    pub async fn refresh_plugin(self: &Arc<Self>, plugin_id: &str) {
        if let Some((_, desc, _)) = self
            .pm
            .entries()
            .await
            .into_iter()
            .find(|(id, _, _)| id == plugin_id)
        {
            self.register_plugin(plugin_id, &desc).await;
        } else {
            self.unregister_plugin(plugin_id).await;
        }
    }

    pub fn start(self: &Arc<Self>) {
        let mut running = self.running.write();
        if *running {
            return;
        }
        *running = true;
        drop(running);
        let this = Arc::clone(self);
        tokio::spawn(async move {
            this.register_all_plugins().await;
        });
    }

    async fn spawn_cron(
        self: &Arc<Self>,
        plugin_id: &str,
        cron_item: &nyanyabot_proto::CronListener,
    ) {
        let Ok(schedule) = Schedule::from_str(&cron_item.schedule) else {
            warn!(plugin_id = %plugin_id, schedule = %cron_item.schedule, "invalid cron");
            return;
        };
        let key = format!("{plugin_id}\0{}", cron_item.id);
        let store = self.store.clone();
        let host = self.host.clone();
        let pm = self.pm.clone();
        let plugin_id = plugin_id.to_string();
        let listener_id = cron_item.id.clone();
        let schedule_str = cron_item.schedule.clone();
        let cron_name = cron_item.name.clone();
        let handle = tokio::spawn(async move {
            loop {
                let cfg = store.get();
                if !cfg.is_plugin_enabled(&plugin_id)
                    || !cfg.is_cron_enabled(&plugin_id, &listener_id)
                {
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    continue;
                }
                let Some(next) = schedule.upcoming(Utc).next() else {
                    break;
                };
                let now = Utc::now();
                let dur = (next - now)
                    .to_std()
                    .unwrap_or(std::time::Duration::from_secs(1));
                tokio::time::sleep(dur).await;
                if pm.get(&plugin_id).await.is_none() {
                    break;
                }
                let trace_id = host.generate_trace_id();
                host.begin_trace(
                    &trace_id,
                    &plugin_id,
                    &listener_id,
                    "cron",
                    json!({
                        "schedule": schedule_str,
                        "cron_name": cron_name,
                    }),
                );
                info!(plugin_id = %plugin_id, cron_id = %listener_id, "cron fired");
                // ensure_awake may restart and re-register; fetch live handle after wake.
                let handle_res = match host.ensure_awake_plugin(&plugin_id).await {
                    Ok(live) => {
                        // Go buildCronEvent parity.
                        let event = json!({
                            "post_type": "cron",
                            "time": 0,
                            "self_id": 0,
                            "plugin_id": plugin_id,
                            "cron_id": listener_id,
                            "cron_name": cron_name,
                            "cron_schedule": schedule_str,
                        });
                        live.handle(&listener_id, event, None, &trace_id).await
                    }
                    Err(err) => {
                        warn!(plugin_id = %plugin_id, error = %err, "ensure_awake failed");
                        Err(nyanyabot_proto::StructuredError::internal(err.to_string()))
                    }
                };
                let (ok, err_msg) = match &handle_res {
                    Ok(_) => (true, String::new()),
                    Err(err) => {
                        warn!(plugin_id = %plugin_id, error = %err, "cron handle failed");
                        (false, err.to_string())
                    }
                };
                host.end_trace(&trace_id, ok, err_msg);
            }
        });
        self.tasks.write().insert(key, CronTask { handle });
    }

    pub async fn stop(&self) {
        *self.running.write() = false;
        let tasks = std::mem::take(&mut *self.tasks.write());
        for (_, t) in tasks {
            t.handle.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PluginControl;
    use crate::onebot::ob11::ApiResponse;
    use crate::plugin::Plugin;
    use crate::pluginhost::PluginHost;
    use crate::pluginhost::host_service::CallOneBotFn;
    use crate::stats::Stats;
    use async_trait::async_trait;
    use nyanyabot_proto::{CommandMatch, CronListener, Descriptor, HandleResult, StructuredError};
    use serde_json::Value;
    use std::time::Duration;
    use tempfile::TempDir;

    /// 只为满足 `Manager::register` 需要的句柄。cron 的触发路径会先调
    /// `PluginHost::ensure_awake_plugin`，而它在 `running` 表里没有条目时
    /// 直接 `bail!("plugin not running: ...")`（process.rs:780），**不会**拉起子进程，
    /// 因此这里不需要真的可调用实现。
    struct Dummy;

    #[async_trait]
    impl Plugin for Dummy {
        async fn descriptor(&self) -> Result<Descriptor, StructuredError> {
            Ok(Descriptor::default())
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
            Ok("OK".into())
        }
        async fn shutdown(&self) -> Result<(), StructuredError> {
            Ok(())
        }
    }

    fn cron(id: &str, schedule: &str) -> CronListener {
        CronListener {
            name: id.into(),
            id: id.into(),
            description: String::new(),
            schedule: schedule.into(),
            handler: "h".into(),
        }
    }

    fn desc(plugin_id: &str, crons: Vec<CronListener>) -> Descriptor {
        Descriptor {
            plugin_id: plugin_id.into(),
            name: plugin_id.into(),
            version: "1".into(),
            author: "a".into(),
            description: "d".into(),
            crons,
            ..Default::default()
        }
    }

    struct Fixture {
        sched: Arc<Scheduler>,
        pm: Arc<Manager>,
        store: Arc<Store>,
        /// 必须持有：`Store` 的 config.json 写在这个目录里，提前析构会让 update 失败。
        _dir: TempDir,
    }

    async fn fixture() -> Fixture {
        let dir = TempDir::new().expect("tempdir");
        let store = Store::new(dir.path()).expect("store");
        let pm = Manager::new();
        let stats = Stats::new();
        let call_onebot: CallOneBotFn =
            Arc::new(|_a, _p, _s, _t| Box::pin(async move { Ok(ApiResponse::default()) }));
        let host = PluginHost::new(pm.clone(), store.clone(), stats, call_onebot)
            .await
            .expect("host");
        let sched = Scheduler::new(pm.clone(), store.clone(), host);
        Fixture {
            sched,
            pm,
            store,
            _dir: dir,
        }
    }

    /// 任务表的键序不稳定，排序后比较，保证失败信息可读。
    fn keys(s: &Scheduler) -> Vec<String> {
        let mut v: Vec<String> = s.tasks.read().keys().cloned().collect();
        v.sort();
        v
    }

    /// 与 `start()` 对 `running` 的赋值等价（mod.rs:96），但**不**触发 `start()` 里
    /// spawn 的那次「扫描全部插件」。用来单独观察 `register_plugin` 自身的行为。
    fn mark_running(s: &Scheduler) {
        *s.running.write() = true;
    }

    fn set_enabled(store: &Store, plugin_id: &str, enabled: bool) {
        store
            .update(|cfg| {
                cfg.plugin_controls.insert(
                    plugin_id.into(),
                    PluginControl {
                        enabled: Some(enabled),
                        ..Default::default()
                    },
                );
            })
            .expect("update config");
    }

    /// 有将来 occurrence 的表达式：每分钟第 0 秒。
    const EVERY_MINUTE: &str = "0 * * * * *";
    /// 能解析、但**永远没有**下一次：2 月没有 31 号。
    const IMPOSSIBLE_DAY: &str = "0 0 0 31 2 *";
    /// 能解析、但下一次早已过去（年份字段是硬上限 1970..=2100 内的过去值）。
    const EXPIRED_YEAR: &str = "0 0 0 1 1 * 2000";

    /// 从 `start()` 返回到「扫描任务把任务表填满」之间没有任何同步点，
    /// 所以有界地让出调度直到形状符合预期。**只用 yield_now，不用 sleep**：
    /// 收敛不到就红，不会靠时序赌运气。
    async fn wait_keys(s: &Scheduler, want: &[&str]) {
        let want: Vec<String> = want.iter().map(|k| k.to_string()).collect();
        for _ in 0..8 {
            if keys(s) == want {
                return;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(keys(s), want, "任务表未在有限次让出后达到预期形状");
    }

    /// 有界等待某个 cron 任务自行退出。
    /// `start_paused` 下 `tokio::time::sleep` 走虚拟时钟，运行时无事可做时会把时钟
    /// 直接推到最早的定时器，所以 120 虚拟秒是瞬时的；它的真正作用是
    /// **把「永远等不到退出」从挂死变成确定的失败**（上限取 120 秒是因为
    /// `EVERY_MINUTE` 距下一次触发最多 60 真实秒，这里换算成虚拟时间）。
    async fn exited(handle: JoinHandle<()>) -> bool {
        matches!(
            tokio::time::timeout(Duration::from_secs(120), handle).await,
            Ok(Ok(()))
        )
    }

    #[tokio::test(start_paused = true)]
    async fn a_valid_schedule_installs_one_task_per_listener_under_a_plugin_scoped_key() {
        let f = fixture().await;
        mark_running(&f.sched);
        f.sched
            .register_plugin(
                "p",
                &desc(
                    "p",
                    vec![cron("c1", EVERY_MINUTE), cron("c2", "0 0 * * * *")],
                ),
            )
            .await;
        // 键形状本身就是契约：`\0` 分隔符 + 「插件 id 在前」，
        // 少了它就没有下面 unregistering_* 那条前缀隔离（见 mod.rs:66 与 :113）。
        assert_eq!(
            keys(&f.sched),
            vec!["p\0c1".to_string(), "p\0c2".to_string()]
        );
    }

    /// 一条写错的表达式只该淹掉它自己。若 `spawn_cron` 的解析失败改成向上传播
    /// （或 `register_plugin` 的循环因此中断），插件里**其余**定时任务会一起消失，
    /// 症状是「改了个不相关的 cron 笔误后，日报再也没发过」。
    #[tokio::test(start_paused = true)]
    async fn an_unparseable_schedule_drops_only_that_listener_not_its_siblings() {
        let f = fixture().await;
        mark_running(&f.sched);
        f.sched
            .register_plugin(
                "p",
                &desc(
                    "p",
                    vec![
                        cron("broken", "not a cron"),
                        cron("ok", EVERY_MINUTE),
                        cron("also_broken", "* * *"),
                    ],
                ),
            )
            .await;
        assert_eq!(
            keys(&f.sched),
            vec!["p\0ok".to_string()],
            "解析失败必须逐条跳过，不能连带丢掉同插件其它 cron"
        );
    }

    /// 卸载插件 A 绝不能顺手停掉插件 B。键是 `{plugin_id}\0{cron_id}`，
    /// 过滤时用的是**带分隔符**的前缀 `{plugin_id}\0`（mod.rs:66）。
    /// 若有人把它简化成 `starts_with(plugin_id)`，id 为 "ab" 的插件会被 "a" 命中，
    /// 症状是「禁用了一个插件，另一个名字更长的插件的定时任务也静默停了」，
    /// 而且没有任何日志指向这次误删。
    #[tokio::test(start_paused = true)]
    async fn unregistering_a_plugin_never_touches_one_whose_id_merely_starts_with_it() {
        let f = fixture().await;
        mark_running(&f.sched);
        f.sched
            .register_plugin("a", &desc("a", vec![cron("x", EVERY_MINUTE)]))
            .await;
        f.sched
            .register_plugin("ab", &desc("ab", vec![cron("y", EVERY_MINUTE)]))
            .await;
        assert_eq!(
            keys(&f.sched),
            vec!["a\0x".to_string(), "ab\0y".to_string()]
        );

        f.sched.unregister_plugin("a").await;
        assert_eq!(
            keys(&f.sched),
            vec!["ab\0y".to_string()],
            "前缀必须带分隔符 \\0：否则摘掉插件 \"a\" 会连带摘掉插件 \"ab\" 的任务"
        );
    }

    /// 重注册必须是**换掉**旧任务，而不是「键已存在就跳过」。
    /// 可观察做法：第一次装一个永不满足的表达式（任务会自己退出，`is_finished` 变真），
    /// 第二次换成合法表达式。若第二次没真的替换，任务表里留下的仍是那个已退出的旧句柄，
    /// `is_finished()` 会保持 true。
    /// 症状：在 WebUI 里改了 cron 表达式，旧表达式照旧触发、新表达式永不生效。
    #[tokio::test(start_paused = true)]
    async fn registering_the_same_plugin_twice_replaces_the_task_instead_of_keeping_the_old_one() {
        let f = fixture().await;
        mark_running(&f.sched);
        set_enabled(&f.store, "p", true);
        // 注意：这里不把 "p" 注册进 Manager —— register_plugin 不依赖 Manager，
        // 而插件不在注册表里可以保证「万一被唤醒」也只会走 break，不会去碰 PluginHost。
        f.sched
            .register_plugin("p", &desc("p", vec![cron("c", IMPOSSIBLE_DAY)]))
            .await;

        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        let before = f
            .sched
            .tasks
            .read()
            .get("p\0c")
            .map(|t| t.handle.is_finished())
            .expect("第一次注册应有任务");
        assert!(
            before,
            "永不满足的表达式应已让任务自行退出（见 a_cron_that_can_never_fire）"
        );

        f.sched
            .register_plugin("p", &desc("p", vec![cron("c", EVERY_MINUTE)]))
            .await;
        let after = f
            .sched
            .tasks
            .read()
            .get("p\0c")
            .map(|t| t.handle.is_finished())
            .expect("重注册后键必须还在");
        assert!(
            !after,
            "同键上留下的必须是新任务；仍是旧句柄说明 register 跳过了替换"
        );
        assert_eq!(keys(&f.sched), vec!["p\0c".to_string()], "不得出现第二条");
    }

    /// `register_plugin` 的两半要分别钉住（mod.rs:51 先注销、mod.rs:52 再判 running）：
    /// 调度器**已停**时，它必须①不再装任何新任务，②但仍然把该插件的旧任务摘掉。
    /// 少了 ①，「stop 之后插件重载」会把定时器装回一个已停的调度器，
    /// 表现为定时消息关不掉；少了 ②，停止后旧任务会一直挂到进程结束。
    #[tokio::test(start_paused = true)]
    async fn registering_while_stopped_installs_nothing_but_still_clears_previous_tasks() {
        let f = fixture().await;
        mark_running(&f.sched);
        f.sched
            .register_plugin("p", &desc("p", vec![cron("c", EVERY_MINUTE)]))
            .await;
        assert_eq!(keys(&f.sched), vec!["p\0c".to_string()]);

        // 停掉调度器（不经由 stop()，以便单独观察 running 这道闸）
        *f.sched.running.write() = false;
        f.sched
            .register_plugin("p", &desc("p", vec![cron("c", EVERY_MINUTE)]))
            .await;
        assert!(
            keys(&f.sched).is_empty(),
            "running=false 时不得装回任务，且原有的那一条也必须被开头的 unregister 摘掉"
        );
    }

    /// `start()` 的 running 提前返回（mod.rs:93-95）保证重复 start 不会二次扫描。
    /// 若这道闸失效，两次 `register_all_plugins` 会各插一遍任务；因为键相同，
    /// 第二条会**替换**第一条并 abort 掉它——最终任务数仍对，但中途会出现
    /// 「旧任务被 abort、新任务从下一个 tick 重新等起」的抖动；
    /// 而真正会红的是下面这条断言：扫描任务被 spawn 了两次，
    /// 一旦 unregister/insert 之间被交错，就会有插件整段任务被自己摘掉。
    #[tokio::test(start_paused = true)]
    async fn a_second_start_does_not_scan_again() {
        let f = fixture().await;
        f.pm.register(
            Arc::new(Dummy),
            desc(
                "p",
                vec![cron("c1", EVERY_MINUTE), cron("c2", EVERY_MINUTE)],
            ),
        )
        .await
        .expect("register");

        f.sched.start();
        f.sched.start();
        wait_keys(&f.sched, &["p\0c1", "p\0c2"]).await;
        // 再让出几轮：若第二次 start 真的又扫了一遍，这中间会看到任务被摘掉后的空窗
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            keys(&f.sched),
            vec!["p\0c1".to_string(), "p\0c2".to_string()]
        );
    }

    /// `start()` 的唯一实质工作是 `register_all_plugins`，它遍历 `pm.entries()`。
    /// 漏掉某只插件（例如有人在遍历里加了 early return / 只取第一个）会让
    /// 那只插件的所有 cron 在宿主重启后集体静默——WebUI 里看得到监听器、日志无异常。
    #[tokio::test(start_paused = true)]
    async fn start_installs_every_cron_of_every_registered_plugin() {
        let f = fixture().await;
        f.pm.register(
            Arc::new(Dummy),
            desc(
                "one",
                vec![cron("a", EVERY_MINUTE), cron("b", EVERY_MINUTE)],
            ),
        )
        .await
        .expect("register one");
        f.pm.register(Arc::new(Dummy), desc("two", vec![cron("c", EVERY_MINUTE)]))
            .await
            .expect("register two");

        f.sched.start();
        wait_keys(&f.sched, &["one\0a", "one\0b", "two\0c"]).await;
        // 结论在本函数体里再写一遍：`wait_keys` 内部也会断言，但断言只存在于
        // helper 里的测试，将来调用点被误删就变成一条空测试。
        assert_eq!(
            keys(&f.sched),
            vec![
                "one\0a".to_string(),
                "one\0b".to_string(),
                "two\0c".to_string()
            ],
            "两只插件的 3 条 cron 必须全部装配"
        );
    }

    /// 描述符里根本没有 crons 的插件不该产生任务；而**没有 cron 的插件**也不能
    /// 让 `register_all_plugins` 提前退出（否则排在它后面的插件全都不会被装配）。
    #[tokio::test(start_paused = true)]
    async fn a_plugin_without_crons_contributes_nothing_and_does_not_stop_the_scan() {
        let f = fixture().await;
        f.pm.register(Arc::new(Dummy), desc("empty", vec![]))
            .await
            .expect("register empty");
        f.pm.register(
            Arc::new(Dummy),
            desc("later", vec![cron("c", EVERY_MINUTE)]),
        )
        .await
        .expect("register later");

        f.sched.start();
        wait_keys(&f.sched, &["later\0c"]).await;
        assert_eq!(
            keys(&f.sched),
            vec!["later\0c".to_string()],
            "空 crons 的插件自己不该产出任务，也不能中断对后续插件的扫描"
        );
    }

    /// 2 月 31 日这类表达式**能通过解析**（cron 0.15 只逐字段校验 1..=31 / 1..=12），
    /// 但 `upcoming(Utc)` 找不到任何 occurrence ⇒ 返回 `None` ⇒ mod.rs:131 直接 `break`。
    /// 这里锁定「任务确实自行退出」这一现状；**它的静默**（无 warn、外部状态不变）
    /// 记在报告 §5-A：用户看到的症状是「这条 cron 在某次重启后再也没触发过，日志一片祥和」。
    #[tokio::test(start_paused = true)]
    async fn a_cron_that_can_never_fire_again_ends_its_task() {
        let f = fixture().await;
        mark_running(&f.sched);
        set_enabled(&f.store, "p", true);
        // 关键：把 "p" **留在注册表里**，好让 mod.rs:138 那道 pm.get() 检查不可能成为
        // 退出原因。这样任务仍然退出，就只能是 L130-131 那条 break 干的。
        f.pm.register(Arc::new(Dummy), desc("p", vec![cron("c", IMPOSSIBLE_DAY)]))
            .await
            .expect("register");
        f.sched
            .register_plugin("p", &desc("p", vec![cron("c", IMPOSSIBLE_DAY)]))
            .await;
        assert_eq!(
            f.pm.plugin_ids().await,
            vec!["p".to_string()],
            "前提检查：注册表里只有这一只插件，否则这条测试会退化为对 L139 的断言"
        );

        let handle = f
            .sched
            .tasks
            .write()
            .remove("p\0c")
            .expect("任务应已登记")
            .handle;
        assert!(
            exited(handle).await,
            "永不满足的表达式必须让任务退出（现状是静默 break，见 §5-A）"
        );
    }

    /// 实跑判定两条**看起来一样**的坏表达式各自走哪条分支，这是上面两条 break 测试的保险：
    /// - `0 0 0 1 1 * 2101` 超出 cron 库的年份上界（1970..=2100）⇒ **解析期**就失败
    ///   ⇒ 走 mod.rs:109，任务表里根本不会有条目；
    /// - `0 0 0 1 1 * 2000` 在界内 ⇒ 解析成功 ⇒ 任务被建出来，之后才发现没有 occurrence。
    ///
    /// 断言的是**任务表形状**（生产行为），不是库的错误文案，所以 cron 升版换报错
    /// 措辞不会红；而若哪天它把过去年份也改成解析期拒绝，这条会先红，
    /// 而不是让上面那两条「任务自行退出」的测试悄悄退化成对别的分支的空断言。
    #[tokio::test(start_paused = true)]
    async fn an_out_of_range_year_never_builds_a_task_while_a_past_year_does() {
        let f = fixture().await;
        mark_running(&f.sched);
        f.sched
            .register_plugin(
                "p",
                &desc(
                    "p",
                    vec![
                        cron("past_year", EXPIRED_YEAR),
                        cron("out_of_range_year", "0 0 0 1 1 * 2101"),
                    ],
                ),
            )
            .await;
        assert_eq!(
            keys(&f.sched),
            vec!["p\0past_year".to_string()],
            "越界年份必须停在解析分支（不建任务），过期年份要能建出任务——
             两者若落到同一分支，上面两条 break 测试就都测不到 L131 了"
        );
    }

    /// 同上，但走「年份字段已经过去」这条路——这是**最真实**的用户事故：
    /// 一次性任务写成 `... 2024`，宿主升到 2025 年后它悄悄消失。
    /// 两条路分开写是因为它们在 cron 库里失败的位置不同
    /// （前者是 day-of-month 区间为空，后者是 year 区间为空），
    /// 只锁一条的话另一条回归不会红。
    #[tokio::test(start_paused = true)]
    async fn a_cron_whose_only_occurrence_is_in_the_past_ends_its_task_too() {
        let f = fixture().await;
        mark_running(&f.sched);
        set_enabled(&f.store, "p", true);
        f.pm.register(Arc::new(Dummy), desc("p", vec![cron("c", EXPIRED_YEAR)]))
            .await
            .expect("register");
        f.sched
            .register_plugin("p", &desc("p", vec![cron("c", EXPIRED_YEAR)]))
            .await;
        assert_eq!(
            f.pm.plugin_ids().await,
            vec!["p".to_string()],
            "前提检查：插件仍在注册表里 ⇒ 退出只能来自 L131，不能来自插件消失"
        );

        let handle = f
            .sched
            .tasks
            .write()
            .remove("p\0c")
            .expect("任务应已登记")
            .handle;
        assert!(
            exited(handle).await,
            "过期年份同样要让任务退出，且同样不得留下任何告警以外的状态"
        );
    }

    /// 合法表达式的任务**不会**立刻退出——它是睡到触发点。这条是给上面两条
    /// 「任务退出了」做对照的：没有它，「任何任务都活不过第一次轮询」这种
    /// 灾难性回归（等价于所有 cron 全灭）也会让那两条测试通过。
    #[tokio::test(start_paused = true)]
    async fn a_schedule_with_a_future_occurrence_stays_parked() {
        let f = fixture().await;
        mark_running(&f.sched);
        set_enabled(&f.store, "p", true);
        f.sched
            .register_plugin("p", &desc("p", vec![cron("c", EVERY_MINUTE)]))
            .await;
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        let finished = f
            .sched
            .tasks
            .read()
            .get("p\0c")
            .map(|t| t.handle.is_finished())
            .expect("任务应已登记");
        assert!(
            !finished,
            "有未来 occurrence 的任务必须仍在等触发，而不是已退出"
        );
    }

    /// 禁用态下的空转轮询（mod.rs:124-129）每圈**重新读一次配置**，
    /// 所以运行中把插件从停用改成启用，最迟一圈就该看到行为变化。
    /// 若有人把 `store.get()` 提到循环外（"优化"成只读一次），
    /// 症状是「WebUI 里启用了插件，cron 到重启才生效」；
    /// 反过来若轮询间隔写成 0，这里会退化成满 CPU 忙等。
    #[tokio::test(start_paused = true)]
    async fn a_parked_cron_notices_that_the_plugin_got_enabled_on_its_next_poll() {
        let f = fixture().await;
        mark_running(&f.sched);
        // 先保持默认（配置里没有条目 => 停用，见 config/mod.rs:597 的 Some(true) 判定）
        f.sched
            .register_plugin("p", &desc("p", vec![cron("c", IMPOSSIBLE_DAY)]))
            .await;
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        assert!(
            f.sched
                .tasks
                .read()
                .get("p\0c")
                .is_some_and(|t| !t.handle.is_finished()),
            "停用时只能停在轮询分支里，不能提前退出（提前退出等于 cron 永久失效）"
        );

        set_enabled(&f.store, "p", true);
        let handle = f
            .sched
            .tasks
            .write()
            .remove("p\0c")
            .expect("停用时任务应仍在表里")
            .handle;
        // 启用后：下一圈轮询越过闸门 => upcoming() 为 None => break => 任务退出。
        // 「退出」就是它确实重新读了配置、越过了 disabled 分支的证据。
        assert!(
            exited(handle).await,
            "配置改成启用后，正在轮询的任务必须在下一圈读到新配置"
        );
    }

    /// 插件从注册表消失后，cron 任务必须在醒来时发现并**自行退出**（mod.rs:138-140）。
    /// 这条覆盖了「等不到触发」的整类断言：不依赖墙钟时刻，只断言退出。
    /// 症状（若这道检查被删或挪到 handle 之后）：插件卸载/替换失败后它的定时器残留，
    /// 每次到点都去唤醒一个已经不存在的插件，表现为日志里反复出现幽灵唤醒。
    #[tokio::test(start_paused = true)]
    async fn a_cron_whose_plugin_left_the_registry_stops_waiting_by_itself() {
        let f = fixture().await;
        mark_running(&f.sched);
        set_enabled(&f.store, "p", true);
        // "p" 从不进 Manager：睡到触发点后 pm.get() 必然是 None
        f.sched
            .register_plugin("p", &desc("p", vec![cron("c", EVERY_MINUTE)]))
            .await;

        let handle = f
            .sched
            .tasks
            .write()
            .remove("p\0c")
            .expect("任务应已登记")
            .handle;
        assert!(
            exited(handle).await,
            "插件不在注册表里时，任务必须睡到触发点后自己收尾，不能无限循环"
        );
    }

    /// `refresh_plugin` 的两条分支：描述符还在 ⇒ 用**新描述符**重装；
    /// 已经查不到 ⇒ 只摘任务。少了后者，卸载插件时它的 cron 会留在表里；
    /// 前者若读的是旧描述符（比如把 entries 快照缓存在别处），
    /// 用户改完 cron 列表会看到「旧的还在跑、新的没起来」。
    #[tokio::test(start_paused = true)]
    async fn refresh_uses_the_live_descriptor_and_an_unknown_id_only_clears() {
        let f = fixture().await;
        mark_running(&f.sched);
        f.pm.register(Arc::new(Dummy), desc("p", vec![cron("old", EVERY_MINUTE)]))
            .await
            .expect("register");
        let current = f.pm.list().await[0].clone();
        f.sched.register_plugin("p", &current).await;
        assert_eq!(keys(&f.sched), vec!["p\0old".to_string()]);

        f.pm.update_descriptor("p", desc("p", vec![cron("new", EVERY_MINUTE)]))
            .await;
        f.sched.refresh_plugin("p").await;
        assert_eq!(
            keys(&f.sched),
            vec!["p\0new".to_string()],
            "refresh 必须按当前描述符重建，旧 cron_id 不得残留"
        );

        // 未知 id：既不能凭空造任务，也不能顺手把别人的任务清了
        f.sched.refresh_plugin("ghost").await;
        assert_eq!(keys(&f.sched), vec!["p\0new".to_string()]);

        // 已知 id 且已从注册表消失：必须摘掉它的任务
        f.pm.unregister("p").await;
        f.sched.refresh_plugin("p").await;
        assert!(
            keys(&f.sched).is_empty(),
            "插件已注销时 refresh 等价于 unregister"
        );
    }

    /// `stop()` 必须同时做两件事：把 running 落下闸、清空任务表
    /// （mod.rs:187-191）。这里能观察到的就是这两条；
    /// **注意**：任务是否真被 `abort()` 掉在本轮无法证明——`CronTask` 交出
    /// `JoinHandle` 后没有第二个观察者（派发点又不可注入），
    /// 若有人删掉 `t.handle.abort()` 只留 `remove`，**没有任何测试会红**。
    /// 这一条记在报告 §5-B，属于「不可观察 ⇒ 不可测」。
    #[tokio::test(start_paused = true)]
    async fn stop_closes_the_gate_and_empties_the_task_table() {
        let f = fixture().await;
        f.pm.register(Arc::new(Dummy), desc("p", vec![cron("c", EVERY_MINUTE)]))
            .await
            .expect("register");
        f.sched.start();
        wait_keys(&f.sched, &["p\0c"]).await;

        f.sched.stop().await;
        assert!(keys(&f.sched).is_empty(), "stop 后任务表必须清空");
        assert!(
            !*f.sched.running.read(),
            "stop 必须落下 running 闸，否则后续 register_plugin 会把定时器装回来"
        );
        // 闸生效的直接证据：停机后再注册不再产生任务
        f.sched
            .register_plugin("p", &desc("p", vec![cron("c", EVERY_MINUTE)]))
            .await;
        assert!(keys(&f.sched).is_empty(), "stop 之后不得再装任务");
    }

    /// `start()` 把扫描 spawn 出去了，所以「start 之后立刻 stop」是完全可能的时序
    /// （开机配置校验失败即关停、快速重启都会走到）。此时扫描迟到，
    /// 必须靠 `register_plugin` 开头那道 running 判断（mod.rs:52）拦住，
    /// 否则会把 cron 任务装进一个已经停掉的调度器里，而且再也没人 abort 它们——
    /// 症状是「进程还活着、调度器已停，但定时消息照发」。
    /// 这条断言的是**迟到扫描一无所获**，且它不依赖任何墙钟等待。
    #[tokio::test(start_paused = true)]
    async fn a_stop_racing_the_delayed_start_scan_leaves_no_tasks_behind() {
        let f = fixture().await;
        f.pm.register(Arc::new(Dummy), desc("p", vec![cron("c", EVERY_MINUTE)]))
            .await
            .expect("register");

        f.sched.start();
        // 故意在扫描任务被调度到之前就把调度器停掉
        f.sched.stop().await;
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(
            keys(&f.sched).is_empty(),
            "迟到的 register_all_plugins 必须被 running 闸拦住，不得留下任务"
        );
    }
}
