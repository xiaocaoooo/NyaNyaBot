# NyaNyaBotConnect 实现与验证状态

> 配置与配对：`connect-config-guide.md`
> 协议规范：`connect-protocol.md`
> 职责边界：`responsibility-boundary.md`

## 一、模块总览

| 模块 | 职责 |
|---|---|
`protocol.rs` | 消息层：`Call` / `Reply` / `Event` / `Control` / `Frag` |
`crypto.rs` | `Noise_KKpsk0` 握手、加解密、rekey、密钥生成 |
`session.rs` | 上游 initiator 握手 + 双向会话循环 |
`wsstream.rs` | WebSocket ↔ `AsyncRead/AsyncWrite` 桥接 |
`bridge.rs` | 事件包装、调用转发、`control/hello` |
`config.rs` | 配置结构与校验 |
`downstream/` | 三种 IM 协议端对接 |
`webui.rs` | 只读管理面板 |
`main.rs` | 可执行入口（`keygen` / `run`） |

## 二、下游实现对照

| 下游 | 文件 | 连接形态 | API 调用 |
|---|---|---|---|
OneBot（单形态） | `downstream/onebot.rs` | 正向 WS + 重连 | 同一 WS 连接（echo） |
OneBot（多形态） | `downstream/onebot_multi.rs` | 反向 WS / HTTP API / HTTP Webhook | HTTP API 优先，回落反向 WS |
Milky | `downstream/milky.rs` | WS **只收事件** | `POST /api/{action}` |
Satori | `downstream/satori.rs` | WS（先发 `{"op":3}`） | `POST /v1/{action}` |
Satori 翻译 | `downstream/satori_translate.rs` | — | 事件翻译成 OneBot 形状 |

### 连接形态的方向

| 形态 | 谁监听 | 说明 |
|---|---|---|
正向 WS | 协议端 | Connect 连出去，自带指数退避重连 |
反向 WS | **Connect** | 协议端连入，同时监听 `/` 与 `/onebot/v11/ws` |
HTTP API | 协议端 | Connect 主动 POST |
HTTP Webhook | **Connect** | 协议端推送，恒定时间 token 校验 |

## 三、验证覆盖

### 单元测试（104 个）

| 领域 | 覆盖点 |
|---|---|
消息层 | 各变体编解码、未知 kind 拒绝、CQ 码字段保留 |
加密 | 握手双向、重放拒绝、PSK 不匹配、rekey、超长明文拒绝 |
帧层 | 大端长度、粘包、半包（未收全≠错误）、越界拒绝 |
翻译 | 群/私聊映射、CQ 转义、图片/表情段、未知类型丢弃、时间戳缺省 |
多形态 | 出站路由、多源入站、token 校验、HTTP 响应归一化 |
配置 | key_id 解析与校验、base64 |

### 集成测试（3 个，真实操作系统进程）

`tests/dual_process_e2e.rs`：

| 测试 | 验证 |
|---|---|
`connect_binary_starts_and_handshakes` | `CARGO_BIN_EXE` 起真子进程 + 临时 config.json → WS 连接 → Noise 握手 → 首帧 `control/hello` |
`invalid_config_exits_nonzero` | 非法配置 → 非 0 退出码 + stderr 说明原因 |
`help_subcommand_succeeds` | CLI 冒烟 |

### 真实网络测试（在 `onebot_multi.rs` 内）

| 测试 | 验证 |
|---|---|
`reverse_ws_round_trip` | mock 协议端连入 → 推事件 → Connect 调用 → echo 回包 |
`webhook_receives_event_and_checks_token` | 错 token → 401 且事件不落地；正确 → 204 且送达 |

### 宿主侧（`NyaNyaBot-wt`）

> 下表是**逐条对照说明**，不含测试总数：总数会随补测增长（此处曾写「274 个测试」，
> 早已过期）。要当前真实数字，跑 `cargo test -p nyanyabot --lib` 看 `test result` 行，
> 或看 `./scripts/ci-test.sh` 的 `[ci-test]` 汇总输出——**以实测为准，别往文档里写死计数**。

| 测试文件 | 验证 |
|---|---|
`connect_realnet_e2e.rs` | 真实 TCP：双向往返 + 未知 key_id 拒绝不泄露 |
`connect_ws_e2e.rs` | 真实 WebSocket：宿主 axum WS ↔ Connect WsByteStream |
`onebot_transports_e2e.rs` | 宿主四种 OneBot 传输的 mock 协议端验证 |

## 四、关键实现决策

### I-001 跨仓库 path 依赖共享协议定义

宿主 `crates/nyanyabot/Cargo.toml`：
```toml
nyanyabot-connect = { path = "../../../NyaNyaBotConnect" }
```

**理由**：`Message` / `Handshake` / `Transport` 必须只有一个真源。
两侧各抄一份迟早漂移。

**代价**：两个仓库须在同一父目录下才能编译。

### I-002 `Transport` 包在 `Arc<Mutex<>>` 里

Noise 收发用两个独立 nonce 计数器，但 Rust 把 `TransportState` 当整体可变对象；
`select!` 同时读写时借用检查器不允许两个 `&mut`。

解法：每个方向只在**一次加解密操作期间**持锁。`Mutex` 串行化同类操作，
因此**方向内帧序严格一致** —— 这正是 Noise 的要求。

### I-003 TLS 交给反向代理，v0 明文 WS

- Noise 已加密全部内容，TLS 是额外纵深防御而非唯一防线
- 部署里本来就有 Caddy 做 TLS 终止
- `tls_cert` / `tls_key` 字段保留，将来接 `axum-server` 时用

### I-004 `decode_frame` 用 `Option` 表达「未收全」

```rust
pub fn decode_frame(buf: &[u8]) -> Result<Option<(&[u8], usize)>>
```

- `Ok(None)` = 还没收全，继续读
- `Err` = 长度非法（对端实现有问题或数据被破坏）

把「还没收完」当成错误会让流式读取完全无法工作。

### I-005 `bot_ids()` 用 `try_read` 不阻塞

`ProtocolAdapter::bot_ids()` 是同步契约，但链路里的名单是异步锁。
拿不到锁时返回空 —— **宁可漏过滤一次自机，也不阻塞事件循环**。

### I-006 握手失败不泄露 key_id 是否存在

查不到 key_id 时统一报 `"connect: handshake rejected"`，
不区分「key_id 不存在」与「PSK 不匹配」。
否则攻击者能靠错误消息探测有效 key_id。

### I-007 WebUI 只读且脱敏

WebUI 常被反代到内网甚至公网，泄漏私钥等于身份被冒充。
因此面板只读，`private_key` / `psk` / `access_token` 一律不输出。
配置改动走文件 + 重启，更安全也更可审计。

### I-008 多形态出站优先 HTTP API

`http_api_base` 非空时优先走 HTTP：无状态、无需维护连接、最稳。
反向 WS 需要活跃连接与 echo 关联，作为回落。

## 五、已知缺口

### 5.1 真实宿主二进制未纳入 e2e

双进程测试中 **Connect 是真子进程**，但**宿主侧是同协议 mock**
（`Handshake::responder` + `WsByteStream`）。

**原因**：真实宿主二进制需要完整 `config.json`、插件目录、可能还有数据库，
启动成本高且在 CI 中脆弱。而这条链路里宿主只做两件事——Noise responder 握手
与收发帧，mock 行为完全一致。

**已覆盖**：配置反序列化、CLI 行为、进程生命周期、启动时序。
**未覆盖**：宿主二进制的真实启动路径。

### 5.2 分片重组未实现

`protocol.rs` 定义了 `FRAGMENT_CHUNK_SIZE = 16 * 1024` 与 `Message::Frag`，
但：

- 发送侧没人构造 `Frag`
- 接收侧 `link.rs` 只打警告：
  ```rust
  Message::Frag { .. } => warn!("connect: fragmented message reassembly not implemented yet")
  ```

**后果**：Noise 单帧明文上限 **65519 字节**，超限直接报错。
**任何超过 64 KB 的明文都发不出去** —— 大图片（base64 后）、长文本、
大的群成员列表都会踩到。

### 5.3 心跳只发不收

`server.rs` 的探活循环：

```rust
loop {
    sleep(30s);                                  // 硬编码，未用配置值
    if link.send_control(Ping).is_err() { break } // 只看"发得出去吗"
}
```

**问题**：
1. 只发 Ping，**从不校验 Pong** —— 对端假死（TCP 在但不再响应）检测不到
2. `heartbeat_interval_secs` / `heartbeat_timeout_secs` 定义了但未使用

### 5.4 rekey 协调（已实现，采用计数器驱动）

~~`Transport::rekey()` 有实现但活链路从不调用~~ → **现已实现自动轮换**。

**为什么不用「请求-确认握手」**：手动 rekey 要求两端在**完全相同的帧边界**切换密钥，
否则一侧已换、另一侧没换，后续帧必然解密失败。这种「停等」在有并发读写时无法保证。

**采用的方案（计数器驱动）**：
- `Transport` 增加 `rekey_after` / `sent` / `received`
- `DEFAULT_REKEY_AFTER = 1 << 20`（约百万条消息轮换一次）
- `seal()` 后 `sent += 1`，达阈值 `rekey_outgoing()`
- `open()` 后 `received += 1`，达阈值 `rekey_incoming()`

两端以**消息序号**为共同时间轴：第 N 条消息都先用旧密钥处理完，再各自轮换，
因此天然同步，没有竞态窗口。

**约束**：`set_rekey_after()` 两端必须同值。已用负向测试锁住
（一端 2、一端 0 → 第 3 条必然解密失败）。

`Message::Control` 的 `Rekey` 分支目前仍只记日志——真正的轮换在 `Transport`
内部按计数自动完成，不依赖控制帧。

## 六、优先级建议

| 项 | 严重度 | 理由 |
|---|---|---|
分片重组 | 🟠 中高 | 不发大图/大响应就没影响，但随时会踩 |
心跳 Pong 校验 | 🟠 中 | 影响故障检测速度，不影响正常跑 |
rekey 协调 | 🟡 低 | 短期无感，长期安全债 |
真实宿主二进制 e2e | 🟡 低 | 验证完备性，不影响功能 |

## 七、环境约束

- **所有 cargo 命令必须用 `zsh -l -c '...'`**，否则找不到 `/opt/homebrew/bin/cargo`
- 构建产物较大，磁盘紧张时先 `cargo clean`
