//! OneBot v11 适配器。
//!
//! OneBot v11 是内部枢纽 IR 本身，所以这里**不做任何翻译**：`call` 直接透传给反向
//! WS 服务端，`call_native` 与 `call` 等价（区别只是返回 `data` 字段而非整个
//! [`ApiResponse`]）。

use std::sync::Arc;

use crate::onebot::transport::OneBotTransports;
use anyhow::Result;
use async_trait::async_trait;
use serde_json::Value;

use super::{BotView, Capabilities, GroupView, ProtocolAdapter, ProtocolKind};
use crate::onebot::ob11::ApiResponse;
use crate::onebot::reversews::Server as ReverseWsServer;

/// OneBot v11（反向 WebSocket）适配器。
pub struct OneBotAdapter {
    server: Arc<ReverseWsServer>,
    /// 多传输集合。为 `None` 时退化为「只有反向 WS」，与既有行为完全一致。
    ///
    /// 刻意做成可选而不是必填：大量既有测试用 `OneBotAdapter::new(server)`
    /// 构造，强制提供 transports 会让它们全部要改，而收益为零。
    transports: Option<Arc<OneBotTransports>>,
}

impl OneBotAdapter {
    pub fn new(server: Arc<ReverseWsServer>) -> Self {
        Self {
            server,
            transports: None,
        }
    }

    /// 带多传输的构造。`call` 会经 [`OneBotTransports`] 按优先级路由，
    /// 使正向 WS / HTTP API 真正参与出站。
    pub fn with_transports(
        server: Arc<ReverseWsServer>,
        transports: Arc<OneBotTransports>,
    ) -> Self {
        Self {
            server,
            transports: Some(transports),
        }
    }

    /// 暴露底层服务端，供 `App` 里依赖反向 WS 的组件（chatlog 群名补全、WebUI、
    /// Dispatcher 的群名解析）继续使用。
    pub fn server(&self) -> &Arc<ReverseWsServer> {
        &self.server
    }
}

#[async_trait]
impl ProtocolAdapter for OneBotAdapter {
    fn kind(&self) -> ProtocolKind {
        ProtocolKind::OneBot
    }

    fn bot_ids(&self) -> Vec<i64> {
        match &self.transports {
            Some(t) => t.all_bot_ids(),
            None => self.server.get_bot_ids(),
        }
    }

    async fn call(&self, self_id: i64, action: &str, params: Value) -> Result<ApiResponse> {
        match &self.transports {
            // 有传输集合时按 self_id 与优先级路由，正向 WS / HTTP API 由此生效
            Some(t) => t.call(self_id, action, params).await,
            None => {
                if self_id != 0 {
                    self.server.call_with_bot(self_id, action, params).await
                } else {
                    self.server.call(action, params).await
                }
            }
        }
    }

    async fn call_native(&self, self_id: i64, action: &str, params: Value) -> Result<Value> {
        let resp = self.call(self_id, action, params).await?;
        Ok(resp.data)
    }

    /// OneBot 反向 WS 握手时会拉一次群列表，这是目前唯一具备群名缓存的协议。
    fn group_name(&self, group_id: i64) -> Option<String> {
        self.server.lookup_group_name(group_id)
    }

    /// OneBot 能提供昵称、对端地址与群列表，覆写默认实现以保留这些信息。
    fn bots(&self) -> Vec<BotView> {
        self.server
            .get_bots()
            .into_iter()
            .map(|info| BotView {
                self_id: info.self_id,
                protocol: ProtocolKind::OneBot,
                nickname: info.nickname,
                remote_addr: info.remote_addr,
                connected_at: Some(info.connected_at.to_rfc3339()),
                online: true,
                group_count: info.group_count,
                groups: info
                    .groups
                    .into_iter()
                    .map(|g| GroupView {
                        group_id: g.group_id,
                        group_name: g.group_name,
                        member_count: g.member_count,
                        max_member_count: g.max_member_count,
                    })
                    .collect(),
            })
            .collect()
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::new(
            ProtocolKind::OneBot,
            &[
                "group",
                "private",
                "temp",
                "notice",
                "request",
                "meta_event",
                "forward",
                "reaction",
                "file_upload",
                "native_api",
                "cq_code",
            ],
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Store;
    use crate::stats::Stats;

    fn adapter() -> OneBotAdapter {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::new(dir.path()).expect("store");
        OneBotAdapter::new(ReverseWsServer::new(store, Stats::new()))
    }

    #[test]
    fn kind_and_capabilities() {
        let a = adapter();
        assert_eq!(a.kind(), ProtocolKind::OneBot);
        let caps = a.capabilities();
        assert_eq!(caps.protocol, ProtocolKind::OneBot);
        assert!(caps.supports("group"));
        assert!(caps.supports("cq_code"));
    }

    #[test]
    fn no_bots_connected_yet() {
        let a = adapter();
        assert!(a.bot_ids().is_empty());
    }

    #[tokio::test]
    async fn call_fails_without_connection() {
        let a = adapter();
        let err = a
            .call(0, "send_group_msg", serde_json::json!({}))
            .await
            .expect_err("没有协议端连接时必须报错");
        // 消息要能被运维一眼看懂，而不是退化成空错误
        assert!(
            err.to_string().contains("no onebot connection"),
            "unexpected: {err}"
        );
    }

    #[tokio::test]
    async fn call_with_unknown_self_id_fails() {
        let a = adapter();
        // 指定了一个没连上来的账号：必须报错，而不是静默回落到别的 bot
        let err = a
            .call(10001, "send_group_msg", serde_json::json!({}))
            .await
            .expect_err("未知 self_id 必须报错");
        assert!(
            err.to_string().contains("bot not connected"),
            "unexpected: {err}"
        );
    }

    #[tokio::test]
    async fn call_native_propagates_connection_error() {
        let a = adapter();
        // call_native 只是从 call 结果里取 data，无连接时同样要报错，
        // 不能静默返回 Value::Null（那会让插件误以为调用成功）。
        assert!(
            a.call_native(0, "get_group_list", serde_json::json!({}))
                .await
                .is_err()
        );
    }

    /// 假传输：记录收到的调用，并回一段固定 data。
    struct FakeTransport {
        kind: crate::onebot::transport::TransportKind,
        ids: Vec<i64>,
        log: Arc<std::sync::Mutex<Vec<(i64, String, Value)>>>,
        reply: Value,
    }

    impl FakeTransport {
        fn new(
            kind: crate::onebot::transport::TransportKind,
            ids: Vec<i64>,
            reply: Value,
            log: Arc<std::sync::Mutex<Vec<(i64, String, Value)>>>,
        ) -> Self {
            Self {
                kind,
                ids,
                log,
                reply,
            }
        }
    }

    #[async_trait]
    impl crate::onebot::transport::OneBotTransport for FakeTransport {
        fn kind(&self) -> crate::onebot::transport::TransportKind {
            self.kind
        }
        fn bot_ids(&self) -> Vec<i64> {
            self.ids.clone()
        }
        async fn call(&self, self_id: i64, action: &str, params: Value) -> Result<ApiResponse> {
            self.log
                .lock()
                .expect("fake log")
                .push((self_id, action.to_string(), params));
            Ok(ApiResponse {
                status: "ok".into(),
                retcode: 0,
                data: self.reply.clone(),
                ..Default::default()
            })
        }
    }

    type Log = Arc<std::sync::Mutex<Vec<(i64, String, Value)>>>;

    fn fake(
        kind: crate::onebot::transport::TransportKind,
        ids: Vec<i64>,
        reply: Value,
        log: Log,
    ) -> Arc<dyn crate::onebot::transport::OneBotTransport> {
        Arc::new(FakeTransport::new(kind, ids, reply, log))
    }

    #[test]
    fn server_accessor_hands_back_the_same_arc() {
        // `server()` 返回 &Arc，供 chatlog/WebUI/Dispatcher 复用同一个反向 WS 服务端；
        // 若有人改成返回克隆出去的新 Arc，这些组件就会各自看着不同的 bot 表。
        let dir = tempfile::tempdir().expect("tempdir");
        let server = ReverseWsServer::new(Store::new(dir.path()).expect("store"), Stats::new());
        let a = OneBotAdapter::new(server.clone());
        assert!(
            Arc::ptr_eq(a.server(), &server),
            "server() 必须指向同一个 ReverseWsServer 实例"
        );
    }

    #[test]
    fn bots_and_group_name_are_empty_before_any_connection() {
        let a = adapter();
        // bots() 走的是 get_bots().map(..) 这条路，空输入必须映射成空输出而不是 panic
        assert!(a.bots().is_empty(), "未连接时不该有 bot 视图");
        assert!(a.group_name(12345).is_none(), "没有群名缓存时返回 None");
        assert!(a.bot_ids().is_empty());
    }

    #[test]
    fn capabilities_declare_the_whole_onebot_surface() {
        // 已有测试只查了 2 项；这里把 11 项全钉住，并确认没有多声明能力：
        // capabilities 是插件用来判断「这个协议能不能干 X」的唯一依据，
        // 少一项会让插件走降级分支，多一项会让插件发出对端不支持的 action。
        let a = adapter();
        let caps = a.capabilities();
        for want in [
            "group",
            "private",
            "temp",
            "notice",
            "request",
            "meta_event",
            "forward",
            "reaction",
            "file_upload",
            "native_api",
            "cq_code",
        ] {
            assert!(caps.supports(want), "OneBot 应声明支持 {want}");
        }
        for nope in ["", "guild", "thread", "GROUP", "unknown_capability"] {
            assert!(!caps.supports(nope), "不应声明支持 {nope}");
        }
    }

    #[tokio::test]
    async fn call_native_unwraps_only_the_data_field() {
        // 模块文档的承诺：call_native 与 call 的唯一区别是返回 data 而不是整个 ApiResponse。
        // 这里用假传输给出可区分的 data，确认没有把 status/retcode 一起漏出去。
        let log: Log = Default::default();
        let transports = crate::onebot::transport::OneBotTransports::new(vec![fake(
            crate::onebot::transport::TransportKind::ForwardWs,
            vec![7],
            serde_json::json!({ "group_id": 42, "message_id": 1 }),
            log.clone(),
        )]);
        let a = OneBotAdapter::with_transports(
            ReverseWsServer::new(
                Store::new(tempfile::tempdir().expect("tempdir").path()).expect("store"),
                Stats::new(),
            ),
            Arc::new(transports),
        );

        let data = a
            .call_native(7, "send_group_msg", serde_json::json!({"text": "hi"}))
            .await
            .expect("假传输应成功");
        assert_eq!(data["group_id"], 42);
        assert_eq!(data["message_id"], 1);
        // data 就是 data，不该被再包一层
        assert!(data.get("status").is_none(), "call_native 不得返回整个信封");
        assert!(
            data.get("retcode").is_none(),
            "call_native 不得返回整个信封"
        );
    }

    #[tokio::test]
    async fn bot_ids_and_call_route_through_transports_when_present() {
        // 有 transports 时 bot_ids()/call() 都必须走 transports，而不是反向 WS 服务端。
        // 服务端此时是空的，所以只要看到 3/7 就证明路由确实换了分支。
        let log: Log = Default::default();
        let transports = crate::onebot::transport::OneBotTransports::new(vec![fake(
            crate::onebot::transport::TransportKind::ForwardWs,
            vec![7, 3, 7],
            serde_json::json!({ "ok": true }),
            log.clone(),
        )]);
        let a = OneBotAdapter::with_transports(
            ReverseWsServer::new(
                Store::new(tempfile::tempdir().expect("tempdir").path()).expect("store"),
                Stats::new(),
            ),
            Arc::new(transports),
        );

        assert_eq!(
            a.bot_ids(),
            vec![3, 7],
            "bot id 需去重升序，且来源是 transports 而非反向 WS"
        );

        let params = serde_json::json!({ "group_id": 1, "text": "喵" });
        let resp = a
            .call(7, "send_group_msg", params.clone())
            .await
            .expect("路由到假传输");
        assert_eq!(resp.status, "ok");
        assert_eq!(resp.data, serde_json::json!({ "ok": true }));

        let seen = log.lock().expect("log");
        assert_eq!(seen.len(), 1, "一次 call 只投递一次");
        assert_eq!(seen[0].0, 7, "self_id 必须原样透传");
        assert_eq!(seen[0].1, "send_group_msg", "action 必须原样透传");
        assert_eq!(seen[0].2, params, "params 必须原样透传，不得裁剪字段");
    }

    #[tokio::test]
    async fn present_but_empty_transports_do_not_fall_back_to_reverse_ws() {
        // 语义要钉死：只要 with_transports() 给了集合，就**以集合为准**。
        // 空集合必须直接报「no transport configured」，而不是悄悄退回反向 WS——
        // 否则「关掉了所有传输」和「退回旧行为」在日志里长得一模一样。
        let log: Log = Default::default();
        let a = OneBotAdapter::with_transports(
            ReverseWsServer::new(
                Store::new(tempfile::tempdir().expect("tempdir").path()).expect("store"),
                Stats::new(),
            ),
            Arc::new(crate::onebot::transport::OneBotTransports::new(vec![])),
        );
        assert!(a.bot_ids().is_empty());
        let err = a
            .call(0, "get_status", serde_json::json!({}))
            .await
            .expect_err("空 transports 必须失败");
        assert!(
            err.to_string().contains("no transport configured"),
            "实际：{err}"
        );
        assert!(log.lock().expect("log").is_empty());
    }

    #[tokio::test]
    async fn multi_transport_routing_prefers_higher_priority_and_requires_self_id() {
        // 文档说 with_transports 会「按优先级路由」，这里用两条都声称拥有 bot 7 的传输验证：
        // ForwardWs(priority=1) 必须赢过 HttpApi(priority=2)，与声明顺序无关。
        let log: Log = Default::default();
        let transports = crate::onebot::transport::OneBotTransports::new(vec![
            // 故意把低优先级的放在前面
            fake(
                crate::onebot::transport::TransportKind::HttpApi,
                vec![7],
                serde_json::json!({ "via": "http_api" }),
                log.clone(),
            ),
            fake(
                crate::onebot::transport::TransportKind::ForwardWs,
                vec![7],
                serde_json::json!({ "via": "forward_ws" }),
                log.clone(),
            ),
        ]);
        let a = OneBotAdapter::with_transports(
            ReverseWsServer::new(
                Store::new(tempfile::tempdir().expect("tempdir").path()).expect("store"),
                Stats::new(),
            ),
            Arc::new(transports),
        );

        let resp = a
            .call(7, "get_status", serde_json::json!({}))
            .await
            .expect("应有传输接管");
        assert_eq!(
            resp.data["via"], "forward_ws",
            "ForwardWs 优先级高于 HttpApi"
        );

        // 多传输部署下 self_id=0 无法推断，必须报错而不是随机挑一条
        let err = a
            .call(0, "get_status", serde_json::json!({}))
            .await
            .expect_err("两条传输时 self_id=0 不可推断");
        assert!(
            err.to_string().contains("self_id is required"),
            "实际：{err}"
        );

        // 没人声称拥有的 bot 也要明确失败，不能广播给所有传输
        let err = a
            .call(999, "get_status", serde_json::json!({}))
            .await
            .expect_err("未拥有的 self_id 必须失败");
        assert!(
            err.to_string().contains("no transport serves self_id 999"),
            "实际：{err}"
        );
    }
}
