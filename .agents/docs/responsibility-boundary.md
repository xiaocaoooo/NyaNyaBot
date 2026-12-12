# 职责边界：Connect 与 NyaNyaBot 的分工

> 本文回答一个问题：**哪些代码应该写在 Connect，哪些必须留在 NyaNyaBot？**

---

## 1. 总原则

**Connect 负责「协议世界的全部复杂性」，NyaNyaBot 负责「业务与插件」。**

判据（按优先级）：
1. 与 IM 平台交互的一切 → **Connect**
2. 加解密与链路管理 → **Connect 与 NyaNyaBot 各一半**（各持一端）
3. 事件语义翻译 → **Connect**（产出 OneBot 形状）
4. 分发、去重、权限、插件、WebUI → **NyaNyaBot**

一句话：**NyaNyaBot 侧只认 OneBot 形状 + 一条加密管道。**

---

## 2. Connect 侧要实现的协议

Connect 需要在「朝 IM」的方向扮演各种角色。注意**拓扑方向并不统一**：

| 协议 | Connect 扮演的角色 | 说明 |
|---|---|---|
| **OneBot 反向 WS** | **服务端** | 协议端（NapCat 等）作为客户端连进 Connect |
| **OneBot 正向 WS** | **客户端** | Connect 主动连协议端的 WS |
| **OneBot HTTP API** | **客户端** | Connect `POST /{action}` 到协议端 |
| **OneBot HTTP 上报** | **服务端** | 协议端 `POST` 事件到 Connect |
| **Milky** | **客户端**（API + 事件流） | Milky 协议端是 HTTP 服务器，Connect 主动连 `/api` 与 `/event` |
| **Satori** | **客户端**（WS + HTTP） | Connect 主动连 `/v1/events`，`POST /v1/{method}` |

### ⚠️ 一个容易搞错的点

OneBot 与 Milky/Satori 的**拓扑方向是相反的**：
- OneBot 反向 WS：**我们听**，协议端连进来
- Milky / Satori：**我们连**，协议端在监听

所以 Connect 必须**同时具备客户端与服务端两种能力**，不能假设某一侧总是被动。

---

## 3. NyaNyaBot 侧保留什么

NyaNyaBot 保留 `ProtocolAdapter` 的**全部四种实现**：

| 适配器 | Connect 部署下是否启用 | 保留理由 |
|---|---|---|
| `onebot` | 通常**不再启用** | 兼容既有直连部署与过渡期；OneBot 是最成熟的路径 |
| `milky` | 通常**不再启用** | 同上 |
| `satori` | 通常**不再启用** | 同上 |
| **`connect`** | **启用** | 唯一通道 |

### 为什么不直接删掉前三个？

1. **渐进迁移**：用户可以先只把某个账号挪到 Connect，其它仍直连。
2. **不通过 Connect 的场景**：单机部署、内网、可信网络下没必要多一跳。
3. **已验证的资产**：三个适配器都有测试与 e2e 支撑，删掉等于扔钱。

**设计约束**：`ProtocolRegistry.resolve()` 已支持「多适配器共存 + 按 `self_id` 路由」，所以这四种可以同时在册。

---

## 4. 事件翻译放在哪一侧：**Connect**

### 结论
Connect 把 IM 原生事件翻译成 **OneBot v11 形状**后再发给 NyaNyaBot。

### 理由
| 方案 | 优点 | 缺点 | 结论 |
|---|---|---|---|
**Connect 翻译**（选定） | NyaNyaBot 侧 `connect` 适配器退化成纯管道；新增 IM 协议只改 Connect | Connect 变重；两侧要对「OneBot 形状」有一致定义 | ✅ 选它 |
NyaNyaBot 翻译 | Connect 瘦，只做透传 | NyaNyaBot 要同时维护 4 套翻译代码；新增协议必须发版 NyaNyaBot | ❌ |

### 具体边界
- **入站**：Connect 产出 `event` 消息，`event` 字段已经是 OneBot 形状
- **出站**：NyaNyaBot 发 `call`（OneBot action 名 + params），Connect 负责翻译成目标协议
- **响应**：Connect 负责把目标协议的响应**造型回 OneBot 形状**（`status`/`retcode`/`data`）后再 `reply`

> 第三点很关键：如果 Connect 只回原生响应，NyaNyaBot 侧的 `shape_onebot_data` 又要做一遍，
> 等于翻译逻辑分散在两侧。**所以响应造型也在 Connect 做。**

### 代价与缓解
代价：Connect 与 NyaNyaBot 必须对「OneBot 形状」有一致定义。

缓解：复用现有适配器的翻译/整形代码作为 Connect 的实现参考。注意两侧结构**并不对称**
（本节早先写作 protocol/satori/translate.rs —— 该文件不存在，已更正；此处刻意不加反引号，
以免被自身的锚点检查误判为待解析引用）：milky 侧有独立的 `protocol/milky/translate.rs`
（实测 2746 行）；satori 侧目录下只有 api.rs、mod.rs、response.rs 三个文件（这三个名字与
milky 侧同名文件重复，故同样不加反引号），其中 `protocol/satori/response.rs` 承担 OneBot 形状整形
（`pub fn shape_onebot_data(action, data)` 及其下的 `login_info` / `group_info` /
`message` / `send_result` 等），`protocol/satori/api.rs` 承担 HTTP 响应归一
（`fn normalize_response(status, body)`），适配器本体在 `protocol/satori/mod.rs`
（`SatoriAdapter` / `SatoriSettings`）。必要时抽成共享 crate。

> 这是一个后续可优化点：把翻译层抽成 `nyanyabot-protocol-translate` 之类的共享 crate，
> 供 NyaNyaBot 的适配器与 Connect 同时依赖，避免两处实现漂移。**但 v0 先不抽**，
> 先让 Connect 复制一份、跑通，再考虑抽象。

---

## 5. 加密与链路管理的分工

| 职责 | 归属 |
|---|---|
| Noise 握手（initiator 角色） | **Connect** |
| Noise 握手（responder 角色） | **NyaNyaBot** |
| 静态密钥对生成与存储 | **各自持有自己的私钥** |
| PSK 与对端公钥的分发 | 配对流程（两侧都要配置） |
| 帧加解密、nonce、rekey | **各自一半**（各自持有自己的 `TransportState`） |
| 心跳、重连、退避 | **Connect**（它是出连方，负责重试） |
| 分片与重组 | **双向**（两侧都要实现） |
| `call`/`reply` 的 id 关联 | **双向**（各自维护 pending 表） |

### 关键点：重连由 Connect 主导

因为 Connect 是 initiator，断链后由它发起重连。NyaNyaBot 侧只是监听，
连接断了就等下一个 —— 不需要主动重连逻辑。

这简化了 NyaNyaBot 侧实现：`connect` 适配器只需处理「接受连接 → 握手 → 收事件/发请求」。

---

## 6. Bot 身份与发现

| 问题 | 方案 |
|---|---|
| NyaNyaBot 如何知道 Connect 侧有哪些 bot？ | Connect 握手完成后发 `control/hello`，带 `bots[]` 列表 |
| bot 列表变更怎么办？ | Connect 发 `control/bot_added`（后期扩展）；v0 先只在重连时重发 `hello` |
| `self_id` 冲突（同一 bot 既直连又在 Connect 里）？ | **配置错误**，启动时报错。`ProtocolRegistry` 的 `all_bot_ids()` 会去重，但两份连接会争抢事件 |
| `self_id == 0` 的请求路由到哪？ | 由 `ProtocolRegistry::resolve()` 处理（唯一持有 bot 的适配器胜出） |

---

## 7. 数据契约（两侧必须一致的部分）

### 7.1 事件（Connect → NyaNyaBot）

**必须**包含的 OneBot 字段（否则下游 dispatch 会静默失效）：
- `post_type`（`message`/`notice`/`request`/`meta_event`）
- `message_type`（`group`/`private`/`temp`）
- `self_id`、`time`、`user_id`
- 消息事件额外需要：`group_id`、`message`（段数组）、`raw_message`（**CQ 码字符串**）、`real_seq`

> `raw_message` 必须是 CQ 码形式：`query` 插件的命令正则直接匹配 `\[CQ:at,...\]`，
> 退化成纯文本会让功能静默失效。

旁挂字段（逃生门）：
- `_protocol`：来源协议名
- `_native`：原始事件

### 7.2 调用（NyaNyaBot → Connect）

- `action`：OneBot v11 action 名
- `params`：OneBot 参数
- `self_id`：目标账号

### 7.3 响应（Connect → NyaNyaBot）

- `status`：`"ok"` / `"failed"`
- `retcode`：整数，`0` 成功
- `data`：**已经造型成 OneBot 形状**
- `msg`：错误信息

---

## 8. 不该跨越边界的实现

明确写下来，防止后续把逻辑放错地方：

| 逻辑 | 不要放在 |
|---|---|
分发、去重、命令匹配 | ❌ Connect（这些是 NyaNyaBot 的业务） |
插件加载与 IPC | ❌ Connect |
权限判定（`bot_access` / `access`） | ❌ Connect（但 **bot 准入**可由 Connect 做初筛） |
WebUI / REST API | ❌ Connect |
事件翻译 | ❌ NyaNyaBot 的 connect 适配器（否则回到「多处翻译」的老问题） |
心跳与重连 | ❌ NyaNyaBot（它是被动侧） |

---

## 9. 一句话总结

```
IM 协议端
   ↕  OneBot / Milky / Satori（Connect 扮演各自的对应角色）
Connect  ── 翻译成 OneBot 形状 + Noise 加密 + 心跳重连
   ↕  自定义协议（KKpsk0）
NyaNyaBot ── connect 适配器（纯管道）+ 分发 + 插件 + WebUI
```

**Connect 承担协议复杂度，NyaNyaBot 保持业务纯净。**

---

## 10. 遗留的待定项

| # | 议题 | 当前倾向 |
|---|---|---|
1 | 翻译层是否抽成共享 crate | v0 不抽（Connect 复制一份），跑通后再评估 |
2 | `hello` 之外的增量 bot 通知 | v0 只在重连时重发 `hello`；后期加 `bot_added` |
3 | 同一 bot 直连 + Connect 双通道 | 视为配置错误，启动时报错 |
4 | Connect 是否也做 `bot_access` 初筛 | 倾向做（在 Connect 拒绝比传到宿主再拒更省资源），但需与 NyaNyaBot 的配置语义对齐 |