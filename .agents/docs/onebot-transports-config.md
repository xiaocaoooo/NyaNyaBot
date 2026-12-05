# OneBot 四种传输：配置与共存规则

> 实现：`crates/nyanyabot/src/onebot/{transport,forwardws,httpapi,httpwebhook}.rs`
> 既有反向 WS：`crates/nyanyabot/src/onebot/reversews/mod.rs`
> 相关文档：`onebot-transport.md`（抽象设计）、`decision-log.md` D-005

## 一、四种传输一览

| 传输 | 谁监听 | 谁发起连接 | 能主动 call | 能接入事件 |
|---|---|---|---|---|
| `reverse_ws` | 我们 | 协议端 | ✅ | ✅ |
| `forward_ws` | 协议端 | 我们（含重连） | ✅ | ✅ |
| `http_api` | 协议端 | 我们（每次 POST） | ✅ | ❌ |
| `http_webhook` | 我们 | 协议端 | ❌ 仅入站 | ✅ |

一句话记忆：
- **WS 双向**（反向 / 正向），只差「谁连谁」与「谁负责重连」
- **HTTP 拆成两半**：`http_api` 管出站、`http_webhook` 管入站，二者**常常搭配使用**

## 二、配置写法

`config.json` 的 `onebot` 段：

```json
{
  "onebot": {
    "reverse_ws": {
      "listen_addr": "0.0.0.0:3001",
      "access_token": ""
    },
    "forward_ws": {
      "url": "ws://127.0.0.1:6700",
      "access_token": "",
      "reconnect_backoff_start_secs": 1,
      "reconnect_backoff_max_secs": 60
    },
    "http_api": {
      "base_url": "http://127.0.0.1:5700",
      "access_token": "",
      "timeout_secs": 30
    },
    "http_webhook": {
      "listen_addr": "0.0.0.0:5701",
      "secret": "",
      "path": "/"
    }
  }
}
```

### 字段说明

**`reverse_ws`**（`ReverseWSConfig`）
- `listen_addr`：默认 `0.0.0.0:3001`
- `access_token`：接受 `Authorization: Bearer` 与 `?access_token=`，空表示不校验

**`forward_ws`**（`ForwardWSConfig`，可选）
- `url`：协议端 WS 地址
- `access_token`：以 `Authorization: Bearer` 头发送
- `reconnect_backoff_start_secs`：退避起点，默认 1
- `reconnect_backoff_max_secs`：退避上限，默认 60

**`http_api`**（`HttpApiConfig`，可选）
- `base_url`：API 根地址，实际请求 `POST {base_url}/{action}`
- `access_token`：Bearer 头，空则不带头
- `timeout_secs`：单次请求超时，默认 30

**`http_webhook`**（`HttpWebhookConfig`，可选）
- `listen_addr`：事件接收监听地址
- `secret`：接受 `Authorization: Bearer` 与 `?access_token=`，空表示不校验
- `path`：接收路径，默认 `/`

## 三、共存规则

### 3.1 四段可并存

四段互不排斥，可任意组合同时启用。典型部署：

| 场景 | 配置 |
|---|---|
| 传统单 bot | 只配 `reverse_ws` |
| 协议端在 NAT 内、只能我们连出去 | `forward_ws` |
| 协议端只提供 HTTP | `http_api` + `http_webhook` |
| 高可用：事件走 WS、调用走 HTTP | `forward_ws`（事件）+ `http_api`（调用） |

### 3.2 至少一段必填

```rust
pub fn validate(&self) -> anyhow::Result<()> {
    if self.active_transports().is_empty() {
        bail!("onebot: at least one transport must be configured ...");
    }
}
```

**注意**：`reverse_ws` 有默认监听地址，所以「空配置」等价于「只用反向 WS」，不会报错。
这条校验真正拦的是「显式清空 `reverse_ws.listen_addr`、又没配其它传输」。

### 3.3 出站路由优先级

同一个 `self_id` 被多条传输覆盖时，`call` 走**优先级最高**的那条：

```
reverse_ws(0) > forward_ws(1) > http_api(2) > http_webhook(3)
```

- 反向 WS 优先：长连接、延迟最低、会话管理成熟
- Webhook 只在入站侧，不参与出站竞争（`can_call() == false`）

### 3.4 `self_id` 语义

| 场景 | 行为 |
|---|---|
| `self_id != 0`，一条传输覆盖 | 用它 |
| `self_id != 0`，多条覆盖 | 按优先级取最高 |
| `self_id != 0`，单传输但 bot_ids 尚空 | 交给唯一传输（启动期兼容） |
| `self_id != 0`，多传输且无覆盖 | **报错**，不猜测 |
| `self_id == 0`，单传输 | 用它（兼容旧部署） |
| `self_id == 0`，多传输 | **报错**，要求指定 `self_id` |

原因：发消息有副作用，`self_id == 0` 在多传输下的「随便挑一个」会让消息进错群。

### 3.5 `http_api` 的特殊性：不声明 bot

`HttpApi::bot_ids()` 恒返回空 —— 它是无状态出站通道，不持有会话，无从得知有哪些 bot。
返回空意味着它**不会抢占路由**，只在显式 `self_id` 或单传输推断时被选中。

## 四、安全红线

**绝不在传输之间重试 `send_*`。**

`send_group_msg` 超时时消息**可能已经发出去了**，重放会造成重复发消息。
断线期间的在途 `call` 一律立即失败（`forward_ws` 断线时会 `clear_link()` 清空在途请求）。

各传输的行为：
- `forward_ws`：断线 → 在途请求立即失败 → 退避重连（1→60s，±20% 抖动防惊群）
- `http_api`：每次独立，超时即失败，不重试
- `http_webhook`：仅入站，`call` 直接报错

## 五、鉴权对照

| 传输 | 支持的凭据形式 | 比较方式 |
|---|---|---|
| `reverse_ws` | `Authorization: Bearer`、`?access_token=` | 恒定时间 |
| `forward_ws` | `Authorization: Bearer`（我们主动带） | — |
| `http_api` | `Authorization: Bearer`（我们主动带） | — |
| `http_webhook` | `Authorization: Bearer`、`?access_token=` | 恒定时间 |

恒定时间比较用于**入站**校验，避免通过响应时间逐字节猜测 token。

## 六、验证状态

```
单测：reverse_ws 11 + forward_ws 5 + http_api 8 + http_webhook 9
e2e ：tests/onebot_transports_e2e.rs 5 个真实网络测试
全量：265 passed
clippy：零告警
```

e2e 曾抓到一个真实死锁：`forward_ws` 的登录信息查询在读循环启动前 await，
导致无人读 socket。已修复（读循环提前到独立 task + 查询加 3s 超时）。

## 七、尚未完成

- **App 层容器接线**：四种传输的实现都已就绪，但尚未组装进 `OneBotTransports`
  并接入 `App` / `Dispatcher`。这是把「能配」变成「真正跑起来」的最后一步。
- **PR 说明**：受用户规则「不能对 GitHub 进行写操作」约束，暂缓。
