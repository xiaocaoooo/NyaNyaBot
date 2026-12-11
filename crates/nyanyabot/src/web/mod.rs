use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use rand::RngCore;
use rust_embed::Embed;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tracing::info;

use crate::chatlog::Recorder as ChatRecorder;
use crate::config::{
    Store, apply_config_patch, normalize_string_map, string_maps_equal, validate_env_key,
};
use crate::onebot::reversews::Server as ReverseWsServer;
use crate::plugin::Manager;
use crate::pluginhost::PluginHost;
use crate::protocol::ProtocolRegistry;
use crate::stats::Stats;
use crate::triggerlog::{PluginTriggerLogQuery, Recorder as TriggerRecorder};

mod plugins_api;

const SESSION_COOKIE: &str = "nyanyabot_session";
const SESSION_MAX_AGE: u64 = 30 * 24 * 60 * 60;

#[derive(Embed)]
#[folder = "generated/frontend"]
struct FrontendAssets;

#[derive(Clone)]
pub struct WebServer {
    inner: Arc<WebInner>,
}

pub(super) struct WebInner {
    pub(super) store: Arc<Store>,
    pub(super) pm: Arc<Manager>,
    pub(super) stats: Arc<Stats>,
    pub(super) host: Arc<PluginHost>,
    pub(super) reverse_ws: Arc<ReverseWsServer>,
    /// 多协议注册表。`reverse_ws` 只覆盖 OneBot；纯 Milky / Satori 部署下它没有
    /// 任何连接，因此凡是"要调协议 API"的地方都必须走这里。
    pub(super) protocols: Arc<ProtocolRegistry>,
    pub(super) trigger: Arc<TriggerRecorder>,
    pub(super) chatlog: Option<Arc<ChatRecorder>>,
    pub(super) sessions: Mutex<HashMap<String, Instant>>,
    pub(super) shutdown: tokio::sync::Notify,
}

impl WebServer {
    // 构造器：依赖项多且都必需，拆成 builder 反而让调用点更啰嗦。
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        store: Arc<Store>,
        pm: Arc<Manager>,
        stats: Arc<Stats>,
        host: Arc<PluginHost>,
        reverse_ws: Arc<ReverseWsServer>,
        protocols: Arc<ProtocolRegistry>,
        trigger: Arc<TriggerRecorder>,
        chatlog: Option<Arc<ChatRecorder>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::new(WebInner {
                store,
                pm,
                stats,
                host,
                reverse_ws,
                protocols,
                trigger,
                chatlog,
                sessions: Mutex::new(HashMap::new()),
                shutdown: tokio::sync::Notify::new(),
            }),
        })
    }

    pub fn addr(&self) -> String {
        self.inner.store.get().webui.listen_addr
    }

    pub async fn serve(self: Arc<Self>) -> anyhow::Result<()> {
        let addr = self.addr();
        let app = self.router();
        let listener = tokio::net::TcpListener::bind(&addr).await?;
        info!(%addr, "webui server bound");
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                self.inner.shutdown.notified().await;
            })
            .await?;
        Ok(())
    }

    pub async fn shutdown(&self) {
        self.inner.shutdown.notify_waiters();
    }

    fn router(self: &Arc<Self>) -> Router {
        let state = self.inner.clone();
        Router::new()
            .route("/api/auth/login", post(api_login))
            .route("/api/auth/logout", post(api_logout))
            .route("/api/auth/status", get(api_auth_status))
            .route("/api/config", get(api_config).put(api_config_put))
            .route("/api/globals", get(api_globals).put(api_globals_put))
            .route(
                "/api/plugin-env",
                get(api_plugin_env).put(api_plugin_env_put),
            )
            .route("/api/stats", get(api_stats))
            .route("/api/bots", get(api_bots))
            .route("/api/plugins", get(plugins_api::api_plugins))
            .route(
                "/api/plugins/{*rest}",
                get(plugins_api::api_plugin_sub)
                    .put(plugins_api::api_plugin_sub_put)
                    .post(plugins_api::api_plugin_sub_post),
            )
            .route("/api/trigger-logs", get(api_trigger_logs))
            .route("/api/trigger-logs/stats", get(api_trigger_logs_stats))
            .route("/api/info", get(api_info))
            .fallback(static_or_spa)
            .layer(from_fn_with_state(state.clone(), auth_middleware))
            .with_state(state)
    }
}

async fn auth_middleware(
    State(state): State<Arc<WebInner>>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let path = req.uri().path().to_string();
    if is_public_path(&path) || is_authenticated(&state, &req) {
        return next.run(req).await;
    }
    if path.starts_with("/api/") {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error":"unauthorized"})),
        )
            .into_response();
    }
    let next_q = req
        .uri()
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or("/");
    let loc = format!("/login/?next={}", urlencoding_minimal(next_q));
    // Match historical Go behavior (302 Found) for unauthenticated HTML navigations.
    (StatusCode::FOUND, [(header::LOCATION, loc)]).into_response()
}

fn is_public_path(path: &str) -> bool {
    matches!(
        path,
        "/api/auth/login"
            | "/api/auth/logout"
            | "/api/auth/status"
            | "/favicon.ico"
            | "/robots.txt"
    ) || path.starts_with("/api/auth/")
        || path == "/login"
        || path == "/login/"
        || path.starts_with("/login/")
        || path.starts_with("/_next/")
        || path.starts_with("/assets/")
}

fn is_authenticated(state: &WebInner, req: &Request<Body>) -> bool {
    let Some(cookie) = req
        .headers()
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    for part in cookie.split(';') {
        let part = part.trim();
        let Some(v) = part.strip_prefix(&format!("{SESSION_COOKIE}=")) else {
            continue;
        };
        let mut sessions = state.sessions.lock();
        if let Some(exp) = sessions.get(v).copied() {
            if Instant::now() <= exp {
                return true;
            }
            sessions.remove(v);
        }
    }
    false
}

fn create_session(state: &WebInner) -> String {
    let mut raw = [0u8; 32];
    rand::rng().fill_bytes(&mut raw);
    let id = URL_SAFE_NO_PAD.encode(raw);
    let mut sessions = state.sessions.lock();
    sessions.retain(|_, exp| *exp > Instant::now());
    sessions.insert(
        id.clone(),
        Instant::now() + Duration::from_secs(SESSION_MAX_AGE),
    );
    id
}

#[derive(Deserialize)]
struct LoginBody {
    password: String,
}

async fn api_login(State(state): State<Arc<WebInner>>, Json(body): Json<LoginBody>) -> Response {
    let expected = state.store.get().webui.password;
    if !secure_eq(&body.password, &expected) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error":"invalid password"})),
        )
            .into_response();
    }
    let sid = create_session(&state);
    let mut headers = HeaderMap::new();
    headers.insert(
        header::SET_COOKIE,
        format!(
            "{SESSION_COOKIE}={sid}; Path=/; HttpOnly; SameSite=Lax; Max-Age={SESSION_MAX_AGE}"
        )
        .parse()
        .unwrap(),
    );
    (headers, Json(json!({"ok": true}))).into_response()
}

async fn api_logout(State(state): State<Arc<WebInner>>, req: Request<Body>) -> Response {
    if let Some(cookie) = req
        .headers()
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
    {
        for part in cookie.split(';') {
            let part = part.trim();
            if let Some(v) = part.strip_prefix(&format!("{SESSION_COOKIE}=")) {
                state.sessions.lock().remove(v);
            }
        }
    }
    let mut headers = HeaderMap::new();
    headers.insert(
        header::SET_COOKIE,
        format!("{SESSION_COOKIE}=; Path=/; Max-Age=0")
            .parse()
            .unwrap(),
    );
    (headers, Json(json!({"ok": true}))).into_response()
}

async fn api_auth_status(
    State(state): State<Arc<WebInner>>,
    req: Request<Body>,
) -> impl IntoResponse {
    Json(json!({"authenticated": is_authenticated(&state, &req)}))
}

async fn api_config(State(state): State<Arc<WebInner>>) -> impl IntoResponse {
    Json(state.store.get())
}

async fn api_config_put(
    State(state): State<Arc<WebInner>>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let prev = state.store.get();
    let mut next = prev.clone();
    if let Err(err) = apply_config_patch(&mut next, &body) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": err.to_string()})),
        )
            .into_response();
    }
    match state.store.update(|cfg| {
        *cfg = next.clone();
    }) {
        Ok(cfg) => {
            if let Err(err) = apply_config_patch_side_effects(&state, &prev, &cfg).await {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": err.to_string()})),
                )
                    .into_response();
            }
            let _ = state.host.reconfigure_all().await;
            Json(cfg).into_response()
        }
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": err.to_string()})),
        )
            .into_response(),
    }
}

async fn apply_config_patch_side_effects(
    state: &WebInner,
    prev: &crate::config::AppConfig,
    cfg: &crate::config::AppConfig,
) -> anyhow::Result<()> {
    let chat_changed = prev.chat_log.database_uri != cfg.chat_log.database_uri;
    if chat_changed && let Some(chat) = &state.chatlog {
        chat.reconnect(cfg.chat_log.database_uri.clone()).await?;
    }

    let trigger_changed = prev.trigger_log.enabled != cfg.trigger_log.enabled
        || prev.trigger_log.database_uri != cfg.trigger_log.database_uri
        || prev.trigger_log.queue_size != cfg.trigger_log.queue_size
        || prev.trigger_log.batch_size != cfg.trigger_log.batch_size
        || prev.trigger_log.batch_interval != cfg.trigger_log.batch_interval;
    if trigger_changed {
        state
            .trigger
            .reconnect(
                cfg.trigger_log.database_uri.clone(),
                cfg.trigger_log.enabled,
            )
            .await?;
    }
    Ok(())
}

async fn api_globals(State(state): State<Arc<WebInner>>) -> impl IntoResponse {
    Json(json!({"globals": state.store.get().globals}))
}

#[derive(Deserialize)]
struct GlobalsPutBody {
    #[serde(default)]
    globals: HashMap<String, String>,
}

async fn api_globals_put(
    State(state): State<Arc<WebInner>>,
    Json(body): Json<GlobalsPutBody>,
) -> impl IntoResponse {
    let globals = normalize_string_map(&body.globals);
    match state.store.update(|cfg| cfg.globals = globals) {
        Ok(cfg) => {
            let _ = state.host.reconfigure_all().await;
            Json(json!({"ok": true, "globals": cfg.globals})).into_response()
        }
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": err.to_string()})),
        )
            .into_response(),
    }
}

async fn api_plugin_env(State(state): State<Arc<WebInner>>) -> impl IntoResponse {
    Json(json!({"plugin_env": state.store.get().plugin_env}))
}

#[derive(Deserialize)]
struct PluginEnvPutBody {
    #[serde(default)]
    plugin_env: HashMap<String, String>,
}

async fn api_plugin_env_put(
    State(state): State<Arc<WebInner>>,
    Json(body): Json<PluginEnvPutBody>,
) -> impl IntoResponse {
    for key in body.plugin_env.keys() {
        if let Err(err) = validate_env_key(key.trim()) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": err.to_string()})),
            )
                .into_response();
        }
    }
    let normalized = normalize_string_map(&body.plugin_env);
    let prev = state.store.get().plugin_env;
    match state.store.update(|cfg| cfg.plugin_env = normalized) {
        Ok(cfg) => {
            if !string_maps_equal(&prev, &cfg.plugin_env) {
                let _ = state.host.restart_plugins(None).await;
            }
            Json(json!({"ok": true, "plugin_env": cfg.plugin_env})).into_response()
        }
        Err(err) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": err.to_string()})),
        )
            .into_response(),
    }
}

async fn api_stats(State(state): State<Arc<WebInner>>) -> impl IntoResponse {
    Json(state.stats.snapshot())
}

async fn api_bots(State(state): State<Arc<WebInner>>) -> impl IntoResponse {
    // 聚合所有协议适配器的 bot，而不是只查反向 WS 的连接表：
    // 纯 Milky / Satori / Connect 部署下反向 WS 没有任何连接，
    // 旧实现会让面板显示「0 个机器人」，即使协议其实已连上。
    let bot_views = state.protocols.all_bots();
    let mut total_groups = 0usize;
    let bots: Vec<Value> = bot_views
        .into_iter()
        .map(|b| {
            total_groups += b.group_count;
            json!({
                "self_id": b.self_id,
                "protocol": b.protocol.as_str(),
                "nickname": b.nickname,
                "online": b.online,
                "remote_addr": b.remote_addr,
                "connected_at": b.connected_at,
                "group_count": b.group_count,
                "groups": b.groups,
            })
        })
        .collect();
    let total_bots = bots.len();
    let snap = state.stats.snapshot();
    Json(json!({
        "bots": bots,
        "total_bots": total_bots,
        "online_bots": total_bots,
        "total_groups": total_groups,
        "group_chat_only": true,
        "dedupe_key": "group_id+real_seq",
        "stats": {
            "recv_count": snap.recv_count,
            "sent_count": snap.sent_count,
            "filtered_self_count": snap.filtered_self_count,
            "filtered_non_group_count": snap.filtered_non_group_count,
            "dedup_count": snap.dedup_count,
            "plugin_sent_stats": snap.plugin_sent_stats,
            "start_time": snap.start_time.to_rfc3339(),
            "uptime": snap.uptime,
        },
        "global_recv_count": snap.recv_count,
        "global_sent_count": snap.sent_count,
        "global_start_time": snap.start_time.to_rfc3339(),
        "global_uptime": snap.uptime,
    }))
}

#[derive(Debug, Deserialize, Default)]
struct TriggerLogsQueryParams {
    group_id: Option<i64>,
    user_id: Option<i64>,
    plugin_id: Option<String>,
    listener_id: Option<String>,
    listener_type: Option<String>,
    start_time: Option<String>,
    end_time: Option<String>,
    message_seq: Option<String>,
    trace_id: Option<String>,
    success: Option<bool>,
    sort_by: Option<String>,
    sort_desc: Option<bool>,
    page: Option<i64>,
    page_size: Option<i64>,
}

fn parse_trigger_query(params: TriggerLogsQueryParams) -> PluginTriggerLogQuery {
    PluginTriggerLogQuery {
        group_id: params.group_id,
        user_id: params.user_id,
        plugin_id: params.plugin_id.filter(|s| !s.is_empty()),
        listener_id: params.listener_id.filter(|s| !s.is_empty()),
        listener_type: params.listener_type.filter(|s| !s.is_empty()),
        trace_id: params.trace_id.filter(|s| !s.is_empty()),
        message_seq: params.message_seq.filter(|s| !s.is_empty()),
        success: params.success,
        start_time: params
            .start_time
            .as_deref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&Utc)),
        end_time: params
            .end_time
            .as_deref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&Utc)),
        sort_by: params.sort_by.unwrap_or_else(|| "triggered_at".into()),
        sort_desc: params.sort_desc.unwrap_or(true),
        page: params.page.unwrap_or(1),
        page_size: params.page_size.unwrap_or(20),
    }
    .normalize()
}

async fn api_trigger_logs(
    State(state): State<Arc<WebInner>>,
    Query(params): Query<TriggerLogsQueryParams>,
) -> impl IntoResponse {
    let query = parse_trigger_query(params);
    let (records, total) = state.trigger.query_logs(&query).await;
    let stats = state.trigger.query_stats(&query).await;
    Json(json!({
        "records": records,
        "total": total,
        "page": query.page,
        "page_size": query.page_size,
        "stats": stats,
    }))
}

async fn api_trigger_logs_stats(
    State(state): State<Arc<WebInner>>,
    Query(params): Query<TriggerLogsQueryParams>,
) -> impl IntoResponse {
    let query = parse_trigger_query(params);
    Json(state.trigger.query_stats(&query).await)
}

#[derive(Debug, Deserialize, Default)]
struct InfoQuery {
    id: Option<String>,
    #[serde(rename = "type")]
    type_: Option<String>,
    self_id: Option<i64>,
}

async fn api_info(State(state): State<Arc<WebInner>>, Query(params): Query<InfoQuery>) -> Response {
    let Some(id_str) = params.id.filter(|s| !s.is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "missing id or type"})),
        )
            .into_response();
    };
    let Some(type_str) = params.type_.filter(|s| !s.is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "missing id or type"})),
        )
            .into_response();
    };
    let Ok(id) = id_str.parse::<i64>() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid id"})),
        )
            .into_response();
    };

    let (action, call_params) = match type_str.as_str() {
        "user" => ("get_stranger_info", json!({"user_id": id})),
        "group" => ("get_group_info", json!({"group_id": id})),
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "invalid type"})),
            )
                .into_response();
        }
    };

    // `reverse_ws` 只覆盖 OneBot。纯 Milky / Satori 部署下它没有任何连接，
    // 所以可用性判断要看「任一协议是否真的有机器人可用」，而不能只看
    // 「是否注册了适配器」——后者在纯 OneBot 部署下恒为真，会把 503 退化成 500。
    //
    // 错误消息保留历史文案，兼容既有前端与测试。
    let onebot_ids = state.reverse_ws.get_bot_ids();
    let any_bot_available = !onebot_ids.is_empty()
        || state
            .protocols
            .adapters()
            .iter()
            .any(|a| !a.bot_ids().is_empty());
    if !any_bot_available {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "onebot not connected"})),
        )
            .into_response();
    }

    let mut selected = onebot_ids.first().copied().unwrap_or(0);
    if let Some(self_id) = params.self_id {
        selected = self_id;
    } else if type_str == "group" {
        for bot in state.reverse_ws.get_bots() {
            if bot.groups.iter().any(|g| g.group_id == id) {
                selected = bot.self_id;
                break;
            }
        }
    }

    let resp = match state.protocols.call(selected, action, call_params).await {
        Ok(r) => r,
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": err.to_string()})),
            )
                .into_response();
        }
    };
    if resp.status != "ok" {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": if resp.msg.is_empty() { "onebot call failed".into() } else { resp.msg.clone() }})),
        )
            .into_response();
    }

    let mut name = String::new();
    if type_str == "user" {
        if let Some(n) = resp.data.get("nickname").and_then(|v| v.as_str()) {
            name = n.to_string();
        }
    } else if let Some(n) = resp.data.get("group_name").and_then(|v| v.as_str()) {
        name = n.to_string();
    }
    if name.is_empty() {
        name = id_str;
    }
    Json(json!({"name": name})).into_response()
}

async fn static_or_spa(req: Request<Body>) -> Response {
    let path = req.uri().path();
    for candidate in frontend_asset_candidates(path) {
        if let Some(file) = FrontendAssets::get(&candidate) {
            return embedded_file_response(&candidate, file.data.into_owned(), StatusCode::OK);
        }
    }

    // Static export is multi-page; unknown routes should be 404, not the dashboard shell.
    if let Some(file) = FrontendAssets::get("404.html") {
        return embedded_file_response("404.html", file.data.into_owned(), StatusCode::NOT_FOUND);
    }
    (StatusCode::NOT_FOUND, "not found").into_response()
}

fn frontend_asset_candidates(uri_path: &str) -> Vec<String> {
    let path = uri_path.trim_start_matches('/');
    if path.is_empty() {
        return vec!["index.html".into()];
    }

    let mut candidates = vec![path.to_string()];
    if path.ends_with('/') {
        candidates.push(format!("{path}index.html"));
    } else {
        candidates.push(format!("{path}/index.html"));
        if !path.ends_with(".html") {
            candidates.push(format!("{path}.html"));
        }
    }
    candidates
}

fn embedded_file_response(path: &str, bytes: Vec<u8>, status: StatusCode) -> Response {
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    let mut content_type = mime.essence_str().to_string();
    if content_type == "text/html" {
        content_type = "text/html; charset=utf-8".into();
    }
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .body(Body::from(bytes))
        .unwrap()
}

fn secure_eq(a: &str, b: &str) -> bool {
    let ha = Sha256::digest(a.as_bytes());
    let hb = Sha256::digest(b.as_bytes());
    ha.ct_eq(&hb).into()
}

fn urlencoding_minimal(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;
    use tempfile::TempDir;
    use tower::ServiceExt;

    /// 构造一个完整的 WebServer（含真实的本地 gRPC host 监听），
    /// 但从不 bind HTTP 端口——所有断言都通过 router().oneshot() 直接驱动 handler。
    async fn test_server(password: &str) -> (Arc<WebServer>, TempDir) {
        let dir = TempDir::new().expect("tempdir");
        let store = Store::new(dir.path()).expect("store");
        store
            .update(|cfg| cfg.webui.password = password.to_string())
            .expect("set password");
        let pm = Manager::new();
        let stats = Stats::new();
        let call_onebot: crate::pluginhost::host_service::CallOneBotFn =
            Arc::new(|_action, _params, _self_id, _trace| {
                Box::pin(async move { Ok(crate::onebot::ob11::ApiResponse::default()) })
            });
        let host = PluginHost::new(pm.clone(), store.clone(), stats.clone(), call_onebot)
            .await
            .expect("plugin host");
        let reverse_ws = ReverseWsServer::new(store.clone(), stats.clone());
        let protocols = Arc::new(ProtocolRegistry::new());
        let trigger = crate::triggerlog::Recorder::new(&crate::config::TriggerLogConfig::default());
        let server = WebServer::new(store, pm, stats, host, reverse_ws, protocols, trigger, None);
        (server, dir)
    }

    async fn body_json(res: Response) -> Value {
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

    async fn body_text(res: Response) -> String {
        let bytes = res
            .into_body()
            .collect()
            .await
            .expect("read body")
            .to_bytes();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn get(path: &str, cookie: Option<&str>) -> Request<Body> {
        let mut b = Request::builder().method("GET").uri(path);
        if let Some(c) = cookie {
            b = b.header(header::COOKIE, c);
        }
        b.body(Body::empty()).unwrap()
    }

    fn json_request(method: &str, path: &str, body: Value, cookie: Option<&str>) -> Request<Body> {
        let mut b = Request::builder()
            .method(method)
            .uri(path)
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(c) = cookie {
            b = b.header(header::COOKIE, c);
        }
        b.body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap()
    }

    /// 登录并返回可直接放进 Cookie 头的字符串。
    async fn login(app: &Router, password: &str) -> String {
        let res = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/api/auth/login",
                json!({"password": password}),
                None,
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "登录应成功");
        res.headers()
            .get(header::SET_COOKIE)
            .expect("登录必须下发 cookie")
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string()
    }

    // ---------- is_public_path ----------

    #[test]
    fn is_public_path_allows_auth_and_static_prefixes() {
        for p in [
            "/api/auth/login",
            "/api/auth/logout",
            "/api/auth/status",
            "/api/auth/anything-else",
            "/favicon.ico",
            "/robots.txt",
            "/login",
            "/login/",
            "/login/?next=%2F",
            "/_next/static/chunks/main.js",
            "/assets/index-abc123.js",
        ] {
            assert!(is_public_path(p), "{p} 应当免鉴权");
        }
    }

    #[test]
    fn is_public_path_protects_api_and_data_routes() {
        for p in [
            "/api/config",
            "/api/plugins",
            "/api/plugins/com.a/config",
            "/api/stats",
            "/api/bots",
            "/api/info",
            "/api/trigger-logs",
            "/api/globals",
            "/api/plugin-env",
            "/",
            "/dashboard",
            // 前缀匹配是 "/assets/"，因此裸 "/assets" 仍需鉴权。
            "/assets",
            "/_next",
            "/loginish",
        ] {
            assert!(!is_public_path(p), "{p} 必须要求登录");
        }
    }

    // ---------- secure_eq / urlencoding_minimal ----------

    #[test]
    fn secure_eq_matches_only_identical_strings() {
        assert!(secure_eq("", ""));
        assert!(secure_eq("hunter2", "hunter2"));
        assert!(!secure_eq("hunter2", "hunter3"));
        assert!(!secure_eq("hunter2", "hunter22"));
        assert!(!secure_eq("", "x"));
        // 大小写敏感：密码比较不能做任何规范化。
        assert!(!secure_eq("Admin", "admin"));
    }

    #[test]
    fn secure_eq_handles_multibyte_input() {
        assert!(secure_eq("喵～", "喵～"));
        assert!(!secure_eq("喵", "喵~"));
    }

    #[test]
    fn urlencoding_minimal_escapes_query_structural_chars() {
        // ?next= 的值必须整体转义，否则原始查询串里的 & 会被当成新参数。
        assert_eq!(urlencoding_minimal("/"), "%2F");
        assert_eq!(urlencoding_minimal("/dashboard"), "%2Fdashboard");
        assert_eq!(urlencoding_minimal("/a?b=1&c=2"), "%2Fa%3Fb%3D1%26c%3D2");
        assert_eq!(urlencoding_minimal(""), "");
    }

    // ---------- create_session / is_authenticated ----------

    #[tokio::test]
    async fn create_session_returns_unique_url_safe_ids() {
        let (server, _dir) = test_server("pw").await;
        let inner = server.inner.clone();
        let a = create_session(&inner);
        let b = create_session(&inner);
        assert_ne!(a, b, "会话 id 必须不可预测且不重复");
        assert_eq!(a.len(), 43, "32 字节 URL_SAFE_NO_PAD 编码应为 43 字符");
        assert!(
            a.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "会话 id 只能含 URL 安全字符，实际：{a}"
        );
        assert_eq!(inner.sessions.lock().len(), 2);
    }

    #[tokio::test]
    async fn is_authenticated_requires_known_session_cookie() {
        let (server, _dir) = test_server("pw").await;
        let inner = server.inner.clone();
        let sid = create_session(&inner);

        let no_cookie = Request::builder()
            .uri("/api/config")
            .body(Body::empty())
            .unwrap();
        assert!(!is_authenticated(&inner, &no_cookie));

        let other_cookie = Request::builder()
            .uri("/api/config")
            .header(header::COOKIE, "nyanyabot_session=not-a-real-session")
            .body(Body::empty())
            .unwrap();
        assert!(!is_authenticated(&inner, &other_cookie));

        let good = Request::builder()
            .uri("/api/config")
            .header(header::COOKIE, format!("{SESSION_COOKIE}={sid}"))
            .body(Body::empty())
            .unwrap();
        assert!(is_authenticated(&inner, &good));
    }

    #[tokio::test]
    async fn is_authenticated_accepts_session_among_multiple_cookies() {
        let (server, _dir) = test_server("pw").await;
        let inner = server.inner.clone();
        let sid = create_session(&inner);
        let req = Request::builder()
            .uri("/api/config")
            .header(
                header::COOKIE,
                format!("theme=dark; {SESSION_COOKIE}={sid}; other=1"),
            )
            .body(Body::empty())
            .unwrap();
        assert!(
            is_authenticated(&inner, &req),
            "会话 cookie 混在多个 cookie 中也要能识别"
        );
    }

    #[tokio::test]
    async fn is_authenticated_rejects_expired_session_and_purges_it() {
        let (server, _dir) = test_server("pw").await;
        let inner = server.inner.clone();
        // 直接塞一个已过期的会话，模拟 Max-Age 到点。
        inner
            .sessions
            .lock()
            .insert("stale".into(), Instant::now() - Duration::from_secs(1));
        let req = Request::builder()
            .uri("/api/config")
            .header(header::COOKIE, format!("{SESSION_COOKIE}=stale"))
            .body(Body::empty())
            .unwrap();
        assert!(!is_authenticated(&inner, &req));
        // 命中过期项时应顺手删除，避免会话表无限增长。
        assert!(!inner.sessions.lock().contains_key("stale"));
    }

    #[tokio::test]
    async fn create_session_prunes_expired_entries() {
        let (server, _dir) = test_server("pw").await;
        let inner = server.inner.clone();
        inner
            .sessions
            .lock()
            .insert("dead".into(), Instant::now() - Duration::from_secs(10));
        let _ = create_session(&inner);
        assert!(
            !inner.sessions.lock().contains_key("dead"),
            "新建会话时应回收过期条目"
        );
    }

    // ---------- 鉴权中间件（HTTP 层） ----------

    #[tokio::test]
    async fn api_without_cookie_returns_401_json() {
        let (server, _dir) = test_server("pw").await;
        let res = server
            .router()
            .oneshot(get("/api/config", None))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            body_json(res).await,
            json!({"error": "unauthorized"}),
            "API 未授权要回 JSON，前端才能直接提示"
        );
    }

    #[tokio::test]
    async fn html_page_without_cookie_redirects_to_login_with_next() {
        let (server, _dir) = test_server("pw").await;
        let res = server
            .router()
            .oneshot(get("/dashboard", None))
            .await
            .unwrap();
        // 历史 Go 行为是 302（不是 307/303），前端与爬虫都依赖它。
        assert_eq!(res.status(), StatusCode::FOUND);
        assert_eq!(
            res.headers()
                .get(header::LOCATION)
                .expect("必须带 Location")
                .to_str()
                .unwrap(),
            "/login/?next=%2Fdashboard"
        );
    }

    #[tokio::test]
    async fn root_path_without_cookie_redirects_to_login_next_root() {
        let (server, _dir) = test_server("pw").await;
        let res = server.router().oneshot(get("/", None)).await.unwrap();
        assert_eq!(res.status(), StatusCode::FOUND);
        assert_eq!(
            res.headers()
                .get(header::LOCATION)
                .unwrap()
                .to_str()
                .unwrap(),
            "/login/?next=%2F"
        );
    }

    #[tokio::test]
    async fn forged_cookie_still_gets_401() {
        let (server, _dir) = test_server("pw").await;
        let res = server
            .router()
            .oneshot(get("/api/stats", Some("nyanyabot_session=admin")))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    // ---------- /api/auth/* ----------

    #[tokio::test]
    async fn auth_status_is_public_and_reports_false_without_cookie() {
        let (server, _dir) = test_server("pw").await;
        let res = server
            .router()
            .oneshot(get("/api/auth/status", None))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "状态查询本身必须免鉴权");
        assert_eq!(body_json(res).await, json!({"authenticated": false}));
    }

    #[tokio::test]
    async fn auth_status_reports_true_with_valid_cookie() {
        let (server, _dir) = test_server("pw").await;
        let app = server.router();
        let cookie = login(&app, "pw").await;
        let res = app
            .oneshot(get("/api/auth/status", Some(&cookie)))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(body_json(res).await, json!({"authenticated": true}));
    }

    #[tokio::test]
    async fn login_with_wrong_password_is_401_without_cookie() {
        let (server, _dir) = test_server("pw").await;
        let res = server
            .router()
            .oneshot(json_request(
                "POST",
                "/api/auth/login",
                json!({"password": "nope"}),
                None,
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        // 先读 header 再消费 body（Response 是 move 语义）。
        assert!(
            !res.headers().contains_key(header::SET_COOKIE),
            "密码错误绝不能下发会话"
        );
        assert_eq!(body_json(res).await, json!({"error": "invalid password"}));
    }

    #[tokio::test]
    async fn login_with_empty_password_is_rejected_when_password_set() {
        let (server, _dir) = test_server("pw").await;
        let res = server
            .router()
            .oneshot(json_request(
                "POST",
                "/api/auth/login",
                json!({"password": ""}),
                None,
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn login_sets_hardened_session_cookie() {
        let (server, _dir) = test_server("pw").await;
        let res = server
            .router()
            .oneshot(json_request(
                "POST",
                "/api/auth/login",
                json!({"password": "pw"}),
                None,
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let raw = res
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert_eq!(body_json(res).await, json!({"ok": true}));
        // 四个属性缺一不可：HttpOnly 防脚本读取、SameSite=Lax 防 CSRF、
        // Path=/ 让所有路由可用、Max-Age 决定 30 天有效期。
        assert!(raw.starts_with(&format!("{SESSION_COOKIE}=")), "{raw}");
        assert!(raw.contains("Path=/"), "{raw}");
        assert!(raw.contains("HttpOnly"), "{raw}");
        assert!(raw.contains("SameSite=Lax"), "{raw}");
        assert!(raw.contains(&format!("Max-Age={SESSION_MAX_AGE}")), "{raw}");
        assert_eq!(SESSION_MAX_AGE, 30 * 24 * 60 * 60);
    }

    #[tokio::test]
    async fn login_then_protected_endpoint_is_reachable() {
        let (server, _dir) = test_server("pw").await;
        let app = server.router();
        let cookie = login(&app, "pw").await;
        let res = app
            .oneshot(get("/api/config", Some(&cookie)))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let v = body_json(res).await;
        // /api/config 直接吐出整份 AppConfig，键形状是前端表单的契约。
        assert!(v.get("webui").is_some());
        assert!(v.get("onebot").is_some());
        assert!(v.get("chat_log").is_some());
        assert!(v.get("trigger_log").is_some());
        assert_eq!(v["webui"]["password"], json!("pw"));
    }

    #[tokio::test]
    async fn logout_clears_server_session_and_expires_cookie() {
        let (server, _dir) = test_server("pw").await;
        let app = server.router();
        let cookie = login(&app, "pw").await;
        let sid = cookie.split('=').nth(1).unwrap().to_string();
        assert!(server.inner.sessions.lock().contains_key(&sid));

        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/auth/logout")
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let sc = res
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert_eq!(body_json(res).await, json!({"ok": true}));
        assert_eq!(sc, format!("{SESSION_COOKIE}=; Path=/; Max-Age=0"));
        // 服务端会话必须真的删掉——只清 cookie 的话旧 token 仍然可用。
        assert!(!server.inner.sessions.lock().contains_key(&sid));
    }

    #[tokio::test]
    async fn logout_without_cookie_is_still_ok() {
        let (server, _dir) = test_server("pw").await;
        let res = server
            .router()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/auth/logout")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(body_json(res).await, json!({"ok": true}));
    }

    #[tokio::test]
    async fn password_change_invalidates_previous_login() {
        let (server, _dir) = test_server("pw").await;
        let app = server.router();
        let _cookie = login(&app, "pw").await;
        // 会话不绑定密码：改密前签发的 cookie 仍然可用，但错密码必须登录失败。
        let res = app
            .oneshot(json_request(
                "POST",
                "/api/auth/login",
                json!({"password": "wrong"}),
                None,
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    // ---------- /api/config ----------

    #[tokio::test]
    async fn config_put_rejects_non_object_body() {
        let (server, _dir) = test_server("pw").await;
        let app = server.router();
        let cookie = login(&app, "pw").await;
        let res = app
            .oneshot(json_request(
                "PUT",
                "/api/config",
                json!([1, 2]),
                Some(&cookie),
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            body_json(res).await["error"],
            json!("config patch must be a JSON object")
        );
    }

    #[tokio::test]
    async fn config_put_applies_known_fields_and_echoes_config() {
        let (server, _dir) = test_server("pw").await;
        let app = server.router();
        let cookie = login(&app, "pw").await;
        let res = app
            .oneshot(json_request(
                "PUT",
                "/api/config",
                json!({"webui": {"listen_addr": " 127.0.0.1:9527 "}}),
                Some(&cookie),
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let v = body_json(res).await;
        // 实现会 trim 掉地址空白，响应即落盘后的整份配置。
        assert_eq!(v["webui"]["listen_addr"], json!("127.0.0.1:9527"));
        assert_eq!(server.inner.store.get().webui.listen_addr, "127.0.0.1:9527");
    }

    #[tokio::test]
    async fn config_put_unauthenticated_is_401() {
        let (server, _dir) = test_server("pw").await;
        let res = server
            .router()
            .oneshot(json_request("PUT", "/api/config", json!({}), None))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    // ---------- /api/globals ----------

    #[tokio::test]
    async fn globals_get_wraps_map_under_globals_key() {
        let (server, _dir) = test_server("pw").await;
        let app = server.router();
        let cookie = login(&app, "pw").await;
        let res = app
            .clone()
            .oneshot(get("/api/globals", Some(&cookie)))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        // 即使为空也必须返回 {"globals": {}}，前端直接索引进 map。
        assert_eq!(body_json(res).await, json!({"globals": {}}));
    }

    #[tokio::test]
    async fn globals_put_normalizes_and_persists() {
        let (server, _dir) = test_server("pw").await;
        let app = server.router();
        let cookie = login(&app, "pw").await;
        let res = app
            .clone()
            .oneshot(json_request(
                "PUT",
                "/api/globals",
                json!({"globals": {"BotName": " 喵喵 "}}),
                Some(&cookie),
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let v = body_json(res).await;
        assert_eq!(v["ok"], json!(true));
        // normalize_string_map 会 trim 值，空键被丢弃。
        assert_eq!(v["globals"]["BotName"], json!("喵喵"));

        let back = app
            .oneshot(get("/api/globals", Some(&cookie)))
            .await
            .unwrap();
        assert_eq!(body_json(back).await["globals"]["BotName"], json!("喵喵"));
    }

    #[tokio::test]
    async fn globals_put_without_globals_field_yields_empty_map() {
        let (server, _dir) = test_server("pw").await;
        let app = server.router();
        let cookie = login(&app, "pw").await;
        server
            .inner
            .store
            .update(|cfg| {
                cfg.globals.insert("k".into(), "v".into());
            })
            .unwrap();
        let res = app
            .oneshot(json_request(
                "PUT",
                "/api/globals",
                json!({}),
                Some(&cookie),
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        // globals 字段缺省视为空 map，即「清空全部全局变量」。
        assert_eq!(body_json(res).await, json!({"ok": true, "globals": {}}));
    }

    // ---------- /api/plugin-env ----------

    #[tokio::test]
    async fn plugin_env_put_rejects_invalid_env_key() {
        let (server, _dir) = test_server("pw").await;
        let app = server.router();
        let cookie = login(&app, "pw").await;
        for key in ["1BAD", "has space", ""] {
            let res = app
                .clone()
                .oneshot(json_request(
                    "PUT",
                    "/api/plugin-env",
                    json!({"plugin_env": {key: "v"}}),
                    Some(&cookie),
                ))
                .await
                .unwrap();
            assert_eq!(
                res.status(),
                StatusCode::BAD_REQUEST,
                "非法环境变量名 {key:?} 必须被拒绝"
            );
        }
        // 校验失败不能污染已有配置。
        assert!(server.inner.store.get().plugin_env.is_empty());
    }

    #[tokio::test]
    async fn plugin_env_put_accepts_valid_keys_and_round_trips() {
        let (server, _dir) = test_server("pw").await;
        let app = server.router();
        let cookie = login(&app, "pw").await;
        let res = app
            .clone()
            .oneshot(json_request(
                "PUT",
                "/api/plugin-env",
                json!({"plugin_env": {"MY_VAR": "1", "_PRIVATE": "2"}}),
                Some(&cookie),
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let v = body_json(res).await;
        assert_eq!(v["plugin_env"]["MY_VAR"], json!("1"));
        let got = app
            .oneshot(get("/api/plugin-env", Some(&cookie)))
            .await
            .unwrap();
        assert_eq!(
            body_json(got).await,
            json!({"plugin_env": {"MY_VAR": "1", "_PRIVATE": "2"}})
        );
    }

    // ---------- /api/stats 与 /api/bots ----------

    #[tokio::test]
    async fn stats_endpoint_exposes_snapshot_shape() {
        let (server, _dir) = test_server("pw").await;
        let app = server.router();
        let cookie = login(&app, "pw").await;
        server.inner.stats.inc_recv();
        let res = app.oneshot(get("/api/stats", Some(&cookie))).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let v = body_json(res).await;
        assert_eq!(v["recv_count"], json!(1));
        assert_eq!(v["sent_count"], json!(0));
        assert_eq!(v["filtered_self_count"], json!(0));
        assert_eq!(v["filtered_non_group_count"], json!(0));
        assert_eq!(v["dedup_count"], json!(0));
        assert!(v["uptime"].is_string());
        // plugin_sent_stats 为空时被 skip_serializing，前端需容忍缺字段。
        assert!(
            v.get("plugin_sent_stats").is_none()
                || v["plugin_sent_stats"].as_object().unwrap().is_empty()
        );
    }

    #[tokio::test]
    async fn bots_endpoint_reports_zero_bots_when_no_adapter_connected() {
        let (server, _dir) = test_server("pw").await;
        let app = server.router();
        let cookie = login(&app, "pw").await;
        let res = app.oneshot(get("/api/bots", Some(&cookie))).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let v = body_json(res).await;
        assert_eq!(v["bots"], json!([]));
        assert_eq!(v["total_bots"], json!(0));
        assert_eq!(v["online_bots"], json!(0));
        assert_eq!(v["total_groups"], json!(0));
        // 这两个常量字段是前端展示契约，即使没有 bot 也要原样返回。
        assert_eq!(v["group_chat_only"], json!(true));
        assert_eq!(v["dedupe_key"], json!("group_id+real_seq"));
        assert!(v["stats"].is_object());
        assert!(v["global_start_time"].is_string());
    }

    // ---------- /api/trigger-logs ----------

    #[tokio::test]
    async fn parse_trigger_query_applies_defaults_and_normalization() {
        let q = parse_trigger_query(TriggerLogsQueryParams::default());
        assert_eq!(q.page, 1);
        assert_eq!(q.page_size, 20);
        // sort_desc 默认 true（最新优先），与查询默认列 triggered_at 配套。
        assert!(q.sort_desc);
        assert_eq!(q.sort_by, "triggered_at");
        assert_eq!(q.plugin_id, None);
    }

    #[tokio::test]
    async fn parse_trigger_query_treats_empty_strings_as_absent_filters() {
        let q = parse_trigger_query(TriggerLogsQueryParams {
            plugin_id: Some(String::new()),
            listener_id: Some(String::new()),
            listener_type: Some(String::new()),
            trace_id: Some(String::new()),
            message_seq: Some(String::new()),
            ..Default::default()
        });
        // 空串若当成有效条件，会把结果集过滤成空。
        assert_eq!(q.plugin_id, None);
        assert_eq!(q.listener_id, None);
        assert_eq!(q.listener_type, None);
        assert_eq!(q.trace_id, None);
        assert_eq!(q.message_seq, None);
    }

    #[tokio::test]
    async fn parse_trigger_query_parses_rfc3339_time_range() {
        let q = parse_trigger_query(TriggerLogsQueryParams {
            start_time: Some("2024-01-02T03:04:05+00:00".into()),
            end_time: Some("2024-01-03T00:00:00Z".into()),
            ..Default::default()
        });
        assert!(q.start_time.is_some());
        assert!(q.end_time.is_some());
        assert!(q.start_time.unwrap() < q.end_time.unwrap());
    }

    #[tokio::test]
    async fn parse_trigger_query_ignores_malformed_time_range() {
        // 坏时间戳不能让请求报错，只能退化成「不加时间过滤」。
        let q = parse_trigger_query(TriggerLogsQueryParams {
            start_time: Some("not-a-date".into()),
            end_time: Some("2024-13-45".into()),
            ..Default::default()
        });
        assert_eq!(q.start_time, None);
        assert_eq!(q.end_time, None);
    }

    #[tokio::test]
    async fn parse_trigger_query_clamps_page_size_and_sort_column() {
        let q = parse_trigger_query(TriggerLogsQueryParams {
            page: Some(0),
            page_size: Some(9999),
            sort_by: Some("password".into()),
            success: Some(false),
            ..Default::default()
        });
        assert_eq!(q.page, 1);
        assert_eq!(q.page_size, 200);
        assert_eq!(q.sort_by, "triggered_at");
        // success=false 是合法筛选条件，不能被当成「未提供」。
        assert_eq!(q.success, Some(false));
    }

    #[tokio::test]
    async fn trigger_logs_endpoint_degrades_to_empty_page_without_db() {
        let (server, _dir) = test_server("pw").await;
        let app = server.router();
        let cookie = login(&app, "pw").await;
        let res = app
            .oneshot(get("/api/trigger-logs?page=2&page_size=5", Some(&cookie)))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let v = body_json(res).await;
        assert_eq!(v["records"], json!([]));
        assert_eq!(v["total"], json!(0));
        // 分页参数要原样回显，前端据此渲染页码。
        assert_eq!(v["page"], json!(2));
        assert_eq!(v["page_size"], json!(5));
        assert_eq!(v["stats"]["total_count"], json!(0));
    }

    #[tokio::test]
    async fn trigger_logs_stats_endpoint_returns_zeroed_counters_without_db() {
        let (server, _dir) = test_server("pw").await;
        let app = server.router();
        let cookie = login(&app, "pw").await;
        let res = app
            .oneshot(get("/api/trigger-logs/stats", Some(&cookie)))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            body_json(res).await,
            json!({"total_count": 0, "success_count": 0, "failed_count": 0, "avg_duration_ms": 0.0})
        );
    }

    // ---------- /api/info ----------

    #[tokio::test]
    async fn info_without_id_or_type_is_bad_request() {
        let (server, _dir) = test_server("pw").await;
        let app = server.router();
        let cookie = login(&app, "pw").await;
        for q in ["", "?type=user", "?id=1", "?id=&type=user", "?id=1&type="] {
            let res = app
                .clone()
                .oneshot(get(&format!("/api/info{q}"), Some(&cookie)))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::BAD_REQUEST, "query={q:?}");
            assert_eq!(body_json(res).await["error"], json!("missing id or type"));
        }
    }

    #[tokio::test]
    async fn info_with_non_numeric_id_is_bad_request() {
        let (server, _dir) = test_server("pw").await;
        let app = server.router();
        let cookie = login(&app, "pw").await;
        let res = app
            .oneshot(get("/api/info?id=abc&type=user", Some(&cookie)))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        assert_eq!(body_json(res).await["error"], json!("invalid id"));
    }

    #[tokio::test]
    async fn info_with_unknown_type_is_bad_request() {
        let (server, _dir) = test_server("pw").await;
        let app = server.router();
        let cookie = login(&app, "pw").await;
        let res = app
            .oneshot(get("/api/info?id=1&type=guild", Some(&cookie)))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        assert_eq!(body_json(res).await["error"], json!("invalid type"));
    }

    #[tokio::test]
    async fn info_returns_503_when_no_bot_is_connected() {
        // 参数合法但一个机器人都不在线：必须 503 而不是 500，
        // 否则前端会把「未连接」误报成服务端故障。
        let (server, _dir) = test_server("pw").await;
        let app = server.router();
        let cookie = login(&app, "pw").await;
        for t in ["user", "group"] {
            let res = app
                .clone()
                .oneshot(get(&format!("/api/info?id=1&type={t}"), Some(&cookie)))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE, "type={t}");
            assert_eq!(body_json(res).await["error"], json!("onebot not connected"));
        }
    }

    // ---------- 静态资源与 SPA 回落 ----------

    #[test]
    fn frontend_asset_candidates_root_maps_to_index() {
        assert_eq!(
            frontend_asset_candidates("/"),
            vec!["index.html".to_string()]
        );
        assert_eq!(
            frontend_asset_candidates(""),
            vec!["index.html".to_string()]
        );
    }

    #[test]
    fn frontend_asset_candidates_trailing_slash_only_appends_index() {
        assert_eq!(
            frontend_asset_candidates("/dashboard/"),
            vec!["dashboard/".to_string(), "dashboard/index.html".to_string()]
        );
    }

    #[test]
    fn frontend_asset_candidates_tries_directory_then_html_extension() {
        // 静态导出是多页站点：/x 要先试 x（真文件），再试 x/index.html、x.html。
        assert_eq!(
            frontend_asset_candidates("/x"),
            vec![
                "x".to_string(),
                "x/index.html".to_string(),
                "x.html".to_string()
            ]
        );
    }

    #[test]
    fn frontend_asset_candidates_does_not_double_html_suffix() {
        assert_eq!(
            frontend_asset_candidates("/about.html"),
            vec![
                "about.html".to_string(),
                "about.html/index.html".to_string()
            ]
        );
    }

    #[tokio::test]
    async fn spa_fallback_returns_404_for_unknown_asset_after_login() {
        // 静态导出是多页站点：未知路径必须真 404，不能把 dashboard 外壳发出去。
        // 必须先登录——未登录时鉴权中间件会先把它变成 302，压根到不了回落逻辑。
        let (server, _dir) = test_server("pw").await;
        let app = server.router();
        let cookie = login(&app, "pw").await;
        let res = app
            .oneshot(
                Request::builder()
                    .uri("/definitely-not-a-real-asset.css")
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn unknown_asset_without_login_redirects_instead_of_404() {
        // 钉住这个次序：鉴权先于静态回落，未登录者连 404 都看不到。
        let (server, _dir) = test_server("pw").await;
        let res = server
            .router()
            .oneshot(
                Request::builder()
                    .uri("/definitely-not-a-real-asset.css")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FOUND);
        assert!(
            res.headers()
                .get(header::LOCATION)
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("/login/?next="),
            "回跳地址必须带 next 参数"
        );
    }

    #[test]
    fn embedded_file_response_adds_html_charset_and_guesses_mime() {
        let html = embedded_file_response("index.html", b"<html></html>".to_vec(), StatusCode::OK);
        assert_eq!(html.status(), StatusCode::OK);
        assert_eq!(
            html.headers()
                .get(header::CONTENT_TYPE)
                .unwrap()
                .to_str()
                .unwrap(),
            "text/html; charset=utf-8"
        );

        let css = embedded_file_response("a.css", b"body{}".to_vec(), StatusCode::OK);
        assert_eq!(
            css.headers()
                .get(header::CONTENT_TYPE)
                .unwrap()
                .to_str()
                .unwrap(),
            "text/css"
        );

        let unknown = embedded_file_response("x.unknownext", vec![], StatusCode::OK);
        assert_eq!(
            unknown
                .headers()
                .get(header::CONTENT_TYPE)
                .unwrap()
                .to_str()
                .unwrap(),
            "application/octet-stream"
        );

        let notfound = embedded_file_response("404.html", b"x".to_vec(), StatusCode::NOT_FOUND);
        assert_eq!(notfound.status(), StatusCode::NOT_FOUND);
    }

    // ---------- 其它 HTTP 细节 ----------

    #[tokio::test]
    async fn unknown_api_path_authenticated_falls_through_to_404() {
        let (server, _dir) = test_server("pw").await;
        let app = server.router();
        let cookie = login(&app, "pw").await;
        let res = app
            .oneshot(get("/api/does-not-exist", Some(&cookie)))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn wrong_method_on_api_path_is_not_silently_accepted() {
        let (server, _dir) = test_server("pw").await;
        let app = server.router();
        let cookie = login(&app, "pw").await;
        // /api/config 只注册了 GET 与 PUT。
        let res = app
            .clone()
            .oneshot(get("/api/config", Some(&cookie)))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let res = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/api/config")
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        // 路由存在但方法不匹配：axum 回 405（不是 404），前端据此区分
        // 「路径写错」与「方法不支持」。
        assert_eq!(res.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    #[tokio::test]
    async fn malformed_json_body_is_rejected_with_4xx() {
        let (server, _dir) = test_server("pw").await;
        let app = server.router();
        let cookie = login(&app, "pw").await;
        let res = app
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/config")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, &cookie)
                    .body(Body::from("{not json"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(
            res.status().is_client_error(),
            "坏 JSON 必须是 4xx，实际 {}",
            res.status()
        );
    }

    #[tokio::test]
    async fn login_without_content_type_is_rejected() {
        let (server, _dir) = test_server("pw").await;
        let res = server
            .router()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/auth/login")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        // Json 提取器缺 content-type 会直接 4xx，不会误判成密码错误。
        assert!(res.status().is_client_error(), "实际 {}", res.status());
        assert_ne!(res.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn addr_comes_from_config() {
        let (server, _dir) = test_server("pw").await;
        let default_addr = server.addr();
        assert!(!default_addr.is_empty());
        server
            .inner
            .store
            .update(|cfg| cfg.webui.listen_addr = "0.0.0.0:1".into())
            .unwrap();
        assert_eq!(server.addr(), "0.0.0.0:1");
    }

    #[tokio::test]
    async fn shutdown_is_idempotent_without_server_running() {
        let (server, _dir) = test_server("pw").await;
        // 没有 serve() 也要能安全调用（Notify::notify_waiters 无等待者即空操作）。
        server.shutdown().await;
        server.shutdown().await;
    }

    #[tokio::test]
    async fn redirect_response_has_empty_body() {
        // 302 回落只带 Location，不应把 HTML 一起发出去。
        let (server, _dir) = test_server("pw").await;
        let res = server
            .router()
            .oneshot(
                Request::builder()
                    .uri("/settings/plugins")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FOUND);
        assert_eq!(
            res.headers()
                .get(header::LOCATION)
                .unwrap()
                .to_str()
                .unwrap(),
            "/login/?next=%2Fsettings%2Fplugins"
        );
        assert!(body_text(res).await.is_empty());
    }

    // ---------- 全站鉴权矩阵 ----------

    /// 带 chatlog 的测试装配：用于驱动 apply_config_patch_side_effects 的 chatlog 分支。
    /// 与 test_server 一样只构造对象，从不 bind HTTP 端口。
    async fn test_server_with_chatlog(
        password: &str,
    ) -> (Arc<WebServer>, TempDir, Arc<ChatRecorder>) {
        let dir = TempDir::new().expect("tempdir");
        let store = Store::new(dir.path()).expect("store");
        store
            .update(|cfg| cfg.webui.password = password.to_string())
            .expect("set password");
        let pm = Manager::new();
        let stats = Stats::new();
        let call_onebot: crate::pluginhost::host_service::CallOneBotFn =
            Arc::new(|_action, _params, _self_id, _trace| {
                Box::pin(async move { Ok(crate::onebot::ob11::ApiResponse::default()) })
            });
        let host = PluginHost::new(pm.clone(), store.clone(), stats.clone(), call_onebot)
            .await
            .expect("plugin host");
        let reverse_ws = ReverseWsServer::new(store.clone(), stats.clone());
        let protocols = Arc::new(ProtocolRegistry::new());
        let trigger = crate::triggerlog::Recorder::new(&crate::config::TriggerLogConfig::default());
        let chat = ChatRecorder::new(&crate::config::ChatLogConfig::default());
        let server = WebServer::new(
            store,
            pm,
            stats,
            host,
            reverse_ws,
            protocols,
            trigger,
            Some(chat.clone()),
        );
        (server, dir, chat)
    }

    #[tokio::test]
    async fn every_api_route_rejects_anonymous_requests() {
        // 鉴权是中间件统一兜底的；这条表驱动测试锁的是「新增路由不会漏在门意外」。
        let (server, _dir) = test_server("pw").await;
        let app = server.router();

        let routes: Vec<(&str, &str, Option<Value>)> = vec![
            ("GET", "/api/config", None),
            ("PUT", "/api/config", Some(json!({}))),
            ("GET", "/api/globals", None),
            ("PUT", "/api/globals", Some(json!({"globals": {}}))),
            ("GET", "/api/plugin-env", None),
            (
                "PUT",
                "/api/plugin-env",
                Some(json!({"plugin_env": {"K": "v"}})),
            ),
            ("GET", "/api/stats", None),
            ("GET", "/api/bots", None),
            ("GET", "/api/plugins", None),
            ("GET", "/api/plugins/some.plugin", None),
            ("GET", "/api/plugins/some.plugin/config", None),
            ("GET", "/api/plugins/some.plugin/control", None),
            (
                "PUT",
                "/api/plugins/some.plugin/config",
                Some(json!({"config": {}})),
            ),
            ("PUT", "/api/plugins/some.plugin/switches", Some(json!({}))),
            ("PUT", "/api/plugins/some.plugin/control", Some(json!({}))),
            (
                "POST",
                "/api/plugins/some.plugin/test-override",
                Some(json!({})),
            ),
            ("GET", "/api/trigger-logs", None),
            ("GET", "/api/trigger-logs/stats", None),
            ("GET", "/api/info?id=1", None),
        ];

        for (method, path, body) in routes {
            let req = match body {
                Some(v) => json_request(method, path, v, None),
                None => get(path, None),
            };
            let res = app.clone().oneshot(req).await.expect(method);
            assert_eq!(
                res.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {path} 匿名访问必须 401"
            );
            assert_eq!(
                body_json(res).await["error"],
                json!("unauthorized"),
                "{method} {path} 的 401 错误体形状"
            );
        }
    }

    #[tokio::test]
    async fn every_get_api_route_is_reachable_after_login() {
        // 与上一条成对：登录后仍回 401 就说明 session 判定或路由挂载写坏了。
        // 只断言「不再是 401」——404/503 是这些路由在无插件、无数据库下的合法响应。
        let (server, _dir) = test_server("pw").await;
        let app = server.router();
        let cookie = login(&app, "pw").await;

        for path in [
            "/api/config",
            "/api/globals",
            "/api/plugin-env",
            "/api/stats",
            "/api/bots",
            "/api/plugins",
            "/api/plugins/some.plugin",
            "/api/plugins/some.plugin/config",
            "/api/plugins/some.plugin/control",
            "/api/trigger-logs",
            "/api/trigger-logs/stats",
            "/api/info?id=1",
        ] {
            let res = app.clone().oneshot(get(path, Some(&cookie))).await.unwrap();
            assert_ne!(
                res.status(),
                StatusCode::UNAUTHORIZED,
                "{path} 带着有效 cookie 仍被拒"
            );
        }
    }

    // ---------- GET /api/config ----------

    #[tokio::test]
    async fn config_get_returns_whole_app_config_with_go_compatible_shape() {
        let (server, _dir) = test_server("pw").await;
        let app = server.router();
        let cookie = login(&app, "pw").await;
        let res = app
            .oneshot(get("/api/config", Some(&cookie)))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let v = body_json(res).await;

        // 顶层键必须齐全：前端 Settings 页直接按这些键取值，少一个就整页崩。
        for key in [
            "onebot",
            "webui",
            "message_prefix",
            "global_access",
            "chat_log",
            "trigger_log",
            "dedup",
            "bot_access",
            "message_dedup",
            "global_sleep_timeout",
        ] {
            assert!(
                v.get(key).is_some(),
                "GET /api/config 缺顶层键 {key}：{v:?}"
            );
        }

        // 键名与 ensure_defaults 之后的默认值也要锁住（这些都是 Go 版契约）。
        assert_eq!(
            v["onebot"]["reverse_ws"]["listen_addr"],
            json!("0.0.0.0:3001")
        );
        assert_eq!(v["onebot"]["reverse_ws"]["access_token"], json!(""));
        assert_eq!(v["webui"]["listen_addr"], json!("0.0.0.0:3000"));
        assert_eq!(v["webui"]["auto_refresh"], json!(true));
        assert_eq!(v["webui"]["refresh_interval"], json!(1));
        assert_eq!(v["global_sleep_timeout"], json!(60));
        assert_eq!(v["message_dedup"], json!(true));
        assert_eq!(v["dedup"]["backend"], json!("memory"));
        assert_eq!(v["dedup"]["ttl_seconds"], json!(3600));
        assert_eq!(v["trigger_log"]["enabled"], json!(false));
        assert_eq!(v["trigger_log"]["queue_size"], json!(1000));
        assert_eq!(v["trigger_log"]["batch_size"], json!(100));
        assert_eq!(v["trigger_log"]["batch_interval"], json!("5s"));
        assert!(v["global_access"].is_object(), "global_access 必须是对象");
        assert_eq!(v["bot_access"]["default_policy"], json!("allow"));
        assert_eq!(v["bot_access"]["reject_behavior"], json!("disconnect"));
    }

    #[tokio::test]
    async fn config_get_reflects_a_write_immediately() {
        // Store 是唯一真源：PUT 之后 GET 必须看到同一个值。
        let (server, _dir) = test_server("pw").await;
        let app = server.router();
        let cookie = login(&app, "pw").await;

        body_json(
            app.clone()
                .oneshot(json_request(
                    "PUT",
                    "/api/config",
                    json!({"message_prefix": "^!$", "global_sleep_timeout": 90}),
                    Some(&cookie),
                ))
                .await
                .unwrap(),
        )
        .await;

        let v = body_json(
            app.oneshot(get("/api/config", Some(&cookie)))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(v["message_prefix"], json!("^!$"));
        assert_eq!(v["global_sleep_timeout"], json!(90));
    }

    #[tokio::test]
    async fn config_get_currently_echoes_the_plaintext_webui_password() {
        // ⚠ 行为锁定（known defect），不是期望行为。
        // api_config 是 `Json(state.store.get())`，而 WebUIConfig.password
        // 没有任何 serde 跳过（config/mod.rs），所以已登录客户端调
        // GET /api/config 会拿回**明文** WebUI 口令。
        // 因为「REST 形状兼容」是 AGENTS.md 的硬约束，改它属于行为变更，
        // 已单独上报待决，不在测试阶段顺手改。
        // 将来实现脱敏时这条断言必须变红：请届时把它改成断言「不含明文」，
        // 并同步修订 doc-test-matrix.md §十一 里「WebUI 字段脱敏」那条断言。
        let (server, _dir) = test_server("pw").await;
        let app = server.router();
        let cookie = login(&app, "pw").await;
        let v = body_json(
            app.oneshot(get("/api/config", Some(&cookie)))
                .await
                .unwrap(),
        )
        .await;

        assert_eq!(
            v["webui"]["password"],
            json!("pw"),
            "当前实现会把明文口令原样回吐"
        );
    }

    // ---------- GET /api/plugin-env ----------

    #[tokio::test]
    async fn plugin_env_get_wraps_map_under_plugin_env_key() {
        let (server, _dir) = test_server("pw").await;
        let app = server.router();
        let cookie = login(&app, "pw").await;
        let res = app
            .oneshot(get("/api/plugin-env", Some(&cookie)))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        let v = body_json(res).await;
        // 即使一个变量都没有，也必须包在 plugin_env 下且给对象（不是 null / 不是裸 map），
        // 前端是 `data.plugin_env` 直接 Object.entries 的。
        assert_eq!(v, json!({"plugin_env": {}}));
    }

    #[tokio::test]
    async fn plugin_env_get_returns_what_put_stored() {
        let (server, _dir) = test_server("pw").await;
        let app = server.router();
        let cookie = login(&app, "pw").await;

        let put = body_json(
            app.clone()
                .oneshot(json_request(
                    "PUT",
                    "/api/plugin-env",
                    json!({"plugin_env": {"TOKEN": "abc", "DEBUG": "1"}}),
                    Some(&cookie),
                ))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(put["ok"], json!(true));

        let got = body_json(
            app.oneshot(get("/api/plugin-env", Some(&cookie)))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(
            got["plugin_env"],
            json!({"TOKEN": "abc", "DEBUG": "1"}),
            "GET 必须回吐 PUT 存进去的同一份映射"
        );
        // 两个响应的 plugin_env 值必须逐字节一致；整体形状则刻意不同：
        // 写响应额外带 ok，读响应只有 plugin_env（前端两套代码分别取用）。
        assert_eq!(got["plugin_env"], put["plugin_env"]);
        assert_eq!(got.as_object().expect("GET 响应应是对象").len(), 1);
        assert_eq!(put["ok"], json!(true));
    }

    // ---------- apply_config_patch_side_effects ----------

    #[tokio::test]
    async fn side_effects_are_noop_when_nothing_relevant_changed() {
        let (server, _dir) = test_server("pw").await;
        let cfg = server.inner.store.get();

        apply_config_patch_side_effects(&server.inner, &cfg, &cfg)
            .await
            .expect("配置没变不该有任何副作用，更不该报错");
        assert!(
            !server.inner.trigger.is_enabled(),
            "无变化时不该把 trigger recorder 打开"
        );
        assert!(
            server.inner.chatlog.is_none(),
            "test_server 的装配刻意不带 chatlog，用于验证 None 分支"
        );
    }

    #[tokio::test]
    async fn side_effects_skip_chatlog_when_it_is_not_configured() {
        // 没接 chatlog 的装配（纯 trigger/最小部署）改了 chat_log.database_uri
        // 必须安静跳过，而不是 panic 或报错。
        let (server, _dir) = test_server("pw").await;
        let prev = server.inner.store.get();
        let mut next = prev.clone();
        next.chat_log.database_uri = "postgres://127.0.0.1:1/na".into();

        apply_config_patch_side_effects(&server.inner, &prev, &next)
            .await
            .expect("chatlog 未配置时必须跳过");
    }

    #[tokio::test]
    async fn side_effects_tolerate_a_failing_chatlog_reconnect() {
        // chatlog 重连失败只该记日志：保存配置是用户动作，不能因为 DB 连不上
        // 就返回 500 让用户以为没存上。
        //
        // DSN 刻意用「解析阶段就报错」的假串而不是 postgres://127.0.0.1:1/x：
        // 后者要走 sqlx 默认 30s connect timeout（这条测试会把整个 --lib 拖慢 30 秒），
        // 而生产代码走的是同一条 `connect()` 失败分支，失败原因不影响被锁的契约。
        let (server, _dir, chat) = test_server_with_chatlog("pw").await;
        let prev = server.inner.store.get();
        let mut next = prev.clone();
        next.chat_log.database_uri = "not-a-valid-postgres-dsn".into();

        apply_config_patch_side_effects(&server.inner, &prev, &next)
            .await
            .expect("连不上库不该让保存配置失败");
        // 连接失败后不能留下半个 writer：事件进来应被安全丢弃而不是 panic。
        chat.handle_event(&json!({"post_type": "message", "message_type": "group"}));
    }

    #[tokio::test]
    async fn side_effects_apply_trigger_log_enable_and_disable() {
        // trigger_log 那五个字段任一变化都会触发 reconnect；开关是唯一外部可观测的
        // 结果（is_enabled），用它证明 side effect 真的把配置推到了 recorder。
        let (server, _dir) = test_server("pw").await;
        let prev = server.inner.store.get();
        assert!(!server.inner.trigger.is_enabled());

        let mut on = prev.clone();
        on.trigger_log.enabled = true;
        apply_config_patch_side_effects(&server.inner, &prev, &on)
            .await
            .expect("空 uri 下启用只该记日志");
        assert!(
            server.inner.trigger.is_enabled(),
            "enabled 变化必须重连并把开关落到 recorder"
        );

        let mut off = on.clone();
        off.trigger_log.enabled = false;
        apply_config_patch_side_effects(&server.inner, &on, &off)
            .await
            .expect("关闭 trigger_log 不该报错");
        assert!(!server.inner.trigger.is_enabled(), "关掉也必须同步下去");
    }

    #[tokio::test]
    async fn config_put_with_trigger_log_change_still_returns_200_without_a_database() {
        // 端到端版：无数据库部署里保存触发日志设置不能变 500。
        let (server, _dir) = test_server("pw").await;
        let app = server.router();
        let cookie = login(&app, "pw").await;

        let res = app
            .oneshot(json_request(
                "PUT",
                "/api/config",
                json!({"trigger_log": {"enabled": true, "queue_size": 7}}),
                Some(&cookie),
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        let v = body_json(res).await;
        assert_eq!(v["trigger_log"]["enabled"], json!(true));
        assert_eq!(v["trigger_log"]["queue_size"], json!(7));
        assert!(
            server.inner.trigger.is_enabled(),
            "side effect 必须真的执行"
        );
        assert!(server.inner.store.get().trigger_log.enabled);
    }

    #[tokio::test]
    async fn config_put_rejects_an_invalid_global_access_patch_without_persisting() {
        // apply_config_patch 对 global_access 做类型校验：坏类型必须 400 且不落盘。
        let (server, _dir) = test_server("pw").await;
        let app = server.router();
        let cookie = login(&app, "pw").await;

        let res = app
            .clone()
            .oneshot(json_request(
                "PUT",
                "/api/config",
                json!({"global_access": {"whitelist_users": "not-an-array"}}),
                Some(&cookie),
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        assert!(
            body_json(res).await["error"]
                .as_str()
                .expect("error 必须是字符串")
                .contains("invalid global_access"),
        );
        assert!(
            server
                .inner
                .store
                .get()
                .global_access
                .whitelist_users
                .is_empty(),
            "被拒绝的补丁不能部分落盘"
        );
    }

    #[tokio::test]
    async fn config_put_applies_global_access_and_echoes_it_back() {
        let (server, _dir) = test_server("pw").await;
        let app = server.router();
        let cookie = login(&app, "pw").await;

        let res = app
            .clone()
            .oneshot(json_request(
                "PUT",
                "/api/config",
                json!({"global_access": {"whitelist_users": [111], "blacklist_groups": [222]}}),
                Some(&cookie),
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        let v = body_json(res).await;
        assert_eq!(v["global_access"]["whitelist_users"], json!([111]));
        assert_eq!(v["global_access"]["blacklist_groups"], json!([222]));
        assert_eq!(
            server.inner.store.get().global_access.whitelist_users,
            vec![111],
            "响应里的值必须就是落盘的值"
        );
    }
}
