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

        let connect_adapter = match cfg.protocols.connect.clone() {
            Some(raw) => match serde_json::from_value::<ConnectSettings>(raw) {
                Ok(s) if s.enabled => {
                    info!(
                        listen = %s.listen_addr,
                        path = %s.path,
                        peers = s.peers.len(),
                        "connect protocol enabled"
                    );
                    let adapter = Arc::new(ConnectAdapter::new(&s));
                    registry.register(adapter.clone());
                    Some(adapter)
                }
                Ok(_) => None,
                Err(err) => {
                    tracing::warn!(error = %err, "invalid connect config; ignoring");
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
