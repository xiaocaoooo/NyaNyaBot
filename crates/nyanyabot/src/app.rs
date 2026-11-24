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
use crate::plugin::Manager;
use crate::pluginhost::PluginHost;
use crate::protocol::ProtocolRegistry;
use crate::protocol::milky::{MilkyAdapter, MilkySettings};
use crate::protocol::onebot::OneBotAdapter;
use crate::protocol::satori::{SatoriAdapter, SatoriSettings};
use crate::stats::Stats;
use crate::triggerlog;
use crate::util::workspace_data_dir;
use crate::web::WebServer;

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

        // 多协议注册表：OneBot v11 是枢纽协议，任何配置下都先注册它。
        let mut registry = ProtocolRegistry::new();
        registry.register(Arc::new(OneBotAdapter::new(onebot.clone())));

        // 非 OneBot 协议：这里只构造并注册适配器，不启动事件循环。
        // 事件循环要与 OneBot 共用同一个 EventSink，而 sink 得等 Dispatcher
        // 建好之后才能组装，见本函数末尾。
        let milky_adapter = match cfg.protocols.milky.clone() {
            Some(raw) => match serde_json::from_value::<MilkySettings>(raw) {
                Ok(s) if s.enabled => {
                    info!(endpoint = %s.endpoint, self_id = s.self_id, "milky protocol enabled");
                    let adapter = Arc::new(MilkyAdapter::new(&s));
                    registry.register(adapter.clone());
                    Some(adapter)
                }
                Ok(_) => None,
                Err(err) => {
                    tracing::warn!(error = %err, "invalid milky config; ignoring");
                    None
                }
            },
            None => None,
        };

        let satori_adapter = match cfg.protocols.satori.clone() {
            Some(raw) => match serde_json::from_value::<SatoriSettings>(raw) {
                Ok(s) if s.enabled => {
                    info!(endpoint = %s.endpoint, platform = %s.platform, "satori protocol enabled");
                    let adapter = Arc::new(SatoriAdapter::new(&s));
                    registry.register(adapter.clone());
                    Some(adapter)
                }
                Ok(_) => None,
                Err(err) => {
                    tracing::warn!(error = %err, "invalid satori config; ignoring");
                    None
                }
            },
            None => None,
        };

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
            Some(onebot.clone()),
        );

        // Chatlog group_name enrichment via OneBot get_group_info (Go group_cache parity).
        {
            let ob = onebot.clone();
            let chat_fetch = chat.clone();
            tokio::spawn(async move {
                chat_fetch
                    .set_group_name_fetcher(std::sync::Arc::new(
                        move |group_id: i64, self_id: i64| {
                            let ob = ob.clone();
                            Box::pin(async move {
                                let resp = if self_id != 0 {
                                    ob.call_with_bot(
                                    self_id,
                                    "get_group_info",
                                    serde_json::json!({"group_id": group_id, "no_cache": false}),
                                )
                                .await?
                                } else {
                                    ob.call(
                                    "get_group_info",
                                    serde_json::json!({"group_id": group_id, "no_cache": false}),
                                )
                                .await?
                                };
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
            let handle = adapter.clone().spawn(sink.clone(), protocol_shutdown.clone());
            tracing::debug!("milky event loop spawned");
            drop(handle);
        }
        if let Some(adapter) = &satori_adapter {
            let handle = adapter.clone().spawn(sink.clone(), protocol_shutdown.clone());
            tracing::debug!("satori event loop spawned");
            drop(handle);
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
            protocol_shutdown,
        })
    }
}

// re-export path for CallOneBotFn visibility
pub use crate::pluginhost::host_service;
