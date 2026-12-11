//! OneBot 传输抽象。
//!
//! # 背景
//!
//! 现状是 OneBot 只有**反向 WebSocket** 一种传输，`App.onebot` 直接持有
//! 一个 `Arc<ReverseWsServer>`。要做到「四种传输并存」（反向 WS / 正向 WS /
//! HTTP API / HTTP Webhook），必须先把「一个 OneBot 连接」抽象出来。
//!
//! # 设计要点
//!
//! 1. **传输只是投递机制**：四种传输的差别只在「怎么把 action 送到协议端」，
//!    action 名与参数格式完全一致。所以抽象面很小。
//! 2. **一个 bot 可能被多条传输覆盖**：例如同时配了反向 WS 与 HTTP API，
//!    两者都能服务同一个 `self_id`。因此需要明确的优先级。
//! 3. **事件推送不在本 trait 里**：四种传输的事件入口形态差别太大
//!    （WS 帧 / HTTP 请求体），强行统一只会把复杂度搬进来而不是消除。
//!    各传输自己实现入口，归一化后调用同一个 `EventSink`。
//!
//! # 路由规则
//!
//! | 场景 | 行为 |
//! |---|---|
//! | `self_id != 0`，恰好一条传输覆盖它 | 用该传输 |
//! | `self_id != 0`，多条传输覆盖它 | 按 [`TransportKind::priority`] 取最高 |
//! | `self_id != 0`，无传输覆盖 | 报错（不猜测、不回落） |
//! | `self_id == 0`，只有一条传输 | 用它（兼容既有单传输部署） |
//! | `self_id == 0`，多条传输 | 报错，要求调用方指定 `self_id` |
//!
//! 最后一条是刻意的：多传输下 `self_id == 0` 意味着「随便挑一个发」，
//! 而发消息是有副作用的操作，猜错了会让消息进错群。

use std::sync::Arc;

use anyhow::{Result, bail};
use async_trait::async_trait;
use serde_json::Value;

use crate::onebot::ob11::ApiResponse;

// 平台差异库：与 NyaNyaBotConnect 共用同一份表，避免两侧各自维护导致行为漂移
// 平台差异库的类型在 forwardws.rs / httpapi.rs 等具体传输中使用

/// 传输种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportKind {
    /// 反向 WebSocket：我们监听，协议端连进来。
    ReverseWs,
    /// 正向 WebSocket：协议端监听，我们连出去。
    ForwardWs,
    /// HTTP API：我们主动 POST 到协议端。
    HttpApi,
    /// HTTP Webhook：协议端 POST 事件给我们（**仅入站**，不能 `call`）。
    HttpWebhook,
}

impl TransportKind {
    pub fn as_str(self) -> &'static str {
        match self {
            TransportKind::ReverseWs => "reverse_ws",
            TransportKind::ForwardWs => "forward_ws",
            TransportKind::HttpApi => "http_api",
            TransportKind::HttpWebhook => "http_webhook",
        }
    }

    /// 同一 bot 被多条传输覆盖时的取用优先级，数值越小越优先。
    ///
    /// 反向 WS 排最前：它是长连接，延迟最低且已有成熟的会话管理与重连逻辑，
    /// 也是既有部署的主要形态。HTTP API 排最后：每次调用都要建连接。
    /// Webhook 只入站，不参与出站竞争。
    pub fn priority(self) -> u8 {
        match self {
            TransportKind::ReverseWs => 0,
            TransportKind::ForwardWs => 1,
            TransportKind::HttpApi => 2,
            TransportKind::HttpWebhook => 3,
        }
    }

    /// 该传输能否主动发起 action。
    pub fn can_call(self) -> bool {
        !matches!(self, TransportKind::HttpWebhook)
    }
}

/// 一种 OneBot 传输。
///
/// 实现者负责：维护连接/会话、把 `call` 投递出去、把响应归一化为
/// [`ApiResponse`]（**业务失败也用 `status`/`retcode` 表达，不返回 `Err`**，
/// 与 `ProtocolAdapter` 的约定一致）。
#[async_trait]
pub trait OneBotTransport: Send + Sync {
    fn kind(&self) -> TransportKind;

    /// 当前该传输能服务的 bot。
    fn bot_ids(&self) -> Vec<i64>;

    /// 发起一次 action。
    ///
    /// `Err` 仅用于**传输层**失败（连接断开、超时、HTTP 不可达）；
    /// 协议端返回的业务错误应包装成 `Ok(ApiResponse { status: "failed", .. })`。
    async fn call(&self, self_id: i64, action: &str, params: Value) -> Result<ApiResponse>;
}

/// 所有已启用的 OneBot 传输。
///
/// 注意这里不实现 `Default`：空集合意味着「一条传输都没有」，
/// 那是个错误状态而不是合理的默认值。
pub struct OneBotTransports {
    transports: Vec<Arc<dyn OneBotTransport>>,
}

impl OneBotTransports {
    /// 构造。调用方负责保证至少一条传输，或接受「调用必失败」的后果。
    pub fn new(transports: Vec<Arc<dyn OneBotTransport>>) -> Self {
        let mut transports = transports;
        // 按优先级稳定排序，让 pick 的语义与声明顺序无关
        transports.sort_by_key(|t| t.kind().priority());
        Self { transports }
    }

    pub fn is_empty(&self) -> bool {
        self.transports.is_empty()
    }

    pub fn len(&self) -> usize {
        self.transports.len()
    }

    /// 已启用的传输种类。
    pub fn kinds(&self) -> Vec<TransportKind> {
        self.transports.iter().map(|t| t.kind()).collect()
    }

    /// 全部 bot id（去重、升序）。
    pub fn all_bot_ids(&self) -> Vec<i64> {
        let mut ids: Vec<i64> = self.transports.iter().flat_map(|t| t.bot_ids()).collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// 某个 bot 由哪条传输在服务（按优先级取第一条）。
    ///
    /// 用于 WebUI 展示「这个 bot 走的是哪种传输」。
    pub fn bot_transport(&self, self_id: i64) -> Option<TransportKind> {
        self.transports
            .iter()
            .find(|t| t.bot_ids().contains(&self_id))
            .map(|t| t.kind())
    }

    /// 选定一条传输来执行 `call`。
    fn pick(&self, self_id: i64) -> Result<&Arc<dyn OneBotTransport>> {
        if self.transports.is_empty() {
            bail!("onebot: no transport configured");
        }

        if self_id != 0 {
            // 优先找真正声明拥有该 bot 的传输
            if let Some(t) = self
                .transports
                .iter()
                .find(|t| t.bot_ids().contains(&self_id))
            {
                return Ok(t);
            }
            // 单传输部署：还没完成登录握手时 bot_ids 可能为空，
            // 此时把请求交给唯一的传输是合理的（它自己会拒绝或排队）。
            if self.transports.len() == 1 {
                return Ok(&self.transports[0]);
            }
            bail!("onebot: no transport serves self_id {self_id}");
        }

        // self_id == 0：只在唯一传输时才可推断
        match self.transports.len() {
            1 => Ok(&self.transports[0]),
            n => bail!("onebot: self_id is required when {n} transports are configured"),
        }
    }

    /// 发起 action。
    pub async fn call(&self, self_id: i64, action: &str, params: Value) -> Result<ApiResponse> {
        let transport = self.pick(self_id)?;
        if !transport.kind().can_call() {
            bail!(
                "onebot: transport '{}' is inbound-only and cannot call",
                transport.kind().as_str()
            );
        }
        transport.call(self_id, action, params).await
    }
}

/// 反向 WebSocket 传输适配器。
///
/// 把既有的 [`crate::onebot::reversews::Server`] 包装成 [`OneBotTransport`]：
/// 只是转调，不改动任何既有行为 —— 这是「重构 reverse_ws 为一种传输」的第一小步，
/// 目的是让上层能用统一的 `OneBotTransports` 容器管理它。
pub struct ReverseWsTransport {
    server: Arc<crate::onebot::reversews::Server>,
    /// 已识别提供者：首次成功调用后惰性探测。
    provider: std::sync::Arc<std::sync::Mutex<Option<nyanyabot_connect::platform::ImProvider>>>,
    /// 防并发重复探测。
    detecting: tokio::sync::Mutex<()>,
}

impl ReverseWsTransport {
    pub fn new(server: Arc<crate::onebot::reversews::Server>) -> Self {
        Self {
            server,
            provider: std::sync::Arc::new(std::sync::Mutex::new(None)),
            detecting: tokio::sync::Mutex::new(()),
        }
    }

    /// 惰性探测提供者：第一次有效 `call` 时经反向 WS 通道发 `get_version_info`。
    ///
    /// 用 `server.call` 而不是 `self.call` 避免自递归。
    async fn ensure_provider_detected(&self) {
        if self.provider.lock().expect("provider mutex").is_some() {
            return;
        }
        let _guard = self.detecting.lock().await;
        if self.provider.lock().expect("provider mutex").is_some() {
            return;
        }

        if let Ok(resp) = self.server.call("get_version_info", Value::Null).await {
            let detected = nyanyabot_connect::platform::provider_from_version_info(&resp.data);
            tracing::debug!(
                provider = detected.name(),
                "reverse_ws: provider identified"
            );
            *self.provider.lock().expect("provider mutex") = Some(detected);
        }
    }
}

#[async_trait]
impl OneBotTransport for ReverseWsTransport {
    fn kind(&self) -> TransportKind {
        TransportKind::ReverseWs
    }

    fn bot_ids(&self) -> Vec<i64> {
        self.server.get_bot_ids()
    }

    async fn call(&self, self_id: i64, action: &str, params: Value) -> Result<ApiResponse> {
        // ── 平台差异拦截（与 Connect 共用同一份表）──
        self.ensure_provider_detected().await;
        {
            let guard = self.provider.lock().expect("provider mutex");
            if let Some(detected) = guard.as_ref()
                && !nyanyabot_connect::platform::ProviderQuirks::of(detected).supports(action)
            {
                let name = detected.name().to_string();
                return Ok(ApiResponse {
                    status: "failed".to_string(),
                    retcode: crate::protocol::UNSUPPORTED_ACTION_RETCODE,
                    msg: format!("action '{}' is not supported by {name}", action),
                    ..Default::default()
                });
            }
        }

        // 明确指定了 bot 就按 bot 走；否则退回 Server 自身的「唯一连接」推断逻辑，
        // 保持与既有调用方（如 self_id=0）完全一致的行为。
        if self_id != 0 {
            self.server.call_with_bot(self_id, action, params).await
        } else {
            self.server.call(action, params).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;

    /// 记录被调用了什么，便于断言路由结果。
    struct FakeTransport {
        kind: TransportKind,
        bots: Vec<i64>,
        calls: Mutex<Vec<(i64, String)>>,
    }

    impl FakeTransport {
        fn new(kind: TransportKind, bots: Vec<i64>) -> Arc<Self> {
            Arc::new(Self {
                kind,
                bots,
                calls: Mutex::new(Vec::new()),
            })
        }
        fn calls(&self) -> Vec<(i64, String)> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl OneBotTransport for FakeTransport {
        fn kind(&self) -> TransportKind {
            self.kind
        }
        fn bot_ids(&self) -> Vec<i64> {
            self.bots.clone()
        }
        async fn call(&self, self_id: i64, action: &str, _params: Value) -> Result<ApiResponse> {
            self.calls
                .lock()
                .unwrap()
                .push((self_id, action.to_string()));
            Ok(ApiResponse {
                status: "ok".into(),
                retcode: 0,
                msg: String::new(),
                wording: String::new(),
                data: json!({ "via": self.kind.as_str() }),
                echo: String::new(),
            })
        }
    }

    #[tokio::test]
    async fn routes_to_the_transport_that_owns_the_bot() {
        let reverse = FakeTransport::new(TransportKind::ReverseWs, vec![10001]);
        let http = FakeTransport::new(TransportKind::HttpApi, vec![20002]);
        let all = OneBotTransports::new(vec![
            reverse.clone() as Arc<dyn OneBotTransport>,
            http.clone() as Arc<dyn OneBotTransport>,
        ]);

        let resp = all.call(20002, "send_group_msg", json!({})).await.unwrap();
        assert_eq!(resp.data["via"], json!("http_api"));
        assert!(reverse.calls().is_empty(), "reverse must not be used");
        assert_eq!(http.calls().len(), 1);
    }

    #[tokio::test]
    async fn unknown_bot_with_multiple_transports_is_an_error() {
        let a = FakeTransport::new(TransportKind::ReverseWs, vec![10001]);
        let b = FakeTransport::new(TransportKind::HttpApi, vec![20002]);
        let all = OneBotTransports::new(vec![
            a as Arc<dyn OneBotTransport>,
            b as Arc<dyn OneBotTransport>,
        ]);

        // 不猜测、不回落：发消息有副作用，猜错会让消息进错群
        let err = all
            .call(99999, "send_group_msg", json!({}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no transport serves"), "{err}");
    }

    #[tokio::test]
    async fn self_id_zero_with_single_transport_is_allowed() {
        let only = FakeTransport::new(TransportKind::ReverseWs, vec![10001]);
        let all = OneBotTransports::new(vec![only.clone() as Arc<dyn OneBotTransport>]);

        // 兼容既有的「单传输 + self_id=0」调用方式
        let resp = all.call(0, "get_status", json!({})).await.unwrap();
        assert_eq!(resp.status, "ok");
        assert_eq!(only.calls(), vec![(0, "get_status".to_string())]);
    }

    #[tokio::test]
    async fn self_id_zero_with_multiple_transports_is_an_error() {
        let a = FakeTransport::new(TransportKind::ReverseWs, vec![10001]);
        let b = FakeTransport::new(TransportKind::HttpApi, vec![20002]);
        let all = OneBotTransports::new(vec![
            a as Arc<dyn OneBotTransport>,
            b as Arc<dyn OneBotTransport>,
        ]);

        let err = all.call(0, "send_group_msg", json!({})).await.unwrap_err();
        assert!(err.to_string().contains("self_id is required"), "{err}");
    }

    #[tokio::test]
    async fn priority_prefers_reverse_ws_when_both_serve_same_bot() {
        // 同一 bot 同时被反向 WS 与 HTTP API 覆盖
        let http = FakeTransport::new(TransportKind::HttpApi, vec![10001]);
        let reverse = FakeTransport::new(TransportKind::ReverseWs, vec![10001]);
        // 故意把 http 放在前面，验证排序与声明顺序无关
        let all = OneBotTransports::new(vec![
            http.clone() as Arc<dyn OneBotTransport>,
            reverse.clone() as Arc<dyn OneBotTransport>,
        ]);

        let resp = all.call(10001, "get_status", json!({})).await.unwrap();
        assert_eq!(resp.data["via"], json!("reverse_ws"));
        assert!(http.calls().is_empty());
    }

    #[tokio::test]
    async fn inbound_only_transport_cannot_call() {
        let webhook = FakeTransport::new(TransportKind::HttpWebhook, vec![10001]);
        let all = OneBotTransports::new(vec![webhook as Arc<dyn OneBotTransport>]);

        let err = all.call(10001, "send_msg", json!({})).await.unwrap_err();
        assert!(err.to_string().contains("inbound-only"), "{err}");
    }

    #[tokio::test]
    async fn no_transport_is_an_error_not_a_silent_ok() {
        let all = OneBotTransports::new(vec![]);
        assert!(all.is_empty());
        let err = all.call(10001, "get_status", json!({})).await.unwrap_err();
        assert!(err.to_string().contains("no transport configured"), "{err}");
    }

    #[test]
    fn all_bot_ids_are_deduped_and_sorted() {
        let a = FakeTransport::new(TransportKind::ReverseWs, vec![30003, 10001]);
        let b = FakeTransport::new(TransportKind::HttpApi, vec![10001, 20002]);
        let all = OneBotTransports::new(vec![
            a as Arc<dyn OneBotTransport>,
            b as Arc<dyn OneBotTransport>,
        ]);

        assert_eq!(all.all_bot_ids(), vec![10001, 20002, 30003]);
    }

    #[test]
    fn bot_transport_reports_highest_priority_kind() {
        let http = FakeTransport::new(TransportKind::HttpApi, vec![10001]);
        let reverse = FakeTransport::new(TransportKind::ReverseWs, vec![10001]);
        let all = OneBotTransports::new(vec![
            http as Arc<dyn OneBotTransport>,
            reverse as Arc<dyn OneBotTransport>,
        ]);

        assert_eq!(all.bot_transport(10001), Some(TransportKind::ReverseWs));
        assert_eq!(all.bot_transport(99999), None);
    }

    #[test]
    fn priority_order_is_explicit() {
        assert!(TransportKind::ReverseWs.priority() < TransportKind::ForwardWs.priority());
        assert!(TransportKind::ForwardWs.priority() < TransportKind::HttpApi.priority());
        assert_eq!(TransportKind::HttpWebhook.priority(), 3);
    }

    #[test]
    fn webhook_is_the_only_inbound_only_kind() {
        assert!(!TransportKind::HttpWebhook.can_call());
        assert!(TransportKind::ReverseWs.can_call());
        assert!(TransportKind::ForwardWs.can_call());
        assert!(TransportKind::HttpApi.can_call());
    }

    // ==================== ReverseWsTransport ====================

    /// 反向 WS 传输 + 它包着的 Server。Store 只在构造期落盘，
    /// 因此 TempDir 可以在这里安全释放（测试不会写配置）。
    fn reverse_ws_transport() -> (ReverseWsTransport, Arc<crate::onebot::reversews::Server>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = crate::onebot::reversews::Server::new(
            crate::config::Store::new(dir.path()).expect("store"),
            crate::stats::Stats::new(),
        );
        (ReverseWsTransport::new(server.clone()), server)
    }

    #[tokio::test]
    async fn reverse_ws_transport_reports_its_kind_and_the_server_bot_list() {
        let (transport, server) = reverse_ws_transport();
        assert_eq!(transport.kind(), TransportKind::ReverseWs);
        assert!(
            transport.bot_ids().is_empty(),
            "没有连接时不该声称持有 bot，否则 /api/bots 会列出幽灵账号"
        );
        assert_eq!(transport.bot_ids(), server.get_bot_ids());
    }

    #[tokio::test(start_paused = true)]
    async fn reverse_ws_call_waits_the_identify_window_for_an_explicit_self_id() {
        let (transport, _server) = reverse_ws_transport();
        let started = tokio::time::Instant::now();
        let err = transport
            .call(10001, "get_status", json!({}))
            .await
            .expect_err("没有连接时必须失败");
        assert_eq!(err.to_string(), "bot not connected: 10001");
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(2_000),
            "显式 self_id 应获得识别窗口的保护"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn reverse_ws_call_with_zero_self_id_skips_the_identify_window() {
        // 现状（值得注意的不对称）：self_id=0 走 Server::call 的「唯一连接」推断，
        // 那条路径**没有**识别窗口保护，因此连接刚建立、还没完成 get_login_info 时
        // 用 self_id=0 出站仍会立刻失败。需要窗口保护的调用方必须显式传 self_id。
        let (transport, _server) = reverse_ws_transport();
        let started = tokio::time::Instant::now();
        let err = transport
            .call(0, "get_status", json!({}))
            .await
            .expect_err("零连接必须失败");
        assert_eq!(err.to_string(), "no onebot connection");
        assert_eq!(
            started.elapsed(),
            std::time::Duration::ZERO,
            "self_id=0 不该等 2s 识别窗口"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn provider_quirks_intercept_locally_before_the_wire() {
        // 平台差异拦截：PicoOnebot 不支持群管理/戳一戳，必须在本地就以结构化
        // 失败挡下（省一次无谓往返，且插件拿到的失败语义与协议端一致）。
        use nyanyabot_connect::platform::ImProvider;
        let (transport, _server) = reverse_ws_transport();
        *transport.provider.lock().expect("provider") = Some(ImProvider::PicoOnebot);

        let started = tokio::time::Instant::now();
        for action in [
            "set_group_ban",
            "set_group_kick",
            "set_group_admin",
            "set_group_card",
            "group_poke",
            "friend_poke",
        ] {
            let resp = transport
                .call(10001, action, json!({}))
                .await
                .unwrap_or_else(|err| panic!("{action} 应返回结构化失败而不是 Err: {err}"));
            assert_eq!(resp.status, "failed", "action={action}");
            assert_eq!(
                resp.retcode,
                crate::protocol::UNSUPPORTED_ACTION_RETCODE,
                "action={action}"
            );
            assert_eq!(
                resp.msg,
                format!("action '{action}' is not supported by PicoOnebot")
            );
            // data 必须是 null：插件若读到全零对象会误判为「调用成功但结果为空」
            assert!(resp.data.is_null(), "action={action}");
        }
        assert_eq!(
            started.elapsed(),
            std::time::Duration::ZERO,
            "被本地拦下的动作不该走到 Server（否则会各等 2s 识别窗口）"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn supported_providers_are_passed_through_to_the_server() {
        use nyanyabot_connect::platform::ImProvider;
        // NapCat 支持群管理 → 不被拦截 → 走到 Server，最终因无连接失败。
        // 「失败原因是 not connected 而不是 not supported」就是没被误拦的证据。
        for provider in [
            ImProvider::NapCat,
            ImProvider::Unknown("某未收录实现".into()),
        ] {
            let (transport, _server) = reverse_ws_transport();
            let name = provider.name().to_string();
            *transport.provider.lock().expect("provider") = Some(provider);
            let err = transport
                .call(10001, "set_group_ban", json!({}))
                .await
                .expect_err("应走到 Server 并因无连接失败");
            assert_eq!(
                err.to_string(),
                "bot not connected: 10001",
                "provider={name} 不该被本地拦截"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_undetected_provider_does_not_block_anything() {
        // provider 还没探测到（None）时必须照常放行：
        // 探测失败不能让所有 action 都变成「不支持」。
        let (transport, _server) = reverse_ws_transport();
        assert!(transport.provider.lock().expect("provider").is_none());
        let err = transport
            .call(10001, "set_group_ban", json!({}))
            .await
            .expect_err("无连接时失败原因应是 not connected");
        assert_eq!(err.to_string(), "bot not connected: 10001");
    }

    #[tokio::test(start_paused = true)]
    async fn the_probe_itself_never_breaks_the_call_when_nothing_is_connected() {
        // ensure_provider_detected 走 Server::call；零连接时它只是失败，
        // 不能把失败传染给真正的业务调用（业务调用的错误必须是自己的那条）。
        let (transport, _server) = reverse_ws_transport();
        let err = transport
            .call(0, "get_status", json!({}))
            .await
            .expect_err("应失败");
        assert_eq!(err.to_string(), "no onebot connection");
        assert!(
            transport.provider.lock().expect("provider").is_none(),
            "探测失败不该写入一个 Unknown 把后续调用永久钉死"
        );
    }

    // ==================== 传输集合的对外视图 ====================

    #[test]
    fn new_normalises_the_list_into_priority_order() {
        // 构造期就按 priority 稳定排序，`kinds()` 因此回显的是**优先级顺序**而非声明顺序。
        // 这正是 pick/bot_transport 与声明顺序无关的根因；WebUI 若直接展示 kinds()，
        // 看到的也是「谁优先」而不是「用户先写哪个」。
        let all = OneBotTransports::new(vec![
            FakeTransport::new(TransportKind::HttpApi, vec![]) as Arc<dyn OneBotTransport>,
            FakeTransport::new(TransportKind::HttpWebhook, vec![]) as Arc<dyn OneBotTransport>,
            FakeTransport::new(TransportKind::ForwardWs, vec![]) as Arc<dyn OneBotTransport>,
        ]);
        assert_eq!(
            all.kinds(),
            vec![
                TransportKind::ForwardWs,
                TransportKind::HttpApi,
                TransportKind::HttpWebhook
            ],
            "kinds() 必须按优先级升序"
        );
        // 同优先级的条目保持相对顺序（稳定排序）
        let dupes = OneBotTransports::new(vec![
            FakeTransport::new(TransportKind::HttpApi, vec![]) as Arc<dyn OneBotTransport>,
            FakeTransport::new(TransportKind::ReverseWs, vec![]) as Arc<dyn OneBotTransport>,
            FakeTransport::new(TransportKind::HttpApi, vec![]) as Arc<dyn OneBotTransport>,
        ]);
        assert_eq!(
            dupes.kinds(),
            vec![
                TransportKind::ReverseWs,
                TransportKind::HttpApi,
                TransportKind::HttpApi
            ]
        );
        assert_eq!(dupes.len(), 3);
        assert!(OneBotTransports::new(vec![]).kinds().is_empty());
    }

    #[test]
    fn as_str_is_the_stable_wire_and_ui_name_of_each_kind() {
        // 这些字符串出现在 `/api/bots` 的 via 字段与错误文案里，是对外契约
        for (kind, want) in [
            (TransportKind::ReverseWs, "reverse_ws"),
            (TransportKind::ForwardWs, "forward_ws"),
            (TransportKind::HttpApi, "http_api"),
            (TransportKind::HttpWebhook, "http_webhook"),
        ] {
            assert_eq!(kind.as_str(), want);
            assert_eq!(
                kind.can_call(),
                want != "http_webhook",
                "{want} 的 can_call 与 as_str 不一致"
            );
        }
    }

    #[tokio::test]
    async fn an_inbound_only_transport_still_advertises_its_bots() {
        // 现状：webhook 是只入站的，但它的 bot_ids 仍会出现在 all_bot_ids() 里，
        // 于是 WebUI 会列出这个 bot，而任何出站调用都会得到 inbound-only 错误。
        // 这条把「可列出 ≠ 可调用」固定下来，避免有人误以为列出来就能发。
        let webhook = FakeTransport::new(TransportKind::HttpWebhook, vec![10001]);
        let all = OneBotTransports::new(vec![webhook as Arc<dyn OneBotTransport>]);
        assert_eq!(all.all_bot_ids(), vec![10001]);
        assert_eq!(all.bot_transport(10001), Some(TransportKind::HttpWebhook));
        let err = all
            .call(10001, "get_status", json!({}))
            .await
            .expect_err("只入站传输不能出站");
        assert!(
            err.to_string()
                .contains("transport 'http_webhook' is inbound-only and cannot call"),
            "错误文案必须点名是哪个传输，实际 {err}"
        );
    }

    #[tokio::test]
    async fn a_single_transport_serves_unknown_bots_but_multiple_do_not() {
        // 单传输部署：bot_ids 可能因尚未登录握手而为空，此时把请求交给唯一
        // 传输是合理的；但多传输下同样的推断会发错通道，必须报错。
        let solo = FakeTransport::new(TransportKind::ForwardWs, vec![]);
        let one = OneBotTransports::new(vec![solo.clone() as Arc<dyn OneBotTransport>]);
        let resp = one
            .call(777, "get_status", json!({}))
            .await
            .expect("单传输应兜底");
        assert_eq!(resp.data["via"], json!("forward_ws"));
        assert_eq!(solo.calls(), vec![(777, "get_status".to_string())]);

        let pair = OneBotTransports::new(vec![
            solo.clone() as Arc<dyn OneBotTransport>,
            FakeTransport::new(TransportKind::HttpApi, vec![]) as Arc<dyn OneBotTransport>,
        ]);
        let err = pair
            .call(777, "get_status", json!({}))
            .await
            .expect_err("多传输且无人认领该 bot 时必须报错");
        assert!(err.to_string().contains("no transport serves"), "{err}");
    }
}
