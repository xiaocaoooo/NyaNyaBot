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
        let mut ids: Vec<i64> = self
            .transports
            .iter()
            .flat_map(|t| t.bot_ids())
            .collect();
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
            n => bail!(
                "onebot: self_id is required when {n} transports are configured"
            ),
        }
    }

    /// 发起 action。
    pub async fn call(
        &self,
        self_id: i64,
        action: &str,
        params: Value,
    ) -> Result<ApiResponse> {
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
            let detected =
                nyanyabot_connect::platform::provider_from_version_info(&resp.data);
            tracing::debug!(provider = detected.name(), "reverse_ws: provider identified");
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
        let err = all.call(99999, "send_group_msg", json!({})).await.unwrap_err();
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
        assert!(
            TransportKind::ReverseWs.priority() < TransportKind::ForwardWs.priority()
        );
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
}