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

pub mod connect;
pub mod milky;
pub mod onebot;
pub mod satori;

/// 事件接收器。所有协议的入站事件最终都汇入同一个 sink。
pub type EventSink = Arc<dyn Fn(Value) + Send + Sync>;

/// 「动作在当前协议下不支持」的统一失败响应。
///
/// # 为什么必须是 `Ok(ApiResponse)` 而不是 `Err`
///
/// 插件的 `call_onebot` 返回值经 gRPC 传来：若适配器返回 `Err`，宿主会把它转成
/// **gRPC `Status::internal`**；而 OneBot 侧对不存在的 action 返回的是结构化
/// `{"status":"failed","retcode":1404}`。
///
/// 同一个插件代码，在 OneBot 下拿到 JSON、在 Milky/Satori 下拿到 gRPC 异常 ——
/// 这就等于**让插件感知到了底层协议**，违背「插件无感」的设计目标。
///
/// 因此凡是「协议不支持」这类**业务性失败**，一律归一化成结构化响应。
pub const UNSUPPORTED_ACTION_RETCODE: i64 = 1404;

/// 内建动作：返回当前已注册适配器的能力列表。
///
/// 插件可用 `call_onebot("get_capabilities", {})` 查询，据此决定某项操作是否值得发起，
/// 而不是靠「调用失败」来猜。
pub const GET_CAPABILITIES_ACTION: &str = "get_capabilities";

/// 判断一个错误是否是「动作不支持」。
///
/// 各适配器的 `translate_action` 在遇到未映射的 action 时统一以
/// `unsupported action '<name>' ...` 形式 `bail!`，本函数据此识别。
pub fn is_unsupported_action(err: &anyhow::Error) -> bool {
    let msg = err.to_string();
    // 各适配器措辞不同，这里按「语义标记」判断，而不是死抠单一文案：
    // - Milky:   "unsupported action '<x>' on milky"
    // - Satori:  "satori: no mapping for onebot action '<x>'"
    //            "satori: action '<x>' has no satori equivalent ..."
    msg.contains("unsupported action")
        || msg.contains("no mapping for onebot action")
        || msg.contains("has no satori equivalent")
}

/// 构造「动作不支持」的结构化失败响应。
pub fn unsupported_action_response(action: &str, protocol: &str) -> ApiResponse {
    ApiResponse {
        status: "failed".to_string(),
        retcode: UNSUPPORTED_ACTION_RETCODE,
        msg: format!("action '{action}' is not supported by {protocol} adapter"),
        wording: "该协议不支持此动作".to_string(),
        data: Value::Null,
        echo: String::new(),
    }
}

/// 协议种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ProtocolKind {
    OneBot,
    Milky,
    Satori,
    /// NyaNyaBotConnect：自有协议 + 应用层加密的桥接端点。
    ///
    /// 对 NyaNyaBot 而言它就是普通适配器（连出去、收 OneBot 形状的事件）；
    /// 协议差异封装在 Connect 侧，宿主不需要感知。
    Connect,
}

impl ProtocolKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OneBot => "onebot",
            Self::Milky => "milky",
            Self::Satori => "satori",
            Self::Connect => "connect",
        }
    }

    /// 宽松解析：接受配置或 action 前缀里的多种写法。
    ///
    /// ⚠️ 必须覆盖**所有**可能出现在 `native:<proto>.<action>` 里的协议名。
    /// 漏一个不会报错，而是让 `parse_native_action` 返回 `None`，请求被静默降级成
    /// 普通 action 路由到错误的适配器 —— 排查成本极高。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "onebot" | "onebot11" | "ob11" | "onebot_v11" => Some(Self::OneBot),
            "milky" => Some(Self::Milky),
            "satori" => Some(Self::Satori),
            "connect" | "nyanyabotconnect" | "nyanyabot_connect" => Some(Self::Connect),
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

    /// 按 `group_id` 查群名。
    ///
    /// 只有具备该能力的适配器（如 OneBot 有群列表缓存）才返回 `Some`；
    /// 其余返回 `None`，由 [`ProtocolRegistry::lookup_group_name`] 继续尝试下一个。
    /// 提供默认实现是为了不破坏既有适配器。
    fn group_name(&self, _group_id: i64) -> Option<String> {
        None
    }

    /// 供 WebUI 展示的 bot 列表。
    ///
    /// 默认实现从 [`Self::bot_ids`] 合成最简信息；具备更丰富元数据的适配器
    /// （如 OneBot 有昵称、对端地址、群列表）应当覆写。
    fn bots(&self) -> Vec<BotView> {
        self.bot_ids()
            .into_iter()
            .map(|self_id| BotView {
                self_id,
                protocol: self.kind(),
                online: true,
                ..Default::default()
            })
            .collect()
    }
}

/// WebUI 用的机器人视图。
///
/// 字段刻意保持与改造前 `api_bots` 输出一致（`remote_addr` / `groups` 等），
/// 避免前端 `<Dashboard />` 与 `use-info-cache` 因字段缺失而报错。
/// 非 OneBot 协议填默认值（空字符串 / 空数组）。
#[derive(Clone, Debug, Serialize)]
pub struct BotView {
    pub self_id: i64,
    pub protocol: ProtocolKind,
    pub nickname: String,
    /// 对端地址。OneBot 下是 WS 连接来源；其它协议可填 endpoint 或留空。
    pub remote_addr: String,
    /// RFC3339；`None` 时前端显示为空。
    pub connected_at: Option<String>,
    pub online: bool,
    pub group_count: usize,
    pub groups: Vec<GroupView>,
}

impl Default for BotView {
    /// `ProtocolKind` 没有（也不该有）`Default`，这里显式给一个中性默认值。
    fn default() -> Self {
        Self {
            self_id: 0,
            protocol: ProtocolKind::OneBot,
            nickname: String::new(),
            remote_addr: String::new(),
            connected_at: None,
            online: true,
            group_count: 0,
            groups: Vec::new(),
        }
    }
}

/// WebUI 用的群视图，字段与 `onebot::reversews::Group` 对齐。
#[derive(Clone, Debug, Default, Serialize)]
pub struct GroupView {
    pub group_id: i64,
    pub group_name: String,
    pub member_count: i64,
    pub max_member_count: i64,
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

    /// 聚合所有适配器声明的 bot id（去重、升序）。
    ///
    /// 用于「需要看全局有哪些机器人」的场景：dispatch 的自机过滤、WebUI 的 bot 列表。
    /// 之前的实现只查反向 WS 的连接表，导致纯 Milky / Satori / Connect 部署下
    /// 拿不到任何 id —— 自机过滤失效会让机器人响应自己发出的命令，形成回环。
    pub fn all_bot_ids(&self) -> Vec<i64> {
        let mut ids: Vec<i64> = self
            .adapters
            .iter()
            .flat_map(|adapter| adapter.bot_ids())
            .collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// 按 `group_id` 反查群名，跨全部适配器取第一个非空结果。
    ///
    /// 不具备群列表能力的协议直接返回 `None`，因此这里会自然跳过。
    pub fn lookup_group_name(&self, group_id: i64) -> Option<String> {
        self.adapters
            .iter()
            .filter_map(|adapter| adapter.group_name(group_id))
            .find(|name| !name.trim().is_empty())
    }

    /// 聚合各适配器的 bot 列表，供 WebUI 展示。
    ///
    /// 早先 WebUI 只查 `reverse_ws.get_bots()`，纯 Milky / Satori / Connect
    /// 部署下会显示「0 个机器人」，即使协议其实已连上。
    pub fn all_bots(&self) -> Vec<BotView> {
        self.adapters
            .iter()
            .flat_map(|adapter| adapter.bots())
            .collect()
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
        // 内建动作：查询当前可用的协议能力。
        //
        // 刻意做成「动作」而不是新增 gRPC RPC：插件无需改 proto 就能用，
        // 也不必为了解协议能力去学一套新接口 —— 它仍然只是在调 OneBot 动作。
        if action == GET_CAPABILITIES_ACTION {
            return Ok(ApiResponse {
                status: "ok".to_string(),
                retcode: 0,
                data: serde_json::to_value(self.capabilities()).unwrap_or(Value::Null),
                ..Default::default()
            });
        }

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
mod unsupported_action_tests {
    use super::*;

    #[test]
    fn marker_matches_adapter_style_errors() {
        let err = anyhow::anyhow!("unsupported action 'set_group_card' on milky");
        assert!(is_unsupported_action(&err));
    }

    #[test]
    fn ordinary_errors_are_not_marked_unsupported() {
        let err = anyhow::anyhow!("connection refused");
        assert!(!is_unsupported_action(&err));
    }

    #[tokio::test]
    async fn get_capabilities_action_returns_registered_adapters() {
        use crate::onebot::reversews::Server as ReverseWsServer;
        use crate::protocol::onebot::OneBotAdapter;
        use crate::stats::Stats;
        use std::sync::Arc;

        let store = crate::config::Store::new(std::env::temp_dir()).expect("store");
        let server = ReverseWsServer::new(store, Stats::new());
        let mut reg = ProtocolRegistry::new();
        reg.register(Arc::new(OneBotAdapter::new(server)));

        let resp = reg
            .call(0, GET_CAPABILITIES_ACTION, Value::Null)
            .await
            .expect("builtin action must succeed");

        assert_eq!(resp.status, "ok");
        let arr = resp
            .data
            .as_array()
            .expect("capabilities should be an array");
        assert!(!arr.is_empty(), "至少应包含 OneBot 适配器");
    }

    /// 跨适配器一致性：**同一逻辑事件**经不同协议归一化后，
    /// 插件依赖的关键字段必须同形同类型。
    ///
    /// 这是「插件无感」最直接的证明：插件只认这些字段，
    /// 只要三个协议产出的结构一致，它就不需要知道自己跑在哪。
    #[test]
    fn adapters_produce_same_plugin_facing_shape() {
        // Milky：群消息（群 123456 / 用户 999 / message_seq 777）
        let milky_raw = serde_json::json!({
            "time": 1_700_000_000i64,
            "self_id": 10_000i64,
            "event_type": "message_receive",
            "data": {
                "message_scene": "group",
                "peer_id": 123_456i64,
                "message_seq": 777i64,
                "sender_id": 999i64,
                "time": 1_700_000_000i64,
                "segments": [
                    {"type": "mention", "data": {"user_id": 10_000i64, "name": "bot"}},
                    {"type": "text", "data": {"text": " 你好"}}
                ],
                "group": {"group_id": 123_456i64, "group_name": "测试群"},
                "group_member": {
                    "user_id": 999i64, "nickname": "小明", "card": "小明明",
                    "role": "admin", "group_id": 123_456i64
                }
            }
        });

        // Satori：等价群消息（群 123456 / 用户 999 / message.id 700）
        let satori_raw = serde_json::json!({
            "id": 1,
            "type": "message-created",
            "platform": "test",
            "self_id": 10_000i64,
            "timestamp": 1_700_000_000_000i64,
            "channel": {"id": "123456", "type": 0},
            "user": {"id": "999", "name": "小明"},
            "message": {
                "id": "700",
                "elements": [
                    {"type": "at", "attrs": {"id": "10000"}},
                    {"type": "text", "attrs": {"content": " 你好"}}
                ]
            }
        });

        let milky = crate::protocol::milky::translate::translate_event(&milky_raw, 10_000)
            .expect("milky should translate");
        let satori = nyanyabot_connect::satori_translate::translate_event(&satori_raw, 10_000)
            .expect("satori should translate");

        for (name, ev) in [("milky", &milky), ("satori", &satori)] {
            // 1) 事件判别：插件靠这两个字段决定怎么处理
            assert_eq!(ev["post_type"], "message", "{name}: post_type");
            assert_eq!(ev["message_type"], "group", "{name}: message_type");

            // 2) 身份字段必须是整数（插件会直接当 i64 用）
            assert!(ev["user_id"].is_i64(), "{name}: user_id 必须是整数");
            assert!(ev["group_id"].is_i64(), "{name}: group_id 必须是整数");
            assert!(ev["self_id"].is_i64(), "{name}: self_id 必须是整数");
            assert_eq!(ev["self_id"], 10_000, "{name}: self_id 值");

            // 3) CQ 码：query 插件的命令正则依赖它
            let raw = ev["raw_message"]
                .as_str()
                .expect("raw_message 必须是字符串");
            // 注意不能断言精确串：at 段可能附带 name= 等可选属性
            // （Milky 实测为 `[CQ:at,name=bot,qq=10000]`），而插件正则匹配的是
            // `\[CQ:at,[^\]]+\]` 这种「段整体」，所以只要求类型与号码都在即可。
            assert!(
                raw.contains("[CQ:at,"),
                "{name}: raw_message 缺 at 段，实际 {raw}"
            );
            assert!(
                raw.contains("10000"),
                "{name}: raw_message 缺被 @ 的号码，实际 {raw}"
            );

            // 4) 去重键：缺了会导致同一条消息被重复处理
            assert!(!ev["real_seq"].is_null(), "{name}: 缺 real_seq");
        }

        // 5) 同一逻辑事件的用户/群 id 必须一致
        assert_eq!(milky["user_id"], satori["user_id"], "user_id 应一致");
        assert_eq!(milky["group_id"], satori["group_id"], "group_id 应一致");
    }

    /// registry 聚合语义：`lookup_group_name` 与 `all_bots` 必须跨适配器聚合。
    ///
    /// 对应 `plan-registry-decoupling.md`：这两处曾经直连反向 WS，
    /// 导致纯 Milky/Satori 部署下群名恒为空、bot 列表为空。
    struct FakeAdapter {
        kind: ProtocolKind,
        bot_id: i64,
        group: Option<(i64, String)>,
    }

    #[async_trait::async_trait]
    impl ProtocolAdapter for FakeAdapter {
        fn kind(&self) -> ProtocolKind {
            self.kind
        }
        fn bot_ids(&self) -> Vec<i64> {
            vec![self.bot_id]
        }
        async fn call(
            &self,
            _self_id: i64,
            action: &str,
            _params: Value,
        ) -> anyhow::Result<ApiResponse> {
            super::unsupported_action_response(action, "fake").pipe_ok()
        }
        async fn call_native(
            &self,
            _self_id: i64,
            _action: &str,
            _params: Value,
        ) -> anyhow::Result<Value> {
            Ok(Value::Null)
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities::new(self.kind, &["group"])
        }
        fn group_name(&self, group_id: i64) -> Option<String> {
            self.group
                .as_ref()
                .filter(|(id, _)| *id == group_id)
                .map(|(_, name)| name.clone())
        }
        fn bots(&self) -> Vec<BotView> {
            vec![BotView {
                self_id: self.bot_id,
                protocol: self.kind,
                nickname: format!("bot-{}", self.bot_id),
                ..Default::default()
            }]
        }
    }

    // 小工具：把 ApiResponse 包成 Ok（FakeAdapter::call 用）
    trait PipeOk {
        fn pipe_ok(self) -> anyhow::Result<ApiResponse>;
    }
    impl PipeOk for ApiResponse {
        fn pipe_ok(self) -> anyhow::Result<ApiResponse> {
            Ok(self)
        }
    }

    #[test]
    fn registry_aggregates_group_name_across_adapters() {
        let mut reg = ProtocolRegistry::new();
        // 只有第二个适配器知道这个群名 —— 聚合必须能找到
        reg.register(std::sync::Arc::new(FakeAdapter {
            kind: ProtocolKind::OneBot,
            bot_id: 10001,
            group: None,
        }));
        reg.register(std::sync::Arc::new(FakeAdapter {
            kind: ProtocolKind::Milky,
            bot_id: 20002,
            group: Some((555, "测试群".to_string())),
        }));

        assert_eq!(reg.lookup_group_name(555), Some("测试群".to_string()));
        assert_eq!(reg.lookup_group_name(999), None, "未知群应返回 None");
    }

    #[test]
    fn registry_aggregates_bots_across_adapters() {
        let mut reg = ProtocolRegistry::new();
        reg.register(std::sync::Arc::new(FakeAdapter {
            kind: ProtocolKind::OneBot,
            bot_id: 10001,
            group: None,
        }));
        reg.register(std::sync::Arc::new(FakeAdapter {
            kind: ProtocolKind::Satori,
            bot_id: 20002,
            group: None,
        }));

        let bots = reg.all_bots();
        assert_eq!(bots.len(), 2, "应聚合两个适配器的 bot");
        let mut ids: Vec<i64> = bots.iter().map(|b| b.self_id).collect();
        ids.sort_unstable();
        assert_eq!(ids, vec![10001, 20002]);
        // 协议字段必须如实反映来源，供 WebUI 展示
        assert!(bots.iter().any(|b| b.protocol == ProtocolKind::Satori));

        let mut all_ids = reg.all_bot_ids();
        all_ids.sort_unstable();
        assert_eq!(
            all_ids,
            vec![10001, 20002],
            "all_bot_ids 应与 all_bots 一致"
        );
    }

    #[test]
    fn response_is_structured_failure_not_panic() {
        let r = unsupported_action_response("set_group_card", "satori");
        assert_eq!(r.status, "failed");
        assert_eq!(r.retcode, UNSUPPORTED_ACTION_RETCODE);
        assert!(r.msg.contains("set_group_card"));
        assert!(r.msg.contains("satori"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_kind_roundtrip() {
        for kind in [
            ProtocolKind::OneBot,
            ProtocolKind::Milky,
            ProtocolKind::Satori,
            ProtocolKind::Connect,
        ] {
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
        // Connect 的逃生门：必须能被识别，否则会静默降级成普通 action
        assert_eq!(
            parse_native_action("native:connect.health"),
            Some((ProtocolKind::Connect, "health"))
        );
        assert_eq!(
            parse_native_action("native:nyanyabotconnect.health"),
            Some((ProtocolKind::Connect, "health"))
        );

        // 普通 action 不受影响
        assert_eq!(parse_native_action("send_group_msg"), None);
        // 非法前缀/空 action
        assert_eq!(parse_native_action("native:unknown.foo"), None);
        assert_eq!(parse_native_action("native:milky."), None);
        assert_eq!(parse_native_action("native:milky"), None);
    }

    /// 防回归：任何 `native:<proto>.*` 的协议名都必须能被 `parse` 识别。
    ///
    /// 漏一个不报错，而是让 `parse_native_action` 返回 `None`，
    /// 请求被静默降级成普通 action 路由到错误的适配器。
    #[test]
    fn every_protocol_kind_is_native_addressable() {
        for kind in [
            ProtocolKind::OneBot,
            ProtocolKind::Milky,
            ProtocolKind::Satori,
            ProtocolKind::Connect,
        ] {
            let action = format!("native:{}.ping", kind.as_str());
            assert_eq!(
                parse_native_action(&action),
                Some((kind, "ping")),
                "protocol '{kind}' must be addressable via {action}"
            );
        }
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
        assert_eq!(
            reg.resolve(0).expect("resolve").kind(),
            ProtocolKind::OneBot
        );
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
            .call_native(
                ProtocolKind::Milky,
                10001,
                "get_cookies",
                serde_json::json!({}),
            )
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
