//! 多协议适配层。
//!
//! NyaNyaBot 以 **OneBot v11 作为内部枢纽 IR**：插件看到的始终是 OneBot 形状的事件
//! JSON 与 action 名。Milky / Satori 通过本模块的 [`ProtocolAdapter`] 与宿主内的
//! OneBot 语义接口做双向翻译，因此 [`crate::dispatch`]、[`crate::pluginhost`] 与所有
//! 插件都无需感知底层协议差异。
//!
//! 三个设计约束：
//!
//! 1. **入站**：各适配器自行把原生事件归一化成 OneBot 形状的 [`Value`]，再交给同一个
//!    [`EventSink`]。
//! 2. **出站**：统一入口是 [`ProtocolRegistry::call`]，所有适配器必须把结果归一化为
//!    OneBot 的 [`ApiResponse`]（业务失败也必须以 `status`/`retcode` 表达，而不是
//!    以 Rust `Err` 返回），这样插件侧的判断逻辑在三协议下完全一致。
//! 3. **逃生门**：`call` 的 action 支持 `native:<protocol>.<action>` 前缀，绕过
//!    OneBot 语义翻译直连原生 API。

use std::sync::Arc;

use anyhow::{Result, bail};
use async_trait::async_trait;
use serde::Serialize;
use serde_json::Value;

use crate::onebot::ob11::ApiResponse;

pub mod milky;
pub mod onebot;
pub mod satori;

/// 事件接收器。所有协议的入站事件最终都汇入同一个 sink。
pub type EventSink = Arc<dyn Fn(Value) + Send + Sync>;

/// 协议种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ProtocolKind {
    OneBot,
    Milky,
    Satori,
}

impl ProtocolKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OneBot => "onebot",
            Self::Milky => "milky",
            Self::Satori => "satori",
        }
    }

    /// 宽松解析：接受配置或 action 前缀里的多种写法。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "onebot" | "onebot11" | "ob11" | "onebot_v11" => Some(Self::OneBot),
            "milky" => Some(Self::Milky),
            "satori" => Some(Self::Satori),
            _ => None,
        }
    }
}

impl std::fmt::Display for ProtocolKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 协议能力描述，供插件探测当前底层协议支持哪些功能。
#[derive(Debug, Clone, Serialize)]
pub struct Capabilities {
    pub protocol: ProtocolKind,
    /// 能力标签，例如 `group` / `private` / `temp` / `forward` / `reaction` /
    /// `file_upload` / `native_api`。
    pub features: Vec<String>,
}

impl Capabilities {
    pub fn new(protocol: ProtocolKind, features: &[&str]) -> Self {
        Self {
            protocol,
            features: features.iter().map(|s| (*s).to_string()).collect(),
        }
    }

    pub fn supports(&self, feature: &str) -> bool {
        self.features.iter().any(|f| f == feature)
    }
}

/// 统一的协议适配器。
#[async_trait]
pub trait ProtocolAdapter: Send + Sync {
    fn kind(&self) -> ProtocolKind;

    /// 当前已知的机器人账号 ID。OneBot 由 `get_login_info` 探测，Milky / Satori
    /// 来自配置或握手结果。返回空表示"暂时无法枚举"，此时按协议种类唯一定位。
    fn bot_ids(&self) -> Vec<i64>;

    /// 以 **OneBot v11 语义**调用本协议，并返回归一化后的 [`ApiResponse`]。
    ///
    /// 约定：协议层的业务失败（OneBot `retcode != 0`、Milky `retcode != 0`、
    /// Satori 的 HTTP 4xx/5xx）都应当塞进 [`ApiResponse`] 的 `status`/`retcode`
    /// 而非返回 `Err`；只有传输层故障（连接断开、超时）才返回 `Err`。
    async fn call(&self, self_id: i64, action: &str, params: Value) -> Result<ApiResponse>;

    /// 直接调用本协议原生 API，不做 OneBot 语义翻译。
    async fn call_native(&self, self_id: i64, action: &str, params: Value) -> Result<Value>;

    fn capabilities(&self) -> Capabilities;
}

/// 已注册适配器集合。
///
/// 用 `Vec` 而不是 map 是因为适配器数量极少（1~3 个），且需要按注册顺序回退。
pub struct ProtocolRegistry {
    adapters: Vec<Arc<dyn ProtocolAdapter>>,
}

impl ProtocolRegistry {
    pub fn new() -> Self {
        Self {
            adapters: Vec::new(),
        }
    }

    pub fn register(&mut self, adapter: Arc<dyn ProtocolAdapter>) {
        self.adapters.push(adapter);
    }

    pub fn is_empty(&self) -> bool {
        self.adapters.is_empty()
    }

    pub fn len(&self) -> usize {
        self.adapters.len()
    }

    pub fn adapters(&self) -> &[Arc<dyn ProtocolAdapter>] {
        &self.adapters
    }

    /// 按 `self_id` 定位适配器。
    ///
    /// 选择顺序：
    /// 1. `self_id != 0` 且某适配器声明了该账号 → 直接用它；
    /// 2. **只有一个适配器真的连上了机器人** → 用它。`self_id = 0` 的典型场景是
    ///    调用方（如 WebUI 按 id 查资料）只关心「任意一个可用机器人」，此时不该
    ///    让调用方去猜；纯 Milky / Satori 部署下 OneBot 侧 bot 列表恒为空，
    ///    若不做这层消歧就会永远报「multiple protocols」；
    /// 3. 只有一个适配器 → 用它；
    /// 4. 其余（多适配器且都连了机器人）→ 报错，要求调用方显式指定。
    pub fn resolve(&self, self_id: i64) -> Result<Arc<dyn ProtocolAdapter>> {
        if self_id != 0
            && let Some(found) = self
                .adapters
                .iter()
                .find(|a| a.bot_ids().contains(&self_id))
        {
            return Ok(found.clone());
        }

        let mut with_bots = self.adapters.iter().filter(|a| !a.bot_ids().is_empty());
        if let Some(only) = with_bots.next()
            && with_bots.next().is_none()
        {
            return Ok(only.clone());
        }

        match self.adapters.len() {
            0 => bail!("no protocol adapter registered"),
            1 => Ok(self.adapters[0].clone()),
            _ => bail!(
                "multiple protocols configured; specify self_id to select one (self_id={self_id})"
            ),
        }
    }

    /// 按协议种类定位适配器（逃生门路径使用）。
    pub fn resolve_kind(
        &self,
        kind: ProtocolKind,
        self_id: i64,
    ) -> Result<Arc<dyn ProtocolAdapter>> {
        let Some(adapter) = self.adapters.iter().find(|a| a.kind() == kind) else {
            bail!("protocol '{kind}' is not configured");
        };
        let ids = adapter.bot_ids();
        if self_id != 0 && !ids.is_empty() && !ids.contains(&self_id) {
            bail!("protocol '{kind}' has no bot with self_id={self_id}");
        }
        Ok(adapter.clone())
    }

    /// 统一出站入口。
    ///
    /// 支持 `native:<protocol>.<action>` 逃生门前缀，其余 action 按 OneBot 语义翻译。
    pub async fn call(&self, self_id: i64, action: &str, params: Value) -> Result<ApiResponse> {
        if let Some((kind, native_action)) = parse_native_action(action) {
            let adapter = self.resolve_kind(kind, self_id)?;
            let data = adapter.call_native(self_id, native_action, params).await?;
            return Ok(ApiResponse {
                status: "ok".to_string(),
                retcode: 0,
                data,
                ..Default::default()
            });
        }
        let adapter = self.resolve(self_id)?;
        adapter.call(self_id, action, params).await
    }

    /// 直接走原生调用，不做 `native:` 前缀解析。
    pub async fn call_native(
        &self,
        kind: ProtocolKind,
        self_id: i64,
        action: &str,
        params: Value,
    ) -> Result<Value> {
        self.resolve_kind(kind, self_id)?
            .call_native(self_id, action, params)
            .await
    }

    pub fn capabilities(&self) -> Vec<Capabilities> {
        self.adapters.iter().map(|a| a.capabilities()).collect()
    }
}

impl Default for ProtocolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// 解析逃生门 action：`native:<protocol>.<action>`。
///
/// 只在**第一个** `.` 处切分，因为 Satori 的 action 自身带点号命名空间：
///
/// - `native:milky.get_cookies` → (`Milky`, `get_cookies`)
/// - `native:satori.message.create` → (`Satori`, `message.create`)
pub fn parse_native_action(action: &str) -> Option<(ProtocolKind, &str)> {
    let rest = action.strip_prefix("native:")?;
    let (proto, tail) = rest.split_once('.')?;
    let kind = ProtocolKind::parse(proto)?;
    if tail.is_empty() {
        return None;
    }
    Some((kind, tail))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_kind_roundtrip() {
        for kind in [ProtocolKind::OneBot, ProtocolKind::Milky, ProtocolKind::Satori] {
            assert_eq!(ProtocolKind::parse(kind.as_str()), Some(kind));
        }
        assert_eq!(ProtocolKind::parse("OneBot11"), Some(ProtocolKind::OneBot));
        assert_eq!(ProtocolKind::parse("OB11"), Some(ProtocolKind::OneBot));
        assert_eq!(ProtocolKind::parse("unknown"), None);
    }

    #[test]
    fn native_action_parsing() {
        assert_eq!(
            parse_native_action("native:milky.get_cookies"),
            Some((ProtocolKind::Milky, "get_cookies"))
        );
        // Satori 的点号命名空间必须原样保留
        assert_eq!(
            parse_native_action("native:satori.message.create"),
            Some((ProtocolKind::Satori, "message.create"))
        );
        assert_eq!(
            parse_native_action("native:onebot.get_group_list"),
            Some((ProtocolKind::OneBot, "get_group_list"))
        );
        // 普通 action 不受影响
        assert_eq!(parse_native_action("send_group_msg"), None);
        // 非法前缀/空 action
        assert_eq!(parse_native_action("native:unknown.foo"), None);
        assert_eq!(parse_native_action("native:milky."), None);
        assert_eq!(parse_native_action("native:milky"), None);
    }

    #[test]
    fn capabilities_supports() {
        let caps = Capabilities::new(ProtocolKind::Milky, &["group", "private"]);
        assert!(caps.supports("group"));
        assert!(!caps.supports("temp"));
    }

    #[test]
    fn empty_registry_resolve_fails() {
        let reg = ProtocolRegistry::new();
        assert!(reg.is_empty());
        assert!(reg.resolve(0).is_err());
        assert!(reg.resolve_kind(ProtocolKind::OneBot, 0).is_err());
    }

    /// 测试用适配器：只关心协议种类与机器人列表。
    struct FakeAdapter {
        kind: ProtocolKind,
        ids: Vec<i64>,
    }

    #[async_trait]
    impl ProtocolAdapter for FakeAdapter {
        fn kind(&self) -> ProtocolKind {
            self.kind
        }
        fn bot_ids(&self) -> Vec<i64> {
            self.ids.clone()
        }
        // 返回值带上协议、action 与路由路径，便于断言「请求被路由到了哪条分支」。
        async fn call(&self, self_id: i64, action: &str, _params: Value) -> Result<ApiResponse> {
            Ok(ApiResponse {
                status: "ok".to_string(),
                retcode: 0,
                data: serde_json::json!({
                    "via": "call",
                    "protocol": self.kind.as_str(),
                    "action": action,
                    "self_id": self_id,
                }),
                ..Default::default()
            })
        }
        async fn call_native(&self, self_id: i64, action: &str, _params: Value) -> Result<Value> {
            Ok(serde_json::json!({
                "via": "call_native",
                "protocol": self.kind.as_str(),
                "action": action,
                "self_id": self_id,
            }))
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities::new(self.kind, &[])
        }
    }

    #[test]
    fn resolve_prefers_the_only_adapter_with_bots() {
        // 纯 Milky 部署：OneBot 没连任何机器人，只有 Milky 报了 self_id。
        // 此时 WebUI / 插件传 self_id=0 也必须能定位到 Milky，而不是报
        // 「multiple protocols」——这是端到端实测暴露的真实回归。
        let mut reg = ProtocolRegistry::new();
        reg.register(Arc::new(FakeAdapter {
            kind: ProtocolKind::OneBot,
            ids: vec![],
        }));
        reg.register(Arc::new(FakeAdapter {
            kind: ProtocolKind::Milky,
            ids: vec![10001],
        }));

        assert_eq!(reg.resolve(0).expect("resolve").kind(), ProtocolKind::Milky);
        assert_eq!(
            reg.resolve(10001).expect("resolve").kind(),
            ProtocolKind::Milky
        );
    }

    #[test]
    fn resolve_errors_when_multiple_adapters_have_bots() {
        let mut reg = ProtocolRegistry::new();
        reg.register(Arc::new(FakeAdapter {
            kind: ProtocolKind::OneBot,
            ids: vec![111],
        }));
        reg.register(Arc::new(FakeAdapter {
            kind: ProtocolKind::Milky,
            ids: vec![222],
        }));

        // 两家都连了机器人，self_id=0 无法判定 → 必须报错要求显式指定
        assert!(reg.resolve(0).is_err());
        assert_eq!(
            reg.resolve(111).expect("onebot").kind(),
            ProtocolKind::OneBot
        );
        assert_eq!(reg.resolve(222).expect("milky").kind(), ProtocolKind::Milky);
    }

    #[test]
    fn resolve_falls_back_to_sole_adapter_without_bots() {
        let mut reg = ProtocolRegistry::new();
        reg.register(Arc::new(FakeAdapter {
            kind: ProtocolKind::OneBot,
            ids: vec![],
        }));
        assert_eq!(reg.resolve(0).expect("resolve").kind(), ProtocolKind::OneBot);
    }

    /// 「OneBot 没连、Milky 连了」——最贴近纯 Milky 部署的形态。
    fn registry_with_milky() -> ProtocolRegistry {
        let mut reg = ProtocolRegistry::new();
        reg.register(Arc::new(FakeAdapter {
            kind: ProtocolKind::OneBot,
            ids: vec![],
        }));
        reg.register(Arc::new(FakeAdapter {
            kind: ProtocolKind::Milky,
            ids: vec![10001],
        }));
        reg
    }

    #[tokio::test]
    async fn call_routes_to_resolved_adapter() {
        let reg = registry_with_milky();
        let resp = reg
            .call(0, "send_group_msg", serde_json::json!({}))
            .await
            .expect("call");
        assert_eq!(resp.status, "ok");
        assert_eq!(resp.retcode, 0);
        assert_eq!(resp.data["via"], "call");
        assert_eq!(resp.data["protocol"], "milky");
        assert_eq!(resp.data["action"], "send_group_msg");
        // self_id 原样透传，由适配器决定具体用哪个账号
        assert_eq!(resp.data["self_id"], 0);
    }

    #[tokio::test]
    async fn call_native_prefix_bypasses_translation() {
        let reg = registry_with_milky();
        let resp = reg
            .call(
                0,
                "native:milky.get_cookies",
                serde_json::json!({"domain": "qun.qq.com"}),
            )
            .await
            .expect("call");
        // 逃生门：走 call_native，action 已剥掉前缀
        assert_eq!(resp.data["via"], "call_native");
        assert_eq!(resp.data["protocol"], "milky");
        assert_eq!(resp.data["action"], "get_cookies");
        // 外层仍统一包装成成功的 ApiResponse，插件侧无需区分
        assert_eq!(resp.status, "ok");
        assert_eq!(resp.retcode, 0);
    }

    #[tokio::test]
    async fn call_native_keeps_satori_dotted_action() {
        let mut reg = ProtocolRegistry::new();
        reg.register(Arc::new(FakeAdapter {
            kind: ProtocolKind::Satori,
            ids: vec![10001],
        }));
        let resp = reg
            .call(0, "native:satori.message.create", serde_json::json!({}))
            .await
            .expect("call");
        // 点号命名空间必须原样保留（只在第一个 . 切分）
        assert_eq!(resp.data["action"], "message.create");
        assert_eq!(resp.data["protocol"], "satori");
    }

    #[tokio::test]
    async fn call_native_unknown_protocol_errors() {
        let reg = registry_with_milky();
        // 未注册 satori，走 native:satori.* 必须明确报错而不是静默失败
        assert!(
            reg.call(0, "native:satori.message.create", serde_json::json!({}))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn call_native_rejects_foreign_self_id() {
        let reg = registry_with_milky();
        // Milky 只声明了 10001，指定别的账号必须报错
        assert!(
            reg.call(99999, "native:milky.get_cookies", serde_json::json!({}))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn call_native_by_kind_direct() {
        let reg = registry_with_milky();
        let data = reg
            .call_native(ProtocolKind::Milky, 10001, "get_cookies", serde_json::json!({}))
            .await
            .expect("call_native");
        assert_eq!(data["via"], "call_native");
        assert_eq!(data["action"], "get_cookies");
    }

    #[test]
    fn capabilities_lists_every_adapter() {
        let reg = registry_with_milky();
        let caps = reg.capabilities();
        assert_eq!(caps.len(), 2);
        assert_eq!(caps[0].protocol, ProtocolKind::OneBot);
        assert_eq!(caps[1].protocol, ProtocolKind::Milky);
    }

    #[test]
    fn resolve_kind_rejects_unknown_bot_or_protocol() {
        let reg = registry_with_milky();
        // 协议存在但 self_id 不属于它
        assert!(reg.resolve_kind(ProtocolKind::Milky, 99999).is_err());
        // 协议压根没注册
        assert!(reg.resolve_kind(ProtocolKind::Satori, 0).is_err());
        // 正常命中
        assert_eq!(
            reg.resolve_kind(ProtocolKind::Milky, 10001)
                .expect("kind")
                .kind(),
            ProtocolKind::Milky
        );
    }

    #[test]
    fn registry_len_tracks_registrations() {
        let mut reg = ProtocolRegistry::new();
        assert_eq!(reg.len(), 0);
        reg.register(Arc::new(FakeAdapter {
            kind: ProtocolKind::OneBot,
            ids: vec![],
        }));
        assert_eq!(reg.len(), 1);
        assert!(!reg.is_empty());
    }
}
