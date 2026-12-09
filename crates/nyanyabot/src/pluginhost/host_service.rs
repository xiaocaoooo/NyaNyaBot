use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use async_trait::async_trait;
use nyanyabot_proto::StructuredError;
use nyanyabot_proto::pb::host_service_server::HostService;
use nyanyabot_proto::pb::{
    CallDependencyRequest, CallDependencyResponse, CallOneBotRequest, CallOneBotResponse,
    GetStatsRequest, GetStatsResponse, ReportCommandProgressRequest, ReportCommandProgressResponse,
};
use serde_json::Value;
use std::sync::RwLock;
use tokio::sync::Mutex;
use tonic::{Request, Response, Status};

use crate::config::Store;
use crate::onebot::ob11::ApiResponse;
use crate::plugin::Manager;
use crate::stats::Stats;

pub type CallOneBotFn = Arc<
    dyn Fn(
            String,
            Value,
            i64,
            String,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<ApiResponse, anyhow::Error>> + Send>,
        > + Send
        + Sync,
>;

pub type EnsureAwakeFn = Arc<
    dyn Fn(
            String,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>>
        + Send
        + Sync,
>;

#[derive(Clone)]
pub struct SharedHostState {
    pub plugin_manager: Arc<Manager>,
    pub stats: Arc<Stats>,
    pub store: Arc<Store>,
    pub tokens: Arc<RwLock<HashMap<String, String>>>, // token -> plugin_id
    pub call_onebot: CallOneBotFn,
    pub plugin_sent: Arc<RwLock<HashMap<String, AtomicI64>>>,
    pub ensure_awake: Arc<RwLock<Option<EnsureAwakeFn>>>,
    pub command_reactions: crate::reaction::CommandReactionTracker,
}

impl SharedHostState {
    pub fn bind_token(&self, plugin_id: &str, token: &str) {
        self.tokens
            .write()
            .unwrap()
            .insert(token.to_string(), plugin_id.to_string());
    }

    pub fn unbind_token(&self, token: &str) {
        self.tokens.write().unwrap().remove(token);
    }

    pub fn plugin_id_for_token(&self, token: &str) -> Option<String> {
        self.tokens.read().unwrap().get(token).cloned()
    }

    pub fn inc_plugin_sent(&self, plugin_id: &str) {
        let mut map = self.plugin_sent.write().unwrap();
        map.entry(plugin_id.to_string())
            .or_insert_with(|| AtomicI64::new(0))
            .fetch_add(1, Ordering::Relaxed);
    }
}

pub struct HostServiceImpl {
    pub state: SharedHostState,
}

#[async_trait]
impl HostService for HostServiceImpl {
    async fn call_one_bot(
        &self,
        request: Request<CallOneBotRequest>,
    ) -> Result<Response<CallOneBotResponse>, Status> {
        let token = nyanyabot_proto::extract_token(&request)
            .ok_or_else(|| Status::unauthenticated("missing plugin token"))?;
        let caller = self
            .state
            .plugin_id_for_token(&token)
            .ok_or_else(|| Status::unauthenticated("unknown plugin token"))?;

        let args = request.into_inner();
        let params: Value = if args.params_json.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&args.params_json)
                .map_err(|e| Status::invalid_argument(e.to_string()))?
        };
        let fut = (self.state.call_onebot)(
            args.action.clone(),
            params,
            args.self_id,
            args.trace_id.clone(),
        );
        let resp = fut.await.map_err(|e| Status::internal(e.to_string()))?;
        // Go hostAPI.CallOneBot: only IncPluginSent when traceID is non-empty.
        // Global sent_count is owned by reversews (IncSent on write / successful send_*).
        if !args.trace_id.trim().is_empty() {
            self.state.inc_plugin_sent(&caller);
            self.state.stats.inc_plugin_sent_only(&caller);
        }
        let response_json =
            serde_json::to_vec(&resp).map_err(|e| Status::internal(e.to_string()))?;
        Ok(Response::new(CallOneBotResponse { response_json }))
    }

    async fn call_dependency(
        &self,
        request: Request<CallDependencyRequest>,
    ) -> Result<Response<CallDependencyResponse>, Status> {
        let token = nyanyabot_proto::extract_token(&request)
            .ok_or_else(|| Status::unauthenticated("missing plugin token"))?;
        let caller = self
            .state
            .plugin_id_for_token(&token)
            .ok_or_else(|| Status::unauthenticated("unknown plugin token"))?;
        let args = request.into_inner();
        let cfg = self.state.store.get();
        if !cfg.is_plugin_enabled(&caller) {
            return Ok(Response::new(CallDependencyResponse {
                result_json: Vec::new(),
                error: Some(
                    StructuredError::forbidden(format!("plugin {caller:?} is disabled")).to_pb(),
                ),
            }));
        }
        if !cfg.is_plugin_enabled(&args.target_plugin_id) {
            return Ok(Response::new(CallDependencyResponse {
                result_json: Vec::new(),
                error: Some(
                    StructuredError::forbidden(format!(
                        "plugin {:?} is disabled",
                        args.target_plugin_id
                    ))
                    .to_pb(),
                ),
            }));
        }

        // Validate dependency declaration.
        let Some((_, caller_desc)) = self.state.plugin_manager.get(&caller).await else {
            return Ok(Response::new(CallDependencyResponse {
                result_json: Vec::new(),
                error: Some(
                    StructuredError::not_found(format!("caller plugin not found: {caller}"))
                        .to_pb(),
                ),
            }));
        };
        if !caller_desc
            .dependencies
            .iter()
            .any(|d| d == &args.target_plugin_id)
        {
            return Ok(Response::new(CallDependencyResponse {
                result_json: Vec::new(),
                error: Some(
                    StructuredError::forbidden(format!(
                        "plugin {caller} does not declare dependency on {}",
                        args.target_plugin_id
                    ))
                    .to_pb(),
                ),
            }));
        }

        let Some((_, target_desc)) = self.state.plugin_manager.get(&args.target_plugin_id).await
        else {
            return Ok(Response::new(CallDependencyResponse {
                result_json: Vec::new(),
                error: Some(
                    StructuredError::not_found(format!(
                        "target plugin not found: {}",
                        args.target_plugin_id
                    ))
                    .to_pb(),
                ),
            }));
        };
        if !target_desc.exports.iter().any(|e| e.name == args.method) {
            return Ok(Response::new(CallDependencyResponse {
                result_json: Vec::new(),
                error: Some(
                    StructuredError::not_found(format!("method not exported: {}", args.method))
                        .to_pb(),
                ),
            }));
        }

        let params: Value = if args.params_json.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&args.params_json)
                .map_err(|e| Status::invalid_argument(e.to_string()))?
        };

        // Wake target if it was idle-stopped (true sleep). Process restart replaces Manager entry.
        let wake = self.state.ensure_awake.read().unwrap().clone();
        if let Some(wake) = wake
            && let Err(err) = wake(args.target_plugin_id.clone()).await
        {
            return Ok(Response::new(CallDependencyResponse {
                result_json: Vec::new(),
                error: Some(
                    StructuredError::internal(format!(
                        "failed to wake dependency {}: {err}",
                        args.target_plugin_id
                    ))
                    .to_pb(),
                ),
            }));
        }

        let Some((target, _)) = self.state.plugin_manager.get(&args.target_plugin_id).await else {
            return Ok(Response::new(CallDependencyResponse {
                result_json: Vec::new(),
                error: Some(
                    StructuredError::not_found(format!(
                        "dependency plugin not found after wake: {}",
                        args.target_plugin_id
                    ))
                    .to_pb(),
                ),
            }));
        };

        match target.invoke(&args.method, params, &caller).await {
            Ok(result) => {
                let result_json =
                    serde_json::to_vec(&result).map_err(|e| Status::internal(e.to_string()))?;
                Ok(Response::new(CallDependencyResponse {
                    result_json,
                    error: None,
                }))
            }
            Err(err) => Ok(Response::new(CallDependencyResponse {
                result_json: Vec::new(),
                error: Some(err.to_pb()),
            })),
        }
    }

    async fn get_stats(
        &self,
        request: Request<GetStatsRequest>,
    ) -> Result<Response<GetStatsResponse>, Status> {
        let token = nyanyabot_proto::extract_token(&request)
            .ok_or_else(|| Status::unauthenticated("missing plugin token"))?;
        if self.state.plugin_id_for_token(&token).is_none() {
            return Err(Status::unauthenticated("unknown plugin token"));
        }
        let snap = self.state.stats.snapshot();
        Ok(Response::new(GetStatsResponse {
            recv_count: snap.recv_count,
            sent_count: snap.sent_count,
            start_time: snap.start_time.to_rfc3339(),
            uptime: snap.uptime,
        }))
    }

    async fn report_command_progress(
        &self,
        request: Request<ReportCommandProgressRequest>,
    ) -> Result<Response<ReportCommandProgressResponse>, Status> {
        let token = nyanyabot_proto::extract_token(&request)
            .ok_or_else(|| Status::unauthenticated("missing plugin token"))?;
        let caller = self
            .state
            .plugin_id_for_token(&token)
            .ok_or_else(|| Status::unauthenticated("unknown plugin token"))?;
        let args = request.into_inner();
        let trace_id = args.trace_id.trim();
        if trace_id.is_empty() {
            return Err(Status::invalid_argument("trace_id is required"));
        }
        let stage = args.stage.trim().to_ascii_lowercase();
        if stage != "effective" {
            return Err(Status::invalid_argument(format!(
                "unsupported stage: {}",
                args.stage
            )));
        }
        if !self
            .state
            .command_reactions
            .mark_effective_for_plugin(trace_id, &caller)
        {
            // Unknown trace or plugin mismatch: ignore softly.
            return Ok(Response::new(ReportCommandProgressResponse {}));
        }
        crate::reaction::maybe_send_start(
            &self.state.call_onebot,
            &self.state.store,
            &self.state.command_reactions,
            trace_id,
        )
        .await;
        Ok(Response::new(ReportCommandProgressResponse {}))
    }
}

/// Keep mutex imported for future use in process module coordination.
#[allow(dead_code)]
type _Unused = Mutex<()>;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    /// 记录宿主收到的每次 OneBot 调用，并可按需返回错误。
    #[derive(Default)]
    struct CallRecorder {
        calls: std::sync::Mutex<Vec<(String, Value, i64, String)>>,
        fail: std::sync::atomic::AtomicBool,
    }

    fn recording_state() -> (SharedHostState, Arc<CallRecorder>, TempDir) {
        let dir = TempDir::new().expect("tempdir");
        let store = Store::new(dir.path()).expect("store");
        let rec = Arc::new(CallRecorder::default());
        let rec_for_fn = rec.clone();
        let call_onebot: CallOneBotFn = Arc::new(move |action, params, self_id, trace_id| {
            let rec2 = rec_for_fn.clone();
            Box::pin(async move {
                rec2.calls
                    .lock()
                    .unwrap()
                    .push((action, params, self_id, trace_id));
                if rec2.fail.load(std::sync::atomic::Ordering::Relaxed) {
                    return Err(anyhow::anyhow!("upstream down"));
                }
                Ok(ApiResponse {
                    status: "ok".into(),
                    retcode: 1,
                    msg: String::new(),
                    wording: String::new(),
                    data: json!({"echo": true}),
                    echo: String::new(),
                })
            })
        });
        let state = SharedHostState {
            plugin_manager: Manager::new(),
            stats: Stats::new(),
            store,
            tokens: Arc::new(RwLock::new(HashMap::new())),
            call_onebot,
            plugin_sent: Arc::new(RwLock::new(HashMap::new())),
            ensure_awake: Arc::new(RwLock::new(None)),
            command_reactions: crate::reaction::CommandReactionTracker::new(),
        };
        (state, rec, dir)
    }

    fn request_with_token<T>(msg: T, token: Option<&str>) -> Request<T> {
        let mut req = Request::new(msg);
        if let Some(t) = token {
            req.metadata_mut().insert(
                nyanyabot_proto::TOKEN_METADATA_KEY,
                t.parse().expect("ascii token"),
            );
        }
        req
    }

    // ---------- token ↔ plugin_id 鉴权映射 ----------

    #[test]
    fn bind_token_then_lookup_returns_bound_plugin_id() {
        let (state, _rec, _dir) = recording_state();
        state.bind_token("com.a", "tok-a");
        assert_eq!(
            state.plugin_id_for_token("tok-a").as_deref(),
            Some("com.a"),
            "绑定后必须能反查出 plugin_id"
        );
    }

    #[test]
    fn plugin_id_for_token_unknown_token_returns_none() {
        let (state, _rec, _dir) = recording_state();
        state.bind_token("com.a", "tok-a");
        // 未注册的 token 一律视为不存在，绝不能返回某个默认插件。
        assert_eq!(state.plugin_id_for_token("nope"), None);
    }

    #[test]
    fn plugin_id_for_token_empty_token_without_binding_returns_none() {
        let (state, _rec, _dir) = recording_state();
        assert_eq!(state.plugin_id_for_token(""), None);
    }

    #[test]
    fn bind_token_is_exact_match_and_not_prefix_insensitive() {
        let (state, _rec, _dir) = recording_state();
        state.bind_token("com.a", "abcdef");
        // 鉴权映射是精确字符串匹配：大小写与前后缀都不能命中。
        assert_eq!(state.plugin_id_for_token("ABCDEF"), None);
        assert_eq!(state.plugin_id_for_token(" abcdef"), None);
        assert_eq!(state.plugin_id_for_token("abcdef "), None);
        assert_eq!(state.plugin_id_for_token("abc"), None);
    }

    #[test]
    fn bind_token_same_token_twice_rebinds_to_latest_plugin() {
        let (state, _rec, _dir) = recording_state();
        state.bind_token("com.old", "shared");
        state.bind_token("com.new", "shared");
        // 后写覆盖：token 表以 token 为主键，一份 token 只能指向一个插件。
        assert_eq!(
            state.plugin_id_for_token("shared").as_deref(),
            Some("com.new")
        );
        assert_eq!(state.tokens.read().unwrap().len(), 1);
    }

    #[test]
    fn bind_token_one_plugin_can_own_multiple_tokens() {
        let (state, _rec, _dir) = recording_state();
        state.bind_token("com.a", "tok-1");
        state.bind_token("com.a", "tok-2");
        assert_eq!(state.plugin_id_for_token("tok-1").as_deref(), Some("com.a"));
        assert_eq!(state.plugin_id_for_token("tok-2").as_deref(), Some("com.a"));
        assert_eq!(state.tokens.read().unwrap().len(), 2);
    }

    #[test]
    fn unbind_token_removes_only_the_given_token() {
        let (state, _rec, _dir) = recording_state();
        state.bind_token("com.a", "tok-a");
        state.bind_token("com.b", "tok-b");
        state.unbind_token("tok-a");
        assert_eq!(state.plugin_id_for_token("tok-a"), None);
        assert_eq!(
            state.plugin_id_for_token("tok-b").as_deref(),
            Some("com.b"),
            "解绑一个 token 不能连带影响其它插件"
        );
    }

    #[test]
    fn unbind_token_unknown_or_empty_is_silent_noop() {
        let (state, _rec, _dir) = recording_state();
        state.bind_token("com.a", "tok-a");
        // 幂等：卸载流程会对可能已不存在的 token 再解绑一次，不能 panic。
        state.unbind_token("ghost");
        state.unbind_token("");
        state.unbind_token("tok-a");
        state.unbind_token("tok-a");
        assert!(state.tokens.read().unwrap().is_empty());
    }

    #[test]
    fn cloned_state_shares_the_same_token_table() {
        let (state, _rec, _dir) = recording_state();
        let alt = state.clone();
        state.bind_token("com.a", "tok-a");
        // SharedHostState 会被 host 与各插件连接共享，token 表必须是同一份。
        assert_eq!(alt.plugin_id_for_token("tok-a").as_deref(), Some("com.a"));
        alt.unbind_token("tok-a");
        assert_eq!(state.plugin_id_for_token("tok-a"), None);
    }

    #[test]
    fn token_map_survives_concurrent_bind_and_read() {
        // gRPC 是多连接并发的：bind 与 read 会同时发生在不同线程上，
        // 这里跑 8×50 次写入并全量回读，确保没有丢写或死锁。
        let (state, _rec, _dir) = recording_state();
        let mut handles = Vec::new();
        for t in 0..8 {
            let s = state.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..50 {
                    let token = format!("tok-{t}-{i}");
                    s.bind_token(&format!("com.p{t}"), &token);
                    assert_eq!(
                        s.plugin_id_for_token(&token).as_deref(),
                        Some(&*format!("com.p{t}"))
                    );
                }
            }));
        }
        for h in handles {
            h.join().expect("no panic under concurrent bind");
        }
        assert_eq!(state.tokens.read().unwrap().len(), 8 * 50);
        assert_eq!(
            state.plugin_id_for_token("tok-3-42").as_deref(),
            Some("com.p3")
        );
    }

    #[test]
    fn inc_plugin_sent_counts_per_plugin_independently() {
        let (state, _rec, _dir) = recording_state();
        state.inc_plugin_sent("com.a");
        state.inc_plugin_sent("com.a");
        state.inc_plugin_sent("com.b");
        let map = state.plugin_sent.read().unwrap();
        assert_eq!(map.get("com.a").unwrap().load(Ordering::Relaxed), 2);
        assert_eq!(map.get("com.b").unwrap().load(Ordering::Relaxed), 1);
        assert!(!map.contains_key("com.c"), "未调用过的插件不应凭空出现条目");
    }

    #[test]
    fn inc_plugin_sent_is_thread_safe() {
        let (state, _rec, _dir) = recording_state();
        let mut handles = Vec::new();
        for _ in 0..4 {
            let s = state.clone();
            handles.push(std::thread::spawn(move || {
                for _ in 0..250 {
                    s.inc_plugin_sent("com.hot");
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        // 4×250 全部计入，说明 entry+fetch_add 没有竞态丢数。
        assert_eq!(
            state
                .plugin_sent
                .read()
                .unwrap()
                .get("com.hot")
                .unwrap()
                .load(Ordering::Relaxed),
            1000
        );
    }

    // ---------- call_one_bot 鉴权与参数转发 ----------

    fn call_one_bot_req(params: Value, trace_id: &str) -> CallOneBotRequest {
        CallOneBotRequest {
            action: "send_group_msg".into(),
            params_json: if params.is_null() {
                Vec::new()
            } else {
                serde_json::to_vec(&params).unwrap()
            },
            self_id: 12345,
            trace_id: trace_id.into(),
        }
    }

    #[tokio::test]
    async fn call_one_bot_without_token_metadata_is_unauthenticated() {
        let (state, _rec, _dir) = recording_state();
        let svc = HostServiceImpl {
            state: state.clone(),
        };
        let err = HostService::call_one_bot(
            &svc,
            request_with_token(call_one_bot_req(json!({}), "t1"), None),
        )
        .await
        .expect_err("缺 token 必须拒绝");
        assert_eq!(err.code(), tonic::Code::Unauthenticated);
        assert_eq!(err.message(), "missing plugin token");
    }

    #[tokio::test]
    async fn call_one_bot_with_unbound_token_is_unauthenticated() {
        let (state, rec, _dir) = recording_state();
        state.bind_token("com.a", "tok-a");
        let svc = HostServiceImpl {
            state: state.clone(),
        };
        let err = HostService::call_one_bot(
            &svc,
            request_with_token(call_one_bot_req(json!({}), "t1"), Some("tok-evil")),
        )
        .await
        .expect_err("未注册 token 必须拒绝");
        assert_eq!(err.code(), tonic::Code::Unauthenticated);
        assert_eq!(err.message(), "unknown plugin token");
        // 鉴权必须发生在转发之前：下游一次都不该被调用。
        assert!(rec.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn call_one_bot_with_bound_token_forwards_action_params_self_id() {
        let (state, rec, _dir) = recording_state();
        state.bind_token("com.a", "tok-a");
        let svc = HostServiceImpl {
            state: state.clone(),
        };
        let resp = HostService::call_one_bot(
            &svc,
            request_with_token(
                call_one_bot_req(json!({"group_id": 1, "message": "hi"}), "trace-x"),
                Some("tok-a"),
            ),
        )
        .await
        .expect("合法 token 应放行")
        .into_inner();

        let calls = rec.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "send_group_msg");
        assert_eq!(calls[0].1, json!({"group_id": 1, "message": "hi"}));
        assert_eq!(calls[0].2, 12345);
        assert_eq!(calls[0].3, "trace-x");

        // 响应是 ApiResponse 的 JSON 字节，插件侧直接反序列化。
        let back: ApiResponse = serde_json::from_slice(&resp.response_json).unwrap();
        assert_eq!(back.status, "ok");
        assert_eq!(back.retcode, 1);
        assert_eq!(back.data, json!({"echo": true}));
    }

    #[tokio::test]
    async fn call_one_bot_empty_params_json_becomes_null() {
        let (state, rec, _dir) = recording_state();
        state.bind_token("com.a", "tok-a");
        let svc = HostServiceImpl {
            state: state.clone(),
        };
        HostService::call_one_bot(
            &svc,
            request_with_token(call_one_bot_req(Value::Null, "tr"), Some("tok-a")),
        )
        .await
        .unwrap();
        // 空字节串表示「无参数」，语义上必须是 JSON null 而不是 {}。
        assert_eq!(rec.calls.lock().unwrap()[0].1, Value::Null);
    }

    #[tokio::test]
    async fn call_one_bot_malformed_params_json_is_invalid_argument() {
        let (state, rec, _dir) = recording_state();
        state.bind_token("com.a", "tok-a");
        let svc = HostServiceImpl {
            state: state.clone(),
        };
        let raw = CallOneBotRequest {
            action: "x".into(),
            params_json: b"{not json".to_vec(),
            self_id: 1,
            trace_id: "tr".into(),
        };
        let err = HostService::call_one_bot(&svc, request_with_token(raw, Some("tok-a")))
            .await
            .expect_err("坏 JSON 应报参数错误");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(rec.calls.lock().unwrap().is_empty(), "解析失败不得转发");
    }

    #[tokio::test]
    async fn call_one_bot_upstream_error_becomes_internal_status() {
        let (state, rec, _dir) = recording_state();
        rec.fail.store(true, std::sync::atomic::Ordering::Relaxed);
        state.bind_token("com.a", "tok-a");
        let svc = HostServiceImpl {
            state: state.clone(),
        };
        let err = HostService::call_one_bot(
            &svc,
            request_with_token(call_one_bot_req(json!({}), "tr"), Some("tok-a")),
        )
        .await
        .expect_err("上游错误应转成 internal");
        assert_eq!(err.code(), tonic::Code::Internal);
        assert_eq!(err.message(), "upstream down");
    }

    #[tokio::test]
    async fn call_one_bot_non_blank_trace_id_counts_plugin_sent() {
        let (state, _rec, _dir) = recording_state();
        state.bind_token("com.a", "tok-a");
        let svc = HostServiceImpl {
            state: state.clone(),
        };
        HostService::call_one_bot(
            &svc,
            request_with_token(call_one_bot_req(json!({}), "trace-1"), Some("tok-a")),
        )
        .await
        .unwrap();
        // Go 侧语义：只有带 trace_id 的调用才计入「插件主动发送」。
        assert_eq!(
            state
                .plugin_sent
                .read()
                .unwrap()
                .get("com.a")
                .unwrap()
                .load(Ordering::Relaxed),
            1
        );
        let snap = state.stats.snapshot();
        assert_eq!(
            snap.plugin_sent_stats.get("com.a").copied(),
            Some(1),
            "统计快照里应能看到 com.a 的发送数"
        );
    }

    #[tokio::test]
    async fn call_one_bot_blank_or_whitespace_trace_id_is_not_counted() {
        let (state, _rec, _dir) = recording_state();
        state.bind_token("com.a", "tok-a");
        let svc = HostServiceImpl {
            state: state.clone(),
        };
        for trace in ["", "   "] {
            HostService::call_one_bot(
                &svc,
                request_with_token(call_one_bot_req(json!({}), trace), Some("tok-a")),
            )
            .await
            .unwrap();
        }
        // 空 trace_id 属于「非命令链路」调用，不计入插件发送数。
        assert!(
            state
                .plugin_sent
                .read()
                .unwrap()
                .get("com.a")
                .map(|v| v.load(Ordering::Relaxed))
                .unwrap_or(0)
                == 0
        );
    }

    #[tokio::test]
    async fn call_one_bot_counts_sent_under_the_bound_plugin_not_the_request_body() {
        // caller 身份只来自 token，请求体里没有 plugin_id 可供伪造。
        let (state, _rec, _dir) = recording_state();
        state.bind_token("com.victim", "tok-victim");
        state.bind_token("com.attacker", "tok-attacker");
        let svc = HostServiceImpl {
            state: state.clone(),
        };
        HostService::call_one_bot(
            &svc,
            request_with_token(call_one_bot_req(json!({}), "tr"), Some("tok-attacker")),
        )
        .await
        .unwrap();
        let map = state.plugin_sent.read().unwrap();
        assert_eq!(map.get("com.attacker").unwrap().load(Ordering::Relaxed), 1);
        assert!(map.get("com.victim").is_none());
    }

    // ---------- call_dependency 鉴权 ----------

    #[tokio::test]
    async fn call_dependency_without_token_is_unauthenticated() {
        let (state, _rec, _dir) = recording_state();
        let svc = HostServiceImpl {
            state: state.clone(),
        };
        let err = HostService::call_dependency(
            &svc,
            request_with_token(
                CallDependencyRequest {
                    target_plugin_id: "com.b".into(),
                    method: "ping".into(),
                    params_json: Vec::new(),
                },
                None,
            ),
        )
        .await
        .expect_err("缺 token 必须拒绝");
        assert_eq!(err.code(), tonic::Code::Unauthenticated);
        assert_eq!(err.message(), "missing plugin token");
    }

    #[tokio::test]
    async fn call_dependency_with_unknown_token_is_unauthenticated() {
        let (state, _rec, _dir) = recording_state();
        state.bind_token("com.a", "tok-a");
        let svc = HostServiceImpl {
            state: state.clone(),
        };
        let err = HostService::call_dependency(
            &svc,
            request_with_token(
                CallDependencyRequest {
                    target_plugin_id: "com.b".into(),
                    method: "ping".into(),
                    params_json: Vec::new(),
                },
                Some("tok-evil"),
            ),
        )
        .await
        .expect_err("未注册 token 必须拒绝");
        assert_eq!(err.code(), tonic::Code::Unauthenticated);
        assert_eq!(err.message(), "unknown plugin token");
    }

    #[tokio::test]
    async fn call_dependency_returns_ok_envelope_with_forbidden_when_caller_disabled() {
        // 默认配置下所有插件都未显式启用 → 走「caller disabled」分支。
        // 注意它是 gRPC OK + StructuredError 业务错误，而不是 transport 错误。
        let (state, _rec, _dir) = recording_state();
        state.bind_token("com.a", "tok-a");
        let svc = HostServiceImpl {
            state: state.clone(),
        };
        let resp = HostService::call_dependency(
            &svc,
            request_with_token(
                CallDependencyRequest {
                    target_plugin_id: "com.b".into(),
                    method: "ping".into(),
                    params_json: Vec::new(),
                },
                Some("tok-a"),
            ),
        )
        .await
        .expect("业务错误应包在 OK 响应里")
        .into_inner();
        assert!(resp.result_json.is_empty());
        let err = resp.error.expect("应带 StructuredError");
        assert_eq!(err.code, nyanyabot_proto::pb::ErrorCode::Forbidden as i32);
        assert!(
            err.message.contains("disabled"),
            "错误文案应指出插件被禁用，实际：{}",
            err.message
        );
    }

    // ---------- get_stats ----------

    #[tokio::test]
    async fn get_stats_without_token_is_unauthenticated() {
        let (state, _rec, _dir) = recording_state();
        let svc = HostServiceImpl {
            state: state.clone(),
        };
        let err = HostService::get_stats(&svc, request_with_token(GetStatsRequest {}, None))
            .await
            .expect_err("缺 token 必须拒绝");
        assert_eq!(err.code(), tonic::Code::Unauthenticated);
        assert_eq!(err.message(), "missing plugin token");
    }

    #[tokio::test]
    async fn get_stats_with_unknown_token_is_unauthenticated() {
        let (state, _rec, _dir) = recording_state();
        let svc = HostServiceImpl {
            state: state.clone(),
        };
        let err = HostService::get_stats(
            &svc,
            request_with_token(GetStatsRequest {}, Some("tok-nope")),
        )
        .await
        .expect_err("未注册 token 必须拒绝");
        assert_eq!(err.code(), tonic::Code::Unauthenticated);
        assert_eq!(err.message(), "unknown plugin token");
    }

    #[tokio::test]
    async fn get_stats_with_valid_token_returns_snapshot_shape() {
        let (state, _rec, _dir) = recording_state();
        state.bind_token("com.a", "tok-a");
        state.stats.inc_recv();
        state.stats.inc_recv();
        let svc = HostServiceImpl {
            state: state.clone(),
        };
        let resp =
            HostService::get_stats(&svc, request_with_token(GetStatsRequest {}, Some("tok-a")))
                .await
                .expect("合法 token 应放行")
                .into_inner();
        assert_eq!(resp.recv_count, 2);
        assert_eq!(resp.sent_count, 0);
        // uptime 是人性化时长字符串，不能为空。
        assert!(!resp.uptime.is_empty(), "uptime 应为可读时长文本");
        // start_time 必须是 RFC3339 字符串，插件侧按文本展示。
        chrono::DateTime::parse_from_rfc3339(&resp.start_time)
            .unwrap_or_else(|e| panic!("start_time 应为 RFC3339，实际 {}/{}", resp.start_time, e));
    }

    // ---------- report_command_progress ----------

    fn progress_req(trace_id: &str, stage: &str) -> ReportCommandProgressRequest {
        ReportCommandProgressRequest {
            trace_id: trace_id.into(),
            stage: stage.into(),
        }
    }

    #[tokio::test]
    async fn report_progress_without_token_is_unauthenticated() {
        let (state, _rec, _dir) = recording_state();
        let svc = HostServiceImpl {
            state: state.clone(),
        };
        let err = HostService::report_command_progress(
            &svc,
            request_with_token(progress_req("tr", "effective"), None),
        )
        .await
        .expect_err("缺 token 必须拒绝");
        assert_eq!(err.code(), tonic::Code::Unauthenticated);
        assert_eq!(err.message(), "missing plugin token");
    }

    #[tokio::test]
    async fn report_progress_with_unknown_token_is_unauthenticated() {
        let (state, _rec, _dir) = recording_state();
        let svc = HostServiceImpl {
            state: state.clone(),
        };
        let err = HostService::report_command_progress(
            &svc,
            request_with_token(progress_req("tr", "effective"), Some("tok-x")),
        )
        .await
        .expect_err("未注册 token 必须拒绝");
        assert_eq!(err.code(), tonic::Code::Unauthenticated);
        assert_eq!(err.message(), "unknown plugin token");
    }

    #[tokio::test]
    async fn report_progress_blank_trace_id_is_invalid_argument() {
        let (state, _rec, _dir) = recording_state();
        state.bind_token("com.a", "tok-a");
        let svc = HostServiceImpl {
            state: state.clone(),
        };
        for trace in ["", "  "] {
            let err = HostService::report_command_progress(
                &svc,
                request_with_token(progress_req(trace, "effective"), Some("tok-a")),
            )
            .await
            .expect_err("空 trace_id 无法定位命令上下文");
            assert_eq!(err.code(), tonic::Code::InvalidArgument);
            assert_eq!(err.message(), "trace_id is required");
        }
    }

    #[tokio::test]
    async fn report_progress_unsupported_stage_is_invalid_argument() {
        let (state, _rec, _dir) = recording_state();
        state.bind_token("com.a", "tok-a");
        let svc = HostServiceImpl {
            state: state.clone(),
        };
        for stage in ["begin", "done", "EFFECTIVE!", ""] {
            let err = HostService::report_command_progress(
                &svc,
                request_with_token(progress_req("tr", stage), Some("tok-a")),
            )
            .await
            .expect_err("只支持 effective 阶段");
            assert_eq!(err.code(), tonic::Code::InvalidArgument);
            assert!(
                err.message().contains("unsupported stage"),
                "文案应回显非法阶段，实际：{}",
                err.message()
            );
        }
    }

    #[tokio::test]
    async fn report_progress_stage_is_case_insensitive_and_trimmed() {
        let (state, _rec, _dir) = recording_state();
        state.bind_token("com.a", "tok-a");
        let svc = HostServiceImpl {
            state: state.clone(),
        };
        // "EFFECTIVE" 带空格必须被接受，因为实现做了 trim + to_ascii_lowercase。
        HostService::report_command_progress(
            &svc,
            request_with_token(progress_req("tr-unknown", "  EFFECTIVE  "), Some("tok-a")),
        )
        .await
        .expect("大小写与空格不应导致拒绝");
    }

    #[tokio::test]
    async fn report_progress_unknown_trace_id_is_ignored_softly() {
        let (state, _rec, _dir) = recording_state();
        state.bind_token("com.a", "tok-a");
        let svc = HostServiceImpl {
            state: state.clone(),
        };
        // 迟到的进度上报（命令已结束）不能报错，否则插件会看到无意义的失败。
        HostService::report_command_progress(
            &svc,
            request_with_token(progress_req("not-in-flight", "effective"), Some("tok-a")),
        )
        .await
        .expect("未知 trace 应静默接受");
    }

    #[tokio::test]
    async fn report_progress_from_other_plugin_does_not_mark_context() {
        let (state, _rec, _dir) = recording_state();
        state.bind_token("com.a", "tok-a");
        state.bind_token("com.b", "tok-b");
        state.command_reactions.begin(
            "tr-1",
            crate::reaction::CommandReactionContext {
                plugin_id: "com.a".into(),
                listener_id: "l1".into(),
                self_id: 1,
                message_id: json!(100),
                effective: false,
                start_sent: false,
            },
        );
        let svc = HostServiceImpl {
            state: state.clone(),
        };
        HostService::report_command_progress(
            &svc,
            request_with_token(progress_req("tr-1", "effective"), Some("tok-b")),
        )
        .await
        .expect("跨插件上报应被忽略而非报错");
        // com.b 冒名上报不能把 com.a 的命令标记成已生效。
        assert!(
            !svc.state
                .command_reactions
                .with_mut("tr-1", |c| c.effective)
                .unwrap(),
            "trace 归属校验必须生效"
        );
    }

    #[tokio::test]
    async fn report_progress_from_owning_plugin_marks_effective() {
        let (state, _rec, _dir) = recording_state();
        state.bind_token("com.a", "tok-a");
        state.command_reactions.begin(
            "tr-1",
            crate::reaction::CommandReactionContext {
                plugin_id: "com.a".into(),
                listener_id: "l1".into(),
                self_id: 1,
                message_id: json!(100),
                effective: false,
                start_sent: false,
            },
        );
        let svc = HostServiceImpl {
            state: state.clone(),
        };
        HostService::report_command_progress(
            &svc,
            request_with_token(progress_req("tr-1", "effective"), Some("tok-a")),
        )
        .await
        .expect("本插件上报应成功");
        assert!(
            state
                .command_reactions
                .with_mut("tr-1", |c| c.effective)
                .unwrap(),
            "本插件上报应把命令标记为已生效"
        );
    }
}
