# 宿主补测第三轮（round 2 补测收口记录）

工作目录：`NyaNyaBot-wt`（worktree，分支 `review-fixes`）
范围：仅 `crates/nyanyabot` 的 `#[cfg(test)]` 代码。未改动任何生产函数签名或逻辑。

## 1. 结果

`cargo test -p nyanyabot --lib` 从基线 **503** 提升到 **615**（+112），0 失败。

| 模块 | 基线测数 | 现在 | 新增 |
| --- | --- | --- | --- |
| `protocol/connect/link.rs` | 6 | 37 | **+31** |
| `chatlog/mod.rs` | 3 | 22 | +19 |
| `protocol/milky/event.rs` | 4 | 18 | +14 |
| `protocol/milky/api.rs` | 6 | 20 | +14 |
| `plugin/mod.rs` | 1 | 11 | +10 |
| `onebot/forwardws.rs` | 5 | 14 | +9 |
| `protocol/connect/server.rs` | 2 | 10 | +8 |
| `protocol/onebot.rs` | 5 | 12 | +7 |
| 合计 | 32 | 144 | **+112** |

`cron/mod.rs` 未补测，原因见第 5 节。

## 2. 取证命令与实测输出

三条门槛命令（每条落盘后立即执行，未通过不进入下一个文件）：

```
$ CARGO_INCREMENTAL=0 cargo check -p nyanyabot --lib --tests
   Compiling nyanyabot v0.1.0 (.../NyaNyaBot-wt/crates/nyanyabot)
warning: nyanyabot@0.1.0: webui/out not found; embedding frontend-placeholder
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 3.68s

$ CARGO_INCREMENTAL=0 cargo test -p nyanyabot --lib
test result: ok. 615 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 2.05s
CARGO_TEST_EXIT=0

$ CARGO_INCREMENTAL=0 cargo clippy -p nyanyabot --all-targets -- -D warnings 2>&1 | grep -E "^error" -A10
（无输出）
```

格式化只对本人修改的 8 个文件执行，未跑仓库级 `cargo fmt`：

```
$ rustfmt --edition 2024 --check <本人的 8 个文件>
ZERO_DIFF_ON_MY_8_FILES
```

全仓 `cargo fmt --check` 的唯一偏差来自他人文件
（`crates/nyanyabot-plugin-e2efull/src/main.rs`），与本轮无关。

### 关于 `cargo check` 的证据边界

本轮最重要的方法论教训：**`cargo check` 通过不代表测试通过**，对「挂起类」缺陷唯一的裁判是真跑测试。
本轮出现过一次真实事故：`milky/event.rs` 的一个测试自死锁，`cargo check` 完全绿，
`cargo test -p nyanyabot --lib` 则挂住 40 分钟（libtest 只在整轮结束才打印失败详情，
所以同一轮里另一条真失败的原因也从未输出）。判据应当是：

- 有 `Blocking waiting for file lock` 且无 `error[E...]` / `error:` 行：排队，不是失败
- `has been running for over 60 seconds`：测试自身有问题（挂起/死锁）
- 用管道接 `tail` 时 `$?` 取到的是 `tail` 的退出码，须用 zsh 的 `${pipestatus[1]}` 或直接落文件

## 3. 测试夹具的标准模式：`snapshot()`

`sink` 一类**同步回调**内部若使用 `std::sync::Mutex`（非重入），必须遵守：

```rust
/// 锁内只做 clone，返回时 Guard 已释放。
fn snapshot(seen: &Arc<Mutex<Vec<Value>>>) -> Vec<Value> {
    seen.lock().expect("mutex").clone()
}
```

两类必须避免的写法（本轮都实际踩到或排除了）：

1. **持 Guard 期间再调会 lock 同一把锁的生产函数** —— 同线程二次 lock 直接死锁，
   表现为测试挂住而不是失败。
2. **在断言的格式化实参里二次 lock**：
   ```rust
   assert!(seen.lock().unwrap().is_empty(), "got: {:?}", seen.lock().unwrap());
   ```
   格式化实参在 panic 分支求值，而外层 Guard 仍存活 —— 于是**断言该失败时反而死锁**，
   CI 表现为无故卡死，且看不出是哪条断言。

主动排查命令（多行匹配「同一个 assert 宏里出现两次 `.lock()`」）：

```
$ rg -U -n --glob '**/*.rs' 'assert[!\(]*[^;]*\.lock\(\)[^;]*\.lock\(\)' crates/nyanyabot/src
（无匹配）
```

该正则的有效性用已知坏写法作控制样本验证过（`/tmp/canary.rs` 能命中），
因此「无匹配」是真结论。

## 4. 按实现锁定的现行语义（行为锁定，不代表认可）

### 4.1 协议信封字段被丢弃（跨组件契约，建议上报决策）

同类的两条，都会让「靠信封字段做关联」的调用方静默拿到空值，比崩溃更难查：

1. **`reply.id` 不回填 `ApiResponse::echo`**。
   `link.rs::dispatch_inbound` 用 `ApiResponse { status, retcode, msg, data, ..Default::default() }`
   构造响应，协议里的 `id` 只用于内部唤醒等待者。因此走 Connect 链路的插件
   读 `echo` 得到的是空串，而走 OneBot HTTP/反向 WS 的插件能拿到。
2. **`Event` 外层的 `self_id` 不注入事件本体**。
   `dispatch_inbound` 只把 `event` 字段交给 sink（`sink(event)`），外层 `self_id` 被丢弃。
   Connect 侧必须自己把 `self_id` 写进事件 JSON，否则下游看到的是缺失/0。

### 4.2 seq / 数值解析

- `chatlog::parse_real_seq` 的字符串分支**不做数值校验**，只排除空串与 `"0"`；
  `"abc"` 原样透传。这与 `reaction::extract_message_id` 的处理一致，是全系统自洽的设计。
  代价：`UNIQUE(group_id, real_seq)` 之下，同群两条带相同垃圾 seq 的不同消息，
  第二条会被当重复丢弃（已由 `dedup_key_is_group_and_seq_after_normalization` 锁定）。
- `chatlog::as_i64` 与 `milky/api::as_i64` **语义不同**，容易误用：
  前者拒绝浮点（`1.0` → `None`），后者接受浮点并做 `as_f64 as i64` 截断 + 饱和溢出
  （`1e30` → `i64::MAX`）。两处都已分别锁定。
- `milky/api::normalize_response`：`retcode` 解析不出来时 `unwrap_or(0)`，
  于是没有 `status` 字段的响应会被判成 `ok`（**fail-open**）。已锁定并注明。

### 4.3 Connect 链路

- `MAX_FRAME` 是**开区间**上限：`m1_len > MAX_FRAME` 才拒绝，恰好等于会继续去读正文。
- 未知 `key_id` 的错误信息对所有输入**逐字节相同**，不回显 `key_id`，
  不含 `unknown` / `not found` / `no such` / `exists`（防端点枚举）。
- PSK 不匹配、未登记的客户端静态公钥，都必须在 `read m1` 处失败且**不产出 transport**。
- 握手消息用 u32 **大端**长度前缀（`m2` 的高三字节必为 0，小端会露出非零首字节）。
- `read_loop` 对分片的行为：未收齐绝不交付半成品；重复分片幂等；
  `seq >= total` / `total == 0` / 非 base64 三类畸形只丢弃不打断读循环；
  同一 `msg_id` 报冲突 `total` 时整条丢弃。
- 篡改密文一个字节必须让 `read_loop` 返回 `Err`（不静默黑洞化整条链路）。

### 4.4 其它

- `WsByteStream` 是 `Send` 但**不是 `Sync`**（axum `WebSocket` 内含 `Box<dyn hyper::upgrade::Io + Send>`）。
  生产路径不受影响，因为 `spawn_link` 只要求 `Send + Unpin + 'static`。
- 本版本 axum `extract::ws::Message` 没有 `is_binary()`，只能按变体 `matches!` 判定。
- `plugin::Manager::register` 只校验 `trim().is_empty()`，**写入时不 trim**，
  因此 `" sp "` 以原样字符串为键；`plugin_id` 属兼容性契约，刻意不做规范化。
- `onebot::ForwardWs::call` 的平台差异拦截发生在**连接检查之前**：
  provider 已知且动作不支持时返回 `Ok` + retcode 1404，
  provider 未知时放行到连接检查（宁放行不错杀）。
- `MilkyApi::new` 只 `trim_end_matches('/')`：**前导空白不裁剪**，
  于是 `"  http://..."` 会在校验期报错；`token` 完全原样保留（不 trim），这是刻意的。

## 5. 需改生产码才能测（只列不改）

1. **注入时钟**：`link.rs::now_ms()` 用 `std::time::SystemTime`。
   `ms_since_last_pong()` 因此不受 tokio 虚拟时钟影响，
   `server.rs::handle_socket` 的「心跳超时丢链路」与「只有当前链路才清空 slot」两条分支
   无法确定性地测。建议把时钟作为参数或 `Clock` trait 注入。
2. **`WsByteStream` 泛型化**：axum `WebSocket` 没有公开构造入口，
   `poll_read` / `poll_write` / `poll_flush` / `poll_shutdown` 的真实分支
   （含 `Pending` 回退、`Close` 帧、空 Binary 帧跳过、Text/Ping/Pong 忽略）
   只能靠把适配器改成对 `Stream<Item=Result<Message>> + Sink<Message>` 泛型来单测。
   目前这些分支由 e2e 的真实 WS 场景覆盖。
3. **`cron::tasks` 无公开访问器**：注册后的任务表读不到，
   任何有意义的断言都需要给生产码加访问器，故本轮未测（不硬测）。
4. **`chatlog::Recorder::queue_size` 不可观测**：`cfg.queue.size <= 0` 时兜底 1000 的逻辑
   只在 `start()` 里用得到，而 `start()` 必须先连上 Postgres；
   没有注入点就无法验证「`mpsc::channel(0)` 不会被创建」。
5. **`event_ws_url` 的 `if host.is_empty()` 是不可达分支**：
   `trim_end_matches('/')` 先把 `"https://"` 削成 `"https:"`，
   于是两个 `strip_prefix` 都不命中，直接报 scheme 错误 —— 用户看到的是误导性文案。
   且 host 内容完全不校验：`"http://h?x=1"` 能拼出 `ws://h?x=1/event`，
   `"https:/// /"` 能拼出 `wss:/// /event`（非法 host 留到连接期才失败）。
   修法是把 trim 顺序调整为「先剥 scheme 再去尾部斜杠」，并对 host 做非空白/可解析校验。
   注意同仓库 `event.rs` 的 `https -> wss` 映射是正确的，
   而 Connect 的 `satori.rs` / `milky.rs` 的 `ws_url()` 无条件拼 `ws://`，属漏抄。
6. **`test-util` 未启用**：根 `Cargo.toml` 的 `tokio` 是 `features = ["full"]`，
   而 `full` **不含** `test-util`，所以 `#[tokio::test(start_paused = true)]` 与
   `tokio::time::advance()` 当前不可用（写了就编译失败）。
   本轮因此全部改用「期望某事不发生」+ 内层小超时 + 外层宽限 `timeout` 的写法，
   慢机器只会更晚触发、不会假通过。第三轮若要用虚拟时间，
   需在 `[dev-dependencies] tokio` 上加 `features = ["test-util"]`（只影响 dev 构建，
   但会重排依赖图，须统一通知）。

## 6. 与并行的其他会话的边界

- 未触碰 `NyaNyaBotConnect`（另一个 agent 在写）。本轮曾两次被其编译错误阻断，
  均以编译器原文向对方报障并等待修复。
- 未触碰 `stats/mod.rs`、`reaction/mod.rs` 的 tracker、`config/mod.rs` 的访问控制与开关语义、
  `cron/mod.rs`，以及 `tests/` 下
  `protocol_semantics.rs` / `command_reaction_and_template.rs` / `onebot_wire_shape.rs` /
  `config_semantics.rs` / `json_float_gotcha.rs`。
- 全程 `CARGO_INCREMENTAL=0`；未执行 `cargo clean`、`scripts/ci-test.sh`、
  `--test e2e_full`、`cargo test --workspace`。
- 磁盘告警：外置盘长期处于 96% 满、剩余约 17.4 GiB；
  本轮期间 `target/debug/deps` 一度被清空，导致一次全量重链接。
