# NyaNyaBotConnect 协议设计（v0 草案）

> 状态：**已实现**。Connect 侧与宿主侧的落地情况见 `connect-implementation.md`。
> 前置决策：D-004（`snow` + `Noise_KKpsk0_25519_ChaChaPoly_BLAKE2s`）

---

## 1. 拓扑与连接方向

```
NapCat / Milky 协议端 / Satori 服务端
        ↑↓  OneBot / Milky / Satori（现成协议）
  ┌─────────────────┐
  │ NyaNyaBotConnect│   跑在用户侧（可能在 NAT 后）
  └─────────────────┘
        ↑↓  本文件定义的协议（Noise 加密）
  ┌─────────────────┐
  │    NyaNyaBot    │   跑在服务器侧
  └─────────────────┘
```

### 连接发起方：Connect

**理由**：
1. Connect 是客户端侧程序，通常位于 NAT / 内网之后，**只能主动出连**。
2. NyaNyaBot 通常有公网可达性（服务器），适合监听。
3. 与现有 `reverse_ws` 的心智一致：协议端连进来。

**因此**：
- NyaNyaBot 提供 **WSS 监听**（如 `wss://0.0.0.0:9443/connect`）
- Connect 作为 **Noise initiator** 主动连接
- 在 `Noise_KKpsk0` 语义中，initiator 先发 m1

### 与 IM 侧的连接

Connect 对 IM 侧扮演**服务端**（NapCat 作为 WS 客户端连入），
这样才能复用 NapCat 的「反向 WebSocket」配置习惯。

> 这与 NyaNyaBot 现在的 `reverse_ws` 角色重叠——但发生在 Connect 进程中，
> 不冲突。NyaNyaBot 侧只保留 `connect` 适配器这一条通道。

---

## 2. 帧格式

### 2.1 传输层分帧（TLS 之上、Noise 之下）

WebSocket 二进制帧，内容：

```
+--------+------------------+
| u32 BE |   ciphertext     |
|  len   |   (len bytes)    |
+--------+------------------+
```

- `len` = 后续密文字节数
- 明文上限 **65519**（Noise 单消息 65535 − 16 tag）
- 因此单帧密文上限 65535，整帧上限 65539

### 2.2 握手前：key_id 前导

WebSocket 建连后、Noise 握手前，initiator 先发 **8 字节**明文 `key_id`：

```
+------------------+
| key_id (8 bytes) |
+------------------+
```

- `key_id = BLAKE2s(静态公钥)[0..8]` 或配置里显式指定
- 双方据此在本地表中查 `(对端静态公钥, 32B PSK)`
- **必须是明文**：此时还没建立加密信道
- 查不到 → 立即关闭连接并记录告警（不泄露是否存在该 key_id，统一回同一错误）

> ⚠️ `key_id` 是明文传输的，攻击者可观察到「有连接尝试」。这是为换取
> 「静态公钥不上线」所付的代价。若需要更强的元数据隐藏，需另加一层
> 固定长度填充 + 统一时序，本版本不做。

### 2.3 握手后：Noise TransportState

握手完成后，`TransportState::write_message` / `read_message` 逐帧加解密。
nonce 由 snow 内部自增，**重放帧必然 `decrypt error`**（已实测）。

---

## 3. 消息层（Noise 明文内容）

密文解出来后是一个 JSON 对象（UTF-8）：

```jsonc
{
  "v": 1,                    // 协议版本
  "id": "uuid-v4",           // 请求/响应关联；单向消息为 null
  "kind": "event" | "call" | "reply" | "control",
  // 以下按 kind 取其一
}
```

### 3.1 `call` —— NyaNyaBot → Connect（下发 API 调用）

```jsonc
{
  "v": 1,
  "id": "550e8400-...",
  "kind": "call",
  "self_id": 123456789,
  "action": "send_group_msg",
  "params": { "group_id": 987654321, "message": [...] }
}
```

Connect 侧把它翻译成对应 IM 协议（OneBot / Milky / Satori）后发出。

### 3.2 `reply` —— Connect → NyaNyaBot（API 响应）

```jsonc
{
  "v": 1,
  "id": "550e8400-...",     // 与 call 的 id 相同
  "kind": "reply",
  "status": "ok" | "failed",
  "retcode": 0,
  "msg": "",
  "data": { }
}
```

**错误约定**（与现有 `ApiResponse` 保持一致，插件侧无需感知差异）：
- 传输层故障 → **不发 reply**，直接断链，由 NyaNyaBot 侧超时处理
- 业务失败 → 发 `status: "failed"` 的 reply，**不抛错**
  （避免插件要在两种错误形态间切换）

### 3.3 `event` —— Connect → NyaNyaBot（事件上报）

```jsonc
{
  "v": 1,
  "id": null,
  "kind": "event",
  "self_id": 123456789,
  "event": { /* OneBot v11 形状的事件 */ }
}
```

**关键约定**：`event` 必须是**已经翻译成 OneBot v11 形状**的事件。
理由：NyaNyaBot 的内部枢纽 IR 就是 OneBot 形状，
Connect 侧完成翻译可以让 `connect` 适配器退化成纯管道（不做翻译）。

好处：NyaNyaBot 侧实现极简，且新增 IM 协议只需改 Connect。
风险：Connect 与 NyaNyaBot 必须对「OneBot 形状」有一致的定义——
用 `_protocol` / `_native` 旁挂字段保留原生信息作为逃生门。

### 3.4 `control` —— 双向控制

```jsonc
{ "v": 1, "id": "uuid", "kind": "control", "op": "ping" }
{ "v": 1, "id": "uuid", "kind": "control", "op": "pong" }
{ "v": 1, "id": null,   "kind": "control", "op": "hello",
  "bots": [ { "self_id": 123, "protocol": "onebot", "nickname": "..." } ] }
{ "v": 1, "id": null,   "kind": "control", "op": "rekey" }
{ "v": 1, "id": null,   "kind": "control", "op": "bye", "reason": "..." }
```

- `hello`：握手完成后 Connect 立即发送，告知自己当前持有哪些 bot
  → NyaNyaBot 的 `connect` 适配器据此实现 `bot_ids()`
- `rekey`：请求双方执行 `TransportState::rekey()`（Noise §11.3，属应用职责）
- `bye`：优雅关闭意图，收到后对端应主动断开而非等待超时

---

## 4. 分片

`event` 的 payload 可能超过 65519 字节（长消息、合并转发）。

**方案**：在消息层之上加一层分片，**每个分片独立走一次 Noise 加密**。

```jsonc
{
  "v": 1,
  "id": "uuid",
  "kind": "frag",
  "msg_id": "uuid",     // 同一条逻辑消息的所有分片共享
  "seq": 0,
  "total": 3,
  "data": "<base64 分片内容>"
}
```

- 分片大小建议 **16 KiB**（留足余量给 JSON 外壳与加密开销）
- 接收方按 `msg_id` 聚合，收齐 `total` 片后拼接再解析
- **超时清理**：单条消息 60 秒未收齐则丢弃并告警（防止内存泄漏）
- 分片顺序不可依赖：按 `seq` 重组

> 为什么不在 Noise 之下分片：Noise 的 API 是「一问一答」的，
> 在它下面拆包需要自己管理 nonce 与重组，容易出错。放在上面更安全。

---

## 5. 会话状态机

```
        ┌──────────────┐
        │ Disconnected │
        └──────┬───────┘
               │ connect()
               ▼
        ┌──────────────┐
        │  TcpTlsUp    │   WSS 建连成功
        └──────┬───────┘
               │ send key_id
               ▼
        ┌──────────────┐
        │ Handshaking  │   Noise_KKpsk0 1 RTT
        └──────┬───────┘   失败 → Backoff
               │ 握手完成
               ▼
        ┌──────────────┐
        │    Ready     │◄──── ping/pong 心跳
        └──────┬───────┘
               │ 收到 bye / 读写出错 / 心跳超时
               ▼
        ┌──────────────┐
        │  Draining    │   拒绝新 call，等待在途 call 完成（上限 5s）
        └──────┬───────┘
               ▼
        ┌──────────────┐
        │    Closed    │
        └──────┬───────┘
               │ 若未主动退出
               ▼
        ┌──────────────┐
        │   Backoff    │   指数退避 1→2→4→…→60s（±20% 抖动）
        └──────┬───────┘
               └────────► 回到 TcpTlsUp
```

### 状态机要点

- **`TransportState` 必须被单个任务独占**（用 `select!` 在读写之间调度），
  否则并发加密会打乱 nonce 顺序 → 对端解密失败。
  多路复用交给消息层的 `id`，**不靠多个加密流**。
- `Draining` 阶段：已有 `call` 必须收到 reply 或超时，不能直接丢弃
  （否则宿主侧会挂 30 秒）。
- 重连成功后，**在途的 `call` 不会自动重放**——
  这是刻意的（见安全红线）。

---

## 6. 心跳与超时

| 项 | 值 | 说明 |
|---|---|---|
心跳间隔 | 30s | 主动发 `control/ping` |
心跳超时 | 90s | 连续 3 次未收到 pong → 判定断链 |
`call` 超时 | 30s | 与现有 `reversws::call_raw` 一致 |
握手超时 | 10s | 与现有 `pluginhost` 的 START_TIMEOUT 一致 |
分片重组超时 | 60s | 未收齐即丢弃 |
优雅关闭等待 | 5s | `Draining` 阶段上限 |

---

## 7. 重连与退避

- 退避序列：1s, 2s, 4s, 8s, 16s, 32s, 60s（上限）
- 抖动：±20%（避免多 Connect 同时重连造成惊群）
- 成功后**重置**退避计数器
- 连续失败 10 次后降为每 60s 重试一次，并记录 `error` 级日志

---

## 8. 错误码

消息层的 `reply.retcode` 沿用 OneBot 语义（`0` 成功、负数为失败）。
另外定义**链路级**错误（用于 `control/bye` 的 `reason` 与日志分类）：

| 码 | 名称 | 含义 | 处置 |
|---|---|---|---|
`0` | OK | 正常 | — |
`-1` | UNKNOWN | 未分类错误 | 重连 |
`-2` | KEY_ID_UNKNOWN | 对端 key_id 不在本地表 | **不重连**，需人工配对 |
`-3` | HANDSHAKE_FAILED | Noise 握手失败（PSK 不匹配 / 版本不符） | 退避重连 |
`-4` | VERSION_MISMATCH | `v` 字段不支持 | 不重连，需升级 |
`-5` | FRAME_TOO_LARGE | 单帧超限 | 记录并丢弃该消息 |
`-6` | REPLAY_DETECTED | Noise 解密失败（疑似重放） | 断链并退避 |
`-7` | HEARTBEAT_TIMEOUT | 心跳超时 | 重连 |
`-8` | BACKPRESSURE | 对端处理不过来 | 短暂退避 |

> `KEY_ID_UNKNOWN` 与 `VERSION_MISMATCH` 不自动重连：这类错误重试无用，
> 只会刷日志，必须人工介入（重新配对 / 升级）。

---

## 9. 安全红线（与 D-005b 呼应）

**绝不在断链后自动重放 `call`。**

理由：`send_group_msg` 这类调用一旦超时，消息**可能已经发到 IM 平台**。
重放会导致重复发消息。宁可让宿主侧看到一次失败，也不能冒重复的风险。

实现约束：
- 重连成功后，所有在途 `call` 一律以「连接中断」错误返回
- 不做「未收到 reply 就换连接重发」的逻辑

---

## 10. 配置形态（两侧）

### NyaNyaBot 侧（`config.json`）

```jsonc
{
  "protocols": {
    "connect": {
      "enabled": true,
      "listen_addr": "0.0.0.0:9443",
      "path": "/connect",
      "tls": { "cert": "/path/cert.pem", "key": "/path/key.pem" },
      "peers": [
        {
          "key_id": "0011223344556677",       // 8 字节 hex
          "public_key": "<base64 Curve25519 公钥>",
          "psk": "<base64 32 字节>"
        }
      ]
    }
  }
}
```

- 自己的静态私钥单独存（不放进 `config.json`，避免配置被随意读取）
- `peers` 是白名单：不在表里的 key_id 直接拒绝

### Connect 侧

```jsonc
{
  "connect": {
    "server": "wss://bot.example.com:9443/connect",
    "key_id": "0011223344556677",
    "public_key": "<自己的 Curve25519 公钥>",
    "private_key_file": "/path/identity.key",
    "peer_public_key": "<NyaNyaBot 的 Curve25519 公钥>",
    "psk": "<base64 32 字节>"
  },
  "im": {
    "onebot": { "listen_addr": "0.0.0.0:6700", "access_token": "..." },
    "milky":  { "listen_addr": "0.0.0.0:8080", "access_token": "..." }
  }
}
```

---

## 11. 待定事项

| # | 议题 | 说明 |
|---|---|---|
1 | TLS 由谁终止 | 本设计假设 NyaNyaBot 自己跑 TLS（`axum-server` + rustls）。若前面有 Caddy/nginx 终止 TLS，则 Noise 层独立于 TLS 存在，仍然有效 |
2 | 首次配对的用户流程 | 怎么把两个公钥 + PSK 安全地送到两端？建议：Connect 首次运行生成密钥对并打印二维码/指纹，用户在 NyaNyaBot 侧录入 |
3 | 一个 Connect 能否连多个 NyaNyaBot | `Noise_KKpsk0` 的 key_id 前导天然支持；需确认业务上是否有此需求 |
4 | `hello` 里的 bot 列表动态性 | 若 IM 侧新账号上线，Connect 需发增量通知（新增 `control/op=bot_added`）还是重新 `hello`？建议前者 |
5 | 是否需要压缩 | 事件 JSON 冗余度高，压缩后可显著减小。但压缩在加密前更有效（加密后不可压）。建议先不做 |