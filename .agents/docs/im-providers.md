# IM 提供者：5 平台对照与识别机制

> 实现：`NyaNyaBotConnect/src/downstream/provider.rs`
> 配置指南：`connect-config-guide.md`

## 一、平台对照表

| # | 平台 | 协议 | 传输形态 | 仓库 |
|---|---|---|---|---|
1 | **NapCat** | OneBot v11 | HTTP / HttpPost / 正向 WS / 反向 WS | NapNeko/NapCatQQ（13k stars，活跃）；补档 XingYunStar/NapCatQQ（v4.15.0–v4.18.42 完整历史 + Docker 镜像）|
2 | **LuckyLillia (LLBot)** | OneBot 11 + Milky + Satori | OneBoT: HTTP/WS/**HTTP SSE**/HttpPost + Token | LLOneBot/LuckyLilliaBot |
3 | **SnowLuma** | OneBot v11 | HTTP（API+上报）/ 正向 WS / 反向 WS；附 WebUI（:5099）/SDK/MCP | TomyJan/SnowLuma（651 stars）；补档 XingYunStar/snowluma |
4 | **PicoOnebot** | OneBot v11 | 正向 WS / 反向 WS / HTTP API / HTTP POST；Android 原生 + WebUI（:6099）| Exmeaning/PicoOnebot |
5 | **Lagrange V2** | **Milky**（非 OneBot 11）| HTTP（API，Incomplete）+ WS（事件推送，唯一 Completed）| LagrangeDev/Lagrange.Core（3.1k stars）+ Lagrange.Milky 组件 |

### 与 Connect downstream 的映射

| 平台 | 走哪个 downstream |
|---|---|
NapCat / SnowLuma / PicoOnebot | `onebot.rs`（正向 WS）或 `onebot_multi.rs`（其余三形态）|
LuckyLillia | OneBot 走 same；Milky 走 `milky.rs`；Satori 走 `satori.rs` |
Lagrange V2 | `milky.rs`（HTTP 调 API + WS 收事件）|

**结论：传输层无需新增代码** —— 现有 `onebot_multi.rs`（4 传输）+ `milky.rs` 已覆盖 5 家全部连接形态。

## 二、识别机制

### 探测时机

| 实现 | 时机 |
|---|---|
`onebot.rs`（正向 WS）| 连接建立后由 `fetch_login_info` 主动探测 |
`onebot_multi.rs`（多形态）| **惰性**：首次有效调用触发（避免给纯入站形态强加一次握手）|
`milky.rs` | 未接探测（Lagrange 身份在配置中已知）|

### 识别依据

调 `get_version_info`（OneBot 11 所有实现都支持的基础动作），从响应的 `app_name` 字段匹配。

**匹配规则**：大小写不敏感的**包含**匹配，因各家版本演进中名称有变体：

| 关键词 | → ImProvider |
|---|---|
`napcat` | NapCat |
`llbot` / `lucky` / `llonebot` | LuckyLillia |
`snowluma` / `snow` | SnowLuma |
`pico` | PicoOnebot |
`lagrange` | Lagrange |
其他任何值 | Unknown(原名) |

**响应形状适配**：`app_name` 可能在顶层（裸 data）或在 `data` 字段里（完整 OneBot 响应体）——`provider_from_version_info` 两种都查，另兼容 `impl_name`（Milky）/ `implementation` / `name` 字段名。

**未识别不拒绝**：OneBot 是开放标准，兼容实现可以无限多。`Unknown` 保留原名并按全能力处理。

## 三、私有 API 归属表

> 实现：`downstream/private_api.rs`

### 为什么需要

五家虽然都标称 OneBot v11，但 **LLBot（LLOneBot 血统）的 135 个接口里约半数是 OB11 标准之外的**（闪传文件 5.3.0+、群相册、群 AI 语音 5.6.1+、Protobuf 发包、输入状态 7.12.3+、精华消息、历史消息、表情回应……）。NapCat 也有一批私有动作（get_file、set_msg_emoji_like、戳一戳、群精华、ocr_image）。

**不处理的后果**：插件调 `set_msg_emoji_like`，NapCat 成功、PicoOnebot 收到协议端五花八门的报错或干脆超时 —— 失败形态随平台漂移，等于让插件感知底层。

**处理方式**：`supports()` 升级为**三层判断**：

```text
① 私有归属表：已收录的私有动作，当前平台不在支持列表 → 本地拦截 1404
② 维度能力：群管理 / 戳一戳（原有逻辑）
③ 未收录 → 放行（协议端自行裁决）
```

### 表内容

- `STANDARD_OB11_ACTIONS`（66 项）：OB11 v1.2 标准全集 + 文件扩展 + **go-cqhttp 生态事实标准**（`.get_image` 点前缀系、`get_group_msg_history`、`download_file` 等——两家都实现在算标准）
- `PRIVATE_ACTIONS`（157 项），全平台视角：

| 分组 | 条数 | 支持方 |
|---|---|---|
**双家共有** | 35 | NapCat + LLBot |
**NapCat 独有** | 99 | **仅 NapCat** |
**LLBot 语义独占** | 23 | **仅 LLBot** |

### 各家独有内容

| 平台 | 独有代表作 | 条数 |
|---|---|---|
**NapCat** | **Qzone 全家桶**（comment_qzone / get_qzone_feeds / send_qzone_msg 等 29 项）、在线文件（send_online_file/receive_online_file）、群待办（set/complete/cancel_group_todo）、内联键盘（click_inline_keyboard_button）、自收藏/合集（create/get_collection）、send_packet（发包） | 99 |
**LLBot** | 闪传文件完整生命周期（upload/download/get_info/share_flash_file）、群 AI 语音（send_group_ai_voice / get_group_ai_voice_list）、Protobuf 发包（send_pb_packet / send_protobuf）、语音转文字（record_convert_text）、群相册创建/删除 | 23 |
**双家共有** | 戳一戳、表情回应、群精华、get_file、get_rkey、合并转发、已读标记、群相册媒体列表、通知、输入状态、群打卡 | 35 |

### 来源（全平台）

| 平台 | 来源 |
|---|---|
NapCat | 补档 `XingYunStar/NapCatQQ` 的 `packages/napcat-onebot/action/router.ts`（ActionName 集中注册，206 项全集，对照标准后 158 项非标准）|
LuckyLillia | `api.luckylillia.com/doc-7202281` 接口索引（135 项）|
标准 | `botuniverse/onebot-11` v1.2 + go-cqhttp 生态事实标准 |
PicoOnebot | 官方 README 明确无私有扩展 → 表中对它全拦截 |
SnowLuma | 文档站 404 清单不可达 → 零收录对它全放行 |

### 两条设计纪律（有测试锁住）

1. **SnowLuma 不标任何私有动作** —— 它的文档站 404 拿不到清单，标了就是瞎猜；测试 `snowluma_is_never_marked_as_implementing_any_private_action` 禁止任何行把它列入
2. **私有表不得收录标准动作** —— 否则那一行的平台过滤成为死代码；测试 `private_table_does_not_shadow_standard` 禁止
3. **拦截是知情优化不是安全边界** —— 未收录的动作一律放行，宁可让协议端拒绝也不错杀

## 四、平台差异拦截

识别后，`ProviderQuirks::of(provider)` 给出能力表；`call()` 在**本地拦截**不支持的动作，不发网络请求：

| 平台 | group_admin | nudge | extended_api | events_stable |
|---|---|---|---|---|
NapCat | ✅ | ✅ | ✅ | ✅ |
LuckyLillia | ✅ | ✅ | ✅ | ✅ |
SnowLuma | ✅ | ✅ | ✅ | ✅ |
**PicoOnebot** | ❌ | ❌ | ❌ | ✅ |
**Lagrange** | ✅ | ❌ | ❌ | ⚠️ 部分 |
Unknown | ✅ | ✅ | ✅ | ✅ |

被拦截的动作返回：
```json
{"status":"failed","retcode":1404,"msg":"action 'group_poke' is not supported by PicoOnebot"}
```
**retcode 1404 与上游宿主的 `UNSUPPORTED_ACTION_RETCODE` 一致** —— 插件拿到的失败语义跨平台一致。

基础收发/查询不拦截（有 `every_quirks_supports_all_basic_actions` 测试保护）。

### Unknown 按全能力假设

宁可发出请求由协议端拒绝，也不在本地错误拦截一个实际可用的动作 —— 拦截是**知情优化**，不是安全机制。

## 五、验证

```
provider.rs 单测     : 12 个（识别变体×5家、嵌套 data、空信息、能力差异、基础动作保护）
onebot_multi e2e    : provider_detection_and_quirks_enforcement（真 WS：识别 PicoOnebot → 拦截 group_poke 不发包 → 基础动作直达）
Connect 全量        : 122 单元 + 3 集成全绿，clippy 零告警
宿主                : 276 全绿，clippy 零告警
```

## 六、已知限制

- SnowLuma 的 OneBot 鉴权文档不可达（文档站 404），当前按标准 Bearer + query 双试；识别到 SnowLuma 后日志可提示
- Lagrange 的 HTTP API 标记 Incomplete，调用可能失败 —— 属上游实现进度，非 Connect 可控
- `milky.rs` 未接自动探测（Lagrange 场景下协议即身份，无需探测）
