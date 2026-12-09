use std::sync::Arc;

use anyhow::{Context, Result};
use serde_json::Value;
use tracing::info;

use crate::chatlog;
use crate::config::Store;
use crate::cron::Scheduler;
use crate::dedup::{Deduper, MemoryDeduper};
use crate::dispatch::Dispatcher;
use crate::onebot::reversews::Server as ReverseWsServer;
use crate::onebot::transport::{OneBotTransports, ReverseWsTransport};
use crate::plugin::Manager;
use crate::pluginhost::PluginHost;
use crate::protocol::ProtocolRegistry;
use crate::protocol::connect::{ConnectAdapter, ConnectSettings};
use crate::protocol::milky::{MilkyAdapter, MilkySettings};
use crate::protocol::onebot::OneBotAdapter;
use crate::protocol::satori::{SatoriAdapter, SatoriSettings};
use crate::stats::Stats;
use crate::triggerlog;
use crate::util::workspace_data_dir;
use crate::web::WebServer;

/// 构造并注册一个非 OneBot 协议适配器：解析配置 → 启用则建适配器并入注册表。
///
/// Milky / Satori / Connect 三个协议的接线形态完全一致，只有设置类型、适配器
/// 构造与启用日志字段不同，故收敛到此。行为与原先三段 `match` 逐字等价
/// （含 `enabled` 判定、无效配置的 `invalid {label} config; ignoring` 文案、
/// 注册顺序；未启用与解析失败都返回 `None`）。
fn register_protocol<S, T>(
    raw: Option<Value>,
    label: &'static str,
    registry: &mut ProtocolRegistry,
    is_enabled: impl FnOnce(&S) -> bool,
    on_enabled: impl FnOnce(&S),
    build: impl FnOnce(&S) -> Arc<T>,
) -> Option<Arc<T>>
where
    S: serde::de::DeserializeOwned,
    T: crate::protocol::ProtocolAdapter + 'static,
{
    let raw = raw?;
    match serde_json::from_value::<S>(raw) {
        Ok(s) if is_enabled(&s) => {
            on_enabled(&s);
            let adapter = build(&s);
            registry.register(adapter.clone());
            Some(adapter)
        }
        Ok(_) => None,
        Err(err) => {
            tracing::warn!(error = %err, "invalid {label} config; ignoring");
            None
        }
    }
}

pub struct App {
    pub store: Arc<Store>,
    pub plugin_manager: Arc<Manager>,
    pub plugin_host: Arc<PluginHost>,
    pub onebot: Arc<ReverseWsServer>,
    pub web: Arc<WebServer>,
    pub cron: Arc<Scheduler>,
    pub stats: Arc<Stats>,
    pub chatlog: Option<Arc<chatlog::Recorder>>,
    pub triggerlog: Arc<triggerlog::Recorder>,
    pub dispatcher: Arc<Dispatcher>,
    /// 多协议适配器集合。OneBot v11 是枢纽协议，其余协议经它做双向翻译。
    pub protocols: Arc<ProtocolRegistry>,
    /// OneBot 的传输集合（反向 WS / 正向 WS / HTTP API / HTTP Webhook 可并存）。
    pub onebot_transports: Arc<OneBotTransports>,
    /// 非 OneBot 协议事件循环的关闭信号。
    pub protocol_shutdown: Arc<tokio::sync::Notify>,
}

impl App {
    pub async fn new() -> Result<Self> {
        let data_dir = workspace_data_dir();
        let store = Store::new(&data_dir).context("config store")?;
        let cfg = store.load_or_create_default().context("load config")?;
        info!(path = %data_dir.join("config.json").display(), "config ready");

        let stats = Stats::new();
        let pm = Manager::new();
        let onebot = ReverseWsServer::new(store.clone(), stats.clone());
        let trigger = triggerlog::Recorder::new(&cfg.trigger_log);
        if cfg.trigger_log.enabled {
            trigger.start();
        }
        // DB writer bootstrapped in main via start_async
        let chat = chatlog::Recorder::new(&cfg.chat_log);

        // ==== OneBot 多传输：先构造对象（此阶段还不 spawn，因为 sink 尚未建立）====
        // 反向 WS 始终作为一种传输存在（由 onebot 服务器本身驱动）。
        let mut ob_transports: Vec<Arc<dyn crate::onebot::transport::OneBotTransport>> =
            vec![Arc::new(ReverseWsTransport::new(onebot.clone()))];

        // 正向 WS：对象先建好，等 sink 就绪后再 spawn 事件循环。
        let forward_ws = cfg
            .onebot
            .forward_ws
            .clone()
            .map(|fw_cfg| Arc::new(crate::onebot::forwardws::ForwardWs::new(&fw_cfg)));
        if let Some(fw) = &forward_ws {
            ob_transports.push(fw.clone());
        }

        // HTTP API：无状态，不需要事件循环。
        if let Some(api_cfg) = cfg.onebot.http_api.clone() {
            ob_transports.push(Arc::new(crate::onebot::httpapi::HttpApi::new(&api_cfg)));
        }

        // HTTP Webhook：对象先建好，等 sink 就绪后再起监听。
        let http_webhook = cfg
            .onebot
            .http_webhook
            .clone()
            .map(|hook_cfg| Arc::new(crate::onebot::httpwebhook::HttpWebhook::new(&hook_cfg)));
        if let Some(hook) = &http_webhook {
            ob_transports.push(hook.clone());
        }

        let onebot_transports = Arc::new(OneBotTransports::new(ob_transports));

        // 多协议注册表：OneBot v11 是枢纽协议，任何配置下都先注册它。
        let mut registry = ProtocolRegistry::new();
        registry.register(Arc::new(OneBotAdapter::with_transports(
            onebot.clone(),
            onebot_transports.clone(),
        )));

        // 非 OneBot 协议：这里只构造并注册适配器，不启动事件循环。
        // 事件循环要与 OneBot 共用同一个 EventSink，而 sink 得等 Dispatcher
        // 建好之后才能组装，见本函数末尾。
        let milky_adapter = register_protocol(
            cfg.protocols.milky.clone(),
            "milky",
            &mut registry,
            |s: &MilkySettings| s.enabled,
            |s| {
                info!(endpoint = %s.endpoint, self_id = s.self_id, "milky protocol enabled");
            },
            |s| Arc::new(MilkyAdapter::new(s)),
        );

        let satori_adapter = register_protocol(
            cfg.protocols.satori.clone(),
            "satori",
            &mut registry,
            |s: &SatoriSettings| s.enabled,
            |s| {
                info!(endpoint = %s.endpoint, platform = %s.platform, "satori protocol enabled");
            },
            |s| Arc::new(SatoriAdapter::new(s)),
        );

        let connect_adapter = register_protocol(
            cfg.protocols.connect.clone(),
            "connect",
            &mut registry,
            |s: &ConnectSettings| s.enabled,
            |s| {
                info!(
                    listen = %s.listen_addr,
                    path = %s.path,
                    peers = s.peers.len(),
                    "connect protocol enabled"
                );
            },
            |s| Arc::new(ConnectAdapter::new(s)),
        );

        if cfg.protocols.has_non_onebot() {
            info!(
                protocols = ?cfg.protocols.active_protocol_names(),
                "non-OneBot protocols active; inbound events are normalized to OneBot shape"
            );
        }

        let protocols = Arc::new(registry);

        let protocols_for_call = protocols.clone();
        let call_onebot: crate::pluginhost::host_service::CallOneBotFn = Arc::new(
            move |action: String, params: Value, self_id: i64, _trace_id: String| {
                let reg = protocols_for_call.clone();
                Box::pin(async move { reg.call(self_id, &action, params).await })
            },
        );

        let host = PluginHost::new(pm.clone(), store.clone(), stats.clone(), call_onebot)
            .await
            .context("plugin host")?;
        host.set_trigger_recorder(trigger.clone());

        // Go creates the deduper only when Dedup.Enabled; dispatch still gates on
        // IsMessageDedupEnabled() && deduper != nil.
        let deduper: Option<Arc<dyn Deduper>> = if cfg.dedup.enabled {
            let ttl = if cfg.dedup.ttl_seconds > 0 {
                cfg.dedup.ttl_seconds
            } else {
                3600
            };
            Some(MemoryDeduper::new(ttl))
        } else {
            None
        };

        let dispatcher = Dispatcher::new(
            pm.clone(),
            store.clone(),
            stats.clone(),
            host.clone(),
            deduper,
            protocols.clone(),
        );

        // Chatlog group_name enrichment via OneBot get_group_info (Go group_cache parity).
        {
            // chatlog 的群名补全走 registry，而不是直连反向 WS：
            // 非 OneBot 部署下 reverse_ws 没有连接，直连会让群名永远为空。
            // registry.call 会按 self_id 路由；self_id == 0 时若只有一个适配器
            // 持有 bot，会自动选中它（见 ProtocolRegistry::resolve）。
            let protocols_for_fetch = protocols.clone();
            let chat_fetch = chat.clone();
            tokio::spawn(async move {
                chat_fetch
                    .set_group_name_fetcher(std::sync::Arc::new(
                        move |group_id: i64, self_id: i64| {
                            let protocols = protocols_for_fetch.clone();
                            Box::pin(async move {
                                let resp = protocols
                                    .call(
                                        self_id,
                                        "get_group_info",
                                        serde_json::json!({"group_id": group_id, "no_cache": false}),
                                    )
                                    .await?;
                                Ok(crate::chatlog::group_name_from_api(&resp))
                            })
                        },
                    ))
                    .await;
            });
        }

        // 所有协议共用的入站事件入口：先落 chatlog，再进分发器。
        //
        // 非 OneBot 协议在这里之前已经把自己原生事件归一化成了 OneBot 形状，
        // 所以 Dispatcher 与插件都不需要感知协议差异。
        let disp = dispatcher.clone();
        let chat2 = chat.clone();
        let sink: crate::protocol::EventSink = Arc::new(move |event: Value| {
            chat2.handle_event(&event);
            disp.dispatch(event);
        });

        onebot.set_handler({
            let sink = sink.clone();
            move |event: Value| sink(event)
        });

        // 启动非 OneBot 协议的事件循环。句柄不 await：循环自身只在 shutdown
        // 时退出，其它错误都在内部按退避重连。
        let protocol_shutdown = Arc::new(tokio::sync::Notify::new());
        if let Some(adapter) = &milky_adapter {
            let handle = adapter
                .clone()
                .spawn(sink.clone(), protocol_shutdown.clone());
            tracing::debug!("milky event loop spawned");
            drop(handle);
        }
        if let Some(adapter) = &satori_adapter {
            let handle = adapter
                .clone()
                .spawn(sink.clone(), protocol_shutdown.clone());
            tracing::debug!("satori event loop spawned");
            drop(handle);
        }
        if let Some(adapter) = &connect_adapter {
            // connect 是服务端形态：spawn 启动 WSS 监听，等 Connect 连进来。
            match adapter
                .clone()
                .spawn(sink.clone(), protocol_shutdown.clone())
            {
                Ok(handle) => {
                    tracing::debug!("connect wss listener spawned");
                    drop(handle);
                }
                Err(err) => {
                    // 私钥缺失时只让 connect 不可用，不拖垮整个进程：
                    // OneBot / Milky / Satori 仍应照常工作。
                    tracing::warn!(error = %err, "connect listener not started");
                }
            }
        }

        // ==== OneBot 多传输：sink 就绪后启动各自的入口 ====
        // 传输对象在上文已构造并注册进 OneBotTransports，这里只负责跑它们的循环。
        if let Some(fw) = &forward_ws {
            let handle = fw.clone().spawn(sink.clone());
            tracing::debug!("forward_ws event loop spawned");
            drop(handle);
        }
        if let Some(hook) = &http_webhook {
            match hook.clone().spawn(sink.clone()) {
                Ok(handle) => {
                    tracing::debug!("http_webhook listener spawned");
                    drop(handle);
                }
                Err(err) => tracing::warn!(error = %err, "http_webhook listener not started"),
            }
        }

        let cron = Scheduler::new(pm.clone(), store.clone(), host.clone());
        let web = WebServer::new(
            store.clone(),
            pm.clone(),
            stats.clone(),
            host.clone(),
            onebot.clone(),
            protocols.clone(),
            trigger.clone(),
            Some(chat.clone()),
        );

        Ok(Self {
            store,
            plugin_manager: pm,
            plugin_host: host,
            onebot,
            web,
            cron,
            stats,
            chatlog: Some(chat),
            triggerlog: trigger,
            dispatcher,
            protocols,
            onebot_transports,
            protocol_shutdown,
        })
    }
}

// re-export path for CallOneBotFn visibility
pub use crate::pluginhost::host_service;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::onebot::ob11::ApiResponse;
    use crate::protocol::{Capabilities, ProtocolAdapter, ProtocolKind, ProtocolRegistry};
    use async_trait::async_trait;
    use serde::Deserialize;
    use serde_json::json;
    use std::sync::Mutex;

    /// `register_protocol` 是泛型函数，测试自带 Settings / Adapter：
    /// 断言只锁「接线形态」（四分支 + 是否真的进了注册表），
    /// 不被 Milky / Satori / Connect 各自真实的配置字段变化带着一起改测试。
    #[derive(Debug, Deserialize)]
    struct FakeSettings {
        #[serde(default)]
        enabled: bool,
        #[serde(default)]
        tag: String,
    }

    struct FakeAdapter {
        kind: ProtocolKind,
        tag: String,
        bot_ids: Vec<i64>,
    }

    #[async_trait]
    impl ProtocolAdapter for FakeAdapter {
        fn kind(&self) -> ProtocolKind {
            self.kind
        }

        fn bot_ids(&self) -> Vec<i64> {
            self.bot_ids.clone()
        }

        async fn call(
            &self,
            self_id: i64,
            action: &str,
            params: Value,
        ) -> anyhow::Result<ApiResponse> {
            // data 里带回 tag，测试才能证明「registry 打到的是刚注册的那个实例」。
            Ok(ApiResponse {
                status: "ok".to_string(),
                retcode: 0,
                data: json!({
                    "tag": self.tag,
                    "self_id": self_id,
                    "action": action,
                    "params": params,
                }),
                ..Default::default()
            })
        }

        async fn call_native(
            &self,
            _self_id: i64,
            action: &str,
            _params: Value,
        ) -> anyhow::Result<Value> {
            Ok(json!({"tag": self.tag, "native_action": action}))
        }

        fn capabilities(&self) -> Capabilities {
            Capabilities::new(self.kind, &["fake"])
        }
    }

    /// 三个闭包都是 `FnOnce`，分支只能靠「有没有副作用」区分，故统一记录调用序列。
    #[derive(Default)]
    struct Recorder {
        calls: Mutex<Vec<String>>,
    }

    impl Recorder {
        fn push(&self, entry: impl Into<String>) {
            self.calls.lock().expect("calls").push(entry.into());
        }

        fn seen(&self) -> Vec<String> {
            self.calls.lock().expect("calls").clone()
        }
    }

    /// 以固定形态驱动被测函数：`label` 固定、`kind` 由调用方给，其余走 recorder。
    fn register_fake(
        raw: Option<Value>,
        registry: &mut ProtocolRegistry,
        rec: &Recorder,
        kind: ProtocolKind,
    ) -> Option<Arc<FakeAdapter>> {
        register_protocol(
            raw,
            "fake",
            registry,
            |s: &FakeSettings| {
                rec.push("is_enabled");
                s.enabled
            },
            |s| rec.push(format!("on_enabled:{}", s.tag)),
            |s| {
                rec.push(format!("build:{}", s.tag));
                Arc::new(FakeAdapter {
                    kind,
                    tag: s.tag.clone(),
                    bot_ids: vec![100],
                })
            },
        )
    }

    // ---------- 分支 1：配置段缺失 ----------

    #[test]
    fn absent_config_returns_none_and_touches_nothing() {
        let mut registry = ProtocolRegistry::new();
        let rec = Recorder::default();

        let got = register_fake(None, &mut registry, &rec, ProtocolKind::Milky);

        assert!(got.is_none(), "未配置协议必须返回 None");
        assert!(registry.is_empty(), "未配置时注册表不该多出一个适配器");
        assert!(
            rec.seen().is_empty(),
            "raw=None 必须在解析之前就短路，三个闭包都不该执行，实际 {:?}",
            rec.seen()
        );
    }

    // ---------- 分支 2：配置解析失败 ----------

    #[test]
    fn invalid_config_is_swallowed_without_registering() {
        // 字段类型写错：tag 是字符串，配置里给成了数字。
        let mut registry = ProtocolRegistry::new();
        let rec = Recorder::default();
        let got = register_fake(
            Some(json!({"enabled": true, "tag": 123})),
            &mut registry,
            &rec,
            ProtocolKind::Milky,
        );

        assert!(
            got.is_none(),
            "无效配置只该 warn 后忽略，不能让宿主启动失败或 panic"
        );
        assert!(registry.is_empty());
        assert!(
            rec.seen().is_empty(),
            "解析失败时 enabled 判定与构造都不该执行，实际 {:?}",
            rec.seen()
        );
    }

    #[test]
    fn non_object_and_null_config_sections_are_also_parse_failures() {
        // 用户在 config.json 里写 `"milky": null` 或 `"milky": "x"`，
        // 与类型写错同属解析失败，行为必须一致：忽略且不注册。
        for raw in [Value::Null, json!("127.0.0.1:8080"), json!([1, 2])] {
            let mut registry = ProtocolRegistry::new();
            let rec = Recorder::default();
            assert!(
                register_fake(Some(raw.clone()), &mut registry, &rec, ProtocolKind::Milky)
                    .is_none(),
                "非法配置段 {raw} 必须返回 None"
            );
            assert!(registry.is_empty(), "非法配置段 {raw} 不该注册适配器");
            assert!(rec.seen().is_empty(), "非法配置段 {raw} 不该执行闭包");
        }
    }

    // ---------- 分支 3：enabled:false ----------

    #[test]
    fn explicitly_disabled_protocol_registers_nothing() {
        let mut registry = ProtocolRegistry::new();
        let rec = Recorder::default();

        let got = register_fake(
            Some(json!({"enabled": false, "tag": "m"})),
            &mut registry,
            &rec,
            ProtocolKind::Milky,
        );

        assert!(got.is_none(), "enabled:false 必须返回 None");
        assert!(registry.is_empty());
        assert_eq!(
            rec.seen(),
            vec!["is_enabled"],
            "只该问一次 enabled；启用日志与构造都不该发生"
        );
    }

    #[test]
    fn omitted_enabled_field_follows_the_settings_default() {
        // 行为锁定：段级 `enabled` 缺省怎么解释，由各协议自己的 Settings 决定，
        // 而不是 register_protocol 里再猜（这里 FakeSettings 缺省 false → 不启用）。
        let mut registry = ProtocolRegistry::new();
        let rec = Recorder::default();

        assert!(
            register_fake(
                Some(json!({"tag": "m"})),
                &mut registry,
                &rec,
                ProtocolKind::Milky
            )
            .is_none()
        );
        assert!(registry.is_empty());
        assert_eq!(rec.seen(), vec!["is_enabled"]);
    }

    // ---------- 分支 4：enabled:true ----------

    #[tokio::test]
    async fn enabled_protocol_is_built_registered_and_returned() {
        let mut registry = ProtocolRegistry::new();
        let rec = Recorder::default();

        let got = register_fake(
            Some(json!({"enabled": true, "tag": "m1"})),
            &mut registry,
            &rec,
            ProtocolKind::Milky,
        )
        .expect("enabled:true 必须返回适配器");

        assert_eq!(registry.len(), 1, "适配器必须已经进注册表");
        let registered: &Arc<dyn ProtocolAdapter> = registry
            .adapters()
            .first()
            .expect("注册表里应有 1 个适配器");
        let got_handle: Arc<FakeAdapter> = Arc::clone(&got);
        let got_as_dyn: Arc<dyn ProtocolAdapter> = got_handle;
        assert!(
            Arc::ptr_eq(&got_as_dyn, registered),
            "注册表里持有的必须就是返回的那个实例（clone 的是 Arc，不是重新构造）"
        );
        assert_eq!(
            rec.seen(),
            vec!["is_enabled", "on_enabled:m1", "build:m1"],
            "顺序必须是：判定 enabled → 打启用日志 → 构造并注册"
        );

        // 关键：真能通过 registry 打到它，而不是只拿到一个返回值。
        let resp = registry
            .call(100, "send_group_msg", json!({"msg": "hi"}))
            .await
            .expect("适配器调用不该返回 Err");
        assert_eq!(resp.status, "ok");
        assert_eq!(resp.data["tag"], json!("m1"));
        assert_eq!(resp.data["action"], json!("send_group_msg"));
        assert_eq!(resp.data["params"], json!({"msg": "hi"}));
    }

    #[tokio::test]
    async fn registered_adapter_answers_the_native_escape_hatch() {
        let mut registry = ProtocolRegistry::new();
        let rec = Recorder::default();
        register_fake(
            Some(json!({"enabled": true, "tag": "nc"})),
            &mut registry,
            &rec,
            ProtocolKind::Connect,
        )
        .expect("connect 已启用");

        // `native:<proto>.<action>` 必须能路由到刚注册的适配器。
        let resp = registry
            .call(0, "native:connect.health", json!({}))
            .await
            .expect("原生调用不该返回 Err");
        assert_eq!(resp.data["tag"], json!("nc"));
        assert_eq!(resp.data["native_action"], json!("health"));

        let data = registry
            .call_native(ProtocolKind::Connect, 0, "health", json!({}))
            .await
            .expect("显式原生调用不该返回 Err");
        assert_eq!(data, json!({"tag": "nc", "native_action": "health"}));
    }

    #[test]
    fn registered_adapter_shows_up_in_webui_facing_aggregations() {
        let mut registry = ProtocolRegistry::new();
        let rec = Recorder::default();
        register_fake(
            Some(json!({"enabled": true, "tag": "s1"})),
            &mut registry,
            &rec,
            ProtocolKind::Satori,
        )
        .expect("satori 已启用");

        // /api/bots 与 /api/info 走这两条聚合路径。
        let bots = registry.all_bots();
        assert!(
            bots.iter()
                .any(|b| b.self_id == 100 && b.protocol == ProtocolKind::Satori),
            "WebUI 必须能看到新注册协议的 bot，实际 {bots:?}"
        );

        let caps = registry.capabilities();
        assert_eq!(caps.len(), 1);
        assert_eq!(caps[0].protocol, ProtocolKind::Satori);
        assert!(caps[0].features.iter().any(|f| f == "fake"));
    }

    #[tokio::test]
    async fn registration_appends_after_existing_adapters_and_keeps_routing() {
        // App::new 先注册 OneBot（枢纽协议），再逐个 register_protocol；
        // 顺序与既有适配器都不该被动到。
        let mut registry = ProtocolRegistry::new();
        registry.register(Arc::new(FakeAdapter {
            kind: ProtocolKind::OneBot,
            tag: "ob".to_string(),
            bot_ids: vec![1],
        }));
        let before = registry.len();

        let rec = Recorder::default();
        register_fake(
            Some(json!({"enabled": true, "tag": "m2"})),
            &mut registry,
            &rec,
            ProtocolKind::Milky,
        )
        .expect("milky 已启用");

        assert_eq!(registry.len(), before + 1);
        assert_eq!(registry.adapters()[0].kind(), ProtocolKind::OneBot);
        assert_eq!(registry.adapters()[1].kind(), ProtocolKind::Milky);
        assert_eq!(registry.all_bot_ids(), vec![1, 100]);

        // 路由按 self_id 命中各自实例，证明两个适配器都真实可用。
        let to_ob = registry
            .call(1, "get_login_info", json!({}))
            .await
            .expect("onebot 调用不该失败");
        assert_eq!(to_ob.data["tag"], json!("ob"));
        let to_milky = registry
            .call(100, "get_login_info", json!({}))
            .await
            .expect("milky 调用不该失败");
        assert_eq!(to_milky.data["tag"], json!("m2"));
    }

    #[test]
    fn each_protocol_slot_can_be_enabled_independently() {
        // 三次调用互不干扰：启用/禁用/无效混排。
        let mut registry = ProtocolRegistry::new();
        let rec = Recorder::default();

        let milky = register_fake(
            Some(json!({"enabled": true, "tag": "m"})),
            &mut registry,
            &rec,
            ProtocolKind::Milky,
        );
        let satori = register_fake(
            Some(json!({"enabled": false, "tag": "s"})),
            &mut registry,
            &rec,
            ProtocolKind::Satori,
        );
        let connect = register_fake(
            Some(json!({"tag": ["bad"]})),
            &mut registry,
            &rec,
            ProtocolKind::Connect,
        );

        assert!(milky.is_some(), "启用的那个必须返回适配器");
        assert!(satori.is_none(), "显式关闭的那个必须返回 None");
        assert!(connect.is_none(), "无效配置的那个必须返回 None");
        assert_eq!(registry.len(), 1, "只有启用的那个进了注册表");
        assert_eq!(registry.adapters()[0].kind(), ProtocolKind::Milky);
    }

    // ==================== 用真实 Settings / Adapter 锁接线契约 ====================
    //
    // 上面那些用例故意用 FakeSettings，好处是不被真实配置字段带着走；
    // 代价是「用户实际会写的那几行 JSON」没被覆盖。这一组换成生产类型，
    // 锁的是「什么样的 config.json 会让哪个适配器进注册表」。

    fn register_milky(raw: Value, registry: &mut ProtocolRegistry) -> Option<Arc<MilkyAdapter>> {
        register_protocol(
            Some(raw),
            "milky",
            registry,
            |s: &MilkySettings| s.enabled,
            |_s| {},
            |s| Arc::new(MilkyAdapter::new(s)),
        )
    }

    fn register_satori(raw: Value, registry: &mut ProtocolRegistry) -> Option<Arc<SatoriAdapter>> {
        register_protocol(
            Some(raw),
            "satori",
            registry,
            |s: &SatoriSettings| s.enabled,
            |_s| {},
            |s| Arc::new(SatoriAdapter::new(s)),
        )
    }

    fn register_connect(
        raw: Value,
        registry: &mut ProtocolRegistry,
    ) -> Option<Arc<ConnectAdapter>> {
        register_protocol(
            Some(raw),
            "connect",
            registry,
            |s: &ConnectSettings| s.enabled,
            |_s| {},
            |s| Arc::new(ConnectAdapter::new(s)),
        )
    }

    #[test]
    fn three_empty_sections_are_valid_and_enable_nothing() {
        // 用户写出 `"milky": {}` 这种半截配置时：解析必须成功（struct 上有
        // #[serde(default)]），但因为 enabled 缺省 false 而**不启用**。
        // 这条很关键：它保证「留着空对象」不会意外开一个 0.0.0.0 的 connect 监听器。
        let mut registry = ProtocolRegistry::new();
        assert!(
            register_milky(json!({}), &mut registry).is_none(),
            "空 milky 段不该启用"
        );
        assert!(
            register_satori(json!({}), &mut registry).is_none(),
            "空 satori 段不该启用"
        );
        assert!(
            register_connect(json!({}), &mut registry).is_none(),
            "空 connect 段不该启用（否则会默认在 0.0.0.0:9443 开监听）"
        );
        assert!(registry.is_empty(), "三段全空时注册表里只剩不存在的适配器");
    }

    #[test]
    fn real_adapters_register_side_by_side_in_the_documented_order() {
        let mut registry = ProtocolRegistry::new();
        let milky = register_milky(
            json!({"enabled": true, "endpoint": "http://127.0.0.1:9", "self_id": 111}),
            &mut registry,
        );
        let satori = register_satori(
            json!({"enabled": true, "endpoint": "http://127.0.0.1:9", "self_id": "222"}),
            &mut registry,
        );
        let connect = register_connect(
            json!({"enabled": true, "listen_addr": "127.0.0.1:9", "peers": []}),
            &mut registry,
        );
        assert!(milky.is_some() && satori.is_some() && connect.is_some());
        assert_eq!(
            registry
                .adapters()
                .iter()
                .map(|a| a.kind())
                .collect::<Vec<_>>(),
            vec![
                ProtocolKind::Milky,
                ProtocolKind::Satori,
                ProtocolKind::Connect
            ],
            "注册顺序必须与 App::new 里的三段调用一致"
        );
        // 三个真实适配器各自报出自己的账号，WebUI 的 /api/bots 直接依赖这点
        assert_eq!(registry.all_bot_ids(), vec![111, 222]);
    }

    #[test]
    fn satori_self_id_is_a_string_and_non_numeric_ids_are_hashed() {
        // Satori 的 self_id 是字符串（Discord 雪花等），适配器构造时折叠成 i64：
        // 数字串走 parse，非数字串走稳定哈希。这决定了插件回传 self_id 时能否命中同一个 bot。
        let mut registry = ProtocolRegistry::new();
        let hashed = register_satori(
            json!({"enabled": true, "self_id": "1234567890123456789"}),
            &mut registry,
        )
        .expect("应启用");
        let numeric = hashed.bot_ids();
        assert_eq!(numeric.len(), 1);
        assert!(numeric[0] > 0, "折叠结果必须非 0（0 表示未知）");

        // 同一份配置再建一次必须得到同一个 id，否则重启后路由会漂移
        let mut registry2 = ProtocolRegistry::new();
        let again = register_satori(
            json!({"enabled": true, "self_id": "1234567890123456789"}),
            &mut registry2,
        )
        .expect("应启用");
        assert_eq!(again.bot_ids(), numeric, "字符串 self_id 的折叠必须可重现");

        // 空串按未知处理（不发布幽灵账号）
        let mut registry3 = ProtocolRegistry::new();
        let blank = register_satori(json!({"enabled": true}), &mut registry3).expect("应启用");
        assert!(
            blank.bot_ids().is_empty(),
            "未配置 self_id 时不声称持有账号"
        );
    }

    #[tokio::test]
    async fn enabling_without_an_endpoint_is_accepted_at_registration_time() {
        // 已知缺口：`{"milky": {"enabled": true}}` 会成功注册一个没有 endpoint 的
        // 适配器（启动期不校验），失败推迟到第一次调用。这里同时锁住
        // 「失败是本地的、不会挂住」这半个契约。
        let mut registry = ProtocolRegistry::new();
        let adapter = register_milky(json!({"enabled": true}), &mut registry).expect("应注册");
        assert!(adapter.bot_ids().is_empty());

        let err = adapter
            .call(0, "get_login_info", json!({}))
            .await
            .expect_err("空 endpoint 必须报错");
        assert!(
            err.to_string().contains("milky endpoint is empty"),
            "错误必须直指缺 endpoint，实际 {err}"
        );
    }

    #[tokio::test]
    async fn the_native_escape_hatch_reaches_the_right_real_adapter() {
        // `native:<proto>.<action>` 必须落到对应协议的真实适配器；
        // 两个适配器都会失败，但**失败原因是各自专属的**，因此可用来证明路由正确。
        let mut registry = ProtocolRegistry::new();
        register_milky(json!({"enabled": true, "endpoint": ""}), &mut registry)
            .expect("milky 应注册");
        register_connect(json!({"enabled": true}), &mut registry).expect("connect 应注册");

        let milky_err = registry
            .call(0, "native:milky.GetGroupList", json!({}))
            .await
            .expect_err("原生调用应把适配器错误透传出来");
        assert!(
            milky_err.to_string().contains("milky endpoint"),
            "应是 milky 的报错，实际 {milky_err}"
        );

        let connect_err = registry
            .call(0, "native:connect.ping", json!({}))
            .await
            .expect_err("未建立链路时应报错");
        assert!(
            connect_err.to_string().contains("connect: no active link"),
            "应是 connect 的报错，实际 {connect_err}"
        );

        // 显式指定协议种类的同一条路必须给出同样的结论
        let by_kind = registry
            .call_native(ProtocolKind::Connect, 0, "ping", json!({}))
            .await
            .expect_err("显式原生调用同样透传");
        assert!(by_kind.to_string().contains("no active link"), "{by_kind}");
    }

    #[test]
    fn a_mis_typed_real_section_disables_only_that_protocol() {
        // 混合三份真实配置：milky 合法、satori 字段类型写错、connect 是字符串。
        // 每个协议槽必须互不影响（这是 register_protocol 逐段调用的意义）。
        let mut registry = ProtocolRegistry::new();
        assert!(
            register_milky(
                json!({"enabled": true, "endpoint": "http://127.0.0.1:9", "self_id": 5}),
                &mut registry
            )
            .is_some()
        );
        assert!(
            register_satori(json!({"enabled": "true"}), &mut registry).is_none(),
            "enabled 写成字符串应判为无效配置"
        );
        assert!(
            register_connect(json!("not an object"), &mut registry).is_none(),
            "整段写成一坨字符串应判为无效配置"
        );
        assert_eq!(registry.len(), 1);
        assert_eq!(registry.all_bot_ids(), vec![5]);
    }

    #[test]
    fn connect_section_rejects_a_malformed_peer_list_without_disabling_everything() {
        // peers 里的一条写坏不影响解析（key_id/public_key/psk 都是 String），
        // 坏材料在握手期才被拒；但 peers 整段类型写错会让 connect 段解析失败。
        let mut registry = ProtocolRegistry::new();
        let adapter = register_connect(
            json!({
                "enabled": true,
                "peers": [{"key_id": "zz", "public_key": "?", "psk": "?"}],
            }),
            &mut registry,
        )
        .expect("材料内容不影响配置解析");
        assert_eq!(adapter.settings().peers.len(), 1);

        let mut registry2 = ProtocolRegistry::new();
        assert!(
            register_connect(
                json!({"enabled": true, "peers": [{"key_id": 1}]}),
                &mut registry2
            )
            .is_none(),
            "key_id 写成数字应判为无效配置"
        );
        assert!(registry2.is_empty());
    }
}
