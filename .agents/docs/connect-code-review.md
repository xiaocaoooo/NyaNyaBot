# 代码审查报告

> 审查范围：`NyaNyaBotConnect` 全部源文件 + 宿主 `protocol/connect/`
> 审查侧重：错误路径、边界条件、状态机漏洞

## 一、发现的问题

### 【已修复】反向 WS 旧连接会把新连接清掉

**位置**：`NyaNyaBotConnect/src/downstream/onebot_multi.rs` 的 `handle_reverse`

**原代码**：
```rust
write.abort();
*state.this.session.lock().expect("session mutex") = None;   // 无条件清空
```

**问题**：协议端快速重连时（先建新连接、旧连接稍后断开），旧连接的清理逻辑
会把**已被替换掉的新连接**一并抹成 `None`。之后所有 `call` 都返回
`onebot reverse_ws: 无活跃连接`，直到协议端再次重连。

**触发条件**：协议端异常重启 / 网络抖动导致的同时存在两条连接。

**修复**：给每条连接分配 `conn_id`，清理时只在「登记的仍是自己」时才清空：
```rust
struct RevSession { tx, pending, conn_id: u64 }

// 清理时
let mut guard = state.this.session.lock().expect("session mutex");
if guard.as_ref().map(|s| s.conn_id) == Some(conn_id) {
    *guard = None;
}
```

**回归测试**：`old_connection_exit_does_not_clobber_new_session`
—— 连 A → 连 B（替换 A）→ 关 A → 断言 B 仍能收到调用。
修复前该测试会在 3 秒处超时失败。

> 宿主侧的 `server.rs::handle_socket` 本来就有 `Arc::ptr_eq` 检查，
> Connect 侧此前遗漏了等价保护。

## 二、待观察项（未改，行为本身有争议）

### 2.1 `message` 与 `raw_message` 的转义不一致

`satori_translate.rs` 里：
- `elements_to_cq`（→ `raw_message`）对文本做了 CQ 转义：`& [ ] ,`
- `elements_to_text`（→ `message`）**没有转义**

**影响**：若插件读 `message` 字段并按 CQ 码解析，用户发送的
`[CQ:face,id=1]` 会被当成真段。目前插件主要用 `raw_message` 匹配命令，
所以实际风险低。

**为什么没改**：OneBot v11 的 `message` 在字符串格式下本就等于 CQ 串，
改成转义会改变语义（可能影响面板展示）。属于需要产品决策的改动，
先记录不擅自动。

### 2.2 HTTP 响应不处理 `Transfer-Encoding: chunked`

`milky.rs` / `satori.rs` / `onebot_multi.rs` 都用手写 HTTP/1.1 读取响应，
`parse_http_json` 只按 `\r\n\r\n` 切分后把剩下全当 body。

**影响**：若协议端返回 chunked 编码，body 会带上 chunk 长度前缀导致解析失败。

**现状**：NapCat / LLBot 的 API 响应通常带 `Content-Length`，暂未观察到问题。
若遇到，换成 hyper 客户端即可。

### 2.3 宿主侧断线时不清空 pending —— 已修复

**位置**：`crates/nyanyabot/src/protocol/connect/link.rs` 的 `read_loop` 结束路径

```rust
if let Err(err) = read_loop(read_half, transport, pending, bot_ids, sink).await {
    warn!(error = %err, "connect: read loop ended");   // 只记日志
}
```

`pending` 映射在链路断开时**未被清空**，其中的 `oneshot::Sender` 只能随 `Arc`
释放时被丢弃。因此断线瞬间的在途 `call` 不会立即失败，而是要**等满
`call_timeout_secs`（默认 30 秒）**才返回超时。

**对比**：Connect 侧的 `forwardws.rs` 有 `clear_link()`：
```rust
fn clear_link(&self) {
    *self.tx.lock()... = None;
    // 在途请求全部失败：不重放、不排队
    self.pending.lock()... .clear();
}
```
即 Connect 断线会立即让在途请求失败，两侧行为不一致。

**已修复**：读任务在 `read_loop` 返回后主动清空：

```rust
let dropped = {
    let mut guard = pending.lock().expect("pending mutex");
    let n = guard.len();
    guard.clear();
    n
};
if dropped > 0 {
    debug!(dropped, "connect: cleared in-flight calls on disconnect");
}
```

注意 `pending` 传给 `read_loop` 时要先 `clone()`，否则原始句柄被 move 走、无法在之后清理。

**回归测试**：`in_flight_call_fails_fast_on_disconnect`
—— 发起一个永不回复的 `call`（超时 30s）→ 断开对端 → 断言 5 秒内返回错误。
修复前该测试会卡满 30 秒。

### 2.4 超大消息被静默丢弃

`session.rs` 写循环：
```rust
match guard.seal(&plaintext) {
    Ok(cipher) => cipher,
    Err(err) => { warn!(...); continue; }   // 丢弃该条消息
}
```

**根因**：Noise 单帧明文上限 65519 字节，超限必然失败。
**现状**：这是「分片重组未实现」的直接后果（见 `connect-implementation.md` §5.2）。
消息被丢弃时有 warn 日志，不会静默无声，但调用方收不到失败反馈。

## 三、审查确认无问题的部分

| 区域 | 结论 |
|---|---|
帧长度校验 | `frame.rs` 严格拒绝 `len < 16` 与 `len > 65535`，不会越界 |
读缓冲区 | `session.rs` 单帧处理完即 `drain`，缓冲区上限受 `MAX_CIPHERTEXT` 约束 |
常量时间比较 | webhook / reverse_ws 的 token 校验均用逐字节异或累积，无提前返回 |
未知 key_id | 统一 `handshake rejected`，不泄露该 key_id 是否存在 |
握手未完成 | `into_transport()` 前检查 `is_handshake_finished()` |
Satori 未知事件 | `event_to_onebot` 返回 `None` 并记 debug 日志，不伪造 |
配置缺省 | `webui` 段与三个多形态字段均可省略，老配置可读 |

## 四、本轮新增测试

### Connect 侧：68 → 89（+21）

**`onebot_multi.rs`（+3）**
- `old_connection_exit_does_not_clobber_new_session` —— 会话替换回归
- `conn_ids_are_unique` —— 连接号单调递增
- `spawn_with_no_forms_fails` —— 无形态配置必须报错

**`satori_translate.rs`（+12）**
- 缺 `channel` / 缺 `user` / 缺 `user.id` → 丢弃且不 panic
- `id` 为数字与字符串两种形态都能取
- 频道 id 非数字 → 保留消息但不填 `group_id`
- 缺 `message` / 缺 `message.id` → 空 `raw_message` / 空 `real_seq`
- 未知元素类型 → `[CQ:video]` 占位
- `br` 元素 → 换行
- 缺 `type` → 丢弃
- `guild-member-removed` → `group_decrease`
- 空 `text.attrs` → 空串

**`config.rs`（+6）**
- 大写 hex 的 key_id 可用
- key_id 前后空白被 trim
- 文件不存在时错误信息含路径
- 非法 JSON 报 `invalid config`
- 缺 `webui` 段时默认为空（不启用）
- 只配正向 WS 时三个多形态字段为空

### 集成测试：3（不变）

`dual_process_e2e.rs` —— 真子进程 + 临时配置 + 同协议 mock 宿主。

## 五、验证结果

```
NyaNyaBotConnect: 89 单元 + 3 集成 = 92 全绿，clippy 零告警
NyaNyaBot       : 265 全绿，clippy 零告警
```

## 六、未覆盖（属功能缺失，非测试缺失）

| 项 | 说明 |
|---|---|
分片重组 | 超 64 KB 明文发不出去，需实现 `Message::Frag` 的切分与重组 |
心跳 Pong 校验 | 只发 Ping 不校验 Pong，对端假死检测不到 |
rekey 协调 | `Transport::rekey()` 有实现但活链路从不调用 |
真实宿主二进制 e2e | 需完整配置与数据库，成本过高 |