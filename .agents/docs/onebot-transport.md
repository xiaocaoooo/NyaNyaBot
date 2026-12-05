# OneBot 多传输抽象设计

> 对应实现：`crates/nyanyabot/src/onebot/transport.rs`
> 相关决策：`decision-log.md` D-005

## 一、为什么需要这层抽象

现状：`App.onebot` 直接持有 `Arc<ReverseWsServer>`，OneBot 只有反向 WS 一种传输。

要做到「反向 WS / 正向 WS / HTTP API / HTTP Webhook 四种可并存」，必须先回答一个
此前不存在的问题：**同一个 `self_id` 可能被多条传输同时服务，`call` 该走哪条？**

`OneBotTransports` 就是回答这个问题的容器。

## 二、抽象面为什么这么小

四种传输的差别**只在投递机制**：action 名与参数格式完全一致。

| 传输 | 谁监听 | 方向 | 能否 call |
|---|---|---|---|
| 反向 WS | 我们 | 双向 | 能 |
| 正向 WS | 协议端 | 双向 | 能 |
| HTTP API | 协议端 | 出站 | 能 |
| HTTP Webhook | 我们 | **仅入站** | **不能** |

所以 trait 只有三件事：`kind()` / `bot_ids()` / `call()`。

## 三、事件推送刻意不放进 trait

四种传输的事件入口形态差别太大（WS 帧 vs HTTP 请求体 vs 连接生命周期），
强行统一只会把复杂度搬进抽象层而不是消除它。

各传输自己实现入口，归一化成 OneBot 形状后调用同一个 `EventSink`。

## 四、路由规则

| 场景 | 行为 |
|---|---|
| `self_id != 0`，恰好一条传输覆盖 | 用该传输 |
| `self_id != 0`，多条覆盖 | 按 `TransportKind::priority` 取最高 |
| `self_id != 0`，单传输但 bot_ids 尚空 | 交给唯一传输（它自己会拒绝或排队） |
| `self_id != 0`，多传输且无覆盖 | **报错**，不猜测、不回落 |
| `self_id == 0`，只有一条传输 | 用它（兼容既有单传输部署） |
| `self_id == 0`，多条传输 | **报错**，要求调用方指定 `self_id` |

### 优先级

```
ReverseWs(0) > ForwardWs(1) > HttpApi(2) > HttpWebhook(3)
```

- 反向 WS 排最前：长连接、延迟最低、已有成熟会话管理与重连
- HTTP API 排最后：每次调用都要建连接
- Webhook 只入站，不参与出站竞争

### 为什么 `self_id == 0` + 多传输要报错

`self_id == 0` 的语义是「随便挑一个发」。但发消息是有副作用的操作，
猜错了会让消息进错群。多传输下这个推断不再安全，必须让调用方显式指定。

## 五、一个刻意的容错

```rust
if self.transports.len() == 1 {
    return Ok(&self.transports[0]);  // bot_ids 尚空时
}
```

单传输部署下，`self_id != 0` 但 `bot_ids()` 还没填充（登录握手未完成）
是正常的启动期状态。此时拒绝请求会让启动期调用全部失败，
交给唯一传输自己决定（拒绝、排队或成功）更合理。

多传输时不做这个放宽 —— 无法确定该发给谁。

## 六、验证

```
onebot::transport  → 11 个单测
全量               → 238 passed
clippy             → 零告警
```

覆盖的行为：
- 路由到真正拥有该 bot 的传输
- 多传输 + 未知 bot → 报错
- 单传输 + `self_id=0` → 允许
- 多传输 + `self_id=0` → 报错
- 同一 bot 被多条覆盖 → 反向 WS 优先（且与声明顺序无关）
- Webhook 不能 call
- 无传输 → 报错而非静默成功
- `all_bot_ids` 去重升序

## 七、尚未接线

`OneBotTransports` 目前是**独立的抽象层**，还没有被 `App` / `ProtocolRegistry` 使用。

下一步是把 `reverse_ws` 包成一个 `OneBotTransport` 实现并接进去 ——
这是「重构 reverse_ws 为一种传输」那条任务的内容。届时现有全部测试必须保持不变。