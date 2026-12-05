# 实施计划：修复三处「绕过 registry 的直连 OneBot 残留」

> 目标：让 NyaNyaBot 在纯 Milky / Satori / Connect 部署下也能正常工作。
> 这三处是**既有缺口**，不是 Connect 引入的；单协议单账号时看不出来，多协议多账号才暴露。

## 总览

| # | 位置 | 问题 | 后果 |
|---|---|---|---|
| 1 | `dispatch/mod.rs:181-188` | 自机过滤只查 `reverse_ws.get_bot_ids()` | Connect 多账号不在列表 → **机器人自己发的消息触发自己的命令，回环** |
| 2 | `web/mod.rs:418-435` | bot 列表只列 `reverse_ws.get_bots()` | 纯 Connect 部署下 `online_bots = 0` |
| 3 | `app.rs:144-173` + `dispatch/mod.rs:448-456` | chatlog 群名补全 / `resolve_group_name` 直连 `reverse_ws` | 非 OneBot 部署下群名恒为空 |

## 前置：先给 `ProtocolRegistry` 补两个聚合方法

`ProtocolRegistry` 目前只有 `register` / `resolve` / `resolve_kind` / `call` / `call_native` / `capabilities` / `is_empty` / `len` / `adapters`。

需要新增（在 `crates/nyanyabot/src/protocol/mod.rs`）：

```rust
/// 聚合所有适配器声明的 bot id（去重、升序）。
///
/// 用途：自机过滤、WebUI bot 列表这类「需要看全局有哪些机器人」的场景。
/// 之前的实现只查反向 WS，导致非 OneBot 部署下拿不到任何 id。
pub fn all_bot_ids(&self) -> Vec<i64> {
    let mut ids: Vec<i64> = self
        .adapters
        .iter()
        .flat_map(|a| a.bot_ids())
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// 按 group_id 反查群名（跨全部适配器，取第一个非空结果）。
pub fn lookup_group_name(&self, group_id: i64) -> Option<String> {
    self.adapters
        .iter()
        .filter_map(|a| a.group_name(group_id))
        .find(|n| !n.trim().is_empty())
}

/// 聚合各适配器的 bot 信息，供 WebUI 展示。
pub fn all_bots(&self) -> Vec<BotView> {
    self.adapters.iter().flat_map(|a| a.bots()).collect()
}
```

这需要在 `ProtocolAdapter` trait 上补两个默认方法（**带默认实现，不破坏既有适配器**）：

```rust
/// 按 group_id 查群名；不具备该能力的适配器返回 `None`。
fn group_name(&self, _group_id: i64) -> Option<String> {
    None
}

/// 供 WebUI 展示的 bot 列表；默认从 `bot_ids()` 合成最简信息。
fn bots(&self) -> Vec<BotView> {
    self.bot_ids()
        .into_iter()
        .map(|id| BotView { self_id: id, protocol: self.kind(), ..Default::default() })
        .collect()
}
```

`BotView` 是新结构（放 `protocol/mod.rs`）：

```rust
#[derive(Debug, Clone, Default, Serialize)]
pub struct BotView {
    pub self_id: i64,
    pub protocol: ProtocolKind,
    pub nickname: String,
    pub online: bool,
    pub endpoint: String,      // 取代 OneBot 专有的 remote_addr
    pub connected_at: Option<String>,  // RFC3339
    pub group_count: usize,
}
```

> 说明：现有 `BotInfo`（`reversews/mod.rs:36-44`）带 `remote_addr` / `groups` 等 OneBot 专有字段。
> 保留它不动，`OneBotAdapter::bots()` 负责把 `BotInfo` 映射成 `BotView`。

## 改动 1：dispatch 自机过滤

**文件**：`crates/nyanyabot/src/dispatch/mod.rs`

1. `Dispatcher` 字段 `reverse_ws: Option<Arc<ReverseWsServer>>` → `protocols: Arc<ProtocolRegistry>`
2. `Dispatcher::new()` 相应改签名（`app.rs` 调用点同步）
3. `:181-188` 改为：

```rust
// 过滤机器人自己 / 其它机器人发的消息。
// 必须查注册表聚合的 id，而不是只查反向 WS —— 否则 Connect / 纯 Milky 部署下
// 拿不到自己的 self_id，机器人会响应自己发出的命令，形成回环。
if self.protocols.all_bot_ids().contains(&user_id) {
    self.stats.inc_filtered_self();
    debug!(user_id, "filtered bot self/other-bot message for commands");
    return;
}
```

4. `resolve_group_name`（`:448`）签名改为接收 `&ProtocolRegistry`：

```rust
fn resolve_group_name(raw: &Value, protocols: &ProtocolRegistry, group_id: i64) -> String {
    let from_event = get_string(raw, "group_name");
    if !from_event.trim().is_empty() {
        return from_event;
    }
    protocols.lookup_group_name(group_id).unwrap_or_default()
}
```

调用点（`:77`）同步。

**行为对比**：纯 OneBot 部署下，`all_bot_ids()` 等于原 `get_bot_ids()`，行为完全不变。

## 改动 2：WebUI bot 列表

**文件**：`crates/nyanyabot/src/web/mod.rs` `:418-435`

现状：`state.reverse_ws.get_bots()` 直接映射成 JSON。

改为：

```rust
let bots: Vec<Value> = state
    .protocols
    .all_bots()
    .into_iter()
    .map(|b| json!({
        "self_id": b.self_id,
        "protocol": b.protocol.as_str(),      // 新增字段，前端可用来分组
        "nickname": b.nickname,
        "online": b.online,
        "endpoint": b.endpoint,
        "connected_at": b.connected_at,
        "group_count": b.group_count,
    }))
    .collect();
```

**注意**：`groups` 字段原本会完整列出群列表。`BotView` 里只保留 `group_count`，
因为跨协议的「群」语义不统一（Satori 的 guild 与 QQ 群不是一回事）。
如果前端依赖 `groups` 明细，需要单独从一个「仅 OneBot 可得」的接口取。

> ⚠️ 这是**前端可见的破坏性变更**。实施时要检查 `webui/` 是否读 `bots[].groups`。

## 改动 3：chatlog 群名补全

**文件**：`crates/nyanyabot/src/app.rs` `:144-173`

现状：`set_group_name_fetcher` 的闭包直连 `ob.call_with_bot("get_group_info", ...)`。

改为走 registry：

```rust
let protocols = protocols.clone();
chat_fetch
    .set_group_name_fetcher(std::sync::Arc::new(
        move |group_id: i64, self_id: i64| {
            let protocols = protocols.clone();
            Box::pin(async move {
                let resp = protocols
                    .call(self_id, "get_group_info",
                          serde_json::json!({"group_id": group_id, "no_cache": false}))
                    .await?;
                Ok(crate::chatlog::group_name_from_api(&resp))
            })
        },
    ))
    .await;
```

**依赖前提**：`registry.call()` 会按 `self_id` 路由；`self_id == 0` 时若只有一个适配器有 bot 会自动选中（已在 `resolve()` 里实现）。所以这里不用改逻辑。

## 改动 4：`config` 认识 connect

**文件**：`crates/nyanyabot/src/config/mod.rs`

**已完成**（本次会话）：`ProtocolsConfig` 已加 `connect` 字段，三个方法已覆盖。

行为意义：`has_non_onebot()` 返回 true 时，`pluginhost/process.rs` 会跳过
`external.amiabot-onebot-websocket-client` 这类「仅 OneBot 语义成立」的插件。
Connect 接入后同样成立（Connect 转发的是已翻译成 OneBot 形状的事件，
下游客户端会踩到降级缺失）。

## 验证清单（工具链恢复后执行）

1. `cargo check --workspace --all-targets` —— 0 error
2. `cargo test -p nyanyabot` —— 现有 201 个必须全绿
3. 新增单测：
   - `ProtocolRegistry::all_bot_ids()` 去重 + 排序
   - `ProtocolRegistry::lookup_group_name()` 跨适配器取第一个非空
   - dispatch 自机过滤在多适配器下的行为（用 `FakeAdapter` 注入两个不同 `bot_ids`）
4. 手工核 `webui/` 前端是否依赖 `bots[].groups`
5. e2e：用 `/tmp/milky-e2e/mock_milky.py`（端口 18181）跑一次，确认群名补全能取到值

## 风险与规避

| 风险 | 规避 |
|---|---|
`all_bot_ids()` 每次事件都遍历适配器 | 适配器数量极小（1–4），且 `bot_ids()` 是内存读取，可接受；如担心可加缓存，但先不优化 |
`Dispatcher::new` 签名变更影响测试 | `host_smoke.rs` 等处已构造 `ReverseWsServer`，需同步改为传 registry |
前端依赖 `bots[].groups` | 实施前先 grep `webui/` 确认 |
群名反查跨协议语义 | 只有 OneBot 适配器实现 `group_name()`，其余返回 `None`；`lookup_group_name` 自然跳过 |