# NyaNyaBotConnect 配置与配对指南

> 实现：`NyaNyaBotConnect/src/{config,main}.rs`、`crates/nyanyabot/src/protocol/connect/mod.rs`
> 协议规范：`connect-protocol.md`　职责边界：`responsibility-boundary.md`

## 一、拓扑

```text
IM 协议端（NapCat / Milky / Satori）
      ↕   下游：OneBot 正向 WS / Milky HTTP+WS / Satori HTTP+WS
NyaNyaBotConnect
      ↕   上游：自定义协议 + Noise_KKpsk0 加密（不是单纯 TLS）
   NyaNyaBot
```

**方向**：Connect 在 NAT 后只能出连，所以它做 Noise **initiator**，
NyaNyaBot 做 **responder**（监听 WSS）。

## 二、配对：四个材料

一次配对需要四个值在两侧对齐：

| 材料 | 长度 | 说明 |
|---|---|---|
`key_id` | 8 字节（16 位 hex） | 握手前明文发送，用于查表定位配对关系 |
`private_key` | 32 字节（base64） | 各自持有，**绝不上线** |
`public_key` | 32 字节（base64） | 交给对方登记 |
`psk` | 32 字节（base64） | 这一对连接专属的预共享密钥 |

### 配对步骤

**第 1 步：两侧各自生成密钥对**

```bash
# 在 NyaNyaBotConnect 所在机器
nyanyabot-connect keygen
# 输出：
# private_key = "..."
# public_key  = "..."
```

NyaNyaBot 侧同样需要一对密钥（可用同一命令生成，或任意 Curve25519 工具）。

**第 2 步：交换公钥**

把 Connect 的 `public_key` 填进 NyaNyaBot 配置的 `peers[].public_key`；
把 NyaNyaBot 的 `public_key` 填进 Connect 配置的 `upstream.remote_public_key`。

**第 3 步：约定 key_id 与 psk**

- `key_id`：任选 8 字节，转成 16 位 hex（如 `0011223344556677`），两侧填同一个
- `psk`：任选 32 字节并 base64 编码，两侧填同一个

```bash
# 生成随机 psk（任选一种）
openssl rand -base64 32
head -c 32 /dev/urandom | base64
```

> ⚠️ **psk 是该连接唯一的对称秘密**。泄漏等于身份被冒充，务必单独保管，
> 不要写进仓库、不要贴聊天窗口。

## 三、NyaNyaBot 侧配置

`config.json` 的 `protocols.connect` 段：

```json
{
  "protocols": {
    "connect": {
      "enabled": true,
      "listen_addr": "0.0.0.0:9443",
      "path": "/connect",
      "identity_key_file": "/etc/nyanyabot/identity.key",
      "peers": [
        {
          "key_id": "0011223344556677",
          "public_key": "<Connect 的 public_key>",
          "psk": "<两侧共享的 psk>"
        }
      ],
      "heartbeat_interval_secs": 30,
      "heartbeat_timeout_secs": 90,
      "call_timeout_secs": 30
    }
  }
}
```

### 字段说明

| 字段 | 说明 |
|---|---|
`enabled` | 关闭时整个 connect 不启用 |
`listen_addr` | WSS 监听地址。**NoneBot 在外网时应放在反向代理后** |
`path` | WebSocket 路径，默认 `/connect` |
`identity_key_file` | 己方静态私钥文件路径。**刻意不写进 config.json** —— 配置文件太容易被复制、备份、误贴 |
`peers[]` | 白名单。不在表里的 `key_id` 一律拒绝，且**不泄露该 key_id 是否存在** |
`heartbeat_*` | 心跳间隔与超时 |
`call_timeout_secs` | 单次 `call` 超时；超时**不重试**（避免重复发消息） |

`identity_key_file` 内容可以是 `keygen` 的原始输出（含 `private_key = "..."` 行），
程序会自动识别；也可以是裸 base64。

### TLS

`tls_cert` / `tls_key` 字段保留但**当前不启用**：TLS 由反向代理终止
（部署里已有 Caddy），Noise 已加密全部内容，TLS 是额外纵深防御。

## 四、Connect 侧配置

```json
{
  "upstream": {
    "url": "ws://127.0.0.1:9443/connect",
    "key_id": "0011223344556677",
    "private_key": "<本机 keygen 的 private_key>",
    "remote_public_key": "<NyaNyaBot 的 public_key>",
    "psk": "<两侧共享的 psk>"
  },
  "downstream": {
    "kind": "onebot",
    "url": "ws://127.0.0.1:3001",
    "access_token": ""
  }
}
```

### upstream 字段

| 字段 | 说明 |
|---|---|
`url` | 上游 WS 地址。经反代时应为 `ws://` 或 `wss://` |
`key_id` | 16 位 hex，与宿主 `peers[].key_id` 一致 |
`private_key` | 本机私钥（base64，32 字节） |
`remote_public_key` | 宿主公钥（base64，32 字节） |
`psk` | 与宿主 `peers[].psk` 一致 |

### 4.1 OneBot：四种形态

OneBot v11 有四种标准连接形态，Connect 全部支持，且**可任意组合**。

| 形态 | 谁监听 | 方向 | 配置字段 |
|---|---|---|---|
正向 WS | 协议端 | 双向（事件 + 调用） | `url` |
反向 WS | **Connect** | 双向 | `reverse_ws_listen` |
HTTP API | 协议端 | 仅调用（我们 POST） | `http_api_base` |
HTTP Webhook | **Connect** | 仅事件 | `http_webhook_listen` |

**只配正向 WS**（最简）：
```json
{ "kind": "onebot", "url": "ws://127.0.0.1:3001", "access_token": "" }
```

**四形态并存**（协议端同时开多个）：
```json
{
  "kind": "onebot",
  "url": "ws://127.0.0.1:3001",
  "reverse_ws_listen": "0.0.0.0:6700",
  "http_api_base": "http://127.0.0.1:5700",
  "http_webhook_listen": "0.0.0.0:5701",
  "access_token": ""
}
```

> **注意**：只要 `reverse_ws_listen` / `http_api_base` / `http_webhook_listen`
> 任一项非空，Connect 就切到**多形态实现**；三项都空则维持原来的正向 WS 行为。
> 这是向后兼容的设计。

#### 出站路由

同时存在 `http_api_base` 与反向 WS 活跃连接时，**优先走 HTTP API**：

```text
http_api_base 非空 → 用 HTTP API（无状态、最稳）
否则               → 用反向 WS 的活跃连接
```

#### 入站多源

反向 WS 与 Webhook 可以**同时开启**，事件都汇入同一个 sink。
协议端做冗余配置时天然支持；重复事件由上游按 `real_seq` 去重。

#### 反向 WS 路径

Connect 的反向 WS 服务端同时监听 `/` 与 `/onebot/v11/ws`，兼容常见协议端配置。

### 4.2 Milky（LLBot 等）—— HTTP 调 API + WS 只收事件

```json
{ "kind": "milky", "endpoint": "http://127.0.0.1:3010", "access_token": "" }
```

> ⚠️ Milky 的 WS **只能收事件**，所有 API 调用必须走 `POST /api/{action}`。
> 这与 OneBot「WS 能双向」根本不同，不能混用一套实现。
> 仅支持明文 `http://`，TLS 交由反向代理。

### 4.3 Satori（LLBot 等）—— HTTP + WS

```json
{
  "kind": "satori",
  "endpoint": "http://127.0.0.1:5600",
  "platform": "LLBot",
  "user_id": 1234567890,
  "access_token": ""
}
```

> `platform` 与 `user_id` 是**必需**的：它们分别填充 `Satori-Platform` 与
> `Satori-User-ID` 请求头，缺任一个都会被拒。WS 连上后还会先发 `{"op": 3}` 鉴权包。

#### Satori 事件会被翻译成 OneBot 形状

Connect 内部执行 `event_to_onebot()` 翻译，映射规则：

| Satori | → | OneBot v11 |
|---|---|---|
`type: "message-created"` | → | `post_type:"message"` + `message_type` |
`channel.type == 1`（DIRECT） | → | `message_type:"private"` |
`channel.type == 0`（TEXT） | → | `message_type:"group"` + `group_id` |
`timestamp`（毫秒） | → | `time`（秒） |
`message.id` | → | **`real_seq`**（去重键） |
`message.elements[]` | → | **`raw_message`**（CQ 码） |
`user.name` | → | `sender.nickname` |
`guild-member-added/removed` | → | `notice` + `group_increase/group_decrease` |

**三个关键行为**：

1. **CQ 码转义**：`&` `[` `]` `,` 会被转义为 `&amp;` `&#91;` `&#93;` `&#44;`，
   否则用户发送 `[CQ:x]` 会被解析成消息段，产生注入
2. **未识别类型明确丢弃**（返回 `None`），不向上游伪造语义错误的事件
3. **`raw_message` 是硬依赖**：上游 `query` 插件靠 `[CQ:at,...]` 匹配命令，
   缺了它命令永远不触发

### 4.4 WebUI（可选）

```json
{ "webui": { "listen_addr": "127.0.0.1:8080" } }
```

留空则完全不启用。

**提供两个端点**：

| 路径 | 内容 |
|---|---|
`GET /` | HTML 状态面板 |
`GET /api/status` | JSON：链路状态、bot 列表、统计、脱敏配置 |

**面板展示**：
- 上游加密链路（已连接 / 未连接）
- 下游协议类型 + bot 列表
- 统计：运行时长、转发事件数、处理调用数
- 配置摘要

> ⚠️ **只读设计，且 `private_key` / `psk` / `access_token` 一律不输出。**
> 理由：WebUI 常被反代到内网甚至公网，泄漏私钥等于身份被冒充。
> 配置改动请编辑文件后重启，更安全也更可审计。

## 五、启动顺序

1. 先启动 **IM 协议端**（NapCat / LLBot），确认它在监听
2. 再启动 **NyaNyaBot**（宿主），确认日志出现 `connect: listening`
3. 最后启动 **Connect**：

```bash
nyanyabot-connect run ./connect.json
```

正常时依次看到：

```text
nyanyabot-connect starting   upstream=... downstream=onebot
onebot reverse_ws: listening                      ← 反向 WS 已监听（若启用）
onebot webhook: listening                          ← Webhook 已监听（若启用）
onebot downstream: connected                       ← 正向 WS 连上（若启用）
上游握手完成                                        ← Noise 握手成功
webui: listening                                   ← 管理面板（若启用）
桥接就绪
```

宿主侧对应出现 `connect: handshake complete`。

## 六、常见问题

| 现象 | 原因 |
|---|---|
宿主日志 `connect: handshake rejected` | `key_id` 不在 `peers` 白名单，或 `psk` 不一致 |
`remote_public_key must be 32 bytes` | 公钥 base64 解出来不是 32 字节，检查是否贴错 |
`onebot downstream: not connected` | 下游 WS 还没连上（IM 协议端没启动或端口错） |
`http_webhook: inbound-only` | 这是宿主侧限制，webhook 不能主动 call，属正常 |
事件到了但插件不响应命令 | 下游没提供 `raw_message`（CQ 码）。`query` 插件靠它匹配 `[CQ:at,...]` |

## 七、安全提示

1. **私钥与 psk 不进仓库**。`identity_key_file` 的文件权限建议 `0600`
2. **不在传输间重试 `send_*`**：`send_group_msg` 超时时消息可能已经发出去了，
   重放会导致重复发消息。Connect 与宿主都遵守这条
3. **`key_id` 未知时不泄露存在性**：统一返回 `handshake rejected`，
   避免攻击者靠错误消息探测有效 key_id
4. **恒定时间比较**用于入站 token 校验，避免时序侧信道