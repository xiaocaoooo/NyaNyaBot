use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use nyanyabot_proto::pb::host_service_server::HostServiceServer;
use nyanyabot_proto::pb::plugin_service_client::PluginServiceClient;
use nyanyabot_proto::pb::{
    AttachHostRequest, ConfigureRequest, DescribeRequest, HandleRequest, InvokeRequest,
    ShutdownRequest, StatusRequest,
};
use nyanyabot_proto::{
    CommandMatch, Descriptor, PROTOCOL_VERSION, Readiness, StructuredError, TokenInterceptor,
    ensure_descriptor_arrays, generate_token,
};
use serde_json::{Value, json};
use std::sync::RwLock;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, mpsc};
use tonic::Request;
use tonic::transport::{Channel, Server};
use tracing::{error, info, warn};

use super::host_service::{HostServiceImpl, SharedHostState};
use super::lazy::LazyPlugin;
use crate::config::{AppConfig, Store, merge_process_env};
use crate::plugin::{Manager, Plugin};
use crate::stats::Stats;
use crate::triggerlog::Recorder as TriggerRecorder;

const START_TIMEOUT: Duration = Duration::from_secs(10);

type AuthedPluginClient =
    PluginServiceClient<tonic::service::interceptor::InterceptedService<Channel, TokenInterceptor>>;

#[allow(dead_code)]
struct RunningPlugin {
    plugin_id: String,
    exe_path: PathBuf,
    child: Child,
    client: AuthedPluginClient,
    plugin_token: String,
    host_token: String,
    descriptor: Descriptor,
    lazy: Arc<LazyPlugin>,
}

#[allow(dead_code)]
pub struct PluginHost {
    pm: Arc<Manager>,
    store: Arc<Store>,
    stats: Arc<Stats>,
    host_state: SharedHostState,
    host_addr: Arc<RwLock<String>>,
    running: Mutex<HashMap<String, RunningPlugin>>,
    by_path: Mutex<HashMap<PathBuf, Vec<String>>>,
    trigger_recorder: RwLock<Option<Arc<TriggerRecorder>>>,
    traces: RwLock<HashMap<String, TraceRecord>>,
    restart_tx: mpsc::UnboundedSender<(PathBuf, String)>,
    _host_server: Mutex<Option<tokio::task::JoinHandle<()>>>,
    _restart_worker: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct TraceRecord {
    pub trace_id: String,
    pub plugin_id: String,
    pub listener_id: String,
    pub trace_type: String,
    pub data: Value,
    pub start: chrono::DateTime<chrono::Utc>,
}

impl PluginHost {
    pub async fn new(
        pm: Arc<Manager>,
        store: Arc<Store>,
        stats: Arc<Stats>,
        call_onebot: super::host_service::CallOneBotFn,
    ) -> Result<Arc<Self>> {
        let host_state = SharedHostState {
            plugin_manager: pm.clone(),
            stats: stats.clone(),
            store: store.clone(),
            tokens: Arc::new(RwLock::new(HashMap::new())),
            call_onebot,
            plugin_sent: Arc::new(RwLock::new(HashMap::new())),
            ensure_awake: Arc::new(RwLock::new(None)),
            command_reactions: crate::reaction::CommandReactionTracker::new(),
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let host_addr = format!("127.0.0.1:{}", addr.port());
        let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
        let svc = HostServiceServer::new(HostServiceImpl {
            state: host_state.clone(),
        });
        let handle = tokio::spawn(async move {
            if let Err(err) = Server::builder()
                .add_service(svc)
                .serve_with_incoming(incoming)
                .await
            {
                error!(error = %err, "host gRPC server error");
            }
        });

        let (restart_tx, mut restart_rx) = mpsc::unbounded_channel::<(PathBuf, String)>();
        let host = Arc::new(Self {
            pm,
            store,
            stats,
            host_state,
            host_addr: Arc::new(RwLock::new(host_addr)),
            running: Mutex::new(HashMap::new()),
            by_path: Mutex::new(HashMap::new()),
            trigger_recorder: RwLock::new(None),
            traces: RwLock::new(HashMap::new()),
            restart_tx,
            _host_server: Mutex::new(Some(handle)),
            _restart_worker: Mutex::new(None),
        });
        let worker_host = Arc::clone(&host);
        let worker = tokio::spawn(async move {
            while let Some((exe, plugin_id)) = restart_rx.recv().await {
                tokio::time::sleep(Duration::from_millis(200)).await;
                match worker_host.restart_plugin_at(&exe, &plugin_id).await {
                    Ok(()) => {
                        info!(path = %exe.display(), plugin_id = %plugin_id, "plugin auto-restarted")
                    }
                    Err(err) => {
                        error!(path = %exe.display(), plugin_id = %plugin_id, error = %err, "plugin auto-restart failed")
                    }
                }
            }
        });
        *host._restart_worker.lock().await = Some(worker);

        // Allow HostService CallDependency to wake idle-stopped plugins.
        let wake_host = Arc::clone(&host);
        *host.host_state.ensure_awake.write().unwrap() =
            Some(Arc::new(move |plugin_id: String| {
                let h = Arc::clone(&wake_host);
                Box::pin(async move {
                    h.ensure_awake(&plugin_id)
                        .await
                        .map_err(|e| format!("{e:#}"))
                })
            }));

        Ok(host)
    }

    pub fn set_trigger_recorder(&self, recorder: Arc<TriggerRecorder>) {
        *self.trigger_recorder.write().unwrap() = Some(recorder);
    }

    pub fn host_addr(&self) -> String {
        self.host_addr.read().unwrap().clone()
    }

    pub fn command_reactions(&self) -> &crate::reaction::CommandReactionTracker {
        &self.host_state.command_reactions
    }

    pub fn call_onebot_fn(&self) -> super::host_service::CallOneBotFn {
        self.host_state.call_onebot.clone()
    }

    pub fn store(&self) -> Arc<Store> {
        self.store.clone()
    }

    pub fn generate_trace_id(&self) -> String {
        uuid::Uuid::new_v4().to_string()
    }

    pub fn begin_trace(
        &self,
        trace_id: &str,
        plugin_id: &str,
        listener_id: &str,
        trace_type: &str,
        data: Value,
    ) {
        // 记录先在锁**外**构造好：取锁之后的临界区里只剩 `insert` 一句，
        // 不再夹着 `Utc::now()` 之类的系统调用，panic 无从发生。
        let record = TraceRecord {
            trace_id: trace_id.to_string(),
            plugin_id: plugin_id.to_string(),
            listener_id: listener_id.to_string(),
            trace_type: trace_type.to_string(),
            data,
            start: chrono::Utc::now(),
        };
        // 中毒恢复（D-2）：`traces` 是互不相关的 `trace_id -> TraceRecord` 映射，
        // 单条记录半更新不会污染其它记录，所以对这把锁而言
        // **丢一次追踪远好于永久停摆**。
        let mut traces = match self.traces.write() {
            Ok(guard) => guard,
            Err(poisoned) => {
                warn!(
                    target: "pluginhost",
                    "traces 写锁已中毒（此前有 panic 发生在持锁期间），本次恢复使用"
                );
                poisoned.into_inner()
            }
        };
        traces.insert(trace_id.to_string(), record);
    }

    pub fn end_trace(&self, trace_id: &str, success: bool, error_message: impl Into<String>) {
        let error_message = error_message.into();
        // 临界区收紧（D-2 的第一处修法）：写守卫**只**在 `remove()` 期间存在，取到值
        // 立刻释放。原先写成 `if let Some(record) = self.traces.write().unwrap()
        // .remove(trace_id) && let Some(rec) = ..`，edition 2024 下 let-chain 的
        // scrutinee 临时量活到整条语句结束，那把写守卫于是横跨下面的数据整形与
        // `tokio::spawn` —— 任一处 panic 都会把 `traces` 永久毒化，此后每一次
        // begin/end 都在 `.unwrap()` 上恐慌；而它们住在 dispatch/cron 任务内部，
        // tokio 在任务边界吞掉 panic，`handle()` 的 panic 也不会让插件进程退出，
        // 结果就是全部插件的触发追踪永久静默且零外部信号。
        // `remove` 仍在判断之前无条件执行，所以未知 id / 无 recorder 的既有语义不变。
        let record = match self.traces.write() {
            Ok(mut guard) => guard.remove(trace_id),
            Err(poisoned) => {
                warn!(
                    target: "pluginhost",
                    "traces 写锁已中毒（此前有 panic 发生在持锁期间），本次恢复使用"
                );
                poisoned.into_inner().remove(trace_id)
            }
        };
        let Some(record) = record else {
            return;
        };
        // `trigger_recorder` 同理：读守卫只用来取一次 `clone()`，随即释放。
        let recorder = match self.trigger_recorder.read() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => {
                warn!(
                    target: "pluginhost",
                    "trigger_recorder 读锁已中毒（此前有 panic 发生在持锁期间），本次恢复使用"
                );
                poisoned.into_inner().clone()
            }
        };
        let Some(rec) = recorder else {
            return;
        };

        // —— 以下全部在锁外执行 ——
        let duration_ms = (chrono::Utc::now() - record.start).num_milliseconds();
        let mut data = record.data.clone();
        if let Some(obj) = data.as_object_mut() {
            obj.insert("success".into(), serde_json::Value::Bool(success));
            if !error_message.is_empty() {
                obj.insert(
                    "error_message".into(),
                    serde_json::Value::String(error_message.clone()),
                );
            }
        }
        let self_id = json_i64(&data, "self_id");
        let user_id = json_i64(&data, "user_id");
        let group_id = json_i64(&data, "group_id");
        let error = error_message;
        // Prefer explicit message_id; fall back to seq/message_seq (Go parseIntOrZero(real_seq)).
        let (message_id, message_seq) = resolve_message_fields(&data);
        let triggered_at = record.start;
        tokio::spawn(async move {
            rec.record_async(crate::triggerlog::TriggerRecord {
                trace_id: record.trace_id,
                plugin_id: record.plugin_id,
                listener_id: record.listener_id,
                listener_type: record.trace_type,
                self_id,
                user_id,
                group_id,
                message_id,
                message_seq,
                success,
                error_message: error,
                duration_ms,
                trigger_data: data,
                triggered_at,
            })
            .await;
        });
    }

    pub async fn load_dir(self: &Arc<Self>, dir: impl AsRef<Path>) -> Result<()> {
        let dir = dir.as_ref();
        if !dir.exists() {
            info!(path = %dir.display(), "plugins dir missing; skip");
            return Ok(());
        }
        let mut paths = list_plugin_executables(dir)?;
        paths.sort();
        let cfg = self.store.get();
        let existing: std::collections::HashSet<String> =
            self.pm.plugin_ids().await.into_iter().collect();

        let mut started: HashMap<String, RunningPlugin> = HashMap::new();
        let mut errors = Vec::new();

        // Phase 1: probe all base descriptors to know dependency set (Go loadStartedCandidates).
        let mut probes: Vec<(std::path::PathBuf, String, Vec<String>)> = Vec::new();
        for path in paths {
            let probe = match self.start_plugin_process(&path, "").await {
                Ok(p) => p,
                Err(err) => {
                    errors.push(format!("{}: {err}", path.display()));
                    continue;
                }
            };
            let base_id = probe.descriptor.plugin_id.clone();
            let deps = probe.descriptor.dependencies.clone();
            // 非 OneBot 协议下，语义完全建立在「底层就是 OneBot」之上的插件不再
            // 成立：它转发给下游的会是翻译产物，下游客户端会踩到所有降级缺失。
            // 这里显式跳过并告警，而不是让它半死不活地跑着。
            if is_onebot_only_plugin(&base_id) && cfg.protocols.has_non_onebot() {
                warn!(
                    plugin_id = %base_id,
                    active_protocols = ?cfg.protocols.active_protocol_names(),
                    "skipping OneBot-only plugin because a non-OneBot protocol is active"
                );
                let _ = self.discard_unregistered(probe).await;
                continue;
            }
            let _ = self.discard_unregistered(probe).await;
            probes.push((path, base_id, deps));
        }

        let mut dep_set: std::collections::HashSet<String> = std::collections::HashSet::new();
        for desc in self.pm.list().await {
            for dep in desc.dependencies {
                dep_set.insert(dep);
            }
        }
        for (_, _, deps) in &probes {
            for dep in deps {
                dep_set.insert(dep.clone());
            }
        }

        // Phase 2: start instances with Go multi-instance rules.
        for (path, base_id, _) in probes {
            let is_dependency = dep_set.contains(&base_id);
            let instance_ids = instance_ids_for(&base_id, &cfg, is_dependency);
            for inst in instance_ids {
                if existing.contains(&inst) || started.contains_key(&inst) {
                    errors.push(format!(
                        "{}: duplicate plugin_id already loaded: {inst}",
                        path.display()
                    ));
                    continue;
                }
                match self.start_plugin_process(&path, &inst).await {
                    Ok(mut running) => {
                        // Force instance identity even if binary reports base id.
                        running.plugin_id = inst.clone();
                        running.descriptor.plugin_id = inst.clone();
                        running.lazy = LazyPlugin::new(
                            inst.clone(),
                            running.lazy.inner(),
                            sleep_timeout_for(&cfg, &inst),
                        );
                        started.insert(inst, running);
                    }
                    Err(err) => errors.push(format!("{} [{inst}]: {err}", path.display())),
                }
            }
        }

        let descs: HashMap<String, Descriptor> = started
            .iter()
            .map(|(id, r)| (id.clone(), r.descriptor.clone()))
            .collect();
        let (order, rejected) = resolve_dependency_order(&descs, &existing);
        for (id, reason) in &rejected {
            errors.push(format!("plugin {id} rejected: {reason}"));
            if let Some(r) = started.remove(id) {
                let _ = self.discard_unregistered(r).await;
            }
        }

        let mut loaded = existing;
        for plugin_id in order {
            let Some(running) = started.remove(&plugin_id) else {
                continue;
            };
            if !deps_ready(&running.descriptor.dependencies, &loaded) {
                errors.push(format!(
                    "plugin {plugin_id} skipped: dependency failed during registration"
                ));
                let _ = self.discard_unregistered(running).await;
                continue;
            }
            match self.finish_load(running).await {
                Ok(()) => {
                    loaded.insert(plugin_id);
                }
                Err(err) => errors.push(format!("plugin {plugin_id}: {err}")),
            }
        }
        // Any leftovers failed ordering
        for (id, running) in started {
            errors.push(format!("plugin {id} not registered (ordering)"));
            let _ = self.discard_unregistered(running).await;
        }

        if errors.is_empty() {
            Ok(())
        } else {
            bail!("load_dir errors: {}", errors.join("; "))
        }
    }

    pub async fn load_exec(self: &Arc<Self>, exe_path: impl AsRef<Path>) -> Result<()> {
        let exe_path = exe_path.as_ref().to_path_buf();
        let cfg = self.store.get();
        let probe = self.start_plugin_process(&exe_path, "").await?;
        let base_id = probe.descriptor.plugin_id.clone();
        let probe_deps = probe.descriptor.dependencies.clone();
        let _ = self.discard_unregistered(probe).await;
        let mut dep_set: std::collections::HashSet<String> = std::collections::HashSet::new();
        for desc in self.pm.list().await {
            for dep in desc.dependencies {
                dep_set.insert(dep);
            }
        }
        for dep in probe_deps {
            dep_set.insert(dep);
        }
        let is_dependency = dep_set.contains(&base_id);
        let instances = instance_ids_for(&base_id, &cfg, is_dependency);
        let mut errors = Vec::new();
        let existing: std::collections::HashSet<String> =
            self.pm.plugin_ids().await.into_iter().collect();
        let mut started = HashMap::new();
        for inst in instances {
            if existing.contains(&inst) {
                errors.push(format!("duplicate plugin_id already loaded: {inst}"));
                continue;
            }
            match self.start_plugin_process(&exe_path, &inst).await {
                Ok(mut running) => {
                    running.plugin_id = inst.clone();
                    running.descriptor.plugin_id = inst.clone();
                    running.lazy = LazyPlugin::new(
                        inst.clone(),
                        running.lazy.inner(),
                        sleep_timeout_for(&cfg, &inst),
                    );
                    started.insert(inst, running);
                }
                Err(err) => errors.push(err.to_string()),
            }
        }
        let descs: HashMap<String, Descriptor> = started
            .iter()
            .map(|(id, r)| (id.clone(), r.descriptor.clone()))
            .collect();
        let (order, rejected) = resolve_dependency_order(&descs, &existing);
        for (id, reason) in rejected {
            errors.push(format!("plugin {id} rejected: {reason}"));
            if let Some(r) = started.remove(&id) {
                let _ = self.discard_unregistered(r).await;
            }
        }
        let mut loaded = existing;
        for plugin_id in order {
            let Some(running) = started.remove(&plugin_id) else {
                continue;
            };
            if !deps_ready(&running.descriptor.dependencies, &loaded) {
                errors.push(format!("plugin {plugin_id} skipped: dependency not ready"));
                let _ = self.discard_unregistered(running).await;
                continue;
            }
            if let Err(err) = self.finish_load(running).await {
                errors.push(format!("{plugin_id}: {err}"));
            } else {
                loaded.insert(plugin_id);
            }
        }
        for (id, running) in started {
            errors.push(format!("plugin {id} not registered"));
            let _ = self.discard_unregistered(running).await;
        }
        if errors.is_empty() {
            Ok(())
        } else {
            bail!("load_exec errors: {}", errors.join("; "))
        }
    }

    async fn discard_unregistered(&self, mut running: RunningPlugin) -> Result<()> {
        self.host_state.unbind_token(&running.host_token);
        let _ = running
            .client
            .shutdown(Request::new(ShutdownRequest {}))
            .await;
        let _ = running.child.kill().await;
        let _ = running.child.wait().await;
        Ok(())
    }

    async fn finish_load(self: &Arc<Self>, mut running: RunningPlugin) -> Result<()> {
        let host_addr = self.host_addr();
        running
            .client
            .attach_host(Request::new(AttachHostRequest {
                host_addr,
                token: running.host_token.clone(),
                plugin_id: running.plugin_id.clone(),
            }))
            .await
            .context("AttachHost")?;

        self.push_config(&mut running).await?;

        let desc = running.descriptor.clone();
        let plugin_id = running.plugin_id.clone();
        let lazy = running.lazy.clone();
        let plugin_arc: Arc<dyn Plugin> = lazy.clone();
        running.lazy.clear_crashed();
        self.pm.register(plugin_arc, desc.clone()).await?;
        self.by_path
            .lock()
            .await
            .entry(running.exe_path.clone())
            .or_default()
            .push(plugin_id.clone());
        self.running.lock().await.insert(plugin_id.clone(), running);

        let host = Arc::clone(self);
        let watch_id = plugin_id.clone();
        tokio::spawn(async move {
            host.watch_plugin(watch_id).await;
        });

        info!(
            plugin_id = %plugin_id,
            name = %desc.name,
            version = %desc.version,
            "plugin loaded"
        );
        Ok(())
    }

    pub async fn restart_plugin_at(self: &Arc<Self>, exe: &Path, plugin_id: &str) -> Result<()> {
        let _ = self.stop_plugin(plugin_id).await;
        let mut running = self.start_plugin_process(exe, plugin_id).await?;
        running.plugin_id = plugin_id.to_string();
        running.descriptor.plugin_id = plugin_id.to_string();
        let cfg = self.store.get();
        running.lazy = LazyPlugin::new(
            plugin_id.to_string(),
            running.lazy.inner(),
            sleep_timeout_for(&cfg, plugin_id),
        );
        self.finish_load(running).await
    }

    async fn push_config(&self, running: &mut RunningPlugin) -> Result<()> {
        let cfg = self.store.get();
        let raw = cfg
            .plugins
            .get(&running.plugin_id)
            .cloned()
            .unwrap_or_else(|| json!({}));
        let (substituted, _) = crate::configtmpl::substitute_json(&raw, &cfg.globals);
        let config_json = serde_json::to_vec(&substituted)?;
        running
            .client
            .configure(Request::new(ConfigureRequest { config_json }))
            .await
            .context("Configure")?;
        Ok(())
    }

    async fn start_plugin_process(
        &self,
        exe_path: &Path,
        known_plugin_id: &str,
    ) -> Result<RunningPlugin> {
        let host_token = generate_token();
        let mut cmd = Command::new(exe_path);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let cfg = self.store.get();
        let plugin_env = if known_plugin_id.is_empty() {
            HashMap::new()
        } else {
            cfg.plugin_controls
                .get(known_plugin_id)
                .map(|c| c.env.clone())
                .unwrap_or_default()
        };
        let env = merge_process_env(
            std::env::vars().map(|(k, v)| format!("{k}={v}")),
            &cfg.plugin_env,
            &plugin_env,
        );
        cmd.env_clear();
        for item in env {
            if let Some((k, v)) = item.split_once('=') {
                cmd.env(k, v);
            }
        }

        let mut child = cmd
            .spawn()
            .with_context(|| format!("spawn {}", exe_path.display()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("missing plugin stdout"))?;
        let stderr = child.stderr.take();
        if let Some(stderr) = stderr {
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    eprintln!("[plugin] {line}");
                }
            });
        }

        let readiness = tokio::time::timeout(START_TIMEOUT, read_readiness(stdout))
            .await
            .map_err(|_| anyhow!("plugin start timeout (10s): {}", exe_path.display()))?
            .with_context(|| format!("read readiness from {}", exe_path.display()))?;
        readiness
            .validate()
            .map_err(|e| anyhow!("invalid readiness: {e}"))?;
        if readiness.protocol_version != PROTOCOL_VERSION {
            bail!(
                "protocol mismatch: got {} want {}",
                readiness.protocol_version,
                PROTOCOL_VERSION
            );
        }

        let channel = Channel::from_shared(format!("http://{}", readiness.addr))?
            .connect()
            .await
            .with_context(|| format!("connect plugin at {}", readiness.addr))?;
        let mut client =
            PluginServiceClient::with_interceptor(channel, TokenInterceptor::new(&readiness.token));

        let desc_resp = client
            .describe(Request::new(DescribeRequest {}))
            .await
            .context("Describe")?
            .into_inner();
        let mut descriptor = Descriptor::from_json_bytes(&desc_resp.descriptor_json)
            .context("parse descriptor json")?;
        ensure_descriptor_arrays(&mut descriptor);
        if descriptor.plugin_id.trim().is_empty() {
            bail!("descriptor plugin_id empty");
        }
        if !known_plugin_id.is_empty() {
            descriptor.plugin_id = known_plugin_id.to_string();
        }
        let plugin_id = descriptor.plugin_id.clone();

        // Bind host token to this plugin identity for HostService auth.
        self.host_state.bind_token(&plugin_id, &host_token);

        let sleep_timeout = sleep_timeout_for(&cfg, &plugin_id);
        let rpc = Arc::new(RpcPlugin {
            client: Mutex::new(client.clone()),
        });
        let lazy = LazyPlugin::new(plugin_id.clone(), rpc, sleep_timeout);

        Ok(RunningPlugin {
            plugin_id,
            exe_path: exe_path.to_path_buf(),
            child,
            client,
            plugin_token: readiness.token,
            host_token,
            descriptor,
            lazy,
        })
    }

    async fn watch_plugin(self: Arc<Self>, plugin_id: String) {
        loop {
            let exited = {
                let mut guard = self.running.lock().await;
                let Some(p) = guard.get_mut(&plugin_id) else {
                    return;
                };
                match p.child.try_wait() {
                    Ok(Some(status)) => Some(status),
                    Ok(None) => None,
                    Err(err) => {
                        warn!(plugin_id = %plugin_id, error = %err, "try_wait failed");
                        None
                    }
                }
            };
            if let Some(status) = exited {
                // If marked sleeping, process exit is expected (idle stop); wait for wake via call path/restart.
                let sleeping = {
                    let guard = self.running.lock().await;
                    guard
                        .get(&plugin_id)
                        .map(|p| p.lazy.is_sleeping())
                        .unwrap_or(false)
                };
                if sleeping {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
                warn!(plugin_id = %plugin_id, %status, "plugin process exited; removing");
                let exe = {
                    let guard = self.running.lock().await;
                    if let Some(p) = guard.get(&plugin_id) {
                        p.lazy.mark_crashed();
                    }
                    guard.get(&plugin_id).map(|p| p.exe_path.clone())
                };
                self.pm.unregister(&plugin_id).await;
                if let Some(old) = self.running.lock().await.remove(&plugin_id) {
                    self.host_state.unbind_token(&old.host_token);
                    if let Some(ids) = self.by_path.lock().await.get_mut(&old.exe_path) {
                        ids.retain(|id| id != &plugin_id);
                    }
                }
                if let Some(exe) = exe {
                    let _ = self.restart_tx.send((exe, plugin_id.clone()));
                }
                return;
            }
            let should_sleep = {
                let guard = self.running.lock().await;
                guard
                    .get(&plugin_id)
                    .map(|p| p.lazy.maybe_sleep())
                    .unwrap_or(false)
            };
            if should_sleep {
                info!(plugin_id = %plugin_id, "plugin idle: stopping process");
                if let Some(p) = self.running.lock().await.get_mut(&plugin_id) {
                    let _ = p.client.shutdown(Request::new(ShutdownRequest {})).await;
                    let _ = p.child.kill().await;
                    let _ = p.child.wait().await;
                }
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    /// OS pid of a running plugin process, if available.
    pub async fn plugin_os_pid(&self, plugin_id: &str) -> Option<u32> {
        let guard = self.running.lock().await;
        guard.get(plugin_id).and_then(|p| p.child.id())
    }

    /// Force-kill a plugin OS process without graceful Shutdown RPC.
    /// Used to exercise crash monitoring / auto-restart.
    pub async fn force_kill_plugin_process(&self, plugin_id: &str) -> Result<()> {
        let mut guard = self.running.lock().await;
        let Some(p) = guard.get_mut(plugin_id) else {
            bail!("plugin not running: {plugin_id}");
        };
        p.child.kill().await.context("force kill plugin")?;
        Ok(())
    }

    /// Whether the lazy wrapper currently marks the plugin as sleeping.
    pub async fn plugin_is_sleeping(&self, plugin_id: &str) -> bool {
        let guard = self.running.lock().await;
        guard
            .get(plugin_id)
            .map(|p| p.lazy.is_sleeping())
            .unwrap_or(false)
    }

    /// Override idle sleep timeout seconds for a running plugin (test/ops helper).
    pub async fn set_plugin_sleep_timeout(&self, plugin_id: &str, secs: i64) -> Result<()> {
        let guard = self.running.lock().await;
        let Some(p) = guard.get(plugin_id) else {
            bail!("plugin not running: {plugin_id}");
        };
        p.lazy.set_sleep_timeout(secs);
        Ok(())
    }

    pub async fn restart_plugin(self: &Arc<Self>, plugin_id: &str) -> Result<()> {
        let exe = {
            let guard = self.running.lock().await;
            guard.get(plugin_id).map(|p| p.exe_path.clone())
        };
        let Some(exe) = exe else {
            bail!("plugin not running: {plugin_id}");
        };
        self.restart_plugin_at(&exe, plugin_id).await
    }

    /// Wake a sleeping plugin process if needed (used before handle/invoke).
    ///
    /// Idle-stop restarts replace the registered plugin Arc. Callers that already
    /// hold a Manager snapshot must re-fetch (or use [`Self::ensure_awake_plugin`])
    /// before handle/invoke, otherwise they talk to a dead gRPC client.
    pub async fn ensure_awake(self: &Arc<Self>, plugin_id: &str) -> Result<()> {
        let (sleeping, exe, alive) = {
            let guard = self.running.lock().await;
            match guard.get(plugin_id) {
                Some(p) => (
                    p.lazy.is_sleeping(),
                    p.exe_path.clone(),
                    p.child.id().is_some(),
                ),
                None => bail!("plugin not running: {plugin_id}"),
            }
        };
        if sleeping || !alive {
            self.restart_plugin_at(&exe, plugin_id).await?;
        }
        Ok(())
    }

    /// Wake if needed and return the currently registered plugin handle.
    ///
    /// Prefer this over `ensure_awake` + a previously snapshotted `Manager` entry:
    /// restart replaces the Arc in the manager.
    pub async fn ensure_awake_plugin(self: &Arc<Self>, plugin_id: &str) -> Result<Arc<dyn Plugin>> {
        self.ensure_awake(plugin_id).await?;
        self.pm
            .get(plugin_id)
            .await
            .map(|(plugin, _)| plugin)
            .ok_or_else(|| anyhow!("plugin not registered after wake: {plugin_id}"))
    }

    pub async fn restart_plugins(self: &Arc<Self>, plugin_ids: Option<Vec<String>>) -> Result<()> {
        let ids = match plugin_ids {
            Some(ids) if !ids.is_empty() => ids,
            _ => self.pm.plugin_ids().await,
        };
        for id in ids {
            if let Err(err) = self.restart_plugin(&id).await {
                warn!(plugin_id = %id, error = %err, "restart failed");
            }
        }
        Ok(())
    }

    pub async fn reconfigure_plugin(self: &Arc<Self>, plugin_id: &str) -> Result<()> {
        // Config push needs a live process; wake if idle-stopped.
        self.ensure_awake(plugin_id).await?;
        let mut guard = self.running.lock().await;
        let Some(running) = guard.get_mut(plugin_id) else {
            bail!("plugin not running: {plugin_id}");
        };
        self.push_config(running).await?;
        running.lazy.touch();
        Ok(())
    }

    pub async fn reconfigure_all(self: &Arc<Self>) -> Result<()> {
        let ids = self.pm.plugin_ids().await;
        for id in ids {
            if let Err(err) = self.reconfigure_plugin(&id).await {
                warn!(plugin_id = %id, error = %err, "reconfigure failed");
            }
        }
        Ok(())
    }

    async fn stop_plugin(&self, plugin_id: &str) -> Result<()> {
        let mut running = {
            let mut guard = self.running.lock().await;
            guard.remove(plugin_id)
        };
        self.pm.unregister(plugin_id).await;
        if let Some(mut p) = running.take() {
            self.host_state.unbind_token(&p.host_token);
            if let Some(ids) = self.by_path.lock().await.get_mut(&p.exe_path) {
                ids.retain(|id| id != plugin_id);
            }
            let _ = p.client.shutdown(Request::new(ShutdownRequest {})).await;
            let _ = p.child.kill().await;
            let _ = p.child.wait().await;
        }
        Ok(())
    }

    pub async fn close(&self) {
        let ids: Vec<String> = self.running.lock().await.keys().cloned().collect();
        for id in ids {
            let _ = self.stop_plugin(&id).await;
        }
    }
}

struct RpcPlugin {
    client: Mutex<AuthedPluginClient>,
}

#[async_trait]
impl Plugin for RpcPlugin {
    async fn descriptor(&self) -> Result<Descriptor, StructuredError> {
        let mut client = self.client.lock().await;
        let resp = client
            .describe(Request::new(DescribeRequest {}))
            .await
            .map_err(|e| StructuredError::internal(e.to_string()))?
            .into_inner();
        Descriptor::from_json_bytes(&resp.descriptor_json)
            .map_err(|e| StructuredError::internal(e.to_string()))
    }

    async fn configure(&self, config: Value) -> Result<(), StructuredError> {
        let config_json = serde_json::to_vec(&config)
            .map_err(|e| StructuredError::invalid_params(e.to_string()))?;
        let mut client = self.client.lock().await;
        client
            .configure(Request::new(ConfigureRequest { config_json }))
            .await
            .map_err(|e| StructuredError::internal(e.to_string()))?;
        Ok(())
    }

    async fn invoke(
        &self,
        method: &str,
        params: Value,
        caller_plugin_id: &str,
    ) -> Result<Value, StructuredError> {
        let params_json = serde_json::to_vec(&params)
            .map_err(|e| StructuredError::invalid_params(e.to_string()))?;
        let mut client = self.client.lock().await;
        let resp = client
            .invoke(Request::new(InvokeRequest {
                method: method.to_string(),
                params_json,
                caller_plugin_id: caller_plugin_id.to_string(),
            }))
            .await
            .map_err(|e| StructuredError::internal(e.to_string()))?
            .into_inner();
        if let Some(err) = resp.error {
            return Err(StructuredError::from_pb(err));
        }
        if resp.result_json.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&resp.result_json)
            .map_err(|e| StructuredError::internal(e.to_string()))
    }

    async fn handle(
        &self,
        listener_id: &str,
        event_raw: Value,
        match_data: Option<CommandMatch>,
        trace_id: &str,
    ) -> Result<nyanyabot_proto::HandleResult, StructuredError> {
        let event_raw_json = serde_json::to_vec(&event_raw)
            .map_err(|e| StructuredError::invalid_params(e.to_string()))?;
        let match_field = match_data.map(|m| nyanyabot_proto::pb::CommandMatch {
            full: m.full,
            groups: m.groups,
        });
        let mut client = self.client.lock().await;
        let resp = client
            .handle(Request::new(HandleRequest {
                listener_id: listener_id.to_string(),
                event_raw_json,
                r#match: match_field,
                trace_id: trace_id.to_string(),
            }))
            .await
            .map_err(|e| StructuredError::internal(e.to_string()))?
            .into_inner();
        if resp.result_json.is_empty() {
            return Ok(nyanyabot_proto::HandleResult::default());
        }
        serde_json::from_slice(&resp.result_json)
            .map_err(|e| StructuredError::internal(format!("invalid handle result json: {e}")))
    }

    async fn status(&self) -> Result<String, StructuredError> {
        let mut client = self.client.lock().await;
        let resp = client
            .status(Request::new(StatusRequest {}))
            .await
            .map_err(|e| StructuredError::internal(e.to_string()))?
            .into_inner();
        Ok(resp.status)
    }

    async fn shutdown(&self) -> Result<(), StructuredError> {
        let mut client = self.client.lock().await;
        client
            .shutdown(Request::new(ShutdownRequest {}))
            .await
            .map_err(|e| StructuredError::internal(e.to_string()))?;
        Ok(())
    }
}

async fn read_readiness<R: tokio::io::AsyncRead + Unpin>(stdout: R) -> Result<Readiness> {
    let mut lines = BufReader::new(stdout).lines();
    let line = lines
        .next_line()
        .await?
        .ok_or_else(|| anyhow!("plugin closed stdout before readiness"))?;
    let readiness = Readiness::parse_line(&line)?;
    Ok(readiness)
}

/// 语义完全建立在「底层就是 OneBot」之上的插件。
///
/// 目前只有 OneBot 桥：它把上游事件原样转发给下游 WS 客户端，并把下游发来的
/// OneBot action 回灌宿主。底层换成 Milky / Satori 之后，它转发出去的是「被翻译
/// 成 OneBot 形状」的事件，下游客户端以为自己在跟真的 OneBot 说话，会踩到所有
/// 能力降级（缺字段、action 不支持）。
///
/// 因此这类插件在非 OneBot 协议下应当跳过加载，而不是带着残缺语义运行。
const ONE_BOT_ONLY_PLUGINS: &[&str] = &["external.amiabot-onebot-websocket-client"];

fn is_onebot_only_plugin(plugin_id: &str) -> bool {
    ONE_BOT_ONLY_PLUGINS.contains(&plugin_id)
}

fn list_plugin_executables(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).with_context(|| format!("read_dir {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        if !name.starts_with("nyanyabot-plugin-") {
            continue;
        }
        #[cfg(windows)]
        {
            if !name.ends_with(".exe") {
                continue;
            }
        }
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = entry.metadata()?;
            if meta.permissions().mode() & 0o111 == 0 {
                // still allow non-executable during dev? require executable bit
                continue;
            }
        }
        out.push(path);
    }
    Ok(out)
}

fn sleep_timeout_for(cfg: &AppConfig, plugin_id: &str) -> i64 {
    let enable_sleep = cfg
        .plugin_controls
        .get(plugin_id)
        .and_then(|c| c.enable_sleep)
        .unwrap_or(true);
    if !enable_sleep {
        return 0;
    }
    if let Some(ctrl) = cfg.plugin_controls.get(plugin_id)
        && let Some(v) = ctrl.sleep_timeout
        && v > 0
    {
        return v as i64;
    }
    if cfg.global_sleep_timeout > 0 {
        cfg.global_sleep_timeout as i64
    } else {
        60
    }
}

/// Resolve instance IDs to start for a probed base plugin.
/// Go rules:
/// - dependency plugins never multi-instance; always base only
/// - functional plugins may start `base@name` from plugins/plugin_controls
/// - when multi-instances exist, also start base iff base configured OR plugin is a dependency
fn instance_ids_for(base_id: &str, cfg: &AppConfig, is_dependency: bool) -> Vec<String> {
    let prefix = format!("{base_id}@");
    let is_functional = !is_dependency;
    let mut multi_ids = Vec::new();
    let mut has_base_configured = false;
    let mut seen = std::collections::HashSet::new();
    for key in cfg.plugins.keys().chain(cfg.plugin_controls.keys()) {
        if key == base_id {
            has_base_configured = true;
        } else if is_functional && key.starts_with(&prefix) && seen.insert(key.clone()) {
            multi_ids.push(key.clone());
        }
    }
    if multi_ids.is_empty() {
        return vec![base_id.to_string()];
    }
    let mut ids = multi_ids;
    if (has_base_configured || is_dependency) && seen.insert(base_id.to_string()) {
        ids.push(base_id.to_string());
    }
    ids.sort();
    ids
}

fn deps_ready(deps: &[String], loaded: &std::collections::HashSet<String>) -> bool {
    deps.iter().all(|d| {
        // Multi-instance deps may be declared as base id; accept any loaded id with base or base@*
        if loaded.contains(d) {
            return true;
        }
        let prefix = format!("{d}@");
        loaded.iter().any(|id| id.starts_with(&prefix))
    })
}

fn resolve_dependency_order(
    descs: &HashMap<String, Descriptor>,
    already_loaded: &std::collections::HashSet<String>,
) -> (Vec<String>, HashMap<String, String>) {
    let mut rejected: HashMap<String, String> = HashMap::new();
    if descs.is_empty() {
        return (Vec::new(), rejected);
    }

    // Reject missing deps (allow already loaded or peer batch / multi-instance base).
    let mut changed = true;
    while changed {
        changed = false;
        for (plugin_id, desc) in descs {
            if rejected.contains_key(plugin_id) {
                continue;
            }
            for dep in &desc.dependencies {
                if descs.contains_key(dep) {
                    if rejected.contains_key(dep) {
                        rejected.insert(
                            plugin_id.clone(),
                            format!("dependency {dep} is unavailable"),
                        );
                        changed = true;
                        break;
                    }
                    continue;
                }
                let prefix = format!("{dep}@");
                let in_batch = descs.keys().any(|k| k == dep || k.starts_with(&prefix));
                let loaded = already_loaded.contains(dep)
                    || already_loaded.iter().any(|k| k.starts_with(&prefix));
                if !in_batch && !loaded {
                    rejected.insert(plugin_id.clone(), format!("missing dependency {dep}"));
                    changed = true;
                    break;
                }
            }
        }
    }

    let active: Vec<String> = descs
        .keys()
        .filter(|id| !rejected.contains_key(*id))
        .cloned()
        .collect();
    let mut indegree: HashMap<String, i32> = active.iter().map(|id| (id.clone(), 0)).collect();
    let mut edges: HashMap<String, Vec<String>> = HashMap::new();
    for id in &active {
        let desc = &descs[id];
        for dep in &desc.dependencies {
            // edge from concrete dep node in active set
            let providers: Vec<String> = active
                .iter()
                .filter(|k| *k == dep || k.starts_with(&format!("{dep}@")))
                .cloned()
                .collect();
            for p in providers {
                if p == *id {
                    continue;
                }
                edges.entry(p).or_default().push(id.clone());
                *indegree.entry(id.clone()).or_default() += 1;
            }
        }
    }
    let mut queue: Vec<String> = indegree
        .iter()
        .filter(|(_, d)| **d == 0)
        .map(|(k, _)| k.clone())
        .collect();
    queue.sort();
    let mut order = Vec::new();
    while let Some(current) = {
        if queue.is_empty() {
            None
        } else {
            Some(queue.remove(0))
        }
    } {
        order.push(current.clone());
        if let Some(nexts) = edges.get(&current).cloned() {
            for next in nexts {
                if let Some(d) = indegree.get_mut(&next) {
                    *d -= 1;
                    if *d == 0 {
                        queue.push(next);
                        queue.sort();
                    }
                }
            }
        }
    }
    if order.len() != active.len() {
        for id in active {
            if !order.contains(&id) && !rejected.contains_key(&id) {
                rejected.insert(id, "dependency cycle".into());
            }
        }
    }
    (order, rejected)
}

fn json_i64(data: &serde_json::Value, key: &str) -> i64 {
    data.get(key).map(value_as_i64).unwrap_or(0)
}

fn json_stringish(data: &serde_json::Value, key: &str) -> Option<String> {
    let v = data.get(key)?;
    if let Some(s) = v.as_str() {
        return Some(s.to_string());
    }
    if let Some(n) = v.as_i64() {
        return Some(n.to_string());
    }
    if let Some(n) = v.as_u64() {
        return Some(n.to_string());
    }
    if let Some(n) = v.as_f64() {
        return Some((n as i64).to_string());
    }
    None
}

fn value_as_i64(v: &serde_json::Value) -> i64 {
    v.as_i64()
        .or_else(|| v.as_u64().map(|n| n as i64))
        .or_else(|| v.as_f64().map(|n| n as i64))
        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
        .unwrap_or(0)
}

/// Resolve message_id / message_seq from begin_trace payload (Go plugin_trigger_logs parity).
fn resolve_message_fields(data: &serde_json::Value) -> (i64, String) {
    let message_id = {
        let direct = json_i64(data, "message_id");
        if direct != 0 {
            direct
        } else {
            let from_seq = json_i64(data, "seq");
            if from_seq != 0 {
                from_seq
            } else {
                json_i64(data, "message_seq")
            }
        }
    };
    let message_seq = json_stringish(data, "message_seq")
        .or_else(|| json_stringish(data, "seq"))
        .unwrap_or_default();
    (message_id, message_seq)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nyanyabot_proto::Descriptor;

    #[test]
    fn instance_ids_default_base() {
        let cfg = AppConfig::default();
        assert_eq!(
            instance_ids_for("external.echo", &cfg, false),
            vec!["external.echo".to_string()]
        );
    }

    #[test]
    fn onebot_only_plugin_list_matches() {
        assert!(is_onebot_only_plugin(
            "external.amiabot-onebot-websocket-client"
        ));
        assert!(!is_onebot_only_plugin("external.echo"));
        assert!(!is_onebot_only_plugin("builtin.status"));
        assert!(!is_onebot_only_plugin(""));
    }

    #[test]
    fn onebot_only_plugin_skipped_only_with_non_onebot_protocol() {
        // 纯 OneBot 部署：即便插件在名单里也应照常加载
        let onebot_only = AppConfig::default();
        assert!(!onebot_only.protocols.has_non_onebot());

        // 启用 Milky 后：名单内插件应被跳过
        let mut with_milky = AppConfig::default();
        with_milky.protocols.milky =
            Some(json!({"enabled": true, "endpoint": "http://127.0.0.1:8080"}));
        assert!(with_milky.protocols.has_non_onebot());

        // 显式关闭 Milky 则回到纯 OneBot 行为
        let mut milky_off = AppConfig::default();
        milky_off.protocols.milky = Some(json!({"enabled": false}));
        assert!(!milky_off.protocols.has_non_onebot());
    }

    #[test]
    fn instance_ids_dependency_ignores_at_suffix() {
        let mut cfg = AppConfig::default();
        cfg.plugins
            .insert("external.screenshot@cdn".into(), json!({}));
        // Dependencies never multi-instance.
        assert_eq!(
            instance_ids_for("external.screenshot", &cfg, true),
            vec!["external.screenshot".to_string()]
        );
    }

    #[test]
    fn instance_ids_functional_multi_without_base() {
        let mut cfg = AppConfig::default();
        cfg.plugins.insert("external.echo@a".into(), json!({}));
        assert_eq!(
            instance_ids_for("external.echo", &cfg, false),
            vec!["external.echo@a".to_string()]
        );
    }

    #[test]
    fn resolve_message_fields_prefers_explicit_keys() {
        let data = serde_json::json!({
            "message_id": 7,
            "message_seq": "42",
            "seq": 99
        });
        let (id, seq) = resolve_message_fields(&data);
        assert_eq!(id, 7);
        assert_eq!(seq, "42");
    }

    #[test]
    fn resolve_message_fields_falls_back_to_numeric_seq() {
        let data = serde_json::json!({"seq": 1001});
        let (id, seq) = resolve_message_fields(&data);
        assert_eq!(id, 1001);
        assert_eq!(seq, "1001");
    }

    #[test]
    fn resolve_message_fields_string_seq() {
        let data = serde_json::json!({"message_seq": "55"});
        let (id, seq) = resolve_message_fields(&data);
        assert_eq!(id, 55);
        assert_eq!(seq, "55");
    }

    #[test]
    fn instance_ids_multi_from_controls() {
        let mut cfg = AppConfig::default();
        cfg.plugin_controls.insert(
            "external.echo@a".into(),
            crate::config::PluginControl::default(),
        );
        cfg.plugins.insert("external.echo".into(), json!({}));
        cfg.plugins.insert("external.echo@b".into(), json!({"x":1}));
        let mut ids = instance_ids_for("external.echo", &cfg, false);
        ids.sort();
        assert_eq!(
            ids,
            vec![
                "external.echo".to_string(),
                "external.echo@a".to_string(),
                "external.echo@b".to_string()
            ]
        );
    }

    #[test]
    fn instance_ids_dependency_forces_base_with_multi() {
        // Even though dependency plugins normally ignore @, if somehow multi were
        // collected, base would be forced. With is_dependency=true multi is empty.
        let mut cfg = AppConfig::default();
        cfg.plugins.insert("external.account@x".into(), json!({}));
        cfg.plugins.insert("external.account".into(), json!({}));
        assert_eq!(
            instance_ids_for("external.account", &cfg, true),
            vec!["external.account".to_string()]
        );
    }

    #[test]
    fn dependency_order_topo() {
        let mut descs = HashMap::new();
        descs.insert(
            "b".into(),
            Descriptor {
                plugin_id: "b".into(),
                dependencies: vec!["a".into()],
                ..Default::default()
            },
        );
        descs.insert(
            "a".into(),
            Descriptor {
                plugin_id: "a".into(),
                dependencies: vec![],
                ..Default::default()
            },
        );
        let (order, rejected) = resolve_dependency_order(&descs, &Default::default());
        assert!(rejected.is_empty());
        assert_eq!(order, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn dependency_missing_rejected() {
        let mut descs = HashMap::new();
        descs.insert(
            "x".into(),
            Descriptor {
                plugin_id: "x".into(),
                dependencies: vec!["missing".into()],
                ..Default::default()
            },
        );
        let (order, rejected) = resolve_dependency_order(&descs, &Default::default());
        assert!(order.is_empty());
        assert!(rejected.contains_key("x"));
    }

    #[test]
    fn sleep_timeout_disabled() {
        let mut cfg = AppConfig {
            global_sleep_timeout: 30,
            ..Default::default()
        };
        let ctrl = crate::config::PluginControl {
            enable_sleep: Some(false),
            ..Default::default()
        };
        cfg.plugin_controls.insert("p".into(), ctrl);
        assert_eq!(sleep_timeout_for(&cfg, "p"), 0);
    }
}

// ===========================================================================
// 第八轮铺量（pluginhost/process.rs）
// ===========================================================================
//
// 本节只钉 `mod process` 里**私有的纯函数**。为什么必须放在这里而不是 tests/：
// `pluginhost/mod.rs:3` 是 `mod process;`（私有模块），下列函数一律无 `pub`，
// 集成测试在语言层面就调不到 —— `tests/` 下 7 个引用 `PluginHost` 的文件
// 只能走 `pub use process::PluginHost` 这条重导出，碰不到这些 helper。
//
// 已核对的覆盖归属（基数见 .agents/docs/testing-round-8-pluginhost-process.md）：
//   * 上面 `mod tests` 的 13 测只覆盖 instance_ids_for / is_onebot_only_plugin /
//     resolve_message_fields / resolve_dependency_order / sleep_timeout_for，
//     且 sleep_timeout_for 只测了 `enable_sleep=false` **一条**分支。
//   * `tests/plugin_grpc_subprocess.rs` 的 9 个重量级子进程测试只能造两种异常
//     进程：「立刻退出」和「永不输出 readiness」，所以 read_readiness 的
//     「首行不是 JSON」「首行 JSON 缺字段」两条分支无法从那里到达。
//   * `list_plugin_executables` 的唯一生产调用方是 `load_dir`，而 `load_dir`
//     在 crates/nyanyabot/tests/ 全部 41 个 .rs 里出现 0 次（真实启动只在
//     `main.rs:21` 调它）。所以这个函数此前**完全无人看守**。
//
// 每条断言锁的是「用户会看见什么故障」，不是「调用过某个函数」。
#[cfg(test)]
mod tests_gaps {
    use super::*;
    use nyanyabot_proto::Descriptor;
    use std::collections::HashSet;

    /// 只改休眠相关的两个控制位，其余走默认。
    fn ctrl(
        enable_sleep: Option<bool>,
        sleep_timeout: Option<i32>,
    ) -> crate::config::PluginControl {
        crate::config::PluginControl {
            enable_sleep,
            sleep_timeout,
            ..Default::default()
        }
    }

    fn loaded_ids(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    fn desc(plugin_id: &str, deps: &[&str]) -> Descriptor {
        Descriptor {
            plugin_id: plugin_id.to_string(),
            dependencies: deps.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    fn descs_of(items: &[(&str, &[&str])]) -> HashMap<String, Descriptor> {
        let mut map = HashMap::new();
        for (id, deps) in items {
            map.insert((*id).to_string(), desc(id, deps));
        }
        map
    }

    // --- sleep_timeout_for ---------------------------------------------------
    // 故障形状：插件该睡不睡 → 六个插件常驻内存/CPU；插件不该睡却睡了 →
    // 用户发的第一条消息要多等一次「唤醒 + gRPC 握手」，表现为偶发慢回复。

    #[test]
    fn sleep_timeout_per_plugin_override_beats_global() {
        let mut cfg = AppConfig {
            global_sleep_timeout: 30,
            ..Default::default()
        };
        cfg.plugin_controls.insert("p".into(), ctrl(None, Some(5)));
        // 锁住「按插件配置优先于全局」。反向回归（先判 global）会让用户的单插件
        // 配置静默失效：他写了 sleep_timeout=5 却仍然是 30 秒后睡。
        assert_eq!(sleep_timeout_for(&cfg, "p"), 5);
    }

    #[test]
    fn sleep_timeout_global_used_for_plugin_without_control() {
        let mut cfg = AppConfig {
            global_sleep_timeout: 30,
            ..Default::default()
        };
        // 只对 q 做了配置，p 完全没配 → p 必须吃全局值。
        cfg.plugin_controls.insert("q".into(), ctrl(None, Some(5)));
        assert_eq!(sleep_timeout_for(&cfg, "p"), 30);
    }

    #[test]
    fn sleep_timeout_defaults_to_60_when_global_is_zero() {
        let cfg = AppConfig::default();
        // `global_sleep_timeout` 的 Default 是 0（config/mod.rs:155），所以这条
        // 走的是函数末尾的兜底常量 60。它是唯一防止「0 = 永不休眠 / 立刻休眠」
        // 语义歧义把插件全灭的护栏：改动这个 60 会让所有未配置的用户行为漂移。
        assert_eq!(cfg.global_sleep_timeout, 0);
        assert_eq!(sleep_timeout_for(&cfg, "any.plugin"), 60);
    }

    #[test]
    fn sleep_timeout_per_plugin_zero_falls_back_to_global() {
        let mut cfg = AppConfig {
            global_sleep_timeout: 30,
            ..Default::default()
        };
        // 配置注释（config/mod.rs:567）写明「None or 0 = use global」，实现里的
        // `v > 0` 就是这个语义。锁死它：若哪天改成 `v >= 0`，用户填 0 想表达的
        // 「立刻睡」会被接受，插件在第一条消息到达前就睡掉了。
        cfg.plugin_controls.insert("p".into(), ctrl(None, Some(0)));
        assert_eq!(sleep_timeout_for(&cfg, "p"), 30);
    }

    #[test]
    fn sleep_timeout_per_plugin_negative_falls_back_to_default() {
        let mut cfg = AppConfig {
            global_sleep_timeout: 0,
            ..Default::default()
        };
        cfg.plugin_controls.insert("p".into(), ctrl(None, Some(-1)));
        // 负数是脏配置。必须落回兜底 60，而不是 `v as i64` 原样透传 ——
        // 透传会让 timeout 立刻到期，插件被反复唤醒/杀死，日志刷屏。
        assert_eq!(sleep_timeout_for(&cfg, "p"), 60);
    }

    #[test]
    fn sleep_timeout_enable_sleep_true_still_resolves_value() {
        let mut cfg = AppConfig {
            global_sleep_timeout: 0,
            ..Default::default()
        };
        cfg.plugin_controls
            .insert("p".into(), ctrl(Some(true), None));
        // 显式 enable_sleep=Some(true) 必须等价于「没配」，不能因为
        // `.unwrap_or(true)` 写成 `.unwrap_or(false)` 之类而退化成 0。
        assert_eq!(sleep_timeout_for(&cfg, "p"), 60);
    }

    // --- deps_ready ----------------------------------------------------------
    // 故障形状：依赖判定错 → load_dir/load_exec 里 `if !deps_ready(..)` 直接拒绝
    // 注册（process.rs:351/435），用户在插件列表里看见它「加载失败：依赖未就绪」，
    // 但配置看起来完全正确。

    #[test]
    fn deps_ready_accepts_multi_instance_provider() {
        // 依赖按 base id 声明，实际加载的是 `base@cdn` 实例 —— 注释里点名的场景。
        assert!(deps_ready(
            &[("external.screenshot").to_string()],
            &loaded_ids(&["external.screenshot@cdn"])
        ));
        // 同 base 也在多实例之后仍要成立
        assert!(deps_ready(
            &["external.screenshot".to_string()],
            &loaded_ids(&["other", "external.screenshot@x"])
        ));
    }

    #[test]
    fn deps_ready_does_not_match_bare_prefix_without_at() {
        // 边界：`external.screenshot` 的 provider 不能是 `external.screenshotter`。
        // 若把 `format!("{d}@")` 的 @ 去掉，这个近似名就会被当成已就绪，
        // 于是真正缺依赖的插件被放行，运行期 invoke 才报「插件不存在」。
        assert!(!deps_ready(
            &["external.screenshot".to_string()],
            &loaded_ids(&["external.screenshotter"])
        ));
        assert!(!deps_ready(
            &["external.screenshot".to_string()],
            &loaded_ids(&["external"])
        ));
    }

    #[test]
    fn deps_ready_requires_every_declared_dep() {
        let deps = vec!["a".to_string(), "b".to_string()];
        // 只满足一半必须判 false。`all()` 写成 `any()` 的话，缺依赖的插件
        // 会在启动阶段被接受，用户看到的是它偶尔能跑、偶尔报错。
        assert!(!deps_ready(&deps, &loaded_ids(&["a"])));
        assert!(deps_ready(&deps, &loaded_ids(&["a", "b"])));
    }

    // --- resolve_dependency_order -------------------------------------------
    // 现有 2 测只覆盖「正常拓扑」和「直接缺依赖」。这里补环、级联拒绝、
    // 多实例 provider、already_loaded 四条。
    // 故障形状：排序错 → 依赖还没起就被 handle()，用户见「插件调用失败」；
    // 环没被拒 → Kahn 队列排空后这些插件既不加载也不报错，凭空消失。

    #[test]
    fn dependency_cycle_rejects_every_participant() {
        let descs = descs_of(&[("a", &["b"]), ("b", &["a"])]);
        let (order, rejected) = resolve_dependency_order(&descs, &Default::default());
        // 环里谁都排不出来：必须一个都不加载 + 两个都被明确拒绝。
        assert_eq!(order, Vec::<String>::new());
        assert_eq!(rejected.len(), 2);
        assert_eq!(
            rejected.get("a").map(String::as_str),
            Some("dependency cycle")
        );
        assert_eq!(
            rejected.get("b").map(String::as_str),
            Some("dependency cycle")
        );
    }

    #[test]
    fn dependency_self_reference_is_not_a_cycle() {
        // 自依赖：`if p == *id { continue }`（L1151）保证不会自己挡自己。
        // 去掉这个 guard 后 indegree 永远 >0，于是正常插件被误判成环而拒绝加载。
        let descs = descs_of(&[("a", &["a"])]);
        let (order, rejected) = resolve_dependency_order(&descs, &Default::default());
        assert_eq!(order, vec!["a".to_string()]);
        assert!(rejected.is_empty());
    }

    #[test]
    fn dependency_unavailable_cascades_to_dependents() {
        // a 缺依赖；b 依赖 a。b 的拒绝理由必须是「a 不可用」而不是「a 缺失」，
        // 且级联要收敛（`while changed` 不死循环）。
        let descs = descs_of(&[("a", &["missing"]), ("b", &["a"]), ("c", &["b"])]);
        let (order, rejected) = resolve_dependency_order(&descs, &Default::default());
        assert_eq!(order, Vec::<String>::new());
        assert_eq!(rejected.len(), 3);
        assert_eq!(
            rejected.get("a").map(String::as_str),
            Some("missing dependency missing")
        );
        assert_eq!(
            rejected.get("b").map(String::as_str),
            Some("dependency a is unavailable")
        );
        assert_eq!(
            rejected.get("c").map(String::as_str),
            Some("dependency b is unavailable")
        );
    }

    #[test]
    fn dependency_multi_instance_provider_sorts_before_dependent() {
        // 依赖写成 base id，本批只提供 `base@cdn`：既不能误判缺失，也必须排在
        // 依赖者前面（provider 边要按 `{dep}@` 前缀匹配，L1147）。
        let descs = descs_of(&[("dep.base@cdn", &[]), ("consumer", &["dep.base"])]);
        let (order, rejected) = resolve_dependency_order(&descs, &Default::default());
        assert!(rejected.is_empty());
        assert_eq!(
            order,
            vec!["dep.base@cdn".to_string(), "consumer".to_string()]
        );
    }

    #[test]
    fn dependency_satisfied_by_already_loaded_instance() {
        // 分两轮加载：provider 在上一轮已经起来了，本轮只有 consumer。
        // already_loaded 分支（L1123-1124）没被现有任何测试碰过。
        let descs = descs_of(&[("consumer", &["dep.base"])]);
        let (order, rejected) = resolve_dependency_order(&descs, &loaded_ids(&["dep.base@cdn"]));
        assert!(rejected.is_empty());
        assert_eq!(order, vec!["consumer".to_string()]);
    }

    #[test]
    fn dependency_order_rejects_nothing_for_empty_batch() {
        // 空批次必须安静返回，不能因为 `descs.is_empty()` 的早退被删掉而
        // 在后面的 indegree 处理里 panic。
        let (order, rejected) = resolve_dependency_order(&HashMap::new(), &Default::default());
        assert_eq!(order, Vec::<String>::new());
        assert!(rejected.is_empty());
    }

    // --- json_i64 / json_stringish / resolve_message_fields ------------------
    // 这些是插件经 gRPC 传回的字段的容错层。故障形状很具体：触发日志里
    // 消息 ID 空白 / 恒为 0、点日志跳不到原消息。

    #[test]
    fn json_i64_missing_and_uncoercible_keys_are_zero() {
        let data = json!({"n": 7, "big": 18446744073709551615u64, "s": "12", "b": true});
        assert_eq!(json_i64(&data, "n"), 7);
        // u64 超出 i64：`as u64 as i64` 会绕成 -1。这是既有语义，钉住它，
        // 免得哪天「顺手修成 0」导致 id 对齐关系变化。
        assert_eq!(json_i64(&data, "big"), -1);
        assert_eq!(json_i64(&data, "s"), 12);
        assert_eq!(json_i64(&data, "b"), 0);
        assert_eq!(json_i64(&data, "absent"), 0);
        let nullish = json!({"k": null});
        assert_eq!(json_i64(&nullish, "k"), 0);
    }

    #[test]
    fn json_stringish_stringifies_every_scalar_shape() {
        let data = json!({
            "s": "42",
            "i": 7,
            "u": 18446744073709551615u64,
            "f": 12.9
        });
        assert_eq!(json_stringish(&data, "s"), Some("42".to_string()));
        assert_eq!(json_stringish(&data, "i"), Some("7".to_string()));
        // 超出 i64 的数字必须走 as_u64 分支拿到完整值，而不是被 as_i64 吞成 None。
        assert_eq!(
            json_stringish(&data, "u"),
            Some("18446744073709551615".to_string())
        );
        // f64 截断成整数串（不是 "12.9"）：seq 语义是整数序号，带小数点会让
        // 下游按字符串比较时匹配不上。
        assert_eq!(json_stringish(&data, "f"), Some("12".to_string()));
    }

    #[test]
    fn json_stringish_rejects_non_scalar_values() {
        let data = json!({"b": true, "o": {"k": 1}, "a": [1], "n": null});
        // 必须返回 None 而不是把 `{"k":1}` 之类序列化出去：否则 message_seq
        // 会变成一段 JSON 文本，日志里出现看不懂的长串。
        assert_eq!(json_stringish(&data, "b"), None);
        assert_eq!(json_stringish(&data, "o"), None);
        assert_eq!(json_stringish(&data, "a"), None);
        assert_eq!(json_stringish(&data, "n"), None);
        assert_eq!(json_stringish(&data, "absent"), None);
    }

    #[test]
    fn resolve_message_fields_zero_message_id_falls_back_to_seq() {
        // 现有 3 测全用非 0 的 message_id，从没走过 `direct != 0` 的 else。
        // OneBot 在某些事件里就是回 message_id: 0，此时 seq 才是可用坐标。
        let data = json!({"message_id": 0, "seq": 5});
        assert_eq!(resolve_message_fields(&data), (5i64, "5".to_string()));
    }

    #[test]
    fn resolve_message_fields_uses_message_seq_before_seq() {
        // 两个键都在时 message_seq 优先（Go getString 对齐）。若优先级反过来，
        // 日志里 seq 与 message_seq 不一致的机器人就会串号。
        let data = json!({"message_id": 3, "message_seq": "900", "seq": "1"});
        assert_eq!(resolve_message_fields(&data), (3i64, "900".to_string()));
    }

    #[test]
    fn resolve_message_fields_empty_payload_is_zeroed() {
        // 兜底必须是 (0, "")，不能 panic / 不能是 (0, "0")。
        assert_eq!(resolve_message_fields(&json!({})), (0i64, String::new()));
    }

    // --- read_readiness ------------------------------------------------------
    // 插件子进程的握手入口。上面说的 9 个子进程测试只能造「立刻退出」和
    // 「挂住不给输出」两种进程；「首行是别的文本」「首行 JSON 缺字段」这两类
    // 现实里最常见的插件 bug 只能在这里钉。

    #[tokio::test]
    async fn readiness_empty_stdout_reports_closed_stream() {
        let err = read_readiness(&b""[..])
            .await
            .expect_err("plugin closing stdout must fail");
        // 逐字锁死这句：它是用户在「插件一闪就没」时唯一能看到的线索。
        assert_eq!(err.to_string(), "plugin closed stdout before readiness");
    }

    #[tokio::test]
    async fn readiness_consumes_only_first_stdout_line() {
        let expected = Readiness::new("127.0.0.1:45123", "a".repeat(64));
        let line = expected.to_json_line().unwrap();
        // readiness 之后继续往 stdout 写日志是常见情况（依赖库直接 println）。
        // 读多一行就会把日志当 JSON 解析，插件永远起不来。
        let stream = format!("{line}\n[info] still logging to stdout\n");
        let got = read_readiness(stream.as_bytes())
            .await
            .expect("first line is a valid readiness");
        assert_eq!(got, expected);
        assert_eq!(got.addr, "127.0.0.1:45123");
        assert_eq!(got.protocol_version, PROTOCOL_VERSION);
    }

    #[tokio::test]
    async fn readiness_rejects_partial_json_first_line() {
        // 首行是合法 JSON 但缺 token：必须报错（由 `?` 转成 anyhow），
        // 不能给你一个 token="" 的客户端然后卡在第一次 gRPC 调用上。
        let stream = "{\"protocol_version\":\"nyanyabot.plugin.v1\",\"addr\":\"127.0.0.1:9\"}\n";
        let err = read_readiness(stream.as_bytes())
            .await
            .expect_err("readiness missing token must fail");
        let msg = err.to_string();
        assert!(
            msg.contains("missing field") && msg.contains("token"),
            "unexpected err: {msg}"
        );
    }

    // --- list_plugin_executables --------------------------------------------
    // 完全无人看守（见文件头注释）。故障形状：plugins/ 目录里多一个杂文件，
    // 用户要么看见插件凭空消失，要么宿主去 spawn 一个根本不是插件的文件。

    #[cfg(unix)]
    fn make_file(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, b"#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[cfg(unix)]
    fn names_of(paths: &[PathBuf]) -> Vec<String> {
        paths
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn plugin_executables_requires_prefix_and_exec_bit() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        make_file(&root.join("nyanyabot-plugin-echo"), 0o755);
        make_file(&root.join("nyanyabot-plugin-notexec"), 0o644);
        make_file(&root.join("helper"), 0o755);
        make_file(&root.join("nyanyabot-plugins-stray"), 0o755);
        let mut found = list_plugin_executables(root).unwrap();
        found.sort();
        // 精确集合：只留「有 `nyanyabot-plugin-` 前缀 + 有执行位」的文件。
        // 两点都各有一个近似名负例（helper 无前缀 / nyanyabot-plugins-stray 少连字符），
        // 少一个 `-` 就放行会让名字相近的二进制被当插件 spawn。
        // notexec 被跳过意味着 chmod 丢了的插件会**静默消失**（不报错、不记日志），
        // 这是已记录的可观测性缺陷，见报告；此断言锁的是当前真实行为。
        assert_eq!(names_of(&found), vec!["nyanyabot-plugin-echo".to_string()]);
    }

    #[cfg(unix)]
    #[test]
    fn plugin_executables_prefix_match_is_not_anchored_at_the_end() {
        // 表征测试（characterization）：前缀过滤只看 `starts_with`，所以
        // `nyanyabot-plugin-echo.bak` 这种备份副本会被当插件返回，宿主随后
        // 会去 spawn 它。当前行为如此，报告里作为缺陷提出；若将来收紧成
        // 完整名/后缀匹配，这条会红 —— 那正是我们想要的提醒。
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        make_file(&root.join("nyanyabot-plugin-echo"), 0o755);
        make_file(&root.join("nyanyabot-plugin-echo.bak"), 0o755);
        make_file(&root.join("nyanyabot-plugin-notes.txt"), 0o755);
        make_file(&root.join("nyanyabot-plugin-"), 0o755);
        let mut found = list_plugin_executables(root).unwrap();
        found.sort();
        // 注意 `nyanyabot-plugin-notes.txt` 也在结果里：它是一段纯文本，只是带了
        // 执行位（从 tar 包里解出来的文档很常见）。宿主拿到它以后会真的去 spawn，
        // 用户看到的是「spawn ...: Exec format error」。当前行为如此。
        assert_eq!(
            names_of(&found),
            vec![
                "nyanyabot-plugin-".to_string(),
                "nyanyabot-plugin-echo".to_string(),
                "nyanyabot-plugin-echo.bak".to_string(),
                "nyanyabot-plugin-notes.txt".to_string()
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn plugin_executables_skips_directories_with_the_same_name() {
        // 目录本身带 x 位（0o755），所以只有 `is_file()` 能挡住它。
        // 若这个 guard 被删，宿主会尝试 spawn 一个目录 → 用户看到
        // 「spawn ...: Permission denied」这种完全看不出根因的报错。
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("nyanyabot-plugin-echo")).unwrap();
        make_file(&root.join("nyanyabot-plugin-real"), 0o755);
        let mut found = list_plugin_executables(root).unwrap();
        found.sort();
        assert_eq!(names_of(&found), vec!["nyanyabot-plugin-real".to_string()]);
    }

    #[test]
    fn plugin_executables_missing_dir_reports_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("plugins");
        let err = list_plugin_executables(&missing).expect_err("missing dir must error");
        let msg = format!("{err:#}");
        // 报错必须带上是哪个目录，否则用户在多个 plugins_dir 里找不到原因。
        assert!(
            msg.contains(&format!("read_dir {}", missing.display())),
            "unexpected err: {msg}"
        );
    }
}

// ===========================================================================
// 第九轮铺量：`begin_trace` / `end_trace` 的配对语义。
//
// 为什么这块必须有人钉：`traces` 全仓只有 4 处用法 —— `PluginHost` 的字段声明、
// `new()` 里的初始化、`begin_trace` 的 insert、`end_trace` 的 remove。**没有 TTL、
// 没有容量上限、没有清扫任务、没有任何其它读者**（D-2 修复没有改变这个事实，只是把
// 后两处各自的临界区收紧到一条语句，并把 `.unwrap()` 换成中毒恢复分支）。
// 生产侧 6 个调用点（dispatch/mod.rs:125/158/263/323、
// cron/mod.rs:142/180）此前在 `crates/nyanyabot/tests/`（41 个 `.rs`）里零引用。
//
// 可观察面（决定了下面为什么只断言 `traces`，不去断言「日志有没有落库」）：
// `end_trace` 落库靠 `tokio::spawn(rec.record_async(..))`，而
// `Recorder` 只有在 `start_async()` 连上 Postgres 后才建 `tx`
// （triggerlog/mod.rs:164-166）；没有库时 `if let Some(tx)` 不成立（:229），
// 记录就地丢弃，而计数器 `Recorder::total` 是私有字段、跨模块读不到，
// `Recorder::stats()` 又只查 Postgres（无库时恒返回 default）。
// ⇒「记录有没有写、字段填得对不对」在单元层面不可观察（见报告的结构缺陷一节）；
// 能确定性观察的只有 `traces` 这张表的增删、`tokio::spawn` 这一句的存在性，
// 以及这把锁**是否还能继续被使用**（D-2 那组测试的全部判据）。
// ===========================================================================
#[cfg(test)]
mod tests_trace {
    use super::*;
    use crate::onebot::ob11::ApiResponse;
    use crate::pluginhost::host_service::CallOneBotFn;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use tempfile::TempDir;

    struct Fixture {
        host: Arc<PluginHost>,
        /// 必须持有：`Store` 的 config.json 写在这个目录里。
        _dir: TempDir,
    }

    /// 形状照抄 `cron/mod.rs:274` 的既有 fixture，不自创。
    /// `PluginHost::new` 绑的是 `127.0.0.1:0`（L97-98）临时端口，
    /// 不存在端口争用；trace 断言全程不建任何 gRPC 连接，也不需要等就绪。
    async fn fixture() -> Fixture {
        let dir = TempDir::new().expect("tempdir");
        let store = Store::new(dir.path()).expect("store");
        let pm = Manager::new();
        let stats = Stats::new();
        let call_onebot: CallOneBotFn = Arc::new(|_action, _params, _self_id, _trace| {
            Box::pin(async move { Ok(ApiResponse::default()) })
        });
        let host = PluginHost::new(pm, store, stats, call_onebot)
            .await
            .expect("plugin host");
        Fixture { host, _dir: dir }
    }

    /// 现存 trace_id，排序后返回，保证失败信息可读、断言与 map 迭代序无关。
    fn live(host: &PluginHost) -> Vec<String> {
        let mut v: Vec<String> = host.traces.read().unwrap().keys().cloned().collect();
        v.sort();
        v
    }

    /// 读 traces 的中毒状态。`RwLock::read()` 的 Err 只有中毒一种成因
    /// （不存在"忙"这种状态），所以它是「已中毒」的精确判据。
    /// 返回 `true` = 已中毒。
    fn traces_poisoned(host: &PluginHost) -> bool {
        host.traces.read().is_err()
    }

    /// `live()` 的中毒容忍版：`read().unwrap()` 在中毒后必然恐慌（std 的中毒标志
    /// 只能由 `clear_poison()` 清除，而修复方案**故意不**清除它 —— 见下面
    /// `end_trace_recovers_after_the_traces_lock_is_poisoned` 的第 ④ 段），
    /// 所以"已经中毒"的那些场景必须用这个读法观察 `traces`。
    /// 它镜像的正是生产代码的恢复分支：`PoisonError::into_inner()`。
    fn live_ignoring_poison(host: &PluginHost) -> Vec<String> {
        let guard = host
            .traces
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut v: Vec<String> = guard.keys().cloned().collect();
        v.sort();
        v
    }

    // --- begin_trace -------------------------------------------------------
    // 故障形状：这里写错的字段会原样变成 plugin_trigger_logs 的列
    // （`end_trace` spawn 出去的 future 直接把 record.* 填进 TriggerRecord），
    // 用户在 WebUI 触发日志里
    // 看到「A 插件的失败记在 B 插件头上」。

    #[tokio::test(start_paused = true)]
    async fn begin_trace_stages_every_field_and_a_plausible_start_stamp() {
        let f = fixture().await;
        let before = chrono::Utc::now();
        f.host.begin_trace(
            "t1",
            "plugin.a",
            "listener.7",
            "command",
            json!({"user_id": 42}),
        );
        let after = chrono::Utc::now();

        let staged = f
            .host
            .traces
            .read()
            .unwrap()
            .get("t1")
            .cloned()
            .expect("begin_trace must stage the record");
        assert_eq!(staged.trace_id, "t1");
        assert_eq!(staged.plugin_id, "plugin.a");
        assert_eq!(staged.listener_id, "listener.7");
        assert_eq!(staged.trace_type, "command");
        assert_eq!(staged.data, json!({"user_id": 42}));
        // `start` 决定 `end_trace` 里的 duration_ms 与 triggered_at。它若退化成
        // Unix epoch，日志页会出现「耗时五十六年」的行；若改成取 end 时刻，
        // 耗时恒为 0。chrono 不受 tokio 虚拟时钟控制（已实测），所以只能取
        // 区间断言 —— 这是量具的边界，不是偷懒。
        assert!(
            staged.start >= before && staged.start <= after,
            "start={} outside [{before}, {after}]",
            staged.start
        );
        assert_eq!(live(&f.host), vec!["t1".to_string()]);
    }

    #[tokio::test(start_paused = true)]
    async fn begin_trace_with_a_reused_id_silently_replaces_the_staged_trace() {
        // 表征测试（characterization）：`begin_trace` 用的是 `insert`，同 id 二次 begin = 覆盖。
        // 第一条 trace 从此不可能被 end（它的 key 已经代表了第二条），日志里
        // 也不会有它任何一行；更糟的是它的 plugin_id 被第二条顶替 ——
        // 如果调用方复用了 trace_id，A 插件的失败会记成 B 插件的失败。
        // uuid v4（见下一条）让这个概率≈0，所以这是"锁语义"而非"报事故"。
        let f = fixture().await;
        f.host
            .begin_trace("dup", "plugin.first", "l1", "command", json!({"n": 1}));
        f.host
            .begin_trace("dup", "plugin.second", "l2", "cron", json!({"n": 2}));

        assert_eq!(live(&f.host), vec!["dup".to_string()]);
        let staged = f
            .host
            .traces
            .read()
            .unwrap()
            .get("dup")
            .cloned()
            .expect("staged");
        assert_eq!(staged.plugin_id, "plugin.second");
        assert_eq!(staged.listener_id, "l2");
        assert_eq!(staged.trace_type, "cron");
        assert_eq!(staged.data, json!({"n": 2}));

        f.host.end_trace("dup", true, "");
        // 一次 end 只能配平一条：覆盖掉的那条没有任何回收路径。
        assert!(f.host.traces.read().unwrap().is_empty());
    }

    #[test]
    fn trace_ids_never_repeat_within_a_batch() {
        // `end_trace` 的唯一 key 就是 trace_id，两条并发触发撞同一个 id 会走上面
        // 那条覆盖路径（前一条永久丢失）。这条锁住 id 生成器不重复、不固定，
        // 而不是只锁「两次不相等」。
        let rt = tokio::runtime::Runtime::new().unwrap();
        let f = rt.block_on(fixture());
        let mut seen = std::collections::HashSet::new();
        for _ in 0..500 {
            assert!(
                seen.insert(f.host.generate_trace_id()),
                "generate_trace_id returned a duplicate"
            );
        }
        assert_eq!(seen.len(), 500);
        drop(f);
        drop(rt);
    }

    // --- end_trace：回收路径 ------------------------------------------------
    // 故障形状：回收靠 `remove(trace_id)` 先行，然后才判 recorder（D-2 修复后是
    // 两次 early-return；修复前是一条 let-chain，`remove` 写在**条件位**上，
    // 所以"先摘条目再判 recorder"这一点前后一致）。
    // 摘多了 = 日志丢行；摘少了 = traces 永久滞留。

    #[tokio::test(start_paused = true)]
    async fn end_trace_drains_the_entry_even_with_no_recorder_configured() {
        // 证伪「recorder 为 None 会让 trace 滞留」这个猜测：`remove` 先执行，
        // 所以条目照样被摘走。代价是整条触发被静默丢弃且无 warn!/error!。
        // 生产可达性已核：`set_trigger_recorder` 只在 app.rs:196 调一次，紧跟
        // `PluginHost::new`（:193）之后、Dispatcher 构造（:211）之前，所以 None
        // 只存在于启动瞬间的窗口内，不是用户可见故障 —— 见报告 §5。
        let f = fixture().await;
        assert!(f.host.trigger_recorder.read().unwrap().is_none());

        f.host.begin_trace("t", "p", "l", "event", json!({}));
        assert_eq!(live(&f.host), vec!["t".to_string()]);
        f.host.end_trace("t", true, "");
        assert!(f.host.traces.read().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn second_end_trace_for_the_same_id_is_a_no_op() {
        // 重复 end 的真实危害是**重复落行**：若哪天把 remove 换成 get，
        // 同一个 trace_id 会在日志页出现两行（其中一行还是相反的 success 结论）。
        // remove 返回 None ⇒ 函数直接 return ⇒ 第二次什么都不做。
        let f = fixture().await;
        f.host.begin_trace("t", "p", "l", "event", json!({}));
        f.host.end_trace("t", true, "");
        assert!(f.host.traces.read().unwrap().is_empty());
        f.host.end_trace("t", false, "boom");
        assert!(f.host.traces.read().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn end_trace_for_an_unknown_id_cannot_disturb_other_traces() {
        // 未知 id 的正确行为是「整条 no-op」，不是「顺手清空」也不是「摘掉任意一条」。
        let f = fixture().await;
        f.host.begin_trace("keep-a", "p", "l", "event", json!({}));
        f.host.begin_trace("keep-b", "p", "l", "cron", json!({}));
        f.host.end_trace("never-begun", true, "");
        assert_eq!(
            live(&f.host),
            vec!["keep-a".to_string(), "keep-b".to_string()]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn interleaved_traces_are_reclaimed_independently() {
        // 两条 trace 同时进行、后开始的先结束（并发 dispatch 的常态）。
        // 若 end 按插入序或「最后一条」回收，这里立刻露馅。
        let f = fixture().await;
        f.host
            .begin_trace("a", "plugin.a", "la", "event", json!({"tag": "a"}));
        f.host
            .begin_trace("b", "plugin.b", "lb", "command", json!({"tag": "b"}));
        assert_eq!(live(&f.host), vec!["a".to_string(), "b".to_string()]);

        f.host.end_trace("b", false, "second one failed");
        assert_eq!(live(&f.host), vec!["a".to_string()]);
        let survivor = f
            .host
            .traces
            .read()
            .unwrap()
            .get("a")
            .cloned()
            .expect("a must survive b's end");
        assert_eq!(survivor.plugin_id, "plugin.a");
        assert_eq!(survivor.data, json!({"tag": "a"}));
        drop(survivor);

        f.host.end_trace("a", true, "");
        assert!(f.host.traces.read().unwrap().is_empty());
    }

    #[test]
    fn concurrent_pairs_never_lose_or_merge_entries() {
        // 真多线程压这把锁：8 个线程各用互不相交的 id 做 begin→end。
        // recorder 保持 None，所以 end_trace 不会走到 tokio::spawn（见下面两条），
        // 纯 std 线程里也能安全调用。
        // 只要 insert/remove 有一次被交错吃掉，末尾就不会是空表。
        let rt = tokio::runtime::Runtime::new().unwrap();
        let f = rt.block_on(fixture());
        let mut expected = 0_usize;
        std::thread::scope(|scope| {
            for t in 0..8 {
                let host = Arc::clone(&f.host);
                scope.spawn(move || {
                    for i in 0..40 {
                        let id = format!("t{t}-{i}");
                        host.begin_trace(&id, "p", "l", "event", json!({"i": i}));
                        host.end_trace(&id, true, "");
                    }
                });
                expected += 40;
            }
        });
        assert_eq!(expected, 320);
        assert!(
            f.host.traces.read().unwrap().is_empty(),
            "unpaired traces: {:?}",
            live(&f.host)
        );
        drop(f);
        drop(rt);
    }

    // --- 跳过 end_trace 的两条真实出口：panic / 取消 -------------------------
    // 这两条不是"理论可能"：begin 与 end 都住在 tokio 任务里
    // （dispatch/mod.rs:51、cron/mod.rs:99/121），任务被 panic 打穿或被 abort 时，
    // end_trace 就是不会执行；而 traces 没有任何兜底可把它收走。

    #[tokio::test(start_paused = true)]
    async fn a_trace_begun_before_a_task_panic_is_never_reclaimed() {
        let f = fixture().await;
        f.host
            .begin_trace("panic-me", "plugin.a", "l", "command", json!({}));

        let host = Arc::clone(&f.host);
        let handle = tokio::spawn(async move {
            // 模拟 begin(L263) 与 end(L323) 之间的宿主代码炸掉。
            let addr = host.host_addr();
            panic!("plugin handler exploded while dispatching to {addr}");
        });
        let err = handle
            .await
            .expect_err("a panicking task must surface a JoinError");
        // 顺带钉住"panic 在任务边界被吞掉"：is_panic() ⇒ 宿主进程继续活着，
        // 于是没有任何后续动作会把这条 trace 补 end。
        assert!(err.is_panic(), "expected a panic, got {err}");
        assert_eq!(live(&f.host), vec!["panic-me".to_string()]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_trace_begun_before_a_task_abort_is_never_reclaimed() {
        // 比 panic 更日常的向量：`Scheduler::stop()`（cron/mod.rs:186-189）对每个
        // cron 任务句柄做 `handle.abort()`，而 begin(cron/mod.rs:142) 与
        // end(cron/mod.rs:180) 之间正好夹着一个 `live.handle(..).await`。
        // 取消点落在中间 ⇒ 这条 trace 永久滞留。
        let f = fixture().await;
        let (begun_tx, begun_rx) = tokio::sync::oneshot::channel::<()>();
        let host = Arc::clone(&f.host);
        let handle = tokio::spawn(async move {
            host.begin_trace(
                "in-flight",
                "plugin.cron",
                "c1",
                "cron",
                json!({"schedule": "* * * * *"}),
            );
            let _ = begun_tx.send(());
            // 悬在 begin 与 end 之间的那个 await 点上，等价于 handler 永不返回。
            std::future::pending::<()>().await;
        });
        // 用 oneshot 而不是 yield_now/sleep 确认 begin **确实执行过**；
        // 否则 abort 可能早于 begin，测试会"因为错误的原因"通过。
        begun_rx.await.expect("task must report begin_trace done");
        handle.abort();
        let err = handle
            .await
            .expect_err("an aborted task must surface a JoinError");
        assert!(err.is_cancelled(), "expected cancellation, got {err}");
        assert_eq!(live(&f.host), vec!["in-flight".to_string()]);
    }

    // --- spawn 的存在性：用「runtime 外调用」当确定性探针 ---------------------

    #[test]
    fn end_trace_does_not_poison_the_traces_lock_when_the_spawn_panics() {
        // ── 历史形状（D-2 的原始证据，改动前这条断言的是"坏"）─────────────────
        // 这条测试原本叫 `end_trace_holds_the_traces_lock_across_the_spawn_and_
        // poisons_it_when_that_panics`，它锁的是**缺陷本身**：`end_trace` 是同步签名，
        // 但落库走 `tokio::spawn` ⇒ 隐含 runtime 依赖，在 runtime 外调它就是一次
        // 确定性 panic。当时 `traces.write()` 的守卫因为 edition 2024 的 let-chain
        // scrutinee 临时量作用域延长到整条 if-let 语句结束，panic 时**仍然持有**
        // ⇒ `RwLock` 中毒，且 `crates/` 下 93 个 `.rs` 里 `clear_poison` 出现 0 次、
        // 非测试代码里 14 处 `into_inner` 逐条核对全是 gRPC `Request`/`Response` 解包、
        // **没有一处**是 `PoisonError::into_inner` ⇒ 一旦中毒只能重启进程。
        // 那两条断言（"必须中毒"、"此后每一次 begin_trace 都必须恐慌"）在修复后
        // 会反向失败，这是**预期结果**，不是回归。
        //
        // ── 现在锁的是恢复语义 ─────────────────────────────────────────────
        // ① 临界区收紧后，spawn panic 时写守卫**已经释放** ⇒ 不再中毒；
        // ② 因此中毒之后的全线停摆也不再可能发生：下一次 begin_trace 照常工作。
        // 「runtime 外调用」这个探针继续留着 —— 它同时还是"recorder 分支确实走到了
        // spawn"的证据（`outcome.is_err()`），与锁是否中毒无关。
        let rt = tokio::runtime::Runtime::new().unwrap();
        let f = rt.block_on(fixture());
        f.host.set_trigger_recorder(TriggerRecorder::new(
            &crate::config::TriggerLogConfig::default(),
        ));
        f.host
            .begin_trace("lost", "plugin.a", "l", "event", json!({}));
        assert_eq!(live(&f.host), vec!["lost".to_string()]);

        let host = Arc::clone(&f.host);
        let outcome = catch_unwind(AssertUnwindSafe(move || {
            host.end_trace("lost", false, "handler exploded");
        }));
        assert!(
            outcome.is_err(),
            "end_trace with a recorder configured must panic when there is no runtime"
        );
        drop(outcome);

        // ① 定位 panic 发生在哪里 —— 现在用"没有中毒"当判据。
        //   守卫只在 `remove()` 期间持有，所以 panic 落在锁外 ⇔ 锁不中毒。
        //   这同时把「spawn 仍在 recorder 分支里」钉住：panic 确实发生了
        //   （上面 is_err），却没碰到任何锁。
        assert!(
            !traces_poisoned(&f.host),
            "the write guard must already be released at the panic point; \
             a panic outside the critical section may never poison `traces`"
        );
        // ② 条目在 spawn **之前**就被摘走：语义与历史形状一致（这条没变），
        //   但现在可以直接 unwrap —— 能 unwrap 本身就是"锁没坏"的证据。
        assert!(
            f.host.traces.read().unwrap().is_empty(),
            "remove must run before the spawn, otherwise the entry would both leak \
             and be unreachable"
        );

        // ③ 爆炸半径归零：历史上这里断言"下一次 begin_trace 必然恐慌"（永久全线静默，
        //   且 tokio 在任务边界吞掉 panic ⇒ 宿主健康检查照常绿）。修复后必须**不恐慌**。
        let outcome = rt.block_on(async {
            let h = Arc::clone(&f.host);
            let task = tokio::spawn(async move {
                h.begin_trace("next", "plugin.a", "l", "event", json!({}));
            });
            task.await
        });
        outcome.expect(
            "a spawn panic must never break later begin_trace calls: tracing may lose \
             one record, but it may not go permanently silent for every plugin",
        );
        assert_eq!(live(&f.host), vec!["next".to_string()]);

        // ④ 收尾也仍然可用（中毒被挡住之后，后续 end_trace 走的是普通路径）。
        rt.block_on(async {
            f.host.end_trace("next", true, "");
        });
        assert!(f.host.traces.read().unwrap().is_empty());
        drop(f);
        drop(rt);
    }

    #[test]
    fn end_trace_spawns_even_when_the_recorder_is_disabled() {
        // 与上一条只差一件事：recorder 显式 enabled=false —— 而这正是
        // `TriggerLogConfig::default()` 的默认值（config/mod.rs:401）。
        // 仍然 panic ⇒ 证明 enabled 的判定在 spawn **之后**
        // （triggerlog/mod.rs:225 在 record_async 内部），也就是说：
        // 即便用户完全没开触发日志，每一条消息/每一个 cron 仍要白付一次
        // tokio 任务的创建与调度。可优化，非缺陷（见报告 §6 可选改进）。
        let rt = tokio::runtime::Runtime::new().unwrap();
        let f = rt.block_on(fixture());
        let recorder = TriggerRecorder::new(&crate::config::TriggerLogConfig::default());
        assert!(!recorder.is_enabled(), "default config must be disabled");
        f.host.set_trigger_recorder(recorder);
        f.host
            .begin_trace("lost", "plugin.a", "l", "event", json!({}));

        let host = Arc::clone(&f.host);
        let outcome = catch_unwind(AssertUnwindSafe(move || {
            host.end_trace("lost", true, "");
        }));
        // 「spawn 确实执行过」的判据就是这次 panic 本身：在没有 runtime 的线程里，
        // `enabled=false` 挡不住 `tokio::spawn`（判定在 record_async 内部），所以
        // 走到 spawn ⇒ 必 panic。历史上这里还用"锁是否中毒"当第二重定位证据，
        // 修复后中毒已不可能发生，于是那条断言改成锁健康的正证（见上一条的理由）。
        assert!(
            outcome.is_err(),
            "a configured recorder is spawned for, regardless of `enabled`"
        );
        drop(outcome);
        assert!(
            !traces_poisoned(&f.host),
            "the panic comes from the spawn, which now runs outside the lock, \
             so `traces` must stay usable"
        );
        assert!(f.host.traces.read().unwrap().is_empty());
        drop(f);
        drop(rt);
    }

    #[test]
    fn end_trace_without_a_recorder_needs_no_runtime_at_all() {
        // 与上面两条构成一组：recorder=None 时那个 `let Some(rec) = .. else { return }`
        // 短路，根本走不到 spawn，所以在 runtime 外调用完全安全。
        // 注意判据的变化：修复前三条靠「中毒 / 不中毒」区分，修复后三条**都不中毒**，
        // 那个判据失去区分力了 —— 所以这里的正判据换成「不 panic」，
        // 与前两条的 `outcome.is_err()` 一一对应：有 recorder ⇒ 必 panic，
        // 没 recorder ⇒ 绝不 panic。单独任一条都挡不住有人把 spawn 提到
        // recorder 判断之前。
        let rt = tokio::runtime::Runtime::new().unwrap();
        let f = rt.block_on(fixture());
        f.host.begin_trace("x", "plugin.a", "l", "event", json!({}));
        let host = Arc::clone(&f.host);
        let outcome = catch_unwind(AssertUnwindSafe(move || {
            host.end_trace("x", true, "");
        }));
        assert!(
            outcome.is_ok(),
            "a missing recorder must not reach the spawn at all, so calling \
             end_trace outside a runtime must be safe"
        );
        drop(outcome);
        assert!(
            !traces_poisoned(&f.host),
            "the lock must stay usable either way"
        );
        assert!(f.host.traces.read().unwrap().is_empty());
        drop(f);
        drop(rt);
    }

    // --- 中毒恢复（D-2）-----------------------------------------------------
    // 这条链原本的故障形状：`end_trace` 在条件位上取 `traces.write()` 守卫，
    // edition 2024 的 let-chain scrutinee 临时量作用域延长到**整条 if-let 块尾**，
    // 于是块内的数据整形与 `tokio::spawn` 全在持锁期间执行；
    // 任一处 panic ⇒ 守卫在 unwind 中被丢弃 ⇒ `std::sync::RwLock` **永久毒化**。
    // 此后每一次 `begin_trace` / `end_trace` 都在 `.unwrap()` 上恐慌，而这两个函数
    // 住在 dispatch（dispatch/mod.rs:125/158/263/323）与 cron（cron/mod.rs:142/180）
    // 任务内部，tokio 在任务边界把 panic 吞掉，spike 也已实测 `handle()` 的 panic
    // 不会让插件进程退出 ⇒ **所有插件的触发追踪永久静默，且零外部可观测信号**。
    //
    // 与上面那组「用 runtime 外调用作探针」不同，这组测试**直接制造中毒**：
    // 专用线程里持有写锁后 panic，unwind 即毒化。探针与故障之间不再隔着一层
    // 间接推理，所以它才是这条缺陷的正证。

    #[tokio::test(start_paused = true)]
    async fn end_trace_recovers_after_the_traces_lock_is_poisoned() {
        let f = fixture().await;
        // 毒化**之前**先留一条在册 trace：恢复必须能让它照常收尾，
        // 否则"恢复"只是把表锁死在中毒那一刻的状态上。
        f.host
            .begin_trace("before", "plugin.a", "l", "event", json!({}));

        // 专用线程持锁 panic；unwind 丢弃写守卫 ⇒ 中毒。这是 `RwLock` 中毒的
        // 唯一确定性成因，不需要依赖任何被测代码参与。
        let poisoner_host = Arc::clone(&f.host);
        let poisoner = std::thread::spawn(move || {
            let _guard = poisoner_host.traces.write().unwrap();
            panic!("simulated panic while holding the traces write lock");
        });
        // panic 的线程 join 返回 Err，这是预期结果，必须忽略而不是 unwrap。
        assert!(
            poisoner.join().is_err(),
            "the poisoning thread must have panicked"
        );

        // ① 前置确认：锁**确实**处于中毒状态。少了这一步，下面所有断言都可能
        //    只是在一个从未中毒的锁上白跑一遍（"因为错误的原因"通过）。
        assert!(
            traces_poisoned(&f.host),
            "poisoning precondition failed — this test would prove nothing"
        );
        assert_eq!(
            live_ignoring_poison(&f.host),
            vec!["before".to_string()],
            "the pre-poison entry must still be on the books"
        );

        // ② `begin_trace` 不再恐慌，并且**真的写进了表**（不是"没恐慌也没写"）。
        f.host
            .begin_trace("after", "plugin.b", "l", "command", json!({}));
        assert_eq!(
            live_ignoring_poison(&f.host),
            vec!["after".to_string(), "before".to_string()]
        );

        // ③ 收尾语义：在中毒过的锁上 `end_trace` 仍能把这条 trace 摘走。
        f.host.end_trace("after", false, "boom");
        assert_eq!(
            live_ignoring_poison(&f.host),
            vec!["before".to_string()],
            "end_trace must still reclaim the entry on a previously poisoned lock"
        );

        // ④ 永久性：连做两轮才叫"降级为丢一次追踪"，而不是"碰巧恢复了第一次"。
        f.host.end_trace("before", true, "");
        assert!(
            live_ignoring_poison(&f.host).is_empty(),
            "the pre-poison entry must be reclaimable too, got {:?}",
            live_ignoring_poison(&f.host)
        );
        for i in 0..2 {
            let id = format!("post-{i}");
            f.host.begin_trace(&id, "plugin.c", "l", "event", json!({}));
            assert_eq!(live_ignoring_poison(&f.host), vec![id.clone()]);
            f.host.end_trace(&id, true, "");
            assert!(live_ignoring_poison(&f.host).is_empty());
        }

        // ⑤ 恢复是**逐次**的而不是自愈的：修复用 `PoisonError::into_inner()`
        //    而不是 `clear_poison()`，所以中毒标志仍在，每一次访问都走恢复分支。
        //    保留这个标志是刻意的：未来若有别的读者（含本文件的 `live()`）撞上它，
        //    仍然能"看见"这里曾经坏过，而不是被静悄悄抹平。
        assert!(
            traces_poisoned(&f.host),
            "the poison flag is deliberately left set; every access goes through \
             the recovery branch, which is what bounds the damage to one lost trace"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn end_trace_drains_the_recorder_path_and_leaves_the_lock_healthy() {
        // 失败收尾的正证：装上 recorder（即 `tokio::spawn` 那一支真的会走到）、
        // 以 success=false + 非空 error_message 收尾，条目必须被摘走，
        // 且这一整次调用不得把锁弄成中毒 —— 数据整形与 spawn 现在都在锁外。
        let f = fixture().await;
        f.host.set_trigger_recorder(TriggerRecorder::new(
            &crate::config::TriggerLogConfig::default(),
        ));
        f.host.begin_trace(
            "fail-1",
            "plugin.a",
            "listener.7",
            "command",
            json!({"self_id": 1, "user_id": 42, "message_id": 99}),
        );

        f.host.end_trace("fail-1", false, "boom");
        // 让被 spawn 的 future 真的跑一次（current_thread + paused 下 spawn 只排队）。
        tokio::task::yield_now().await;

        assert!(
            f.host.traces.read().unwrap().is_empty(),
            "the entry must be reclaimed even on the failure path, got {:?}",
            live(&f.host)
        );
        assert!(
            !traces_poisoned(&f.host),
            "a normal end_trace must never leave traces poisoned"
        );
        // 为什么到此为止：`success` / `error_message` 落在 spawned future 构造的
        // `TriggerRecord` 里，而那条记录的唯一去处是 `Recorder::record_async`
        // （triggerlog/mod.rs:224-232）—— 它先把记录投给 `tx`（私有字段，跨模块
        // 无法安装），再靠 `total: AtomicI64`（同为私有字段）计数；`Recorder::stats()`
        // 只查 Postgres，无库时恒返回 default。⇒ 单元层面**没有任何 pub 读面**能看到
        // 这两个字段。这里能确定性断言的最大面就是"条目被摘走 + 锁健康 + 走到 spawn
        // 而不炸"，字段级契约由 triggerlog 自己的测试与集成层覆盖（见报告）。
    }

    // --- instance_ids_for 的 seen 去重（上一轮点名「恰好没构造重复键」）------

    #[test]
    fn instance_ids_dedups_a_key_present_in_both_config_maps() {
        // `seen`（L1062/L1066）存在的唯一理由：`cfg.plugins` 与
        // `cfg.plugin_controls` 是两个独立 map，同一个实例名可以合法地同时出现在
        // 两边（用户在两处都写了 `external.echo@cdn`）。去掉 seen 就会返回两条
        // 一样的 id ⇒ 宿主在 L310 撞上 `started.contains_key(&inst)`，用户看到
        // 「duplicate plugin_id already loaded: external.echo@cdn」，
        // 而这纯粹是他自己没做任何错事的结果。
        let mut cfg = AppConfig::default();
        cfg.plugins
            .insert("external.echo@cdn".into(), json!({"x": 1}));
        cfg.plugin_controls
            .insert("external.echo@cdn".into(), Default::default());
        assert_eq!(
            instance_ids_for("external.echo", &cfg, false),
            vec!["external.echo@cdn".to_string()]
        );
    }

    #[test]
    fn instance_ids_never_repeats_base_when_base_is_configured_in_both_maps() {
        // 第二个 `seen.insert(base_id)`（L1074）核起来是**恒真的死条件**：multi_ids
        // 只收 `key != base_id`（L1064 的 if/else 已经排他）且
        // `key.starts_with("base@")` 的键，base 自己永远进不了 seen。
        // 所以这里锁的是它外面的行为（base 恰好出现一次），并作为「将来有人改动
        // seen 语义」的哨兵 —— 那两个 seen 现在是同一张网的两股，拆掉任一股都会红。
        let mut cfg = AppConfig::default();
        cfg.plugins.insert("external.echo".into(), json!({}));
        cfg.plugins.insert("external.echo@cdn".into(), json!({}));
        cfg.plugin_controls
            .insert("external.echo".into(), Default::default());
        cfg.plugin_controls
            .insert("external.echo@cdn".into(), Default::default());
        let mut ids = instance_ids_for("external.echo", &cfg, false);
        let count = ids.len();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), count, "duplicate instance id in {ids:?}");
        assert_eq!(
            ids,
            vec!["external.echo".to_string(), "external.echo@cdn".to_string()]
        );
    }
}
