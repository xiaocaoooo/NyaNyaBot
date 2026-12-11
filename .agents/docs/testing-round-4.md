# 宿主补测第四轮（round 3 补测收口记录）

工作目录：`NyaNyaBot-wt`（worktree，分支 `review-fixes`）
范围：仅 `crates/nyanyabot` 的 `#[cfg(test)]` 代码。**未改动任何生产函数签名或逻辑**，
未改 `Cargo.toml`，未跑仓库级 `cargo fmt`。

## 1. 结果

`cargo test -p nyanyabot --lib` 从基线 **615** 提升到 **735**（+120），0 失败，
连续 3 次整轮结果一致。

| 模块 | 基线测数 | 现在 | 新增 |
| --- | --- | --- | --- |
| `onebot/reversews/mod.rs`（`tests`） | 10 | 33 | +23 |
| `onebot/reversews/socket_tests.rs`（新文件） | 0 | 9 | **+9** |
| `reaction/mod.rs` | 6 | 29 | **+23** |
| `protocol/connect/mod.rs` | 8 | 20 | +12 |
| `protocol/satori/response.rs` | 11 | 26 | +15 |
| `protocol/milky/response.rs` | 10 | 21 | +11 |
| `onebot/transport.rs` | 11 | 22 | +11 |
| `protocol/milky/mod.rs`（`tests`+`unsupported_action_tests`） | 8 | 17 | +9 |
| `app.rs` | 10 | 17 | +7 |
| 合计 | 74 | 194 | **+120** |

宿主 lib 总数 615 → 735，与逐模块增量之和（+120）完全相等，说明本轮没有他人改动 lib 测数。

## 2. 本轮的能力增量：虚拟时钟 + 内存链路

### 2.1 `start_paused` 的 13 处用法（已审计，无硬凑）

`tokio/test-util` 让时间相关分支变成确定性断言，不再赌时序。
计数口径：匹配**注解语法** `#[tokio::test(start_paused = true)]`，
而不是匹配 `start_paused` 这个字符串（后者会多数 1 次 —— `socket_tests.rs:100`
是一行提醒「虚拟时钟下阈值必须大于被测的生产超时」的注释，不是注解）。

```
$ grep -rn 'tokio::test(start_paused = true)' crates/nyanyabot/src | wc -l
13
$ grep -rn 'start_paused' crates/nyanyabot/src | wc -l
14        # 多的那 1 次是 socket_tests.rs:100 的注释
```

分布：`onebot/reversews/mod.rs` 6、`onebot/transport.rs` 6、`onebot/reversews/socket_tests.rs` 1。

| 位置 | 依赖的时间判据 | 虚拟时钟是否真正起作用 |
| --- | --- | --- |
| `reversews/mod.rs:1014` `call_with_bot_waits_out_the_identify_window_instead_of_failing_fast` | `IDENTIFY_WAIT` 2s + `POLL` 25ms | 是（决定成败） |
| `reversews/mod.rs:1041` `call_with_bot_gives_up_after_the_full_identify_window` | 同上，断言 `2.0s <= elapsed < 2.2s` | 是 |
| `reversews/mod.rs:1099` `call_raw_times_out_after_thirty_seconds_and_cleans_up` | `call_raw` 30s 超时 | 是 |
| `reversews/mod.rs:1116` `call_raw_is_canceled_when_the_waiter_is_evicted` | 不依赖时间（靠 mpsc 同步入队排序） | 否，只是容忍暂停时钟 |
| `reversews/mod.rs:1172` `send_actions_are_counted_twice_on_ok_only` | 同上 | 否 |
| `reversews/mod.rs:1201` `call_raw_without_stats_still_works` | 同上 | 否 |
| `socket_tests.rs:265` `silent_peer_times_out_the_login_and_closes` | `call_raw` 30s | 是（测试自身阈值取 60s，见下） |
| `transport.rs:483` `reverse_ws_call_waits_the_identify_window_for_an_explicit_self_id` | 2s 窗口 | 是（断言 `elapsed >= 2s`） |
| `transport.rs:498` `reverse_ws_call_with_zero_self_id_skips_the_identify_window` | 与上一条对照 | 是（断言 `elapsed == 0`） |
| `transport.rs:517` `provider_quirks_intercept_locally_before_the_wire` | 拦截必须零耗时 | 是（断言 `elapsed == 0`） |
| `transport.rs:558` `supported_providers_are_passed_through_to_the_server` | 2s 窗口 | 否，只靠错误文案区分 |
| `transport.rs:582` `an_undetected_provider_does_not_block_anything` | 2s 窗口 | 否 |
| `transport.rs:595` `the_probe_itself_never_breaks_the_call_when_nothing_is_connected` | `Server::call` 零连接即时失败 | 否 |

两个使用注意（都实测踩过）：

- 暂停时钟下 `tokio::time::timeout` 的阈值**也走虚拟时钟**，所以测试自己的上限必须大于
  被测的生产超时，否则会先跳过测试阈值（`silent_peer_...` 的收帧上限取 60s > `call_raw` 的 30s）。
- 用 `elapsed()` 断言时间时，`transport.rs` 的「0 秒」与「2 秒」是一对**互相校验**的断言，
  单看任何一条都不足以证明窗口存在与窗口边界。

审计结论：`grep -rn "SystemTime\|now_ms\|unix_timestamp" src/onebot/reversews/` **无输出**，
即 reverse_ws 这条链路上没有任何 `SystemTime` 老化判据，所以上表 13 处（其中真正依赖时间的 8 处）
全部落在 `tokio::time::*` 上，不存在「拿虚拟时钟去测 SystemTime 分支」的假通过。
Connect 的 `link.rs::now_ms()`（pong 过期 / 心跳老化）仍属需注入时钟的欠账，本轮未触碰。

### 2.2 `handle_socket` / `ws_upgrade` 的内存链路（本轮新方法）

`axum::extract::ws::WebSocket` 的 `inner` 字段私有，只能由 hyper 完成 101 升级后构造，
因此这两个函数此前完全无法在单元测试里驱动。`socket_tests.rs` 的做法：

- `tokio::io::duplex(1 << 20)` 当网线，**不 bind 任何端口、不起监听**；
- 服务端一侧：与 `Server::start` 一字不差的路由（`/` 与 `/onebot/v11/ws`）+
  `hyper::server::conn::http1::Builder::serve_connection(...).with_upgrades()`；
- 需要一个 `WithRemote<S>` 中间层把 `ConnectInfo(SocketAddr)` 插进 request extensions，
  因为 `ws_upgrade` 用它取远端地址，而内存管道不提供连接信息
  （`axum::Router` 是 `impl<B> Service<Request<B>> for Router<()>>`，可直接 `into_service::<Incoming>()`）；
- 客户端一侧：`tokio_tungstenite::client_async`，于是握手、帧编解码、Close 语义全部走真实路径。

这条链路覆盖了 mock 拿不到的部分：握手期鉴权、识别时序、访问控制、顶号、畸形帧存活。
3 次整轮 + 3 次单模块重跑均稳定通过（单模块 0.62s）。

新文件已在 `src/onebot/reversews/mod.rs` 末尾声明（`#[cfg(test)] mod socket_tests;`），
并留下「未声明的 .rs 文件完全不参与编译」的注释；`scripts/check-orphan-rs.py` 已自证。

## 3. 本轮锁定的语义与安全属性（按价值排序，覆盖率数字本身价值最低）

### 3.1 安全 / 权限相关

1. **入站事件的 self_id 以连接身份为准**（`reversews`）：已识别连接上收到
   `self_id: 999` 的伪造事件会被改写成连接的 5；且**只改顶层**，
   `detail_body.self_id`（转发的原始消息）原样保留 —— 既不冒充别的 bot，也不篡改留证。
2. **`role` 只能收紧不能放宽**（`milky/response`）：`owner`/`admin` 之外的任何取值
   （缺失、`""`、`visitor`、`creator`、`"owner "` 带空白、数字 `1`）一律降级为 `member`。
   带空白的 `"owner "` 不被认，是宁严勿松的取舍，已锁。
3. **Satori 侧的角色推断相反方向：任意非空 `roles` 数组都升格为 `admin`**
   （判据实现在 Connect crate 的 `satori_translate::member_role`，本轮锁的是
   `shape_onebot_data("get_group_member_info", ..)` 的输出）。
   也就是说「有随便一个角色」=「管理员」。跨仓库耦合，改动那一侧会在这里红。
4. **失败响应不得被伪装成成功**（两个 response 形状模块）：只有**字面 `null`** 才短路，
   `{}` 会被摊成全零的「成功形状」。推论：调用方判断成败必须看 `retcode`，
   不能看 `data` 是否为空。已用断言写死。
5. **`onebot_action_ok` 里 retcode==0 优先于 status**（`reaction`）：`status="failed"` 但
   retcode 为 0 也算成功。风险点在于「响应里根本没写 retcode」会被 serde 默认成 0，
   从而被当成成功 —— 已锁现状并在 §5 登记。
6. **`bot_access` 三种策略的对外形态各不相同**（`socket_tests`）：默认拒绝走 `Close(1008, "bot access denied")`；
   `reject_behavior="ignore"` **不断连**（保留 socket 让 IM 端不重连风暴）但**停止分发事件**且不注册 bot；
   放行则正常注册。三种形态若被改混，出站会打向一个「看起来连着」的、事件已被静默丢弃的会话。
7. **令牌校验的失败面**：非 UTF-8 的 `Authorization` 头 `to_str()` 失败后**静默跳过**而不是放行；
   空值 `access_token=`、空查询串、`"&&&"`、大小写不同的键名 `Access_Token` 全部拒绝；
   多字节令牌按解码后的字节比较；分隔符只认第一个空格（`"Bearer\tx"` 拒绝）。
8. **`percent_decode` 只解一层**：`%2541` → `%41` 而不是 `A`，避免二次解码把上游已转义的
   令牌拆成别的东西；非法 UTF-8 字节用替换字符兜底而不是 panic。
9. **transport 的 provider 拦截发生在网络之前**（`transport`）：PicoOnebot 的群管理/戳一戳
   5 个动作以结构化失败返回（`retcode=UNSUPPORTED_ACTION_RETCODE`、`data` 必须是 `null`），
   并用虚拟时钟断言 `elapsed == 0`，证明**没有**走到 Server（否则会各等 2s 识别窗口）。
   反向同样锁住：NapCat 与未识别 provider 必须**放行**（错拦比漏拦更糟），
   其失败原因必须是 `bot not connected` 而不是 `not supported`。
10. **`ConnectAdapter::bot_ids()` 绝不在锁上阻塞**（`connect`）：持有链路写锁期间它返回空名单
    （`try_read` 降级），即「宁可漏过滤自己也不阻塞事件循环」这一注释里的契约。
11. **`peer_index` 与 `spawn` 的 peers 判据不一致**（`connect`）：握手索引只要求 `key_id` 可解码，
    公钥/PSK 写坏的条目**照样进索引**，拒绝被推到 Noise 握手期；而 `spawn` 给 `ServerState`
    的表要求三件材料全部合法。两张表口径不同已写死在断言里，改任一张都必须同步看另一张。
12. **重复 `key_id` 的覆盖方向是确定的**（`connect`）：`peer_index`（HashMap collect）后者胜出，
    `find_peer`（线性查找）前者胜出。同一 key_id 的两条 peer 会静顶掉其中一个端点，
    且两张表给出的答案相反 —— 已登记 §5。
13. **私钥文件读取的健壮性与不泄露**：`#` 注释行里的 `private_key` 不被误用；多行合法时取第一行；
    长度错误的文案只泄露长度（`must be 32 bytes, got 31`）并断言**不回显密钥内容**；
    近似键名 `private_keyX` 不被接受（落到裸 base64 分支后失败），即不会静默用错材料。
14. **`spawn` 在没有可用私钥时拒绝启动**：默认配置报 `identity_key_file is not configured`，
    16 字节密钥报 `must be 32 bytes, got 16`，两者都**不 bind 端口、不 panic**。
    这正是 `app.rs` 里 `connect listener not started` 分支的成因。

### 3.2 边界与竞态

15. **识别竞态窗口被确定性地双向锁住**（`reversews`）：会话在 300ms（虚拟）后出现时
    `call_with_bot` 必须成功（这就是那次「command matched 后 38ms 才 identified」的修复），
    且始终不出现时必须等满 2s 才失败（防止有人把窗口缩短回几百毫秒让竞态复活）。
16. **`self_id=0` 没有识别窗口保护**（`transport`）：`self_id=0` 走 `Server::call` 的唯一连接推断，
    零连接时 `elapsed == 0` 立刻失败；显式 `self_id` 才等 2s。
    这个不对称是既有行为，需要窗口保护的调用方必须显式传 `self_id`。
17. **`Session::close` 的三条副作用**：幂等（只写一帧 Close）、清空 pending、
    清空后等待方拿到的是 **`TryRecvError::Closed`** 而不是 `Empty`
    （判据精确到变体，否则「sender 已 drop」与「只是还没人回」无法区分）。
18. **`call_raw` 的三条清理路径都不泄漏等待者**：`ws send failed`、`timeout`、`canceled`
    之后 `pending` 一律为空；closed 检查发生在写通道之前（不会给对端发野请求）。
19. **`sent` 统计口径 = 写出去的请求数**：超时也计一次；`send_group_msg`/`send_private_msg`/
    `send_msg` 且 `status=="ok"` 再 +1（Go 的 callWithSession 对齐），
    `send_forward_msg` 与失败响应都只 +1。这个口径直接体现在 `/api/stats`。
20. **顶号的清理不能误删新会话**（`socket_tests`）：旧连接收到 `Close(1000, "replaced by new connection")`
    后退出时，靠 `Arc::ptr_eq` 指针比对保留新会话；测试用「经新连接完成一次 API 往返」作为
    因果屏障，而不是 `sleep` 猜时间。
21. **畸形输入不杀循环**（`socket_tests`）：非 JSON 文本被静默丢弃且后续事件照常分发、
    注册状态不变；带 `status`+未知 `echo` 的帧被吞掉（**不会**退化成事件，
    即伪造响应塞不进插件事件流）；缺 `status` 的帧不满足响应判据，落到事件分发，
    引导继续等待，补上 `status` 后才完成。
22. **`get_bot_ids` 的排序是对外契约**：HashMap 迭代顺序随机，升序是 `/api/bots`
    与 `call` 的「单 bot 判定」唯一依赖的稳定性。
23. **数值折叠的三个危险边界**（多处）：超过 `i64::MAX` 的 u64 走 `as i64` **回绕成负数**
    （`u64::MAX` → `-1`）；浮点 id 一律降为 0（不是四舍五入）；非十进制字符串（`"1e3"`、`"0x10"`）
    降为 0。`value_as_i64` / `pick_int` / `id_from_str` 三处各自锁了一遍。
24. **`OneBotTransports::new` 在构造期按 priority 稳定排序**（本轮实测纠正的假设）：
    `kinds()` 回显的是优先级顺序而不是声明顺序，同优先级保持相对顺序。
    这是 `pick` / `bot_transport` 与声明顺序无关的根因。
25. **可列出 ≠ 可调用**：webhook 的 bot 出现在 `all_bot_ids()` 里、`bot_transport()` 也会报它，
    但出站必失败，错误文案点名是哪个传输（`transport 'http_webhook' is inbound-only and cannot call`）。
26. **表情链路的一致性**：`send_emoji_like` 必须以**空 trace_id** 发出（宿主副作用不得计入
    `plugin_sent` 统计）；无效 `message_id` 在发出之前拦住（零出站调用）；
    `claim_start_send` 认领后发送失败必须回滚 `start_sent`，否则表情永久丢失；
    `finish_reactions` 先 `take`，因此重复调用不会重复点亮；
    只在结尾 `handled=true` 的插件会补发 start，顺序严格 start→end。
27. **`Satori.self_id` 是字符串**（`app.rs`）：数字串走 `parse`，非数字串走稳定哈希且结果 > 0、
    可重现，空串按未知处理（不发布幽灵账号）。这决定了插件回传 self_id 能否命中同一个 bot。
28. **三份真实配置的接线**（`app.rs`）：`{}` 三段都不启用（不会意外开 0.0.0.0 监听器）；
    三个真实适配器可并存且注册顺序与 `App::new` 的三段调用一致；
    `native:<proto>.<action>` 用「失败原因各自专属」证明路由正确
    （milky → `milky endpoint ...`，connect → `connect: no active link`）。

## 4. 取证命令与实测输出

三条门槛命令，每条落盘后立即执行，未通过不进入下一个文件。

### 门槛 1：编译

```
$ zsh -l -c 'CARGO_INCREMENTAL=0 cargo check -p nyanyabot --lib --tests 2>&1 | tail -3'
   Compiling nyanyabot v0.1.0 (/Volumes/xiaocaooooDisk/Macmini/Users/xiaocaoooo/code/amiahana-milky/NyaNyaBot-wt/crates/nyanyabot)
warning: nyanyabot@0.1.0: webui/out not found; embedding frontend-placeholder (run `pnpm build` in webui/ or `cargo xtask frontend` for the real UI)
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 3.72s
```

### 门槛 2：测试

```
$ zsh -l -c 'CARGO_INCREMENTAL=0 cargo test -p nyanyabot --lib 2>&1 | tail -2'
test result: ok. 735 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 2.05s
```

稳定性复核（同一条命令连续执行）：

```
test result: ok. 735 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 2.05s
test result: ok. 735 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 2.06s
test result: ok. 735 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 2.05s
```

### 门槛 3：clippy（CI 第 2 层覆盖 `#[cfg(test)]`）

```
$ zsh -l -c 'CARGO_INCREMENTAL=0 cargo clippy -p nyanyabot --all-targets -- -D warnings 2>&1 | grep -E "^error" -A 10'
（无输出）
```

### 格式化：只对本轮修改的 9 个文件

```
$ rustfmt --edition 2024 <本人 9 个文件>       # 应用
$ rustfmt --edition 2024 --check <本人 9 个文件>
ZERO_DIFF_ON_MY_9_FILES
```

未执行仓库级 `cargo fmt`。

### 孤儿文件自检

```
$ python3 scripts/check-orphan-rs.py crates/nyanyabot
OK: crates/nyanyabot 无孤儿 .rs 文件
VERDICT: OK —— 所有 .rs 文件均在编译单元内
ORPHAN_EXIT=0
```

### 纯新增证据（删除行数全为 0）

```
$ git diff --numstat -- crates/nyanyabot/src/app.rs crates/nyanyabot/src/onebot/reversews/mod.rs \
    crates/nyanyabot/src/onebot/transport.rs crates/nyanyabot/src/reaction/mod.rs \
    crates/nyanyabot/src/protocol/connect/mod.rs crates/nyanyabot/src/protocol/milky/mod.rs \
    crates/nyanyabot/src/protocol/milky/response.rs crates/nyanyabot/src/protocol/satori/response.rs
233	0	crates/nyanyabot/src/app.rs
643	0	crates/nyanyabot/src/onebot/reversews/mod.rs
253	0	crates/nyanyabot/src/onebot/transport.rs
319	0	crates/nyanyabot/src/protocol/connect/mod.rs
195	0	crates/nyanyabot/src/protocol/milky/mod.rs
293	0	crates/nyanyabot/src/protocol/milky/response.rs
378	0	crates/nyanyabot/src/protocol/satori/response.rs
572	0	crates/nyanyabot/src/reaction/mod.rs
```

另有新建文件 `crates/nyanyabot/src/onebot/reversews/socket_tests.rs`（529 行，未跟踪，故不在 numstat 中）。
`git status --short` 全仓仅上述 8 改 + 1 新增，**未触碰 `Cargo.toml` 与任何生产码文件**。

## 5. 需改生产码才能测 / 才能修（只列不改）

1. `onebot/reversews/mod.rs` `handle_socket` 的两个引导失败分支
   （`invalid login info`、`login failed`）：`session.close()` 只把 Close 帧入队，
   紧接着 `write_task.abort()`，那一帧还没写出任务就死了，对端实际收到
   `ResetWithoutClosingHandshake` 而不是干净的 Close。

   **机理（经父叙述者核实并订正）**：能正常发出 Close 的 `bot access denied` 分支靠的是一对
   显式动作 —— 先 `tx.send(Message::Close(..))`（`mod.rs:431`）把帧入队，
   再 `sleep(50ms)`（`mod.rs:436`）给写任务一个冲刷窗口，最后的 `session.close(..)`
   （`mod.rs:437`）在那之后只做状态清理（置 closed 位 + 清 pending，它的 `tx.send` 是重复的第二次）。
   所以另两个分支缺的**不是「少一次 sleep」**，而是缺「显式 send + send 之后的冲刷窗口」这一对：
   单加 sleep 而不先 send，或只 send 不给窗口，都修不好。
   建议改为 `tx.close()` 后 await 写任务收尾（不要用固定 sleep）。

   本轮测试按**现状**断言（`assert_reset_without_closing_handshake`，判据名
   `ResetWithoutClosingHandshake` 已确认无误），修好后该断言会红，提醒同步改成 Close 断言。
   注：`socket_tests.rs` 里那段辅助函数的注释沿用了本轮早期的粗略措辞（「留了 50ms 冲刷窗口」），
   因收口正在后台跑、避免与 target 锁竞争，本轮**未**改动源码文件；措辞以本节为准，
   后续对齐时只改注释文字即可。
2. `app.rs` `App::new()` 完全不可测：`workspace_data_dir()` 硬编码 `current_dir()/data`，
   没有注入点。在 lib 测试里跑会往 `crates/nyanyabot/data/` 落盘，且依赖进程级 CWD
   （`set_current_dir` 在并发测试里会影响他人）。建议提供 `App::with_data_dir(PathBuf)`
   或让 `workspace_data_dir()` 接受注入。
3. `protocol/connect/mod.rs`：`peer_index()` 只校验 `key_id`，`spawn()` 的 peers 表要求三件材料
   全部合法。同一份配置下两张表的可用集合不同，白名单阶段不会因密钥损坏而拒绝。
   建议统一判据（在 `peer_index` 侧一并校验，或让 `find_peer` 走同一张索引）。
4. `protocol/connect/mod.rs` 同一 `key_id` 的多条 peer：`peer_index` 后者覆盖、`find_peer` 前者胜出，
   且不会有任何告警。建议启动期做一次重复 key_id 校验（warn 或拒绝）。
5. `protocol/connect/mod.rs` `b64_decode` / `hex_decode` 的错误文案会带上 base64 的
   `InvalidByte(index, byte)`，即密钥文件里某个字节的值与位置会进入错误文本
   （`app.rs` 以 `warn!` 落日志）。建议对身份密钥这条路径做 redact，只报「第 N 个字符非法」。
6. `onebot/transport.rs`：`all_bot_ids()` / `bot_transport()` 会把只入站传输的 bot 也报出来，
   WebUI 列出却无法出站调用。若要让列表只含可调用项，需要改聚合层。
7. `reaction/mod.rs`：`send_emoji_like` 不 trim `emoji_id`，trim 只发生在两个调用点上。
   新增调用点极易漏（会发出带空白的 emoji_id）。建议把 trim 收进 `send_emoji_like`。
8. `reaction/mod.rs`：`onebot_action_ok(0, "failed")` 为真（retcode 优先）。
   若要在 `retcode` 缺失时不默认成功，需要改 `ApiResponse` 的 serde 语义（例如 `Option<i64>`）。
9. `reaction/mod.rs`：`message_id_is_invalid` 对 `"00"`、`0.0`、容器类型判为有效并原样发出；
   `extract_message_id` 对浮点 `message_id` 直接降为 `Null`。要收紧需改这两个函数。
10. `protocol/connect/link.rs`：`now_ms()` 用 `std::time::SystemTime`，虚拟时钟不可达，
    心跳老化 / pong 过期分支仍不可测（上一轮已登记，本轮确认未重复投入）。
    另外 `ensure_provider_detected` 的「探测成功后不再重复探测」需要一个能应答
    `get_version_info` 的活连接才能真正覆盖。

## 6. 本轮踩到 / 纠正的假设（供后续接手者参考）

三条断言在写下时被实现驳回，均已回读实现、改正断言并在注释里写明原因（未弱化任何一条）：

1. 「`close()` 之后通道里不该有帧」—— 错。`close()` 自己会写一帧 Close，
   必须先把它取走才能断言「没有请求帧」。
2. 「`send_emoji_like` 会 trim emoji_id」—— 错。trim 在调用点，见 §5.7。
3. 「`OneBotTransports::kinds()` 保持声明顺序」—— 错。`new()` 会按 priority 稳定排序，见 §3.24。

另有一条**由父叙述者抽查指出并当场收紧**的判据缺陷：
`oneshot::Receiver::try_recv().is_err()` 对 `Empty`/`Disconnected`/`Closed` 三种取值都成立，
分不清「sender 已 drop」与「只是还没人回」，已改为
`matches!(.., Err(oneshot::error::TryRecvError::Closed))`。
教训：**负向断言必须精确到后件**，`is_err()` / `is_none()` 经常比作者以为的弱。

---

## 结论降级标注（补记于 `24867f6`，非原作者所写）

本轮 Connect 侧「零生产码改动」由 `scripts/verify-snapshot-untouched.py` 背书，该工具当时
具备漏报能力（测试块在前且含不配平 `{` 时吞掉其后全部生产码，两侧生产区同为空串仍报
`RC=0`），已于 `24867f6` 修复。

不必撤回的依据与降级说明同 `testing-round-5-summary.md` 末尾标注：Connect 的测试块均在
文件末尾，漏报通道在这批输入上不可达；但当时那份 pristine 快照已不可复现，故该前提
无法由工具背书。详见 `tooling-fix-verify-snapshot-untouched.md` §8。
