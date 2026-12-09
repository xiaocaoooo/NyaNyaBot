use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use nyanyabot_proto::{Descriptor, ensure_descriptor_arrays};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::config::{AccessControl, AppConfig, PluginControl, validate_env_key};
use crate::plugin::Manager;
use crate::util::OverrideRule;

use super::WebInner;

#[derive(Debug, Clone, Serialize)]
pub struct PluginStateView {
    pub enabled: bool,
    pub commands: Map<String, Value>,
    pub events: Map<String, Value>,
    pub crons: Map<String, Value>,
    pub command_prefix: String,
    pub enable_sleep: bool,
    pub sleep_timeout: i32,
    pub status: String,
    pub access: AccessControl,
    pub command_access: Map<String, Value>,
    pub event_access: Map<String, Value>,
    pub command_overrides: Map<String, Value>,
    pub env: Map<String, Value>,
    pub command_reactions: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize)]
struct PluginListItem {
    #[serde(flatten)]
    descriptor: Descriptor,
    state: PluginStateView,
}

#[derive(Debug, Default, Deserialize)]
struct PluginConfigPatch {
    #[serde(default)]
    config: Value,
}

#[derive(Debug, Default, Deserialize)]
struct PluginSwitchPatch {
    enabled: Option<bool>,
    commands: Option<HashMap<String, bool>>,
    events: Option<HashMap<String, bool>>,
    crons: Option<HashMap<String, bool>>,
    prefix: Option<String>,
    enable_sleep: Option<bool>,
    sleep_timeout: Option<i32>,
    access: Option<AccessControl>,
    command_access: Option<HashMap<String, AccessControl>>,
    event_access: Option<HashMap<String, AccessControl>>,
    command_overrides: Option<HashMap<String, Vec<OverrideRule>>>,
    env: Option<HashMap<String, String>>,
    command_reactions: Option<HashMap<String, crate::config::CommandReactionConfig>>,
}

fn bool_map_to_value_map(m: &HashMap<String, bool>) -> Map<String, Value> {
    m.iter()
        .map(|(k, v)| (k.clone(), Value::Bool(*v)))
        .collect()
}

fn string_map_to_value_map(m: &HashMap<String, String>) -> Map<String, Value> {
    m.iter()
        .map(|(k, v)| (k.clone(), Value::String(v.clone())))
        .collect()
}

fn access_map_to_value_map(m: &HashMap<String, AccessControl>) -> Map<String, Value> {
    m.iter()
        .map(|(k, v)| (k.clone(), serde_json::to_value(v).unwrap_or(Value::Null)))
        .collect()
}

fn overrides_map_to_value_map(m: &HashMap<String, Vec<OverrideRule>>) -> Map<String, Value> {
    m.iter()
        .map(|(k, v)| (k.clone(), serde_json::to_value(v).unwrap_or(Value::Null)))
        .collect()
}

pub async fn build_plugin_state(
    pm: &Manager,
    cfg: &AppConfig,
    desc: &Descriptor,
) -> PluginStateView {
    let control = cfg.plugin_controls.get(&desc.plugin_id);

    let mut commands = HashMap::new();
    for cmd in &desc.commands {
        commands.insert(
            cmd.id.clone(),
            cfg.is_command_enabled(&desc.plugin_id, &cmd.id),
        );
    }
    let mut events = HashMap::new();
    for evt in &desc.events {
        events.insert(
            evt.id.clone(),
            cfg.is_event_enabled(&desc.plugin_id, &evt.id),
        );
    }
    let mut crons = HashMap::new();
    for cron in &desc.crons {
        crons.insert(
            cron.id.clone(),
            cfg.is_cron_enabled(&desc.plugin_id, &cron.id),
        );
    }

    let mut command_prefix = String::new();
    let mut enable_sleep = true;
    let mut sleep_timeout = cfg.global_sleep_timeout;
    let mut access = AccessControl::default();
    let mut command_access = HashMap::new();
    let mut event_access = HashMap::new();
    let mut command_overrides = HashMap::new();
    let mut env_map = HashMap::new();
    let mut command_reactions = HashMap::new();

    if let Some(control) = control {
        command_prefix = control.command_prefix.clone();
        access = control.access.clone();
        command_access = control.command_access.clone();
        event_access = control.event_access.clone();
        command_overrides = control.command_overrides.clone();
        env_map = control.env.clone();
        command_reactions = control.command_reactions.clone();
        enable_sleep = control.enable_sleep.unwrap_or(true);
        if let Some(st) = control.sleep_timeout
            && st > 0
        {
            sleep_timeout = st;
        }
    }

    let mut status = "Unknown".to_string();
    if let Some((plugin, _)) = pm.get(&desc.plugin_id).await {
        match plugin.status().await {
            Ok(s) if !s.trim().is_empty() => status = s,
            Err(_) => status = "Crashed".into(),
            Ok(_) => {}
        }
    }

    PluginStateView {
        enabled: cfg.is_plugin_enabled(&desc.plugin_id),
        commands: bool_map_to_value_map(&commands),
        events: bool_map_to_value_map(&events),
        crons: bool_map_to_value_map(&crons),
        command_prefix,
        enable_sleep,
        sleep_timeout,
        status,
        access,
        command_access: access_map_to_value_map(&command_access),
        event_access: access_map_to_value_map(&event_access),
        command_overrides: overrides_map_to_value_map(&command_overrides),
        env: string_map_to_value_map(&env_map),
        command_reactions: command_reactions
            .iter()
            .map(|(k, v)| (k.clone(), serde_json::to_value(v).unwrap_or(Value::Null)))
            .collect(),
    }
}

fn apply_listener_switches(disabled: Vec<String>, patch: &HashMap<String, bool>) -> Vec<String> {
    let mut set: BTreeSet<String> = disabled
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    for (id, enabled) in patch {
        let id = id.trim();
        if id.is_empty() {
            continue;
        }
        if *enabled {
            set.remove(id);
        } else {
            set.insert(id.to_string());
        }
    }
    set.into_iter().collect()
}

fn validate_listener_switch_ids(
    desc: &Descriptor,
    commands: Option<&HashMap<String, bool>>,
    events: Option<&HashMap<String, bool>>,
    crons: Option<&HashMap<String, bool>>,
) -> Result<(), String> {
    if let Some(commands) = commands {
        let allowed: HashSet<&str> = desc.commands.iter().map(|c| c.id.as_str()).collect();
        for id in commands.keys() {
            let id = id.trim();
            if id.is_empty() {
                return Err("command listener id is empty".into());
            }
            if !allowed.contains(id) {
                return Err(format!("unknown command listener \"{id}\""));
            }
        }
    }
    if let Some(events) = events {
        let allowed: HashSet<&str> = desc.events.iter().map(|e| e.id.as_str()).collect();
        for id in events.keys() {
            let id = id.trim();
            if id.is_empty() {
                return Err("event listener id is empty".into());
            }
            if !allowed.contains(id) {
                return Err(format!("unknown event listener \"{id}\""));
            }
        }
    }
    if let Some(crons) = crons {
        let allowed: HashSet<&str> = desc.crons.iter().map(|c| c.id.as_str()).collect();
        for id in crons.keys() {
            let id = id.trim();
            if id.is_empty() {
                return Err("cron listener id is empty".into());
            }
            if !allowed.contains(id) {
                return Err(format!("unknown cron listener \"{id}\""));
            }
        }
    }
    Ok(())
}

fn validate_env_map(env: Option<&HashMap<String, String>>) -> Result<(), String> {
    let Some(env) = env else {
        return Ok(());
    };
    for k in env.keys() {
        validate_env_key(k).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn apply_plugin_switch_patch(
    mut control: PluginControl,
    patch: PluginSwitchPatch,
) -> PluginControl {
    if let Some(enabled) = patch.enabled {
        control.enabled = Some(enabled);
    }
    if let Some(prefix) = patch.prefix {
        control.command_prefix = prefix.trim().to_string();
    }
    if let Some(enable_sleep) = patch.enable_sleep {
        control.enable_sleep = Some(enable_sleep);
    }
    if let Some(sleep_timeout) = patch.sleep_timeout {
        control.sleep_timeout = Some(sleep_timeout);
    }
    if let Some(commands) = patch.commands.as_ref() {
        control.disabled_commands = apply_listener_switches(control.disabled_commands, commands);
    }
    if let Some(events) = patch.events.as_ref() {
        control.disabled_events = apply_listener_switches(control.disabled_events, events);
    }
    if let Some(crons) = patch.crons.as_ref() {
        control.disabled_crons = apply_listener_switches(control.disabled_crons, crons);
    }
    if let Some(access) = patch.access {
        control.access = access;
    }
    if let Some(command_access) = patch.command_access {
        control.command_access = command_access;
    }
    if let Some(event_access) = patch.event_access {
        control.event_access = event_access;
    }
    if let Some(command_overrides) = patch.command_overrides {
        control.command_overrides = command_overrides;
    }
    if let Some(env) = patch.env {
        control.env = env;
    }
    if let Some(command_reactions) = patch.command_reactions {
        control.command_reactions = command_reactions;
    }
    control
}

pub async fn api_plugins(State(state): State<Arc<WebInner>>) -> Response {
    let cfg = state.store.get();
    let mut descs = state.pm.list().await;
    descs.sort_by(|a, b| match a.name.cmp(&b.name) {
        std::cmp::Ordering::Equal => a.plugin_id.cmp(&b.plugin_id),
        other => other,
    });
    // NOTE: fix Equal below via sed after write
    let mut items = Vec::with_capacity(descs.len());
    for mut desc in descs {
        ensure_descriptor_arrays(&mut desc);
        let state_view = build_plugin_state(&state.pm, &cfg, &desc).await;
        items.push(PluginListItem {
            descriptor: desc,
            state: state_view,
        });
    }
    Json(items).into_response()
}

async fn handle_plugin_config_get(state: &WebInner, plugin_id: &str) -> Response {
    let plugin_id = plugin_id.trim();
    if plugin_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "plugin_id is empty"})),
        )
            .into_response();
    }
    if state.pm.get(plugin_id).await.is_none() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "plugin not found"})),
        )
            .into_response();
    }
    let cfg = state.store.get();
    let config = cfg
        .plugins
        .get(plugin_id)
        .cloned()
        .unwrap_or_else(|| json!({}));
    Json(json!({"plugin_id": plugin_id, "config": config})).into_response()
}

async fn handle_plugin_config_put(state: &WebInner, plugin_id: &str, body: Value) -> Response {
    let plugin_id = plugin_id.trim();
    if plugin_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "plugin_id is empty"})),
        )
            .into_response();
    }
    if state.pm.get(plugin_id).await.is_none() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "plugin not found"})),
        )
            .into_response();
    }
    let patch: PluginConfigPatch = match serde_json::from_value(body) {
        Ok(p) => p,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": err.to_string()})),
            )
                .into_response();
        }
    };
    let config = match patch.config {
        Value::Null => json!({}),
        Value::Object(map) => Value::Object(map),
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "config must be a JSON object"})),
            )
                .into_response();
        }
    };
    match state.store.update(|cfg| {
        cfg.plugins.insert(plugin_id.to_string(), config);
    }) {
        Ok(_) => {
            let _ = state.host.reconfigure_plugin(plugin_id).await;
            Json(json!({"ok": true})).into_response()
        }
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": err.to_string()})),
        )
            .into_response(),
    }
}

async fn handle_plugin_switches_put(state: &WebInner, plugin_id: &str, body: Value) -> Response {
    let plugin_id = plugin_id.trim();
    if plugin_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "plugin_id is empty"})),
        )
            .into_response();
    }
    let Some((_plugin, mut desc)) = state.pm.get(plugin_id).await else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "plugin not found"})),
        )
            .into_response();
    };
    ensure_descriptor_arrays(&mut desc);
    let patch: PluginSwitchPatch = match serde_json::from_value(body) {
        Ok(p) => p,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": err.to_string()})),
            )
                .into_response();
        }
    };
    if let Err(err) = validate_listener_switch_ids(
        &desc,
        patch.commands.as_ref(),
        patch.events.as_ref(),
        patch.crons.as_ref(),
    ) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": err}))).into_response();
    }
    if let Err(err) = validate_env_map(patch.env.as_ref()) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": err}))).into_response();
    }

    let prev_env = state
        .store
        .get()
        .plugin_controls
        .get(plugin_id)
        .map(|c| c.env.clone())
        .unwrap_or_default();

    let cfg = match state.store.update(|cfg| {
        let control = cfg
            .plugin_controls
            .get(plugin_id)
            .cloned()
            .unwrap_or_default();
        cfg.plugin_controls.insert(
            plugin_id.to_string(),
            apply_plugin_switch_patch(control, patch),
        );
    }) {
        Ok(cfg) => cfg,
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": err.to_string()})),
            )
                .into_response();
        }
    };

    let new_env = cfg
        .plugin_controls
        .get(plugin_id)
        .map(|c| c.env.clone())
        .unwrap_or_default();
    if prev_env != new_env {
        let _ = state
            .host
            .restart_plugins(Some(vec![plugin_id.to_string()]))
            .await;
    }

    let state_view = build_plugin_state(&state.pm, &cfg, &desc).await;
    Json(json!({"ok": true, "state": state_view})).into_response()
}

pub async fn api_plugin_sub(
    State(state): State<Arc<WebInner>>,
    Path(rest): Path<String>,
) -> Response {
    let parts: Vec<&str> = rest
        .trim_matches('/')
        .split('/')
        .filter(|p| !p.is_empty())
        .collect();
    if parts.is_empty() {
        return (StatusCode::NOT_FOUND, Json(json!({"error": "not found"}))).into_response();
    }
    let plugin_id = parts[0];
    if parts.len() == 1 {
        return match state.pm.get(plugin_id).await {
            Some((_, mut d)) => {
                ensure_descriptor_arrays(&mut d);
                Json(d).into_response()
            }
            None => (
                StatusCode::NOT_FOUND,
                Json(json!({"error": "plugin not found"})),
            )
                .into_response(),
        };
    }
    match parts.get(1).copied() {
        Some("config") => handle_plugin_config_get(&state, plugin_id).await,
        Some("control") => {
            let cfg = state.store.get();
            let val = cfg
                .plugin_controls
                .get(plugin_id)
                .cloned()
                .unwrap_or_default();
            Json(val).into_response()
        }
        _ => (StatusCode::NOT_FOUND, Json(json!({"error": "not found"}))).into_response(),
    }
}

pub async fn api_plugin_sub_put(
    State(state): State<Arc<WebInner>>,
    Path(rest): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let parts: Vec<&str> = rest
        .trim_matches('/')
        .split('/')
        .filter(|p| !p.is_empty())
        .collect();
    if parts.len() < 2 {
        return (StatusCode::NOT_FOUND, Json(json!({"error": "not found"}))).into_response();
    }
    let plugin_id = parts[0];
    match parts[1] {
        "config" => handle_plugin_config_put(&state, plugin_id, body).await,
        "switches" => handle_plugin_switches_put(&state, plugin_id, body).await,
        "control" => match serde_json::from_value::<PluginControl>(body.clone()) {
            Ok(ctrl) => match state.store.update(|cfg| {
                cfg.plugin_controls.insert(plugin_id.to_string(), ctrl);
            }) {
                Ok(_) => Json(body).into_response(),
                Err(err) => (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": err.to_string()})),
                )
                    .into_response(),
            },
            Err(err) => (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": err.to_string()})),
            )
                .into_response(),
        },
        _ => (StatusCode::NOT_FOUND, Json(json!({"error": "not found"}))).into_response(),
    }
}

pub async fn api_plugin_sub_post(
    State(state): State<Arc<WebInner>>,
    Path(rest): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let parts: Vec<&str> = rest
        .trim_matches('/')
        .split('/')
        .filter(|p| !p.is_empty())
        .collect();
    if parts.len() < 2 {
        return (StatusCode::NOT_FOUND, Json(json!({"error": "not found"}))).into_response();
    }
    let plugin_id = parts[0];
    match parts[1] {
        "test-override" => handle_test_override(&state, plugin_id, body).await,
        _ => (StatusCode::NOT_FOUND, Json(json!({"error": "not found"}))).into_response(),
    }
}

async fn handle_test_override(_state: &WebInner, _plugin_id: &str, body: Value) -> Response {
    #[derive(Deserialize)]
    struct Req {
        #[serde(default)]
        input: String,
        #[serde(default)]
        overrides: Vec<crate::util::OverrideRule>,
        #[serde(default)]
        commands: Vec<CommandListenerIn>,
    }
    #[derive(Deserialize)]
    struct CommandListenerIn {
        #[serde(default)]
        id: String,
        #[serde(default)]
        name: String,
        #[serde(default)]
        pattern: String,
    }

    let req: Req = match serde_json::from_value(body) {
        Ok(v) => v,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": err.to_string()})),
            )
                .into_response();
        }
    };
    let commands: Vec<crate::util::CommandPattern> = req
        .commands
        .into_iter()
        .map(|c| crate::util::CommandPattern {
            id: c.id,
            name: c.name,
            pattern: c.pattern,
        })
        .collect();
    Json(crate::util::test_override_response(
        &req.input,
        &req.overrides,
        &commands,
    ))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{CommandReactionConfig, Store, WebUIConfig};
    use crate::onebot::reversews::Server as ReverseWsServer;
    use crate::plugin::Plugin;
    use crate::pluginhost::PluginHost;
    use crate::pluginhost::host_service::CallOneBotFn;
    use crate::protocol::ProtocolRegistry;
    use crate::stats::Stats;
    use crate::web::WebServer;
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::{Request, header};
    use http_body_util::BodyExt;
    use nyanyabot_proto::{
        CommandListener, CronListener, EventListener, ExportSpec, HandleResult, StructuredError,
    };
    use tempfile::TempDir;
    use tower::ServiceExt;

    /// 可配置状态的假插件：让 build_plugin_state 的三条 status 分支都能被驱动。
    /// `override_desc` 为 Some 时用它替代默认的 com.zeta 描述符，
    /// 以便注册多个插件、驱动 /api/plugins 的排序分支。
    struct FakePlugin {
        status_result: Result<String, StructuredError>,
        override_desc: Option<Descriptor>,
    }

    #[async_trait]
    impl Plugin for FakePlugin {
        async fn descriptor(&self) -> Result<Descriptor, StructuredError> {
            Ok(self
                .override_desc
                .clone()
                .unwrap_or_else(desc_with_listeners))
        }
        async fn configure(&self, _config: Value) -> Result<(), StructuredError> {
            Ok(())
        }
        async fn invoke(
            &self,
            _method: &str,
            _params: Value,
            _caller: &str,
        ) -> Result<Value, StructuredError> {
            Ok(json!({"invoked": true}))
        }
        async fn handle(
            &self,
            _listener_id: &str,
            _event_raw: Value,
            _match_data: Option<nyanyabot_proto::CommandMatch>,
            _trace_id: &str,
        ) -> Result<HandleResult, StructuredError> {
            Ok(HandleResult::default())
        }
        async fn status(&self) -> Result<String, StructuredError> {
            self.status_result.clone()
        }
        async fn shutdown(&self) -> Result<(), StructuredError> {
            Ok(())
        }
    }

    fn desc_with_listeners() -> Descriptor {
        Descriptor {
            name: "Zeta".into(),
            plugin_id: "com.zeta".into(),
            version: "1.2.3".into(),
            author: "mia".into(),
            description: "test plugin".into(),
            dependencies: vec!["com.dep".into()],
            exports: vec![ExportSpec {
                name: "ping".into(),
                description: "ping".into(),
                params_schema: json!({}),
                result_schema: json!({}),
            }],
            commands: vec![
                CommandListener {
                    id: "cmd.a".into(),
                    name: "A".into(),
                    pattern: r"^a$".into(),
                    handler: "h_a".into(),
                    ..Default::default()
                },
                CommandListener {
                    id: "cmd.b".into(),
                    name: "B".into(),
                    pattern: r"^b$".into(),
                    handler: "h_b".into(),
                    ..Default::default()
                },
            ],
            events: vec![EventListener {
                id: "evt.msg".into(),
                name: "Msg".into(),
                event: "message".into(),
                handler: "h_evt".into(),
                ..Default::default()
            }],
            crons: vec![CronListener {
                id: "cron.daily".into(),
                name: "Daily".into(),
                schedule: "0 0 * * *".into(),
                handler: "h_cron".into(),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    async fn manager_with_plugin(status: Result<String, StructuredError>) -> Arc<Manager> {
        let pm = Manager::new();
        pm.register(
            Arc::new(FakePlugin {
                status_result: status,
                override_desc: None,
            }),
            desc_with_listeners(),
        )
        .await
        .expect("register fake plugin");
        pm
    }

    /// 注册多个「只有 id/name 不同」的插件，用于断言 /api/plugins 的排序契约。
    async fn manager_with_named(items: &[(String, String)]) -> Arc<Manager> {
        let pm = Manager::new();
        for (plugin_id, name) in items {
            let d = Descriptor {
                plugin_id: plugin_id.clone(),
                name: name.clone(),
                ..Default::default()
            };
            pm.register(
                Arc::new(FakePlugin {
                    status_result: Ok("OK".into()),
                    override_desc: Some(d.clone()),
                }),
                d,
            )
            .await
            .expect("register named plugin");
        }
        pm
    }

    fn map<K, V>(pairs: &[(K, V)]) -> HashMap<K, V>
    where
        K: Eq + std::hash::Hash + Clone,
        V: Clone,
    {
        pairs.iter().cloned().collect()
    }

    /// PluginStateView 里的 map 字段是 serde_json::Map（不是 HashMap），单独给个构造器。
    fn jmap(pairs: &[(&str, Value)]) -> Map<String, Value> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect()
    }

    fn reaction(enabled: bool, start_emoji: &str) -> CommandReactionConfig {
        CommandReactionConfig {
            enabled,
            start_enabled: true,
            end_enabled: true,
            start_emoji_id: start_emoji.into(),
            end_emoji_id: String::new(),
        }
    }

    fn switches(body: Value) -> PluginSwitchPatch {
        serde_json::from_value(body).expect("switch patch 应能反序列化")
    }

    fn access(whitelist_users: Vec<i64>) -> AccessControl {
        AccessControl {
            whitelist_users,
            blacklist_users: vec![],
            whitelist_groups: vec![],
            blacklist_groups: vec![],
        }
    }

    // ---------- 小工具：map → serde_json::Map ----------

    #[test]
    fn bool_map_to_value_map_preserves_keys_and_bool_types() {
        let m = map(&[("a".to_string(), true), ("b".to_string(), false)]);
        let v = Value::Object(bool_map_to_value_map(&m));
        assert_eq!(v, json!({"a": true, "b": false}));
        // false 必须保留为布尔，不能因为「假值」被丢掉。
        assert!(v.get("b").is_some());
    }

    #[test]
    fn string_map_to_value_map_keeps_empty_strings() {
        let m = map(&[("K".to_string(), String::new())]);
        assert_eq!(Value::Object(string_map_to_value_map(&m)), json!({"K": ""}));
    }

    #[test]
    fn access_map_to_value_map_nests_access_control_objects() {
        let m = map(&[("cmd.a".to_string(), access(vec![1, 2]))]);
        assert_eq!(
            Value::Object(access_map_to_value_map(&m)),
            json!({"cmd.a": {"whitelist_users": [1, 2]}})
        );
        // 空 AccessControl 的四个字段都是 skip_serializing_if，序列化成 {}。
        let empty = map(&[("x".to_string(), AccessControl::default())]);
        assert_eq!(
            Value::Object(access_map_to_value_map(&empty)),
            json!({"x": {}})
        );
    }

    #[test]
    fn overrides_map_to_value_map_serializes_rule_arrays() {
        let m: HashMap<String, Vec<OverrideRule>> = map(&[(
            "cmd.a".to_string(),
            vec![OverrideRule {
                pattern: "^hi$".into(),
                replacement: "hello".into(),
            }],
        )]);
        assert_eq!(
            Value::Object(overrides_map_to_value_map(&m)),
            json!({"cmd.a": [{"pattern": "^hi$", "replacement": "hello"}]})
        );
    }

    // ---------- apply_listener_switches ----------

    #[test]
    fn apply_listener_switches_disabling_adds_id_to_disabled_list() {
        let out = apply_listener_switches(vec![], &map(&[("cmd.a".to_string(), false)]));
        assert_eq!(out, vec!["cmd.a".to_string()]);
    }

    #[test]
    fn apply_listener_switches_enabling_removes_id_from_disabled_list() {
        let out = apply_listener_switches(
            vec!["cmd.a".into(), "cmd.b".into()],
            &map(&[("cmd.a".to_string(), true)]),
        );
        assert_eq!(out, vec!["cmd.b".to_string()]);
    }

    #[test]
    fn apply_listener_switches_trims_and_drops_blank_ids_from_existing_list() {
        // 历史配置里可能混入空串或带空白的 id，落盘前必须洗干净。
        let out = apply_listener_switches(
            vec!["  ".into(), " cmd.a ".into(), "".into()],
            &HashMap::new(),
        );
        assert_eq!(out, vec!["cmd.a".to_string()]);
    }

    #[test]
    fn apply_listener_switches_ignores_blank_patch_key() {
        let out =
            apply_listener_switches(vec!["cmd.a".into()], &map(&[("   ".to_string(), false)]));
        assert_eq!(out, vec!["cmd.a".to_string()], "空 id 的开关项应被忽略");
    }

    #[test]
    fn apply_listener_switches_result_is_sorted_and_deduplicated() {
        // BTreeSet 保证输出稳定，配置文件的 diff 才不会因顺序抖动。
        let out = apply_listener_switches(
            vec!["z".into(), "a".into(), "z".into()],
            &map(&[("m".to_string(), false), ("a".to_string(), false)]),
        );
        assert_eq!(out, vec!["a".to_string(), "m".to_string(), "z".to_string()]);
    }

    #[test]
    fn apply_listener_switches_trims_patch_key_before_matching() {
        // " cmd.a " 的开关必须命中已有的 "cmd.a"，否则关掉再打开会留下幽灵禁用项。
        let out =
            apply_listener_switches(vec!["cmd.a".into()], &map(&[(" cmd.a ".to_string(), true)]));
        assert!(out.is_empty(), "实际：{out:?}");
    }

    #[test]
    fn apply_listener_switches_mixed_batch_applies_all_entries() {
        let out = apply_listener_switches(
            vec!["keep".into(), "drop".into()],
            &map(&[
                ("drop".to_string(), true),
                ("new".to_string(), false),
                ("keep".to_string(), false),
            ]),
        );
        assert_eq!(out, vec!["keep".to_string(), "new".to_string()]);
    }

    // ---------- validate_listener_switch_ids ----------

    #[test]
    fn validate_listener_switch_ids_accepts_none_and_known_ids() {
        let d = desc_with_listeners();
        assert!(validate_listener_switch_ids(&d, None, None, None).is_ok());
        assert!(
            validate_listener_switch_ids(
                &d,
                Some(&map(&[("cmd.a".to_string(), true)])),
                Some(&map(&[("evt.msg".to_string(), false)])),
                Some(&map(&[("cron.daily".to_string(), true)])),
            )
            .is_ok()
        );
    }

    #[test]
    fn validate_listener_switch_ids_rejects_unknown_ids_per_kind() {
        let d = desc_with_listeners();
        assert_eq!(
            validate_listener_switch_ids(&d, Some(&map(&[("nope".to_string(), true)])), None, None),
            Err("unknown command listener \"nope\"".to_string())
        );
        assert_eq!(
            validate_listener_switch_ids(&d, None, Some(&map(&[("nope".to_string(), true)])), None),
            Err("unknown event listener \"nope\"".to_string())
        );
        assert_eq!(
            validate_listener_switch_ids(&d, None, None, Some(&map(&[("nope".to_string(), true)]))),
            Err("unknown cron listener \"nope\"".to_string())
        );
    }

    #[test]
    fn validate_listener_switch_ids_rejects_blank_ids() {
        let d = desc_with_listeners();
        assert_eq!(
            validate_listener_switch_ids(&d, Some(&map(&[("  ".to_string(), true)])), None, None),
            Err("command listener id is empty".to_string())
        );
        assert_eq!(
            validate_listener_switch_ids(&d, None, Some(&map(&[("".to_string(), true)])), None),
            Err("event listener id is empty".to_string())
        );
        assert_eq!(
            validate_listener_switch_ids(&d, None, None, Some(&map(&[("".to_string(), true)]))),
            Err("cron listener id is empty".to_string())
        );
    }

    #[test]
    fn validate_listener_switch_ids_trims_before_lookup() {
        let d = desc_with_listeners();
        // 前端偶尔带上空格，不能被误判成未知 id。
        assert!(
            validate_listener_switch_ids(
                &d,
                Some(&map(&[(" cmd.a ".to_string(), false)])),
                None,
                None
            )
            .is_ok()
        );
    }

    #[test]
    fn validate_listener_switch_ids_cross_kind_id_is_still_rejected() {
        let d = desc_with_listeners();
        // cron 的 id 不能拿来当 command id 用。
        assert!(
            validate_listener_switch_ids(
                &d,
                Some(&map(&[("cron.daily".to_string(), true)])),
                None,
                None
            )
            .is_err()
        );
    }

    #[test]
    fn validate_listener_switch_ids_accepts_empty_map() {
        let d = desc_with_listeners();
        assert!(validate_listener_switch_ids(&d, Some(&HashMap::new()), None, None).is_ok());
    }

    // ---------- validate_env_map ----------

    #[test]
    fn validate_env_map_allows_none_and_shell_legal_keys() {
        assert!(validate_env_map(None).is_ok());
        assert!(
            validate_env_map(Some(&map(&[
                ("GOOD_KEY".to_string(), "1".to_string()),
                ("_PRIVATE".to_string(), "2".to_string()),
                ("a1".to_string(), "3".to_string()),
            ])))
            .is_ok()
        );
    }

    #[test]
    fn validate_env_map_rejects_illegal_keys_with_message() {
        for key in ["1LEADING", "HAS SPACE", "lower-dash", ""] {
            let err = validate_env_map(Some(&map(&[(key.to_string(), "v".to_string())])))
                .expect_err("{key:?} 应被拒绝");
            assert!(
                err.contains("invalid env key") || err.contains("env key is empty"),
                "文案应说明原因，实际：{err}"
            );
        }
    }

    #[test]
    fn validate_env_map_rejects_entire_request_when_any_key_bad() {
        // 一个坏键就整体失败，避免半份 env 落盘。
        assert!(
            validate_env_map(Some(&map(&[
                ("OK_KEY".to_string(), "1".to_string()),
                ("BAD KEY".to_string(), "2".to_string()),
            ])))
            .is_err()
        );
    }

    // ---------- apply_plugin_switch_patch ----------

    #[test]
    fn apply_plugin_switch_patch_empty_patch_keeps_control_untouched() {
        let control = PluginControl {
            enabled: Some(true),
            command_prefix: "!".into(),
            disabled_commands: vec!["cmd.a".into()],
            ..Default::default()
        };
        let out = apply_plugin_switch_patch(control.clone(), PluginSwitchPatch::default());
        assert_eq!(out.enabled, Some(true));
        assert_eq!(out.command_prefix, "!");
        assert_eq!(out.disabled_commands, vec!["cmd.a".to_string()]);
    }

    #[test]
    fn apply_plugin_switch_patch_sets_scalar_fields_only_when_present() {
        let base = PluginControl::default();
        let out = apply_plugin_switch_patch(
            base,
            switches(json!({"enabled": false, "enable_sleep": false, "sleep_timeout": 0})),
        );
        assert_eq!(out.enabled, Some(false));
        assert_eq!(out.enable_sleep, Some(false));
        // 0 也要如实写入：语义是「回落到全局超时」，不是「未提供」。
        assert_eq!(out.sleep_timeout, Some(0));
    }

    #[test]
    fn apply_plugin_switch_patch_trims_prefix() {
        let out = apply_plugin_switch_patch(
            PluginControl::default(),
            switches(json!({"prefix": "  #  "})),
        );
        assert_eq!(out.command_prefix, "#");
    }

    #[test]
    fn apply_plugin_switch_patch_merges_listener_maps_into_disabled_lists() {
        let base = PluginControl {
            disabled_commands: vec!["cmd.b".into()],
            disabled_events: vec!["evt.msg".into()],
            disabled_crons: vec!["cron.daily".into()],
            ..Default::default()
        };
        let out = apply_plugin_switch_patch(
            base,
            switches(json!({
                "commands": {"cmd.a": false, "cmd.b": true},
                "events": {"evt.msg": true},
                "crons": {"cron.daily": false}
            })),
        );
        assert_eq!(out.disabled_commands, vec!["cmd.a".to_string()]);
        assert!(out.disabled_events.is_empty());
        assert_eq!(out.disabled_crons, vec!["cron.daily".to_string()]);
    }

    #[test]
    fn apply_plugin_switch_patch_replaces_collection_fields_wholesale() {
        // access/env/command_access 是整体替换语义（不是合并），
        // 前端必须回传完整集合，否则未列出的项会丢失。
        let base = PluginControl {
            access: access(vec![1]),
            env: map(&[("OLD".to_string(), "1".to_string())]),
            command_access: map(&[("cmd.a".to_string(), access(vec![9]))]),
            ..Default::default()
        };
        let out = apply_plugin_switch_patch(
            base,
            switches(json!({
                "access": {"whitelist_users": [2]},
                "env": {"NEW": "2"},
                "command_access": {"cmd.b": {"whitelist_users": [3]}}
            })),
        );
        assert_eq!(out.access.whitelist_users, vec![2]);
        assert_eq!(out.env, map(&[("NEW".to_string(), "2".to_string())]));
        assert!(!out.command_access.contains_key("cmd.a"));
        assert!(out.command_access.contains_key("cmd.b"));
    }

    #[test]
    fn apply_plugin_switch_patch_handles_overrides_and_reactions() {
        let out = apply_plugin_switch_patch(
            PluginControl::default(),
            switches(json!({
                "command_overrides": {"cmd.a": [{"pattern": "^x$", "replacement": "y"}]},
                "command_reactions": {"cmd.a": {"enabled": true, "start_emoji_id": "👍"}}
            })),
        );
        assert_eq!(out.command_overrides["cmd.a"][0].replacement, "y");
        assert!(out.command_reactions.contains_key("cmd.a"));
        assert_eq!(out.command_reactions["cmd.a"].start_emoji_id, "👍");
    }

    // ---------- build_plugin_state ----------

    async fn state_for(cfg: &AppConfig, pm: &Manager) -> PluginStateView {
        build_plugin_state(pm, cfg, &desc_with_listeners()).await
    }

    #[tokio::test]
    async fn build_plugin_state_without_control_uses_safe_defaults() {
        let pm = manager_with_plugin(Ok("OK".into())).await;
        let cfg = AppConfig::default();
        let s = state_for(&cfg, &pm).await;
        // 未配置的插件默认「关闭 + 允许休眠」，绝不能默认开启。
        assert!(!s.enabled);
        assert!(s.enable_sleep);
        assert_eq!(s.sleep_timeout, cfg.global_sleep_timeout);
        assert_eq!(s.command_prefix, "");
        assert!(s.access.is_empty());
    }

    #[tokio::test]
    async fn build_plugin_state_lists_every_listener_as_enabled_by_default() {
        let pm = manager_with_plugin(Ok("OK".into())).await;
        let cfg = AppConfig::default();
        let s = state_for(&cfg, &pm).await;
        // 监听器必须全部出现在响应里，否则前端渲染不出开关。
        assert_eq!(s.commands.len(), 2);
        // 关键契约：监听器开关是「opt-out」语义——没有 control 条目时默认为 true
        // （is_command_enabled 的 unwrap_or(true)）。这与插件整体的 enabled
        // 默认 false 相反，别写反。
        assert_eq!(s.commands["cmd.a"], json!(true));
        assert_eq!(s.commands["cmd.b"], json!(true));
        assert_eq!(s.events["evt.msg"], json!(true));
        assert_eq!(s.crons["cron.daily"], json!(true));
    }

    #[tokio::test]
    async fn build_plugin_state_listener_default_holds_even_when_plugin_disabled() {
        // 插件整体关闭不影响监听器视图：两者是独立维度。
        let pm = manager_with_plugin(Ok("OK".into())).await;
        let mut cfg = AppConfig::default();
        cfg.plugin_controls.insert(
            "com.zeta".into(),
            PluginControl {
                enabled: Some(false),
                ..Default::default()
            },
        );
        let s = state_for(&cfg, &pm).await;
        assert!(!s.enabled);
        assert_eq!(s.commands["cmd.a"], json!(true));
    }

    #[tokio::test]
    async fn build_plugin_state_reflects_enabled_control() {
        let pm = manager_with_plugin(Ok("OK".into())).await;
        let mut cfg = AppConfig::default();
        cfg.plugin_controls.insert(
            "com.zeta".into(),
            PluginControl {
                enabled: Some(true),
                disabled_commands: vec!["cmd.b".into()],
                command_prefix: "!".into(),
                enable_sleep: Some(false),
                sleep_timeout: Some(60),
                env: map(&[("K".to_string(), "V".to_string())]),
                ..Default::default()
            },
        );
        let s = state_for(&cfg, &pm).await;
        assert!(s.enabled);
        assert_eq!(s.command_prefix, "!");
        assert!(!s.enable_sleep);
        assert_eq!(s.sleep_timeout, 60);
        // cmd.a 未列入禁用 → true；cmd.b 禁用 → false。
        assert_eq!(s.commands["cmd.a"], json!(true));
        assert_eq!(s.commands["cmd.b"], json!(false));
        assert_eq!(s.env["K"], json!("V"));
    }

    #[tokio::test]
    async fn build_plugin_state_ignores_non_positive_per_plugin_sleep_timeout() {
        // sleep_timeout<=0 表示「沿用全局值」，不能把全局超时覆盖成 0。
        let pm = manager_with_plugin(Ok("OK".into())).await;
        let mut cfg = AppConfig {
            global_sleep_timeout: 700,
            ..Default::default()
        };
        cfg.plugin_controls.insert(
            "com.zeta".into(),
            PluginControl {
                sleep_timeout: Some(0),
                ..Default::default()
            },
        );
        let s = state_for(&cfg, &pm).await;
        assert_eq!(s.sleep_timeout, 700);
    }

    #[tokio::test]
    async fn build_plugin_state_status_ok_and_crashed() {
        let pm = manager_with_plugin(Ok("Healthy".into())).await;
        assert_eq!(
            state_for(&AppConfig::default(), &pm).await.status,
            "Healthy"
        );

        let pm = manager_with_plugin(Err(StructuredError::internal("boom"))).await;
        // status() 报错说明子进程不健康，要显式呈现 Crashed。
        assert_eq!(
            state_for(&AppConfig::default(), &pm).await.status,
            "Crashed"
        );
    }

    #[tokio::test]
    async fn build_plugin_state_blank_status_stays_unknown() {
        let pm = manager_with_plugin(Ok("   ".into())).await;
        assert_eq!(
            state_for(&AppConfig::default(), &pm).await.status,
            "Unknown",
            "空白状态不能覆盖成空串显示"
        );
    }

    #[tokio::test]
    async fn build_plugin_state_unknown_plugin_reports_unknown() {
        // 描述符存在但 Manager 里没有实例（例如已卸载）→ Unknown。
        let pm = Manager::new();
        let s = build_plugin_state(&pm, &AppConfig::default(), &desc_with_listeners()).await;
        assert_eq!(s.status, "Unknown");
    }

    #[test]
    fn plugin_state_view_serializes_all_contract_fields() {
        // 这些键名是 WebUI 插件页的硬契约。
        let v = serde_json::to_value(PluginStateView {
            enabled: true,
            commands: jmap(&[("cmd.a", json!(true))]),
            events: Map::new(),
            crons: Map::new(),
            command_prefix: "!".into(),
            enable_sleep: true,
            sleep_timeout: 300,
            status: "OK".into(),
            access: AccessControl::default(),
            command_access: Map::new(),
            event_access: Map::new(),
            command_overrides: Map::new(),
            env: Map::new(),
            command_reactions: jmap(&[(
                "cmd.a",
                serde_json::to_value(reaction(true, "1")).unwrap(),
            )]),
        })
        .unwrap();
        for key in [
            "enabled",
            "commands",
            "events",
            "crons",
            "command_prefix",
            "enable_sleep",
            "sleep_timeout",
            "status",
            "access",
            "command_access",
            "event_access",
            "command_overrides",
            "env",
            "command_reactions",
        ] {
            assert!(v.get(key).is_some(), "缺少契约字段 {key}");
        }
        assert_eq!(v["status"], json!("OK"));
        assert_eq!(v["sleep_timeout"], json!(300));
    }

    #[test]
    fn plugin_list_item_flattens_descriptor_next_to_state() {
        // 前端读的是扁平形状：item.name / item.state.enabled 同级共存。
        let item = PluginListItem {
            descriptor: desc_with_listeners(),
            state: PluginStateView {
                enabled: true,
                commands: Map::new(),
                events: Map::new(),
                crons: Map::new(),
                command_prefix: String::new(),
                enable_sleep: true,
                sleep_timeout: 0,
                status: "OK".into(),
                access: AccessControl::default(),
                command_access: Map::new(),
                event_access: Map::new(),
                command_overrides: Map::new(),
                env: Map::new(),
                command_reactions: Map::new(),
            },
        };
        let v = serde_json::to_value(item).unwrap();
        assert_eq!(v["plugin_id"], json!("com.zeta"));
        assert_eq!(v["name"], json!("Zeta"));
        assert_eq!(v["version"], json!("1.2.3"));
        assert!(v["commands"].is_array());
        assert_eq!(v["state"]["enabled"], json!(true));
        assert_eq!(v["state"]["status"], json!("OK"));
        // flatten 不应把 descriptor 再嵌一层。
        assert!(v.get("descriptor").is_none());
    }

    #[test]
    fn plugin_switch_patch_rejects_wrong_scalar_types() {
        // 类型错误必须在反序列化阶段就被拒，而不是静默变成 None 后「什么都不改」。
        assert!(serde_json::from_value::<PluginSwitchPatch>(json!({"enabled": "yes"})).is_err());
        assert!(
            serde_json::from_value::<PluginSwitchPatch>(json!({"sleep_timeout": "x"})).is_err()
        );
        assert!(
            serde_json::from_value::<PluginSwitchPatch>(json!({"commands": {"a": "yes"}})).is_err()
        );
    }

    #[test]
    fn plugin_switch_patch_ignores_unknown_fields() {
        // 前端会回传整份对象（含版本、状态等只读字段），不能被未知键卡住。
        let p: PluginSwitchPatch = serde_json::from_value(json!({
            "enabled": true,
            "name": "Zeta",
            "state": {"status": "OK"}
        }))
        .unwrap();
        assert_eq!(p.enabled, Some(true));
        assert!(p.commands.is_none());
    }

    #[test]
    fn plugin_config_patch_defaults_missing_config_to_null() {
        let p: PluginConfigPatch = serde_json::from_value(json!({})).unwrap();
        assert_eq!(p.config, Value::Null);
        let p2: PluginConfigPatch =
            serde_json::from_value(json!({"config": {"a": 1}, "x": 2})).unwrap();
        assert_eq!(p2.config, json!({"a": 1}));
    }

    // ---------- HTTP 层（oneshot，不起真服务） ----------

    async fn fresh_store(dir: &std::path::Path, password: &str) -> Arc<Store> {
        let store = Store::new(dir).expect("store");
        store
            .update(|cfg| {
                cfg.webui = WebUIConfig {
                    listen_addr: "127.0.0.1:0".into(),
                    password: password.into(),
                    auto_refresh: None,
                    refresh_interval: 5,
                };
            })
            .expect("set password");
        store
    }

    async fn build_app(
        pm: Arc<Manager>,
        password: &str,
    ) -> (axum::Router, TempDir, Arc<WebServer>) {
        let dir = TempDir::new().expect("tempdir");
        let store = fresh_store(dir.path(), password).await;
        let stats = Stats::new();
        let call_onebot: CallOneBotFn = Arc::new(|_a, _p, _s, _t| {
            Box::pin(async move { Ok(crate::onebot::ob11::ApiResponse::default()) })
        });
        let host = PluginHost::new(pm.clone(), store.clone(), stats.clone(), call_onebot)
            .await
            .expect("host");
        let server = WebServer::new(
            store,
            pm,
            stats,
            host,
            ReverseWsServer::new(store_placeholder(), Stats::new()),
            Arc::new(ProtocolRegistry::new()),
            crate::triggerlog::Recorder::new(&crate::config::TriggerLogConfig::default()),
            None,
        );
        let app = server.router();
        (app, dir, server)
    }

    async fn app_with(
        status: Result<String, StructuredError>,
        password: &str,
    ) -> (axum::Router, TempDir, Arc<WebServer>) {
        let pm = manager_with_plugin(status).await;
        build_app(pm, password).await
    }

    /// 只为满足 ReverseWsServer 的构造依赖，测试里不会用到它的路径。
    fn store_placeholder() -> Arc<Store> {
        // 复用系统临时目录，避免在仓库盘上留下产物。
        let dir = std::env::temp_dir().join(format!("nyanyabot-webui-{}", std::process::id()));
        Store::new(dir).expect("placeholder store")
    }

    async fn body_json(res: axum::response::Response) -> Value {
        let bytes = res
            .into_body()
            .collect()
            .await
            .expect("read body")
            .to_bytes();
        serde_json::from_slice(&bytes).unwrap_or_else(|e| {
            panic!("响应体不是 JSON: {e} / {}", String::from_utf8_lossy(&bytes))
        })
    }

    async fn cookie_for(app: &axum::Router) -> String {
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/auth/login")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&json!({"password": "pw"})).unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "登录必须成功");
        res.headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string()
    }

    async fn call(
        app: &axum::Router,
        method: &str,
        uri: &str,
        body: Option<Value>,
        cookie: &str,
    ) -> axum::response::Response {
        let mut b = Request::builder().method(method).uri(uri);
        b = b.header(header::COOKIE, cookie);
        let body = match body {
            Some(v) => {
                b = b.header(header::CONTENT_TYPE, "application/json");
                Body::from(serde_json::to_vec(&v).unwrap())
            }
            None => Body::empty(),
        };
        app.clone().oneshot(b.body(body).unwrap()).await.unwrap()
    }

    #[tokio::test]
    async fn plugins_list_requires_authentication() {
        let (app, _dir, _srv) = app_with(Ok("OK".into()), "pw").await;
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/plugins")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn plugins_list_returns_flattened_items_sorted_by_name() {
        let (app, _dir, _srv) = app_with(Ok("OK".into()), "pw").await;
        let cookie = cookie_for(&app).await;
        let res = call(&app, "GET", "/api/plugins", None, &cookie).await;
        assert_eq!(res.status(), StatusCode::OK);
        let v = body_json(res).await;
        let arr = v.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["plugin_id"], json!("com.zeta"));
        assert_eq!(arr[0]["state"]["status"], json!("OK"));
        // dependencies / exports 由 descriptor 摊平带出。
        assert_eq!(arr[0]["dependencies"], json!(["com.dep"]));
        assert_eq!(arr[0]["exports"][0]["name"], json!("ping"));
    }

    #[tokio::test]
    async fn plugins_list_is_sorted_by_name_then_plugin_id() {
        // 注册顺序刻意打乱：列表必须按 name 升序，name 相同再按 plugin_id 升序，
        // 否则 WebUI 插件卡片每次刷新都会抖动。
        let pm = manager_with_named(&[
            ("zz.id".into(), "Beta".into()),
            ("aa.id".into(), "Zeta".into()),
            ("bb.id".into(), "Beta".into()),
            ("cc.id".into(), "Alpha".into()),
        ])
        .await;
        let (app, _dir, _srv) = build_app(pm, "pw").await;
        let cookie = cookie_for(&app).await;
        let res = call(&app, "GET", "/api/plugins", None, &cookie).await;
        assert_eq!(res.status(), StatusCode::OK);
        let v = body_json(res).await;
        let names: Vec<&str> = v
            .as_array()
            .unwrap()
            .iter()
            .map(|it| it["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["Alpha", "Beta", "Beta", "Zeta"]);
    }

    #[tokio::test]
    async fn plugins_list_breaks_name_tie_with_plugin_id() {
        // 两个同名插件：谁排前面必须由 plugin_id 决定（bb.id < zz.id）。
        let pm = manager_with_named(&[
            ("zz.id".into(), "Same".into()),
            ("bb.id".into(), "Same".into()),
        ])
        .await;
        let (app, _dir, _srv) = build_app(pm, "pw").await;
        let cookie = cookie_for(&app).await;
        let v = body_json(call(&app, "GET", "/api/plugins", None, &cookie).await).await;
        let ids: Vec<&str> = v
            .as_array()
            .unwrap()
            .iter()
            .map(|it| it["plugin_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["bb.id", "zz.id"]);
    }

    #[tokio::test]
    async fn plugin_list_get_with_trailing_slash_falls_through_to_static_404() {
        // 实测行为（与直觉不同，故钉住）：/api/plugins/ 不会进入通配路由，
        // axum 把它交给 fallback static_or_spa，回的是内置 404.html（HTML 而非 JSON）。
        // 前端若拼错出斜杠，拿到的是 HTML，因此不能盲目 JSON.parse。
        let (app, _dir, _srv) = app_with(Ok("OK".into()), "pw").await;
        let cookie = cookie_for(&app).await;
        let res = call(&app, "GET", "/api/plugins/", None, &cookie).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        let ct = res
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        assert!(ct.starts_with("text/html"), "实际 content-type: {ct}");
    }

    #[tokio::test]
    async fn plugin_sub_handler_rejects_empty_rest_when_called_directly() {
        // 上面那条证明了 rest 为空的情况在路由层就已经被 fallback 吃掉，
        // 所以 api_plugin_sub 里的 parts.is_empty() 守卫只能直接调 handler 才覆盖得到。
        // 它的存在是防御性的：一旦将来路由放宽，仍必须回 404 JSON 而不是 panic。
        let (_app, _dir, srv) = app_with(Ok("OK".into()), "pw").await;
        for rest in ["/", "", "///"] {
            let res = api_plugin_sub(State(srv.inner.clone()), Path(rest.to_string())).await;
            assert_eq!(res.status(), StatusCode::NOT_FOUND, "rest={rest:?}");
            assert_eq!(body_json(res).await, json!({"error": "not found"}));
        }
    }

    #[tokio::test]
    async fn plugin_detail_returns_descriptor_with_arrays_ensured() {
        let (app, _dir, _srv) = app_with(Ok("OK".into()), "pw").await;
        let cookie = cookie_for(&app).await;
        let res = call(&app, "GET", "/api/plugins/com.zeta", None, &cookie).await;
        assert_eq!(res.status(), StatusCode::OK);
        let v = body_json(res).await;
        assert_eq!(v["plugin_id"], json!("com.zeta"));
        // ensure_descriptor_arrays 保证 None 字段被补成空数组。
        assert!(v["commands"].is_array());
        assert!(v["events"].is_array());
        assert!(v["crons"].is_array());
        assert!(v["exports"].is_array());
    }

    #[tokio::test]
    async fn plugin_detail_unknown_id_is_404_with_error_field() {
        let (app, _dir, _srv) = app_with(Ok("OK".into()), "pw").await;
        let cookie = cookie_for(&app).await;
        let res = call(&app, "GET", "/api/plugins/com.missing", None, &cookie).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        assert_eq!(body_json(res).await, json!({"error": "plugin not found"}));
    }

    #[tokio::test]
    async fn plugin_sub_unknown_second_segment_is_404() {
        let (app, _dir, _srv) = app_with(Ok("OK".into()), "pw").await;
        let cookie = cookie_for(&app).await;
        let res = call(&app, "GET", "/api/plugins/com.zeta/bogus", None, &cookie).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        assert_eq!(body_json(res).await, json!({"error": "not found"}));
    }

    #[tokio::test]
    async fn plugin_config_get_defaults_to_empty_object() {
        let (app, _dir, _srv) = app_with(Ok("OK".into()), "pw").await;
        let cookie = cookie_for(&app).await;
        let res = call(&app, "GET", "/api/plugins/com.zeta/config", None, &cookie).await;
        assert_eq!(res.status(), StatusCode::OK);
        // 未配置时回 {}，前端直接当对象渲染。
        assert_eq!(
            body_json(res).await,
            json!({"plugin_id": "com.zeta", "config": {}})
        );
    }

    #[tokio::test]
    async fn plugin_config_get_returns_stored_config() {
        let (app, _dir, srv) = app_with(Ok("OK".into()), "pw").await;
        srv.inner
            .store
            .update(|cfg| {
                cfg.plugins
                    .insert("com.zeta".into(), json!({"greeting": "nya"}));
            })
            .unwrap();
        let cookie = cookie_for(&app).await;
        let res = call(&app, "GET", "/api/plugins/com.zeta/config", None, &cookie).await;
        assert_eq!(body_json(res).await["config"], json!({"greeting": "nya"}));
    }

    #[tokio::test]
    async fn plugin_config_get_unknown_plugin_is_404() {
        let (app, _dir, _srv) = app_with(Ok("OK".into()), "pw").await;
        let cookie = cookie_for(&app).await;
        let res = call(
            &app,
            "GET",
            "/api/plugins/com.missing/config",
            None,
            &cookie,
        )
        .await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn plugin_config_put_persists_and_confirms() {
        let (app, _dir, srv) = app_with(Ok("OK".into()), "pw").await;
        let cookie = cookie_for(&app).await;
        let res = call(
            &app,
            "PUT",
            "/api/plugins/com.zeta/config",
            Some(json!({"config": {"a": 1}})),
            &cookie,
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(body_json(res).await, json!({"ok": true}));
        assert_eq!(
            srv.inner.store.get().plugins.get("com.zeta"),
            Some(&json!({"a": 1})),
            "配置必须真的落进 store"
        );
    }

    #[tokio::test]
    async fn plugin_config_put_null_config_stores_empty_object() {
        let (app, _dir, srv) = app_with(Ok("OK".into()), "pw").await;
        let cookie = cookie_for(&app).await;
        let res = call(
            &app,
            "PUT",
            "/api/plugins/com.zeta/config",
            Some(json!({"config": null})),
            &cookie,
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        // null 视为「清空」，但存的仍是 {}，读取方不必判 null。
        assert_eq!(
            srv.inner.store.get().plugins.get("com.zeta"),
            Some(&json!({}))
        );
    }

    #[tokio::test]
    async fn plugin_config_put_rejects_non_object_config() {
        let (app, _dir, srv) = app_with(Ok("OK".into()), "pw").await;
        let cookie = cookie_for(&app).await;
        for bad in [json!([1, 2]), json!("str"), json!(7), json!(true)] {
            let res = call(
                &app,
                "PUT",
                "/api/plugins/com.zeta/config",
                Some(json!({"config": bad})),
                &cookie,
            )
            .await;
            assert_eq!(
                res.status(),
                StatusCode::BAD_REQUEST,
                "config={bad} 应被拒绝"
            );
            assert_eq!(
                body_json(res).await["error"],
                json!("config must be a JSON object")
            );
        }
        assert!(srv.inner.store.get().plugins.is_empty(), "非法请求不得写入");
    }

    #[tokio::test]
    async fn plugin_config_put_missing_config_key_stores_empty_object() {
        let (app, _dir, srv) = app_with(Ok("OK".into()), "pw").await;
        let cookie = cookie_for(&app).await;
        // 缺 config 字段走 serde default → Value::Null → 归一化成 {}。
        let res = call(
            &app,
            "PUT",
            "/api/plugins/com.zeta/config",
            Some(json!({})),
            &cookie,
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            srv.inner.store.get().plugins.get("com.zeta"),
            Some(&json!({}))
        );
    }

    #[tokio::test]
    async fn plugin_config_put_unknown_plugin_is_404() {
        let (app, _dir, srv) = app_with(Ok("OK".into()), "pw").await;
        let cookie = cookie_for(&app).await;
        let res = call(
            &app,
            "PUT",
            "/api/plugins/com.missing/config",
            Some(json!({"config": {"a": 1}})),
            &cookie,
        )
        .await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        assert_eq!(body_json(res).await, json!({"error": "plugin not found"}));
        assert!(srv.inner.store.get().plugins.is_empty());
    }

    #[tokio::test]
    async fn plugin_control_get_returns_default_control_when_absent() {
        let (app, _dir, _srv) = app_with(Ok("OK".into()), "pw").await;
        let cookie = cookie_for(&app).await;
        let res = call(&app, "GET", "/api/plugins/com.zeta/control", None, &cookie).await;
        assert_eq!(res.status(), StatusCode::OK);
        // PluginControl 里只有 access 不带 skip_serializing_if，
        // 所以未配置时的形状是 {"access":{}}，前端不能假设是 {}。
        assert_eq!(body_json(res).await, json!({"access": {}}));
    }

    #[tokio::test]
    async fn plugin_control_put_stores_and_echoes_body() {
        let (app, _dir, srv) = app_with(Ok("OK".into()), "pw").await;
        let cookie = cookie_for(&app).await;
        let body = json!({"enabled": true, "command_prefix": "!", "disabled_commands": ["cmd.b"]});
        let res = call(
            &app,
            "PUT",
            "/api/plugins/com.zeta/control",
            Some(body.clone()),
            &cookie,
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(body_json(res).await, body, "control PUT 原样回显提交体");
        let saved = srv
            .inner
            .store
            .get()
            .plugin_controls
            .get("com.zeta")
            .unwrap()
            .clone();
        assert_eq!(saved.enabled, Some(true));
        assert_eq!(saved.command_prefix, "!");
        assert_eq!(saved.disabled_commands, vec!["cmd.b".to_string()]);
    }

    #[tokio::test]
    async fn plugin_control_put_rejects_unparseable_control() {
        let (app, _dir, srv) = app_with(Ok("OK".into()), "pw").await;
        let cookie = cookie_for(&app).await;
        let res = call(
            &app,
            "PUT",
            "/api/plugins/com.zeta/control",
            Some(json!({"enabled": "not-a-bool"})),
            &cookie,
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        assert!(body_json(res).await.get("error").is_some());
        assert!(
            !srv.inner
                .store
                .get()
                .plugin_controls
                .contains_key("com.zeta")
        );
    }

    #[tokio::test]
    async fn plugin_switches_put_round_trips_state_view() {
        let (app, _dir, srv) = app_with(Ok("OK".into()), "pw").await;
        let cookie = cookie_for(&app).await;
        let res = call(
            &app,
            "PUT",
            "/api/plugins/com.zeta/switches",
            Some(json!({"enabled": true, "commands": {"cmd.a": false}})),
            &cookie,
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        let v = body_json(res).await;
        assert_eq!(v["ok"], json!(true));
        let st = &v["state"];
        assert_eq!(st["enabled"], json!(true));
        // 响应里的 state 就是重新计算后的视图，前端无需再 GET 一次。
        assert_eq!(st["commands"]["cmd.a"], json!(false));
        assert_eq!(st["commands"]["cmd.b"], json!(true));
        assert!(
            srv.inner
                .store
                .get()
                .plugin_controls
                .contains_key("com.zeta")
        );
    }

    #[tokio::test]
    async fn plugin_switches_put_rejects_unknown_listener_id() {
        let (app, _dir, srv) = app_with(Ok("OK".into()), "pw").await;
        let cookie = cookie_for(&app).await;
        for (field, value) in [
            ("commands", json!({"ghost": true})),
            ("events", json!({"ghost": true})),
            ("crons", json!({"ghost": true})),
        ] {
            let res = call(
                &app,
                "PUT",
                "/api/plugins/com.zeta/switches",
                Some(json!({field: value})),
                &cookie,
            )
            .await;
            assert_eq!(
                res.status(),
                StatusCode::BAD_REQUEST,
                "{field} 的未知 id 必须被拒绝"
            );
            let msg = body_json(res).await["error"].as_str().unwrap().to_string();
            assert!(msg.contains("unknown"), "实际文案：{msg}");
        }
        assert!(
            !srv.inner
                .store
                .get()
                .plugin_controls
                .contains_key("com.zeta"),
            "校验失败不得留下半成品配置"
        );
    }

    #[tokio::test]
    async fn plugin_switches_put_rejects_invalid_env_key() {
        let (app, _dir, srv) = app_with(Ok("OK".into()), "pw").await;
        let cookie = cookie_for(&app).await;
        let res = call(
            &app,
            "PUT",
            "/api/plugins/com.zeta/switches",
            Some(json!({"enabled": true, "env": {"1BAD": "x"}})),
            &cookie,
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        assert!(
            body_json(res).await["error"]
                .as_str()
                .unwrap()
                .contains("invalid env key")
        );
        assert!(
            !srv.inner
                .store
                .get()
                .plugin_controls
                .contains_key("com.zeta")
        );
    }

    #[tokio::test]
    async fn plugin_switches_put_accepts_valid_env_and_persists_it() {
        let (app, _dir, srv) = app_with(Ok("OK".into()), "pw").await;
        let cookie = cookie_for(&app).await;
        let res = call(
            &app,
            "PUT",
            "/api/plugins/com.zeta/switches",
            Some(json!({"env": {"TOKEN": "abc"}})),
            &cookie,
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            srv.inner
                .store
                .get()
                .plugin_controls
                .get("com.zeta")
                .unwrap()
                .env
                .get("TOKEN")
                .map(String::as_str),
            Some("abc")
        );
    }

    #[tokio::test]
    async fn plugin_switches_put_accepts_empty_body() {
        let (app, _dir, _srv) = app_with(Ok("OK".into()), "pw").await;
        let cookie = cookie_for(&app).await;
        // 空对象是合法补丁（什么都不改），必须回 200 而不是 400。
        let res = call(
            &app,
            "PUT",
            "/api/plugins/com.zeta/switches",
            Some(json!({})),
            &cookie,
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(body_json(res).await["ok"], json!(true));
    }

    #[tokio::test]
    async fn plugin_switches_put_rejects_bad_json_shape() {
        let (app, _dir, _srv) = app_with(Ok("OK".into()), "pw").await;
        let cookie = cookie_for(&app).await;
        // 数组无法反序列化成 PluginSwitchPatch。
        let res = call(
            &app,
            "PUT",
            "/api/plugins/com.zeta/switches",
            Some(json!([])),
            &cookie,
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        assert!(body_json(res).await.get("error").is_some());
    }

    #[tokio::test]
    async fn plugin_switches_put_unknown_plugin_is_404() {
        let (app, _dir, _srv) = app_with(Ok("OK".into()), "pw").await;
        let cookie = cookie_for(&app).await;
        let res = call(
            &app,
            "PUT",
            "/api/plugins/com.missing/switches",
            Some(json!({"enabled": true})),
            &cookie,
        )
        .await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn plugin_sub_put_without_second_segment_is_404() {
        let (app, _dir, _srv) = app_with(Ok("OK".into()), "pw").await;
        let cookie = cookie_for(&app).await;
        let res = call(
            &app,
            "PUT",
            "/api/plugins/com.zeta",
            Some(json!({"config": {}})),
            &cookie,
        )
        .await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        assert_eq!(body_json(res).await, json!({"error": "not found"}));
    }

    #[tokio::test]
    async fn plugin_sub_put_unknown_subresource_is_404() {
        let (app, _dir, _srv) = app_with(Ok("OK".into()), "pw").await;
        let cookie = cookie_for(&app).await;
        let res = call(
            &app,
            "PUT",
            "/api/plugins/com.zeta/bogus",
            Some(json!({})),
            &cookie,
        )
        .await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_override_endpoint_applies_rules_and_reports_match() {
        let (app, _dir, _srv) = app_with(Ok("OK".into()), "pw").await;
        let cookie = cookie_for(&app).await;
        let res = call(
            &app,
            "POST",
            "/api/plugins/com.zeta/test-override",
            Some(json!({
                "input": "看看我的cnid是什么",
                "overrides": [{"pattern": "^看看我的(?P<server>cn|jp)id是什么$", "replacement": "${server}id"}],
                "commands": [{"id": "cmd.a", "name": "A", "pattern": "^cnid$"}]
            })),
            &cookie,
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        let v = body_json(res).await;
        assert_eq!(v["result"], json!("cnid"));
        assert_eq!(v["match_info"]["command_id"], json!("cmd.a"));
        assert_eq!(v["match_info"]["command_name"], json!("A"));
        // groups 只来自「命令自身正则」的命名捕获组，
        // override 规则里的 (?P<server>) 不会泄漏到 match_info。
        assert_eq!(v["match_info"]["groups"], json!({}));
    }

    #[tokio::test]
    async fn test_override_endpoint_reports_named_groups_of_matched_command() {
        let (app, _dir, _srv) = app_with(Ok("OK".into()), "pw").await;
        let cookie = cookie_for(&app).await;
        let res = call(
            &app,
            "POST",
            "/api/plugins/com.zeta/test-override",
            Some(json!({
                "input": "看看我的cnid是什么",
                "overrides": [{"pattern": "^看看我的(cn)id是什么$", "replacement": "cnid $1"}],
                "commands": [{"id": "cmd.a", "name": "A", "pattern": "^cnid (?P<server>cn|jp)$"}]
            })),
            &cookie,
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        let v = body_json(res).await;
        assert_eq!(v["result"], json!("cnid cn"));
        // groups 只来自「命令自身正则」的命名捕获组，
        // override 规则里同名 (?P<server>) 不会泄漏进来。
        assert_eq!(v["match_info"]["groups"], json!({"server": "cn"}));
        assert_eq!(v["match_info"]["command_id"], json!("cmd.a"));

        let res2 = call(
            &app,
            "POST",
            "/api/plugins/com.zeta/test-override",
            Some(json!({
                "input": "hello",
                "overrides": [{"pattern": "^hello$", "replacement": "cnid jp"}],
                "commands": [{"id": "cmd.a", "name": "A", "pattern": "^cnid (?P<server>cn|jp)$"}]
            })),
            &cookie,
        )
        .await;
        let v2 = body_json(res2).await;
        assert_eq!(v2["result"], json!("cnid jp"));
        assert_eq!(v2["match_info"]["groups"], json!({"server": "jp"}));
    }

    #[tokio::test]
    async fn test_override_endpoint_reports_null_match_when_unmatched() {
        let (app, _dir, _srv) = app_with(Ok("OK".into()), "pw").await;
        let cookie = cookie_for(&app).await;
        let res = call(
            &app,
            "POST",
            "/api/plugins/com.zeta/test-override",
            Some(json!({"input": "hello"})),
            &cookie,
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        let v = body_json(res).await;
        // 没有规则时原文返回；没有命令时 match_info 明确为 null。
        assert_eq!(v["result"], json!("hello"));
        assert_eq!(v["match_info"], Value::Null);
    }

    #[tokio::test]
    async fn test_override_endpoint_rejects_bad_body_type() {
        let (app, _dir, _srv) = app_with(Ok("OK".into()), "pw").await;
        let cookie = cookie_for(&app).await;
        let res = call(
            &app,
            "POST",
            "/api/plugins/com.zeta/test-override",
            Some(json!("just a string")),
            &cookie,
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        assert!(body_json(res).await.get("error").is_some());
    }

    #[tokio::test]
    async fn plugin_sub_post_unknown_subresource_is_404() {
        let (app, _dir, _srv) = app_with(Ok("OK".into()), "pw").await;
        let cookie = cookie_for(&app).await;
        let res = call(
            &app,
            "POST",
            "/api/plugins/com.zeta/bogus",
            Some(json!({})),
            &cookie,
        )
        .await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        assert_eq!(body_json(res).await, json!({"error": "not found"}));
    }

    #[tokio::test]
    async fn plugin_sub_post_without_second_segment_is_404() {
        let (app, _dir, _srv) = app_with(Ok("OK".into()), "pw").await;
        let cookie = cookie_for(&app).await;
        let res = call(
            &app,
            "POST",
            "/api/plugins/com.zeta",
            Some(json!({})),
            &cookie,
        )
        .await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn plugin_routes_trailing_slash_paths_are_tolerated() {
        // 路由是 /api/plugins/{*rest}，多余斜杠会被 trim_matches 吃掉，
        // 前端写 /api/plugins//com.zeta// 也应该命中同一个插件。
        let (app, _dir, _srv) = app_with(Ok("OK".into()), "pw").await;
        let cookie = cookie_for(&app).await;
        let res = call(&app, "GET", "/api/plugins//com.zeta//config", None, &cookie).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(body_json(res).await["plugin_id"], json!("com.zeta"));
    }

    #[tokio::test]
    async fn plugin_id_is_trimmed_before_lookup() {
        // handle_* 都会先 trim；URL 里带 %20 时行为要保持一致。
        let (app, _dir, _srv) = app_with(Ok("OK".into()), "pw").await;
        let cookie = cookie_for(&app).await;
        let res = call(
            &app,
            "GET",
            "/api/plugins/%20com.zeta%20/config",
            None,
            &cookie,
        )
        .await;
        assert_eq!(
            res.status(),
            StatusCode::OK,
            "带空白的 plugin_id 应被 trim 后命中"
        );
    }
}
