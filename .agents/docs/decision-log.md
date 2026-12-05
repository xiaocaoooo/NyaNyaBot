# 决策记录（Decision Log）

> 每条决策记录：背景 → 候选 → 结论 → 理由 → 影响。
> 新决策追加在末尾，不覆盖历史。

---

## D-001 以 OneBot v11 作为内部枢纽 IR

- **背景**：NyaNyaBot 原只支持 OneBot v11，事件与 API 全程是裸 `serde_json::Value`。需要新增 Milky 与 Satori。
- **候选**：① 以 OneBot 为 IR；② 以 Satori 为 IR；③ 每种协议直连插件。
- **结论**：**以 OneBot v11 为内部枢纽 IR**。
- **理由**：
  1. 插件侧 ABI 已经是 `HandleRequest{event_raw_json: bytes}` + `CallOneBot{action, params_json}`，天然协议无关，且那个「不透明形状」恰好就是 OneBot —— 用它当 IR，既有插件零改动。
  2. 以 Satori 为 IR 会强制重写全部 15 个 AmiaBot 插件，且 guild/channel 模型与 QQ 群聊错配。
  3. `@satorijs/protocol` 正从 1.x 向 2.0-alpha 破坏性重写，绑定它等于双重返工。
- **影响**：`nyanyabot-proto` 零改动；插件二进制兼容；新增协议只需实现 `ProtocolAdapter`。

---

## D-002 三个翻译方向，缺一不可

- **背景**：最初只设计了「入站事件」与「出站 action」两个方向。
- **结论**：必须同时做**第三方向——响应体归一化**。
- **理由**：端到端实测发现 `get_group_info` 在 Milky 返回 `{"group": {...}}`、Satori 返回 `{"id","name"}`，
  而宿主 `chatlog::group_name_from_api` 只读 `resp.data.group_name` → 非 OneBot 部署下群名恒为空。
- **影响**：`protocol/{milky,satori}/response.rs` 各实现 `shape_onebot_data(action, data)`。

---

## D-003 逃生门用 action 前缀，不新增 RPC

- **背景**：需要让插件访问协议原生能力。
- **候选**：① 新增 gRPC RPC；② 复用现有 `CallOneBot` 加前缀；③ 事件旁挂原生数据。
- **结论**：**两者都做** —— `native:<proto>.<action>` 前缀 + 事件上挂 `_protocol` / `_native`。
- **理由**：改 `plugin.proto` 会让所有插件产物需重编；前缀方案零成本。
- **关键实现**：`parse_native_action` 只在**第一个** `.` 处切分，因为 Satori 的 method 自带点号命名空间（`message.create`）。
- **⚠️ 硬前提**：`ProtocolKind::parse()` 必须认识所有前缀里的协议名，否则返回 `None` 后会被**静默降级成普通 action** 路由到错误适配器——不报错，只行为诡异。

---

## D-004 Connect 加密：`snow` + `Noise_KKpsk0`（用户已拍板）

- **背景**：Connect 与 NyaNyaBot 之间需要一层应用层非对称加密，不能只依赖 TLS（防 TLS 中间盒 / 反代卸载后的明文）。
- **候选 crate**：`snow`（Noise 框架）vs 手拼 `x25519-dalek` + `chacha20poly1305`。
- **结论**：**用 `snow = "0.10"`**。
- **理由**：
  - 纯 Rust，**25 个传递依赖、0 个 `-sys`、0 个 openssl**（与项目现有零 openssl 基线一致）
  - 带 Noise 官方测试向量，149 个反向依赖（含 `libp2p-noise`）
  - 手拼要自己正确实现 HKDF 链、`h` 作为 AEAD 关联数据的更新顺序、nonce 语义、rekey —— 净收益为 0
  - 唯一保留意见：官方声明「未经过正式安全审计」→ 因此**叠在 TLS 之上**，并自行补齐应用层职责
- **握手模式（用户选定）**：**`Noise_KKpsk0_25519_ChaChaPoly_BLAKE2s`**
  - 1 RTT，双向认证，**双方静态公钥全程不上线**（身份隐藏 5/5），前向保密
  - 每个 Connect↔NyaNyaBot **配对**持有独立 32 字节 PSK
  - 前置 **8 字节随机 `key_id` 明文**，双方据此查 `(静态公钥, PSK)`
  - 引导/兜底形态保留 `XXpsk3`（仅需实例级 token，1.5 RTT），用于首次配对
- **被否决的候选**：
  - `IK` —— 客户端静态身份无前向保密
  - `NK` / `NN` —— 不认证客户端
  - `XXpsk3` 作为主形态 —— 实测确认其 PSK 必须在服务端 `build` 阶段确定，
    服务端无法「先看客户端是谁再选 token」，只能配全局共享 token，单点泄露即全线失守
- **影响**：需要一个**配对流程**（双方互换公钥 + 生成每对 PSK），配置文件需存放
  「自己的私钥 + 对方公钥 + PSK + key_id」。

### D-004a 已实测确认的 Noise 细节

| 项 | 结论 |
|---|---|
单帧明文上限 | **65519** 字节（65535 − 16 tag）→ 按 **16 KiB** 主动分片 |
nonce | **完全由 snow 内部自增**，重放同一帧必 `decrypt error`（已实测） |
rekey | 用**密文内的 `RekeyNotice` 帧**同步两端 |
载体 | **WebSocket over TLS**，一连接一 Noise 会话 |
顺序保证 | **单任务 `select!` 独占 `TransportState`**，保证「加密顺序 == 发送顺序」 |
多路复用 | 交给 envelope 的 `id` 字段 |
已知限制 | snow 未实现 `fallback` 修饰符 → Noise Pipes（0-RTT 恢复）不可用，只能应用层「先试 IK 失败重连换 XX」 |

### D-004b 三个实测踩出来的坑

1. `Builder` 每个方法都返回 `Result`，必须逐个 `?`
2. `TransportState` 的方法叫 **`write_message` / `read_message`**，不是 `encrypt` / `decrypt`
3. **`XX` 的 m1 payload 是明文**，绝不能往里放 token

---

## D-005 OneBot 多传输：先引入中间层，不要直接加实现

- **背景**：用户要求 OneBot 支持反向 WS 之外的传输（正向 WS / HTTP API / HTTP Webhook）。
- **关键事实**：`App.onebot` 是 `Arc<ReverseWsServer>` **单实例**，全库没有「传输集合 / 路由」概念。
- **结论**：**必须先引入中间层**，否则每加一种传输都要改 5 个模块。
- **理由（数据结构层面的硬约束）**：`sessions: HashMap<i64, Arc<Session>>` 是 **1 bot : 1 连接**，
  而「同一 bot 同时有反向 WS 和 HTTP API 两条通道」在这门结构里无处安放。
- **影响**：需要把「self_id → 可调用端点」从 `HashMap<i64, Session>` 泛化为支持一对多。

### D-005a 职责划分（15 项）

**应上移的通用能力（10 项）**：注册表、bot 元信息、调用路由、echo/pending（仅 WS 类）、
发送计数、事件出口、`ensure_self_id`、bot 准入校验、握手令牌算法、群列表拉取。

**留在传输实现（5 项，WS 服务端特有）**：axum 监听器与路由、`WebSocketUpgrade`/`ConnectInfo` 提取、
socket split/写任务/Close 帧、`Message::Text` 编码、`reject_behavior == "ignore"` 挂住连接。

### D-005b ⚠️ 安全红线

**绝不允许跨传输重试 `send_*`。** 超时或失败后换一条传输重发会**重复发消息**——
消息可能已经发出去了。这条优先级高于可用性。

### D-005c 路由规则（建议）

- `self_id != 0`：按 `reverse_ws > forward_ws > http_api` 优先级裁决
- `self_id == 0`：**只允许唯一可用传输**，否则报错（不要猜）
- 配置用 `Option<T>` + `skip_serializing_if` 扩展，老配置零改动
- 至少一段必填校验

---

## D-006 修掉三处「绕过 registry 的直连 OneBot 残留」

- **背景**：Connect 部署（多账号、非 OneBot 协议）会放大这些既有缺口。
- **结论**：必须修，且**与 Connect 实现解耦先行**。
- **清单**：
  1. `dispatch/mod.rs:181-188` 自机过滤只查 `reverse_ws.get_bot_ids()`
     → Connect 多账号不在列表 → **机器人自己发的消息触发自己的命令，回环**
  2. `web/mod.rs:418-435` bot 列表只列 `reverse_ws.get_bots()`
     → 纯 Connect 部署下 `online_bots = 0`
  3. `app.rs:144-173` chatlog 群名补全直连 `reverse_ws` → Connect 部署下群名恒为空
- **共性根因**：这三处都绕过了 `ProtocolRegistry`，而主流程（dispatch 主体 / pluginhost / web API）已经收敛到 registry 上。

---

## D-007 实施顺序：先做行为不变的重构

- **原则**：每一步都必须能**独立编译并通过测试**，不允许出现「改到一半整个 crate 编译不过」。
- **顺序**：先把 `reverse_ws` 重构为「一种传输」（对外行为完全不变，201 个测试兜底），
  再依次加 `forward_ws` → `http_api` → `http_webhook`。