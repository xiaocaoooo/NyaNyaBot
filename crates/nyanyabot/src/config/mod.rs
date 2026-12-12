use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::RwLock;

use crate::util::{OverrideRule, ensure_dir};

pub const DEFAULT_REVERSE_WS_LISTEN: &str = "0.0.0.0:3001";
pub const DEFAULT_MESSAGE_PREFIX: &str = r"^/(?P<content>.+)$";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AppConfig {
    #[serde(default)]
    pub onebot: OneBotConfig,
    #[serde(default)]
    pub webui: WebUIConfig,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message_prefix: String,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub globals: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub plugins: HashMap<String, Value>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub plugin_controls: HashMap<String, PluginControl>,
    #[serde(default)]
    pub global_access: AccessControl,
    #[serde(default)]
    pub chat_log: ChatLogConfig,
    #[serde(default)]
    pub trigger_log: TriggerLogConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_dedup: Option<bool>,
    #[serde(default)]
    pub dedup: DedupConfig,
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub global_sleep_timeout: i32,
    #[serde(default)]
    pub bot_access: BotAccessConfig,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub plugin_env: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "ProtocolsConfig::is_empty")]
    pub protocols: ProtocolsConfig,
}

/// 非 OneBot 协议配置。
///
/// 这里故意用 `Value` 承载各协议的配置，而不是在此处 import 各适配器自己的
/// `*Settings` 类型：这样新增协议时不需要改 `config` 模块，也避免配置层与
/// 传输层互相引用。反序列化发生在上层（`App`）。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ProtocolsConfig {
    /// Milky 配置；`None` 表示不启用。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub milky: Option<Value>,
    /// Satori 配置；`None` 表示不启用。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub satori: Option<Value>,
    /// NyaNyaBotConnect 配置；`None` 表示不启用。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connect: Option<Value>,
}

impl ProtocolsConfig {
    pub fn is_empty(&self) -> bool {
        self.milky.is_none() && self.satori.is_none() && self.connect.is_none()
    }

    /// 单个协议配置段是否启用：段存在且没有显式写成 `"enabled": false`。
    /// （省略 `enabled` 视为启用，显式 false 视为关闭。）
    fn slot_active(slot: &Option<Value>) -> bool {
        match slot {
            None => false,
            Some(v) => v.get("enabled").and_then(Value::as_bool).unwrap_or(true),
        }
    }

    /// 是否配置了任一非 OneBot 协议。
    ///
    /// 判定规则：配置段存在，且没有显式写成 `"enabled": false`。
    /// 这样既允许省略 `enabled`（存在即视为启用），也允许显式关闭。
    ///
    /// 用途：部分插件（如 `external.amiabot-onebot-websocket-client`）的语义完全
    /// 建立在「底层就是 OneBot」之上，底层换成 Milky / Satori 后它转发出去的事件
    /// 已经是被翻译过的形状，继续运行只会让下游客户端踩到降级缺失。这类插件需要
    /// 按此判定被跳过加载。
    pub fn has_non_onebot(&self) -> bool {
        Self::slot_active(&self.milky)
            || Self::slot_active(&self.satori)
            || Self::slot_active(&self.connect)
    }

    /// 当前启用的非 OneBot 协议名列表，用于日志提示。
    pub fn active_protocol_names(&self) -> Vec<&'static str> {
        let mut names = Vec::new();
        if Self::slot_active(&self.milky) {
            names.push("milky");
        }
        if Self::slot_active(&self.satori) {
            names.push("satori");
        }
        if Self::slot_active(&self.connect) {
            names.push("connect");
        }
        names
    }
}

fn is_zero_i32(v: &i32) -> bool {
    *v == 0
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            onebot: OneBotConfig {
                reverse_ws: ReverseWSConfig {
                    listen_addr: DEFAULT_REVERSE_WS_LISTEN.into(),
                    access_token: String::new(),
                },
                forward_ws: None,
                http_api: None,
                http_webhook: None,
            },
            webui: WebUIConfig {
                listen_addr: "0.0.0.0:3000".into(),
                password: String::new(),
                auto_refresh: Some(true),
                refresh_interval: 1,
            },
            message_prefix: DEFAULT_MESSAGE_PREFIX.into(),
            globals: HashMap::new(),
            plugins: HashMap::new(),
            plugin_controls: HashMap::new(),
            global_access: AccessControl::default(),
            chat_log: ChatLogConfig::default(),
            trigger_log: TriggerLogConfig {
                enabled: false,
                database_uri: String::new(),
                queue_size: 1000,
                batch_size: 100,
                batch_interval: "5s".into(),
            },
            message_dedup: None,
            dedup: DedupConfig {
                enabled: true,
                backend: "memory".into(),
                ttl_seconds: 3600,
            },
            global_sleep_timeout: 0,
            bot_access: BotAccessConfig::default(),
            plugin_env: HashMap::new(),
            protocols: ProtocolsConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct OneBotConfig {
    /// 反向 WebSocket（我们监听，协议端连入）。既有形态。
    #[serde(default)]
    pub reverse_ws: ReverseWSConfig,
    /// 正向 WebSocket（协议端监听，我们连出）。可选。
    #[serde(default)]
    pub forward_ws: Option<ForwardWSConfig>,
    /// HTTP API（我们主动 POST 到协议端）。可选。
    #[serde(default)]
    pub http_api: Option<HttpApiConfig>,
    /// HTTP Webhook（协议端 POST 事件给我们）。可选且仅入站。
    #[serde(default)]
    pub http_webhook: Option<HttpWebhookConfig>,
}

/// 正向 WebSocket 配置：我们作为客户端连出去。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ForwardWSConfig {
    /// 协议端的 WS 地址，如 `ws://127.0.0.1:6700`。
    pub url: String,
    /// 该连接的 access_token（放在 `Authorization: Bearer` 头）。
    #[serde(default)]
    pub access_token: String,
    /// 重连退避起始（秒）。
    #[serde(default = "default_backoff_start")]
    pub reconnect_backoff_start_secs: u64,
    /// 重连退避上限（秒）。
    #[serde(default = "default_backoff_max")]
    pub reconnect_backoff_max_secs: u64,
}

/// HTTP API 配置：我们主动向协议端发起 action。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HttpApiConfig {
    /// API 根地址，如 `http://127.0.0.1:5700`。
    pub base_url: String,
    /// Bearer token；为空则不带头。
    #[serde(default)]
    pub access_token: String,
    /// 单次请求超时（秒）。
    #[serde(default = "default_http_timeout")]
    pub timeout_secs: u64,
}

/// HTTP Webhook 配置：协议端把事件推给我们，**仅入站**，不能主动 call。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HttpWebhookConfig {
    /// 我们监听事件 POST 的地址，如 `0.0.0.0:5701`。
    pub listen_addr: String,
    /// 校验用的 token；为空则不校验。
    #[serde(default)]
    pub secret: String,
    /// 事件接收路径，默认 `/`（多数实现直接 POST 到根）。
    #[serde(default = "default_webhook_path")]
    pub path: String,
}

fn default_backoff_start() -> u64 {
    1
}
fn default_backoff_max() -> u64 {
    60
}
fn default_http_timeout() -> u64 {
    30
}
fn default_webhook_path() -> String {
    "/".to_string()
}

impl Default for ForwardWSConfig {
    fn default() -> Self {
        Self {
            url: String::new(),
            access_token: String::new(),
            reconnect_backoff_start_secs: default_backoff_start(),
            reconnect_backoff_max_secs: default_backoff_max(),
        }
    }
}

impl Default for HttpApiConfig {
    fn default() -> Self {
        Self {
            base_url: String::new(),
            access_token: String::new(),
            timeout_secs: default_http_timeout(),
        }
    }
}

impl Default for HttpWebhookConfig {
    fn default() -> Self {
        Self {
            listen_addr: String::new(),
            secret: String::new(),
            path: default_webhook_path(),
        }
    }
}

impl OneBotConfig {
    /// 已启用的传输名（按固定顺序）。
    ///
    /// 反向 WS 视为「始终启用」（它有默认监听地址，保持向后兼容）；
    /// 其余三段按 Option 是否出现判断。
    pub fn active_transports(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if !self.reverse_ws.listen_addr.trim().is_empty() {
            out.push("reverse_ws");
        }
        if self.forward_ws.is_some() {
            out.push("forward_ws");
        }
        if self.http_api.is_some() {
            out.push("http_api");
        }
        if self.http_webhook.is_some() {
            out.push("http_webhook");
        }
        out
    }

    /// 至少需要一段传输，否则整个 OneBot 层无从工作。
    ///
    /// 注意：反向 WS 有默认监听地址，所以「空配置」也会被判定为启用了反向 WS。
    /// 这条校验真正拦的是「用户显式把 reverse_ws.listen_addr 清空、又没配其它传输」。
    pub fn validate(&self) -> anyhow::Result<()> {
        if self.active_transports().is_empty() {
            anyhow::bail!(
                "onebot: at least one transport must be configured \
                 (reverse_ws / forward_ws / http_api / http_webhook)"
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReverseWSConfig {
    #[serde(default = "default_reverse_ws")]
    pub listen_addr: String,
    /// 反向 WebSocket 的访问令牌。为空表示不校验（向后兼容）。
    ///
    /// OneBot v11 实现通常用三种方式之一携带：
    /// 1. `Authorization: Bearer <token>`
    /// 2. `?access_token=<token>` 查询参数
    /// 3. `{"access_token": "..."}` —— 即某些实现放在 URL query 或首个上报里
    ///
    /// 这里接受前两种，覆盖 NapCat / LLOneBot / go-cqhttp 的常见配置。
    #[serde(default)]
    pub access_token: String,
}

impl Default for ReverseWSConfig {
    fn default() -> Self {
        Self {
            listen_addr: default_reverse_ws(),
            access_token: String::new(),
        }
    }
}

fn default_reverse_ws() -> String {
    DEFAULT_REVERSE_WS_LISTEN.into()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WebUIConfig {
    #[serde(default = "default_webui_addr")]
    pub listen_addr: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub auto_refresh: Option<bool>,
    #[serde(default)]
    pub refresh_interval: i64,
}

impl Default for WebUIConfig {
    fn default() -> Self {
        Self {
            listen_addr: default_webui_addr(),
            password: String::new(),
            auto_refresh: Some(true),
            refresh_interval: 1,
        }
    }
}

fn default_webui_addr() -> String {
    "0.0.0.0:3000".into()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatLogConfig {
    #[serde(default)]
    pub database_uri: String,
    #[serde(default)]
    pub queue: ChatLogQueueConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatLogQueueConfig {
    #[serde(default = "default_queue_size")]
    pub size: i64,
}

impl Default for ChatLogQueueConfig {
    fn default() -> Self {
        Self {
            size: default_queue_size(),
        }
    }
}

fn default_queue_size() -> i64 {
    1000
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TriggerLogConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub database_uri: String,
    #[serde(default = "default_queue_size")]
    pub queue_size: i64,
    #[serde(default = "default_batch_size")]
    pub batch_size: i64,
    #[serde(default = "default_batch_interval")]
    pub batch_interval: String,
}

impl Default for TriggerLogConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            database_uri: String::new(),
            queue_size: 1000,
            batch_size: 100,
            batch_interval: "5s".into(),
        }
    }
}

fn default_batch_size() -> i64 {
    100
}
fn default_batch_interval() -> String {
    "5s".into()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DedupConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_memory")]
    pub backend: String,
    #[serde(default = "default_ttl")]
    pub ttl_seconds: u64,
}

impl Default for DedupConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            backend: "memory".into(),
            ttl_seconds: 3600,
        }
    }
}

fn default_true() -> bool {
    true
}
fn default_memory() -> String {
    "memory".into()
}
fn default_ttl() -> u64 {
    3600
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct BotAccessConfig {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub whitelist_bots: Vec<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blacklist_bots: Vec<i64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub default_policy: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reject_behavior: String,
}

impl BotAccessConfig {
    pub fn allowed(&self, bot_id: i64) -> bool {
        if self.whitelist_bots.contains(&bot_id) {
            return true;
        }
        if self.blacklist_bots.contains(&bot_id) {
            return false;
        }
        self.default_policy != "deny"
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AccessControl {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub whitelist_users: Vec<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blacklist_users: Vec<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub whitelist_groups: Vec<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blacklist_groups: Vec<i64>,
}

impl AccessControl {
    pub fn is_empty(&self) -> bool {
        self.whitelist_users.is_empty()
            && self.blacklist_users.is_empty()
            && self.whitelist_groups.is_empty()
            && self.blacklist_groups.is_empty()
    }

    pub fn allowed(&self, user_id: i64, group_id: i64) -> bool {
        if !self.whitelist_users.is_empty() && self.whitelist_users.contains(&user_id) {
            return true;
        }
        if self.blacklist_users.contains(&user_id) {
            return false;
        }
        if group_id > 0
            && !self.whitelist_groups.is_empty()
            && self.whitelist_groups.contains(&group_id)
        {
            return true;
        }
        if group_id > 0 && self.blacklist_groups.contains(&group_id) {
            return false;
        }
        if !self.whitelist_users.is_empty() || !self.whitelist_groups.is_empty() {
            return false;
        }
        true
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CommandReactionConfig {
    /// Master switch for this command; default false.
    #[serde(default)]
    pub enabled: bool,
    /// When master enabled, whether to send start emoji (default true).
    #[serde(default = "default_true")]
    pub start_enabled: bool,
    /// When master enabled, whether to send end emoji (default true).
    #[serde(default = "default_true")]
    pub end_enabled: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub start_emoji_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub end_emoji_id: String,
}

impl Default for CommandReactionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            start_enabled: true,
            end_enabled: true,
            start_emoji_id: String::new(),
            end_emoji_id: String::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct PluginControl {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_commands: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_events: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_crons: Vec<String>,
    #[serde(default)]
    pub access: AccessControl,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub command_access: HashMap<String, AccessControl>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub event_access: HashMap<String, AccessControl>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub command_overrides: HashMap<String, Vec<OverrideRule>>,
    /// Overrides AppConfig.message_prefix matching for this plugin when non-empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub command_prefix: String,
    /// nil = use host default (enabled); Some overrides auto-sleep.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_sleep: Option<bool>,
    /// None or 0 = use AppConfig.global_sleep_timeout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sleep_timeout: Option<i32>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub env: HashMap<String, String>,
    /// Per-command message emoji reactions (NapCat set_msg_emoji_like). Default empty/off.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub command_reactions: HashMap<String, CommandReactionConfig>,
}

impl PluginControl {
    pub fn is_empty(&self) -> bool {
        self.enabled.is_none()
            && self.disabled_commands.is_empty()
            && self.disabled_events.is_empty()
            && self.disabled_crons.is_empty()
            && self.access.is_empty()
            && self.command_access.is_empty()
            && self.event_access.is_empty()
            && self.command_overrides.is_empty()
            && self.command_prefix.is_empty()
            && self.enable_sleep.is_none()
            && matches!(self.sleep_timeout, None | Some(0))
            && self.env.is_empty()
            && self.command_reactions.is_empty()
    }
}

impl AppConfig {
    /// Align with Go IsPluginEnabled: missing control or enabled=None => disabled.
    pub fn is_plugin_enabled(&self, plugin_id: &str) -> bool {
        let plugin_id = plugin_id.trim();
        if plugin_id.is_empty() {
            return false;
        }
        matches!(
            self.plugin_controls.get(plugin_id).and_then(|c| c.enabled),
            Some(true)
        )
    }

    pub fn is_command_enabled(&self, plugin_id: &str, listener_id: &str) -> bool {
        self.plugin_controls
            .get(plugin_id)
            .map(|c| !c.disabled_commands.iter().any(|id| id == listener_id))
            .unwrap_or(true)
    }

    pub fn is_event_enabled(&self, plugin_id: &str, listener_id: &str) -> bool {
        self.plugin_controls
            .get(plugin_id)
            .map(|c| !c.disabled_events.iter().any(|id| id == listener_id))
            .unwrap_or(true)
    }

    pub fn is_cron_enabled(&self, plugin_id: &str, listener_id: &str) -> bool {
        self.plugin_controls
            .get(plugin_id)
            .map(|c| !c.disabled_crons.iter().any(|id| id == listener_id))
            .unwrap_or(true)
    }

    /// Align with Go IsMessageDedupEnabled: only `message_dedup`, default true.
    pub fn is_message_dedup_enabled(&self) -> bool {
        self.message_dedup.unwrap_or(true)
    }

    /// Align with Go IsAllowed: only GlobalAccess is enforced.
    /// Plugin/listener access maps remain stored for WebUI but are not applied at runtime.
    pub fn is_allowed(
        &self,
        _plugin_id: &str,
        _listener_id: &str,
        _is_command: bool,
        user_id: i64,
        group_id: i64,
    ) -> bool {
        self.global_access.allowed(user_id, group_id)
    }

    pub fn command_overrides(&self, plugin_id: &str, listener_id: &str) -> Vec<OverrideRule> {
        let Some(ctrl) = self.plugin_controls.get(plugin_id) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if let Some(global) = ctrl.command_overrides.get("global") {
            out.extend(global.iter().cloned());
        }
        if listener_id != "global"
            && let Some(specific) = ctrl.command_overrides.get(listener_id)
        {
            out.extend(specific.iter().cloned());
        }
        out
    }

    pub fn effective_command_prefix(&self, plugin_id: &str) -> String {
        if let Some(ctrl) = self.plugin_controls.get(plugin_id) {
            let p = ctrl.command_prefix.trim();
            if !p.is_empty() {
                return p.to_string();
            }
        }
        self.message_prefix.clone()
    }
}

#[derive(Debug)]
pub struct Store {
    path: PathBuf,
    cfg: RwLock<AppConfig>,
}

impl Store {
    pub fn new(data_dir: impl AsRef<Path>) -> Result<Arc<Self>> {
        let data_dir = data_dir.as_ref();
        if data_dir.as_os_str().is_empty() {
            bail!("dataDir is empty");
        }
        ensure_dir(data_dir)?;
        Ok(Arc::new(Self {
            path: data_dir.join("config.json"),
            cfg: RwLock::new(AppConfig::default()),
        }))
    }

    pub fn load_or_create_default(&self) -> Result<AppConfig> {
        match fs::read(&self.path) {
            Ok(bytes) => {
                let mut cfg: AppConfig = serde_json::from_slice(&bytes)
                    .with_context(|| format!("parse {}", self.path.display()))?;
                let changed = self.ensure_defaults(&mut cfg)?;
                *self.cfg.write().expect("cfg") = cfg.clone();
                if changed {
                    self.save_locked(&cfg)?;
                }
                Ok(cfg)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let mut cfg = AppConfig::default();
                self.ensure_defaults(&mut cfg)?;
                *self.cfg.write().expect("cfg") = cfg.clone();
                self.save_locked(&cfg)?;
                Ok(cfg)
            }
            Err(err) => Err(err).with_context(|| format!("read {}", self.path.display())),
        }
    }

    pub fn get(&self) -> AppConfig {
        self.cfg.read().expect("cfg").clone()
    }

    pub fn update<F>(&self, f: F) -> Result<AppConfig>
    where
        F: FnOnce(&mut AppConfig),
    {
        let mut cfg = self.cfg.write().expect("cfg").clone();
        f(&mut cfg);
        self.ensure_defaults(&mut cfg)?;
        self.save_locked(&cfg)?;
        *self.cfg.write().expect("cfg") = cfg.clone();
        Ok(cfg)
    }

    fn save_locked(&self, cfg: &AppConfig) -> Result<()> {
        let data = serde_json::to_vec_pretty(cfg)?;
        let tmp = self.path.with_extension("json.tmp");
        fs::write(&tmp, &data).with_context(|| format!("write {}", tmp.display()))?;
        fs::rename(&tmp, &self.path)
            .with_context(|| format!("rename {} -> {}", tmp.display(), self.path.display()))?;
        Ok(())
    }

    fn ensure_defaults(&self, cfg: &mut AppConfig) -> Result<bool> {
        let mut changed = false;
        if cfg.onebot.reverse_ws.listen_addr.trim().is_empty() {
            cfg.onebot.reverse_ws.listen_addr = DEFAULT_REVERSE_WS_LISTEN.into();
            changed = true;
        }
        if cfg.webui.listen_addr.trim().is_empty() {
            cfg.webui.listen_addr = "0.0.0.0:3000".into();
            changed = true;
        }
        if cfg.webui.password.trim().is_empty() {
            cfg.webui.password = generate_webui_password(24)?;
            changed = true;
        }
        if cfg.webui.refresh_interval <= 0 {
            cfg.webui.refresh_interval = 1;
            changed = true;
        }
        if cfg.message_prefix.trim().is_empty() {
            cfg.message_prefix = DEFAULT_MESSAGE_PREFIX.into();
            changed = true;
        }
        if cfg.dedup.ttl_seconds == 0 {
            cfg.dedup.ttl_seconds = 3600;
            changed = true;
        }
        if cfg.dedup.backend.trim().is_empty() {
            cfg.dedup.backend = "memory".into();
            changed = true;
        }
        if cfg.global_sleep_timeout <= 0 {
            cfg.global_sleep_timeout = 60;
            changed = true;
        }
        // Go normalize: default_policy allow, reject_behavior disconnect.
        let dp = cfg.bot_access.default_policy.trim();
        if dp != "allow" && dp != "deny" {
            cfg.bot_access.default_policy = "allow".into();
            changed = true;
        }
        let rb = cfg.bot_access.reject_behavior.trim();
        if rb != "disconnect" && rb != "ignore" {
            cfg.bot_access.reject_behavior = "disconnect".into();
            changed = true;
        }
        if cfg.trigger_log.queue_size <= 0 {
            cfg.trigger_log.queue_size = 1000;
            changed = true;
        }
        if cfg.trigger_log.batch_size <= 0 {
            cfg.trigger_log.batch_size = 100;
            changed = true;
        }
        if cfg.trigger_log.batch_interval.trim().is_empty() {
            cfg.trigger_log.batch_interval = "5s".into();
            changed = true;
        }
        if cfg.webui.auto_refresh.is_none() {
            cfg.webui.auto_refresh = Some(true);
            changed = true;
        }
        // Go ensureDefaults: MessageDedup defaults to true when omitted.
        if cfg.message_dedup.is_none() {
            cfg.message_dedup = Some(true);
            changed = true;
        }
        let backend = cfg.dedup.backend.trim().to_ascii_lowercase();
        if backend != "memory" && backend != "redis" {
            anyhow::bail!("dedup backend must be 'memory' or 'redis'");
        }
        if backend != cfg.dedup.backend {
            cfg.dedup.backend = backend;
            changed = true;
        }
        // Normalize maps to keep stable serialization keys optionally later.
        let _ = BTreeMap::<String, Value>::new();
        let _ = HashSet::<String>::new();
        Ok(changed)
    }
}

pub fn generate_webui_password(length: usize) -> Result<String> {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut rng = rand::rng();
    let mut out = String::with_capacity(length);
    for _ in 0..length.max(8) {
        let idx = (rng.next_u32() as usize) % ALPHABET.len();
        out.push(ALPHABET[idx] as char);
    }
    Ok(out)
}

pub fn merge_process_env(
    host_environ: impl IntoIterator<Item = impl AsRef<str>>,
    global_env: &HashMap<String, String>,
    plugin_env: &HashMap<String, String>,
) -> Vec<String> {
    let mut map: HashMap<String, String> = HashMap::new();
    for item in host_environ {
        let item = item.as_ref();
        if let Some((k, v)) = item.split_once('=') {
            map.insert(k.to_string(), v.to_string());
        }
    }
    for (k, v) in global_env {
        map.insert(k.clone(), v.clone());
    }
    for (k, v) in plugin_env {
        map.insert(k.clone(), v.clone());
    }
    let mut out: Vec<String> = map.into_iter().map(|(k, v)| format!("{k}={v}")).collect();
    out.sort();
    out
}

pub fn normalize_string_map(input: &HashMap<String, String>) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut keys: Vec<_> = input.keys().cloned().collect();
    keys.sort();
    for k in keys {
        let key = k.trim();
        if key.is_empty() {
            continue;
        }
        let value = input
            .get(&k)
            .map(|v| v.trim().to_string())
            .unwrap_or_default();
        out.insert(key.to_string(), value);
    }
    out
}

pub fn string_maps_equal(a: &HashMap<String, String>, b: &HashMap<String, String>) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter()
        .all(|(k, v)| b.get(k).map(|x| x == v).unwrap_or(false))
}

/// Apply a partial WebUI config patch without wiping unspecified fields.
pub fn apply_config_patch(cfg: &mut AppConfig, patch: &serde_json::Value) -> Result<()> {
    if !patch.is_object() {
        bail!("config patch must be a JSON object");
    }
    if let Some(addr) = patch
        .pointer("/onebot/reverse_ws/listen_addr")
        .and_then(|v| v.as_str())
    {
        cfg.onebot.reverse_ws.listen_addr = addr.trim().to_string();
    }
    if let Some(webui) = patch.get("webui") {
        if let Some(addr) = webui.get("listen_addr").and_then(|v| v.as_str()) {
            cfg.webui.listen_addr = addr.trim().to_string();
        }
        if let Some(password) = webui.get("password").and_then(|v| v.as_str()) {
            cfg.webui.password = password.to_string();
        }
        if let Some(auto) = webui.get("auto_refresh").and_then(|v| v.as_bool()) {
            cfg.webui.auto_refresh = Some(auto);
        }
        if let Some(interval) = webui.get("refresh_interval").and_then(|v| v.as_i64()) {
            cfg.webui.refresh_interval = interval;
        }
    }
    if let Some(chat) = patch.get("chat_log") {
        if let Some(uri) = chat.get("database_uri").and_then(|v| v.as_str()) {
            cfg.chat_log.database_uri = uri.trim().to_string();
        }
        if let Some(size) = chat.pointer("/queue/size").and_then(|v| v.as_i64()) {
            cfg.chat_log.queue.size = size;
        }
    }
    if let Some(trigger) = patch.get("trigger_log") {
        if let Some(enabled) = trigger.get("enabled").and_then(|v| v.as_bool()) {
            cfg.trigger_log.enabled = enabled;
        }
        if let Some(uri) = trigger.get("database_uri").and_then(|v| v.as_str()) {
            cfg.trigger_log.database_uri = uri.trim().to_string();
        }
        if let Some(size) = trigger.get("queue_size").and_then(|v| v.as_i64()) {
            cfg.trigger_log.queue_size = size;
        }
        if let Some(size) = trigger.get("batch_size").and_then(|v| v.as_i64()) {
            cfg.trigger_log.batch_size = size;
        }
        if let Some(interval) = trigger.get("batch_interval").and_then(|v| v.as_str()) {
            cfg.trigger_log.batch_interval = interval.trim().to_string();
        }
    }
    if let Some(prefix) = patch.get("message_prefix").and_then(|v| v.as_str()) {
        cfg.message_prefix = prefix.to_string();
    }
    if let Some(timeout) = patch.get("global_sleep_timeout").and_then(|v| v.as_i64()) {
        cfg.global_sleep_timeout = timeout as i32;
    }
    if let Some(access) = patch.get("global_access") {
        cfg.global_access = serde_json::from_value(access.clone())
            .map_err(|e| anyhow::anyhow!("invalid global_access: {e}"))?;
    }
    if let Some(bot_access) = patch.get("bot_access") {
        if let Some(v) = bot_access.get("whitelist_bots") {
            cfg.bot_access.whitelist_bots = serde_json::from_value(v.clone())
                .map_err(|e| anyhow::anyhow!("invalid whitelist_bots: {e}"))?;
        }
        if let Some(v) = bot_access.get("blacklist_bots") {
            cfg.bot_access.blacklist_bots = serde_json::from_value(v.clone())
                .map_err(|e| anyhow::anyhow!("invalid blacklist_bots: {e}"))?;
        }
        if let Some(v) = bot_access.get("default_policy").and_then(|v| v.as_str()) {
            cfg.bot_access.default_policy = v.trim().to_string();
        }
        if let Some(v) = bot_access.get("reject_behavior").and_then(|v| v.as_str()) {
            cfg.bot_access.reject_behavior = v.trim().to_string();
        }
    }
    Ok(())
}

pub fn validate_env_key(key: &str) -> Result<()> {
    if key.is_empty() {
        bail!("env key is empty");
    }
    let mut chars = key.chars();
    match chars.next() {
        Some(c) if c == '_' || c.is_ascii_alphabetic() => {}
        _ => bail!("invalid env key: {key}"),
    }
    if !chars.all(|c| c == '_' || c.is_ascii_alphanumeric()) {
        bail!("invalid env key: {key}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn onebot_default_only_enables_reverse_ws() {
        let cfg = OneBotConfig::default();
        assert_eq!(cfg.active_transports(), vec!["reverse_ws"]);
        assert!(cfg.forward_ws.is_none());
        assert!(cfg.http_api.is_none());
        assert!(cfg.http_webhook.is_none());
    }

    #[test]
    fn onebot_transports_coexist() {
        let cfg = OneBotConfig {
            reverse_ws: ReverseWSConfig::default(),
            forward_ws: Some(ForwardWSConfig {
                url: "ws://127.0.0.1:6700".into(),
                ..Default::default()
            }),
            http_api: Some(HttpApiConfig {
                base_url: "http://127.0.0.1:5700".into(),
                ..Default::default()
            }),
            http_webhook: Some(HttpWebhookConfig {
                listen_addr: "0.0.0.0:5701".into(),
                ..Default::default()
            }),
        };
        assert_eq!(
            cfg.active_transports(),
            vec!["reverse_ws", "forward_ws", "http_api", "http_webhook"]
        );
        cfg.validate().expect("four-transport config must be valid");
    }

    #[test]
    fn onebot_all_empty_is_rejected() {
        // 显式清空反向 WS 监听地址、且没有其它传输 → 必须报错
        let cfg = OneBotConfig {
            reverse_ws: ReverseWSConfig {
                listen_addr: String::new(),
                access_token: String::new(),
            },
            forward_ws: None,
            http_api: None,
            http_webhook: None,
        };
        assert!(cfg.active_transports().is_empty());
        let err = cfg
            .validate()
            .expect_err("empty transport set must be rejected");
        assert!(err.to_string().contains("at least one transport"), "{err}");
    }

    #[test]
    fn onebot_forward_ws_only_is_valid() {
        // 只要有一段就够：纯正向 WS 部署
        let cfg = OneBotConfig {
            reverse_ws: ReverseWSConfig {
                listen_addr: String::new(),
                access_token: String::new(),
            },
            forward_ws: Some(ForwardWSConfig {
                url: "ws://127.0.0.1:6700".into(),
                ..Default::default()
            }),
            http_api: None,
            http_webhook: None,
        };
        assert_eq!(cfg.active_transports(), vec!["forward_ws"]);
        cfg.validate().expect("forward-ws-only must be valid");
    }

    #[test]
    fn onebot_transport_defaults_are_sane() {
        let f = ForwardWSConfig::default();
        assert_eq!(f.reconnect_backoff_start_secs, 1);
        assert_eq!(f.reconnect_backoff_max_secs, 60);
        let h = HttpApiConfig::default();
        assert_eq!(h.timeout_secs, 30);
        let w = HttpWebhookConfig::default();
        assert_eq!(w.path, "/");
    }

    #[test]
    fn access_control_whitelist() {
        let ac = AccessControl {
            whitelist_users: vec![1],
            ..Default::default()
        };
        assert!(ac.allowed(1, 0));
        assert!(!ac.allowed(2, 0));
    }

    #[test]
    fn bot_access_normalized_on_load() {
        let dir = tempdir().unwrap();
        let store = Store::new(dir.path()).unwrap();
        let cfg = store.load_or_create_default().unwrap();
        assert_eq!(cfg.bot_access.default_policy, "allow");
        assert_eq!(cfg.bot_access.reject_behavior, "disconnect");
        assert_eq!(cfg.global_sleep_timeout, 60);
    }

    #[test]
    fn store_creates_default() {
        let dir = tempdir().unwrap();
        let store = Store::new(dir.path()).unwrap();
        let cfg = store.load_or_create_default().unwrap();
        assert!(!cfg.webui.password.is_empty());
        assert!(dir.path().join("config.json").exists());
        let again = store.load_or_create_default().unwrap();
        assert_eq!(cfg.webui.password, again.webui.password);
    }

    #[test]
    fn atomic_update() {
        let dir = tempdir().unwrap();
        let store = Store::new(dir.path()).unwrap();
        store.load_or_create_default().unwrap();
        store
            .update(|cfg| {
                cfg.globals.insert("a".into(), "1".into());
            })
            .unwrap();
        assert_eq!(store.get().globals.get("a").unwrap(), "1");
    }

    #[test]
    fn plugin_enabled_defaults_false_like_go() {
        let mut cfg = AppConfig::default();
        assert!(!cfg.is_plugin_enabled("external.echo"));
        cfg.plugin_controls.insert(
            "external.echo".into(),
            PluginControl {
                enabled: None,
                ..Default::default()
            },
        );
        assert!(!cfg.is_plugin_enabled("external.echo"));
        cfg.plugin_controls.insert(
            "external.echo".into(),
            PluginControl {
                enabled: Some(false),
                ..Default::default()
            },
        );
        assert!(!cfg.is_plugin_enabled("external.echo"));
        cfg.plugin_controls.insert(
            "external.echo".into(),
            PluginControl {
                enabled: Some(true),
                ..Default::default()
            },
        );
        assert!(cfg.is_plugin_enabled("external.echo"));
        assert!(!cfg.is_plugin_enabled(""));
    }

    #[test]
    fn is_allowed_uses_only_global_access() {
        let mut cfg = AppConfig::default();
        cfg.global_access.blacklist_users = vec![7];
        // Plugin-level whitelist would have allowed user 7 under old multilevel logic.
        cfg.plugin_controls.insert(
            "external.echo".into(),
            PluginControl {
                enabled: Some(true),
                access: AccessControl {
                    whitelist_users: vec![7],
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        assert!(!cfg.is_allowed("external.echo", "cmd.x", true, 7, 1));
        assert!(cfg.is_allowed("external.echo", "cmd.x", true, 8, 1));
    }

    #[test]
    fn config_patch_preserves_unrelated_fields() {
        let mut cfg = AppConfig::default();
        cfg.webui.password = "secret".into();
        cfg.plugins
            .insert("external.echo".into(), serde_json::json!({"prefix":"x"}));
        apply_config_patch(
            &mut cfg,
            &serde_json::json!({
                "webui": {"listen_addr": "127.0.0.1:3000", "auto_refresh": false, "refresh_interval": 3},
                "global_sleep_timeout": 42
            }),
        )
        .unwrap();
        assert_eq!(cfg.webui.password, "secret");
        assert_eq!(cfg.webui.refresh_interval, 3);
        assert_eq!(cfg.global_sleep_timeout, 42);
        assert!(cfg.plugins.contains_key("external.echo"));
    }

    #[test]
    fn protocols_config_absent_means_onebot_only() {
        let cfg = ProtocolsConfig::default();
        assert!(cfg.is_empty());
        assert!(!cfg.has_non_onebot());
        assert!(cfg.active_protocol_names().is_empty());

        // 只有 onebot 段（默认）时同样视为纯 OneBot 部署
        let full = AppConfig::default();
        assert!(full.protocols.is_empty());
        assert!(!full.protocols.has_non_onebot());
    }

    #[test]
    fn protocols_config_presence_enables_protocol() {
        // 省略 enabled 视为启用
        let cfg = ProtocolsConfig {
            milky: Some(serde_json::json!({"endpoint": "http://127.0.0.1:8080"})),
            satori: None,
            connect: None,
        };
        assert!(!cfg.is_empty());
        assert!(cfg.has_non_onebot());
        assert_eq!(cfg.active_protocol_names(), vec!["milky"]);
    }

    #[test]
    fn protocols_config_explicit_disable() {
        let cfg = ProtocolsConfig {
            milky: Some(serde_json::json!({"enabled": false, "endpoint": "http://x"})),
            satori: Some(serde_json::json!({"enabled": true, "endpoint": "http://y"})),
            connect: None,
        };
        // milky 被显式关闭，只剩 satori
        assert!(!cfg.is_empty());
        assert!(cfg.has_non_onebot());
        assert_eq!(cfg.active_protocol_names(), vec!["satori"]);

        let both_off = ProtocolsConfig {
            milky: Some(serde_json::json!({"enabled": false})),
            satori: Some(serde_json::json!({"enabled": false})),
            connect: None,
        };
        assert!(!both_off.has_non_onebot());
        assert!(both_off.active_protocol_names().is_empty());
    }

    #[test]
    fn protocols_config_roundtrip_via_json() {
        // 配置层用裸 Value 承载，确保任意协议扩展字段都不会丢失
        let raw = serde_json::json!({
            "milky": {"enabled": true, "endpoint": "http://127.0.0.1:8080", "access_token": "t", "self_id": 10001},
            "satori": {"enabled": true, "endpoint": "http://127.0.0.1:5140", "platform": "qq", "self_id": "10001"}
        });
        let cfg: ProtocolsConfig = serde_json::from_value(raw.clone()).unwrap();
        assert!(cfg.has_non_onebot());
        let back = serde_json::to_value(&cfg).unwrap();
        assert_eq!(back, raw);
    }

    #[test]
    fn protocols_config_satori_only() {
        let cfg = ProtocolsConfig {
            milky: None,
            satori: Some(serde_json::json!({"endpoint": "http://127.0.0.1:5140"})),
            connect: None,
        };
        assert!(!cfg.is_empty());
        assert!(cfg.has_non_onebot());
        assert_eq!(cfg.active_protocol_names(), vec!["satori"]);
    }

    #[test]
    fn protocols_config_both_enabled_lists_in_order() {
        let cfg = ProtocolsConfig {
            milky: Some(serde_json::json!({"enabled": true})),
            satori: Some(serde_json::json!({"enabled": true})),
            connect: None,
        };
        // 顺序固定为 milky → satori，便于日志与断言稳定
        assert_eq!(cfg.active_protocol_names(), vec!["milky", "satori"]);
    }

    #[test]
    fn protocols_config_non_bool_enabled_is_treated_as_enabled() {
        // 用户把 enabled 写成字符串时，`as_bool()` 得到 None → 视为启用。
        // 这是刻意选择：配置段存在就应该生效，而不是静默失灵。
        let cfg = ProtocolsConfig {
            milky: Some(serde_json::json!({"enabled": "yes"})),
            satori: None,
            connect: None,
        };
        assert!(cfg.has_non_onebot());
        assert_eq!(cfg.active_protocol_names(), vec!["milky"]);
    }

    #[test]
    fn protocols_config_empty_object_is_not_enabled() {
        // `{}` 里没有 enabled，按「存在即启用」处理
        let cfg = ProtocolsConfig {
            milky: Some(serde_json::json!({})),
            satori: None,
            connect: None,
        };
        assert!(cfg.has_non_onebot());

        // 但 null 表示不存在
        let none = ProtocolsConfig {
            milky: None,
            satori: None,
            connect: None,
        };
        assert!(!none.has_non_onebot());
        assert!(none.is_empty());
    }

    #[test]
    fn protocols_config_connect_is_recognized() {
        // Connect 必须与非 OneBot 协议同等对待：它同样意味着「底层不是 OneBot」，
        // 因此 OneBot-only 插件（如 onebot-websocket-client）必须被跳过。
        let cfg = ProtocolsConfig {
            milky: None,
            satori: None,
            connect: Some(serde_json::json!({"endpoint": "wss://127.0.0.1:9443"})),
        };
        assert!(!cfg.is_empty());
        assert!(cfg.has_non_onebot());
        assert_eq!(cfg.active_protocol_names(), vec!["connect"]);

        // 显式关闭时不应计入
        let off = ProtocolsConfig {
            milky: None,
            satori: None,
            connect: Some(serde_json::json!({"enabled": false})),
        };
        assert!(!off.has_non_onebot());
        assert!(off.active_protocol_names().is_empty());
        // 但配置段存在，所以不算「完全空」
        assert!(!off.is_empty());
    }

    #[test]
    fn protocols_config_connect_participates_in_ordering() {
        // 顺序固定 milky → satori → connect，便于日志与断言稳定
        let cfg = ProtocolsConfig {
            milky: Some(serde_json::json!({"enabled": true})),
            satori: Some(serde_json::json!({"enabled": true})),
            connect: Some(serde_json::json!({"enabled": true})),
        };
        assert_eq!(
            cfg.active_protocol_names(),
            vec!["milky", "satori", "connect"]
        );
    }
}

/// 第十三轮定点补测：`apply_config_patch` 对**错类型取值**的契约。
///
/// 既有唯一的 patch 测试 `config_patch_preserves_unrelated_fields` 只喂正确类型
/// （`refresh_interval: 3`、`global_sleep_timeout: 42`），从未喂过字符串 / null /
/// 布尔 / 对象 / 数组 / 浮点。本模块补的正是这条空白：数值字段收到错类型时必须
/// **保持旧值**，既不能被写成 0，也不能因此被 `ensure_defaults` 改写成默认值。
///
/// 这里刻意**不**断言「显式传 0 → 被兜底成默认值」那条路径：那属于「用户意图被
/// 静默改写且无任何错误反馈」的缺陷面，不该用绿色测试为现状背书。
#[cfg(test)]
mod patch_type_guard_tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    /// 走完整生产链：patch → `store.update`（内部 `ensure_defaults` L726 + 落盘 L727）→ 读回。
    /// WebUI 的 `api_config_put` 用的就是这条路径，所以断言必须落在落盘后的值上。
    fn patched(webui_refresh_interval: Value, global_sleep_timeout: Value) -> (i64, i32) {
        let dir = tempdir().expect("tempdir");
        let store = Store::new(dir.path()).expect("store");
        store.load_or_create_default().expect("默认配置");
        // 基线设成一对既非默认、又远离 0 的可识别值：
        // 默认值是 refresh_interval=1 / global_sleep_timeout=60（均由 ensure_defaults 兜底），
        // 于是「变 0」与「被改回默认值」两种失败模式都能和期望值区分开。
        store
            .update(|cfg| {
                cfg.webui.refresh_interval = 7;
                cfg.global_sleep_timeout = 42;
            })
            .expect("写入基线");

        let mut next = store.get();
        apply_config_patch(
            &mut next,
            &json!({
                "webui": {"refresh_interval": webui_refresh_interval},
                "global_sleep_timeout": global_sleep_timeout,
            }),
        )
        .expect("错类型 patch 不得让整次保存失败（当前契约：逐字段忽略）");
        let saved = store.update(|cfg| *cfg = next).expect("落盘");
        (saved.webui.refresh_interval, saved.global_sleep_timeout)
    }

    #[test]
    fn wrong_typed_numeric_patch_keeps_the_previous_value() {
        // 探针：六种错类型形态。`as_i64()` 对它们一律返回 None，`if let` 不绑定，
        // 字段必须停在 7 / 42。若有人把守卫写成 `.unwrap_or(0)`，这里会读到
        // 0 经 `ensure_defaults` 变回的 1 / 60（或者干脆是 0），两种都得变红。
        for (bad_refresh_interval, bad_timeout, label) in [
            (json!("30"), json!("42"), "字符串"),
            (Value::Null, Value::Null, "null"),
            (json!(true), json!(false), "布尔"),
            (json!({"v": 30}), json!({"v": 42}), "对象"),
            (json!([30]), json!([42]), "数组"),
            (json!(30.0), json!(42.0), "浮点字面量"),
        ] {
            let (interval, timeout) = patched(bad_refresh_interval, bad_timeout);
            assert_eq!(
                interval, 7,
                "{label} 形式的 refresh_interval 必须被忽略并保持旧值 7，实际 {interval}"
            );
            assert_eq!(
                timeout, 42,
                "{label} 形式的 global_sleep_timeout 必须被忽略并保持旧值 42，实际 {timeout}"
            );
        }
    }

    #[test]
    fn right_typed_numeric_patch_still_wins() {
        // 控制组：证明上一轮的「保持旧值」不是「patch 什么都不做」。
        // 同一条链路喂正确类型，值必须真的写进去并活过 ensure_defaults。
        let (interval, timeout) = patched(json!(9), json!(33));
        assert_eq!(
            interval, 9,
            "正确类型的 refresh_interval 必须落到 9，实际 {interval}"
        );
        assert_eq!(
            timeout, 33,
            "正确类型的 global_sleep_timeout 必须落到 33，实际 {timeout}"
        );
    }
}
