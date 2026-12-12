# 第十三轮：reaction 定点补测与三处疑点核验

- 仓库：`/Volumes/xiaocaooooDisk/Macmini/Users/xiaocaoooo/code/amiahana-milky/NyaNyaBot-wt`
- 分支：`review-fixes`；基线：`4fded79`（`Merge pull request #28 from xiaocaoooo/review-fixes`）
- 交付性质：只新增 `#[cfg(test)]` 测试；未改任何现有行；未 commit、未 push
- 执行时间窗：2026-12-12 02:15 至 03:05（本机时钟）

## 0. 基线核对（先行事实，后续所有结论依赖此节）

```
$ git log --oneline -1 4fded79
4fded79 Merge pull request #28 from xiaocaoooo/review-fixes

$ git diff --numstat 4fded79 HEAD        # 基线与 HEAD 的差异
（空输出）
```

`4fded79` 与当前 `HEAD`（`bfde113 Merge remote-tracking branch 'origin/main' into review-fixes`）的树内容完全相同。因此本轮**不存在行号漂移**：上一轮取证给出的所有行号在本轮复核中原样成立，下文行号即实测行号，无需换算。

会话开始时 `git status --short` 为空输出（工作树干净、无未跟踪文件），本轮所有改动均为本人所加（见 §6 第三方文件时间窗）。

## 1. 复核后的锚点

被测函数 `finish_reactions` = [crates/nyanyabot/src/reaction/mod.rs](../../crates/nyanyabot/src/reaction/mod.rs) L144-L197。逐条实测复核：

| 编号 | 分支 | 实测行号 | 复核结论 |
|---|---|---|---|
| 缺口3 | 孤儿 `trace_id`（`take` 返回 `None`）早退 | L151-L153 | 成立。`let Some(mut ctx) = tracker.take(trace_id) else { return; };` |
| — | 过早 mark 门禁（非本轮目标，仅记录） | L158-L160 | `if !handled_flag && !ctx.start_sent { return; }` |
| 缺口2 | start 补发路径的空白 emoji 校验 | L166-L182，判据在 L168 | 成立。`&& !rcfg.start_emoji_id.trim().is_empty()` |
| 缺口1 | end 表情守卫 | L184 | 成立。`if rcfg.end_enabled && !rcfg.end_emoji_id.trim().is_empty() {` |
| 附带 | 冗余析取（等价变异来源，见 §4 M7） | L186 | `if ctx.start_sent || handled_flag {` |

夹具侧复核（任务描述的行号属于此类，且同样未漂移）：

- `store_with_reaction` 定义于 L473-L501；`started_store` L504-L506。任务写的「L505 / L808 / L880」是 `store_with_reaction` 的**调用行**（另有 L916、L951），不是定义行，口径需区分。
- 5 处调用的 `end_enabled` 实参**全部为 `true`**（L505、L808、L880、L916、L951），`end_emoji_id` 实参**全部非空白**（`" 200 "` 或 `"200"`）。缺口 1 的两个子分支（开关关闭 / 空白）确认从未执行。
- `start_emoji_id` 实参为 `" 100 "` / `"100"` / `"100"`（L880 那条走 `start_enabled=false`）。空白只在 `maybe_send_start_respects_the_switches_and_blank_emoji`（L800-L821，实参 `""` 与 `"   "`）里出现过，该测试调用的是 `maybe_send_start`（L814），走 L124 那条判据，与 `finish` 路径的 L168 是两处代码。缺口 2 确认成立。
- 既有 7 个 `finish_reactions` 测试（L826、L843、L861、L879、L896、L915、L932）每一次调用前都执行了 `t.begin(...)`（L831、L848、L867、L884、L902、L920、L940），孤儿 trace 从未在调用**之前**传入。缺口 3 确认成立。

## 2. 新增测试（6 条，只增不删）

### 2.1 `reaction::finish_guard_tests`（4 条）

位置：[crates/nyanyabot/src/reaction/mod.rs](../../crates/nyanyabot/src/reaction/mod.rs) L975-L1212（`#[cfg(test)]` L975，`mod` L976，与既有 `mod tests`(L309) 不重名）。

因既有夹具全部是 `mod tests` 的私有项，兄弟模块不可见，本模块自带等价夹具（`Spy` 记录器、`spy_call`、`store_with`、`reaction_ctx`）。`spy_call` 一律返回 `retcode=0/status=ok`：发送失败分支已由既有 `tests::finish_survives_a_failing_end_send` 覆盖，本模块只管「有没有发、发的是什么」。

| 测试 | 锁住的守卫 | 具体期望值 |
|---|---|---|
| `finish_skips_end_emoji_when_the_end_switch_is_off` | L184 `rcfg.end_enabled` | `end_enabled=false` 时出站序列必须**恰好** `["100"]`；控制组（同夹具仅开开关）必须 `["100","200"]` |
| `finish_skips_end_emoji_when_the_end_emoji_id_is_blank` | L184 `!...end_emoji_id.trim().is_empty()` | 空白三形 `""`/`"   "`/`"\t"` 各轮必须 `["100"]`；控制组 `" 200 "` 必须 `["100","200"]`（证明空白判定不是一律不发，且发送处确有 trim） |
| `finish_skips_the_start_backfill_when_the_start_emoji_id_is_blank` | L168 补发侧空白校验 | 空白三形各轮必须 `["200"]`；并逐条断言出站 `emoji_id` 满足 `sent.trim()==sent` 且 `!sent.is_empty()`；控制组 `" 100 "` 必须 `["100","200"]`（顺序即 start 先于 end） |
| `finish_with_an_unknown_trace_id_never_reaches_the_transport` | L151-L153 早退 | 对 `"never-begun"`/`"   "`/`""` 三种孤儿，`finish_reactions(handled=true)` 后出站调用数必须**恒为 0** 且 `tracker.take()` 仍为 `None`；随后同一夹具处理真实 trace 必须 `["100","200"]`（反空跑）；同一条 trace 第二次 `finish` 后出站数必须仍为 `2`（幂等） |

### 2.2 `config::patch_type_guard_tests`（2 条）

位置：[crates/nyanyabot/src/config/mod.rs](../../crates/nyanyabot/src/config/mod.rs) L1343-L1417（与既有 `mod tests`(L977) 不重名）。

走完整生产链：`apply_config_patch` → `store.update`（内部先 `ensure_defaults` L726 再落盘 L727，返回 normalize 后的值 L730）→ 断言落盘值。基线先置 `refresh_interval=7`、`global_sleep_timeout=42`，这对值与「变 0」和「被 `ensure_defaults` 改回默认 1/60」两种失败模式都可区分。

| 测试 | 具体期望值 |
|---|---|
| `wrong_typed_numeric_patch_keeps_the_previous_value` | 六种错类型形态（字符串 `"30"`、`null`、布尔、对象、数组、浮点字面量 `30.0`）注入后，两字段必须仍为 `7` 与 `42` |
| `right_typed_numeric_patch_still_wins` | 控制组：正确类型 `9`/`33` 必须真的落到 `9` 与 `33`，证明上一条的「保持旧值」不是「patch 什么都不做」 |

刻意**未**断言「显式传 0 被兜底成默认值」：那条属于用户意图被静默改写且无任何错误反馈的缺陷面，不为现状写背书测试（缺陷记录见 §3.6）。

## 3. 三处疑点的核验结论

结论口径：确实没被覆盖 / 已被覆盖 / 生产缺陷不该用测试锁死。

### 3.1 疑点 4A `triggerlog` 的 `duration_ms` i64→i32：**生产缺陷，不写背书测试**

完整链条（逐行实测）：

| 环节 | 位置 | 事实 |
|---|---|---|
| 生产端计算 | `crates/nyanyabot/src/pluginhost/process.rs:210` | `let duration_ms = (chrono::Utc::now() - record.start).num_milliseconds();` — `i64`，无钳位、无上限校验，且依赖**墙钟** |
| 内存字段 | `crates/nyanyabot/src/triggerlog/mod.rs:92` | `pub duration_ms: i64` |
| 截断点 | `crates/nyanyabot/src/triggerlog/mod.rs:372` | `.bind(rec.duration_ms as i32)` — 全链路唯一的 `as i32` |
| 存储列 | `crates/nyanyabot/src/triggerlog/mod.rs:319` | `duration_ms INTEGER NOT NULL DEFAULT 0`（Postgres `INTEGER` 即 i32 域） |
| 读回 | `crates/nyanyabot/src/triggerlog/mod.rs:489` | `i64::from(row.try_get::<i32,_>("duration_ms").unwrap_or(0))` |

`as` 转换是**回绕**而非饱和：`2147483648 → -2147483648`；`3000000000 → -1294967296`；`4294967296 → 0`（49.7 天的耗时显示为 0ms）。负值还有第二条独立入口：`process.rs:210` 用 `Utc::now()` 相减，NTP 回拨或手工改时直接产出负 `num_milliseconds()`，无需 24.86 天的挂起即可污染数据。后果：`fetch_stats` 的 `AVG(duration_ms)`（`triggerlog/mod.rs:508`）被负值拉成巨大负数；`ORDER BY duration_ms`（`triggerlog/mod.rs:454-460`）排序结论反向。

判「不写测试」的理由：`flush_batch` 把值直接 bind 给 sqlx，仓库内唯一的池夹具 `refused_pool()`（`triggerlog/mod.rs:1172`）指向 `127.0.0.1:1` 必然拒连，落库值在单测里根本不可读（现有 `flush_batch_drains_buffer_even_when_inserts_fail` 确实**执行**了 L372，但从未**断言**过它，执行到不等于断言到）。断言 `x as i32` 的回绕结果只是在复述 Rust 语义，对生产码零约束。修法：列改 `BIGINT` + 去掉 `as i32` + `try_get::<i64,_>?`；若必须留 `INTEGER`，把转换抽成纯函数并 `clamp`，钳位可纯单测覆盖 —— 属「修完再测」。

附带缺陷（同函数）：`triggerlog/mod.rs:319` 的建表是 `CREATE TABLE IF NOT EXISTS`（L306），对历史表不做列类型迁移。若旧库该列是 `BIGINT`，则 `:489` 的 `try_get::<i32,_>` 对**每一行**解码失败并被 `unwrap_or(0)` 咽掉 → WebUI 所有触发日志耗时静默显示 0，而同函数其余字段一律用 `?` 传播。

### 3.2 疑点 4B `count_logs` 的 `unwrap_or(0)`：**前提不成立**（真正的问题在别处）

实测：`triggerlog/mod.rs:441` 的 `Ok(row.try_get::<i64,_>(0).unwrap_or(0))` 兜的是**第 0 列的解码错误**，不是 IO/SQL 错误。真实故障在 `:440` 的 `let row = qb.build().fetch_one(pool).await?;` 就以 `?` 上抛，并由调用方 `query_logs` 在 `:251` `warn!(error = %err, "triggerlog count failed")` 记日志、`:252` 返回 `(vec![], 0)`。所以「数据库故障被 `unwrap_or(0)` 说成 0 条」在 `count_logs` 内部不成立。

真正的「故障说成空」发生在 `:252`：对 HTTP 调用方，「计数查询失败」与「确实一条日志都没有」返回同一形状 `(vec![], 0)`，无错误状态码、无 `error` 字段，WebUI 会把数据库故障渲染成「暂无触发日志」——但它有 `warn!` 痕迹，与「完全静默」不同。同类解码兜底在 `fetch_stats` 还有四处（`:515`、`:516`、`:517`、`:518`），而 `:505-507` 已显式 `::bigint` 转型，说明作者当时只修了 SQL 侧、没修 Rust 侧的 `?`。

判：观测语义缺陷 → 记入缺陷，不写背书测试。触发这些分支需要一个「存在但会失败」的池，而 `query_logs_without_pool_returns_empty_and_zero_total`（`:890`）走的是「无池降级」（`:244-246` 提前返回），二者容易误认为已覆盖，实际不是同一条路径。

### 3.3 疑点 4C `record_async` 队列满：**已被现有测试覆盖**，且前提的影响面被夸大

代码事实：`triggerlog/mod.rs:228` `self.total.fetch_add(1, ..)` 在 `:230` `let _ = tx.try_send(rec);` **之前**执行，`TrySendError::Full` 与 `Disconnected` 都发生在计数之后，且 `:229` 的 `if let` 无 `else`（`tx` 为 `None` 时同样丢弃）。函数体内没有任何 `warn!`/`error!`/dropped 计数，而同文件其余路径（`:161`、`:201`、`:251`、`:259`、`:378`）都在用日志宏，唯独这里没有。

覆盖判定：**已被覆盖**，且是被具体期望值锁住的：

- `record_async_full_channel_is_dropped_not_blocked`（`triggerlog/mod.rs:782-L794`）：容量 1、无人消费、灌两条，断言 `assert_eq!(rec.total.load(Ordering::Relaxed), 2)`（`:793`），注释 `:792` 明写「计数统计的是尝试记录，溢出丢弃不减少计数」。
- `record_async_enabled_without_worker_counts_but_drops`（`:756-L763`）：断言 `total == 2` 且 `rec.tx.read().await.is_none()`（`:761`、`:762`）。

推翻的部分：任务把这条描述成「记不上但说记住了」（即对客可见的自相矛盾）。实测 `Recorder::total` 在整个 crate 内**没有任何读取方**——字段私有（`:106`）、无 getter，全仓 `total.load` 只命中本文件测试（`:692`、`:752`、`:761`、`:778`、`:793`）；WebUI 的条数与统计来自数据库：`web/mod.rs:518`、`web/mod.rs:533` → `query_stats` → `fetch_stats` 的 `COUNT(*)`（`triggerlog/mod.rs:505`）。所以不存在「WebUI 显示 100 条而库里 90 条」这种两数不一致；真实后果是「库里和 UI 彼此一致，但都小于实际触发次数，且缺失量无指标、无日志、无返回码」，外加一个只写不读的僵尸计数器。丢弃量不可量化这一点仍是缺陷（`:230`、`:228`），修法为新增 `dropped: AtomicI64` + 限频 `warn!` + 对外 `dropped_count()`，属「修完再测」。

### 3.4 疑点 5 `dispatch/mod.rs`：**确实没被测试覆盖**，但本轮不在该文件下笔

实测：

- `finish_reactions` 在 `dispatch/mod.rs:315-L322` 被**直接 `.await`** 调用，位于 `dispatch_inner`（L56-L326）的命令循环体内；宿主 RPC 侧只调 `mark_effective_for_plugin`/`maybe_send_start`（`pluginhost/host_service.rs:300`、`:305`），`dispatch` 内完全没有 `maybe_send_start`。
- `dispatch` 的测试模块 `mod tests`（L498-L670）有 13 条测试，全部是同步 `#[test]`、全部只调 L329-L496 的模块级纯函数，**零条构造 `Dispatcher`、零条 async、零个 fake**。即测试面 100% 落在纯函数上，`L49-L327`（`Dispatcher`、`dispatch`、`dispatch_inner`）覆盖率为 0。
- 未被任何具体期望值锁住的高价值分支：`L190-L194` 机器人自过滤（`all_bot_ids().contains(&user_id)` → `inc_filtered_self(); return;`）。这是防自回环的唯一防线（注释 L185-L189 自己写明旧实现曾因此完全跳过过滤），但全仓无一条断言该计数或「自己的消息不触发命令」。

本轮不下笔的理由（不是回避，是成本判定）：`Dispatcher::new` 需要 6 个依赖 `Arc<Manager>`/`Arc<Store>`/`Arc/Stats`/`Arc<PluginHost>`/`Option<Arc<dyn Deduper>>`/`Arc<ProtocolRegistry>`（`dispatch/mod.rs:32-L38`），全仓仅 `tests/reverse_ws_e2e.rs:146` 构造过它；且 `dispatch()` 是 fire-and-forget（`JoinHandle` 被丢弃），断言「未执行」需要虚拟时间或轮询。搭这套 harness 属于铺量，与本轮「定点补测」的边界冲突。任务真正指向的那条分支（孤儿 trace 早退）已在 reaction 层以 3 行成本锁住（§2.1 第 4 条），且它在 dispatch 路径上本就不可达（§5 第 2 条）。

附带纠正两处会持续误导后人的既有内容（本轮只读，未改）：

- `dispatch/mod.rs:282` 的注释 `Register emoji-reaction context (no-op unless command_reactions enabled)` **不成立**：`CommandReactionTracker::begin`（`reaction/mod.rs:32-L40`）无条件插入，配置开关要到 `reaction/mod.rs:161` 的 `reaction_config` 才拦截。
- `dispatch/mod.rs:252-L257` 是空循环体（循环内只有 `let _ = m;`），可删的死码。

### 3.5 疑点 6 `apply_config_patch`：**前提不成立**，但确有一条真实空白（已补测）

实测：[crates/nyanyabot/src/config/mod.rs](../../crates/nyanyabot/src/config/mod.rs) L883-L959 共 16 处标量取值，**全部**是 `if let Some(x) = ....and_then(|v| v.as_i64()/as_bool()/as_str())` 形态，函数体内**不存在** `unwrap_or(0)` / `unwrap_or_default()`。`as_i64()` 对字符串、`null`、布尔、对象、数组以及**任何浮点字面量（含 `30.0`）**返回 `None` → `if let` 不绑定 → **字段保持旧值**，函数照常返回 `Ok(())`，HTTP 层 200。所以「传错类型 → 静默变成 0 → 被 `ensure_defaults` 改回默认值」这条链条不成立；「0 → 默认值」的兜底（`ensure_defaults` L755-L758 `refresh_interval <= 0 → 1`、L771-L774 `global_sleep_timeout <= 0 → 60`）只在用户显式传合法非正整数时触发。

覆盖判定：**确实没被测试覆盖**。唯一直接测 `apply_config_patch` 的 `config_patch_preserves_unrelated_fields`（L1158-L1176）只喂正确类型（`refresh_interval: 3`、`global_sleep_timeout: 42`），断言 L1172-L1175 全是正例；web 层 `config_put_rejects_non_object_body`、`config_put_rejects_an_invalid_global_access_patch_without_persisting` 覆盖的是仅有的两条 `Err` 路径（L884-L886 整体非 object、L939-L940/L944-L950 `from_value` 失败）。错类型输入在 config 层与 web 层均无断言 → 已按 §2.2 补 2 条。

未用测试锁死、只记缺陷的部分：

1. `config/mod.rs:936` `cfg.global_sleep_timeout = timeout as i32;` — `i64 → i32` 截断且无校验。传 `4294967338`（2^32+42）静默变成 `42` 落盘，任何兜底都拦不住。修法：`i32::try_from(..).map_err(..)?` 后 `bail!`。
2. `config/mod.rs:911-L913` `chat_log.queue.size` 可写入任意 `i64`，而 `ensure_defaults`（L741-L819）对该字段**零校验**，与同类字段 `trigger_log.queue_size`（L786-L789 `<=0 → 1000`）、`trigger_log.batch_size`（L790-L793 `<=0 → 100`）不对称。后果：`size<=0` 持久化后 chatlog 队列行为异常。
3. 全函数对类型错误**完全不报错、不打日志**（`config/mod.rs` 内 `warn!`/`info!`/`tracing` 零命中），且父段传成非 object（如 `"webui": 123`）时段内每次 `.get()` 均 `None` → 整段静默忽略。用户意图丢失且 HTTP 200。这是「反馈缺失」缺陷，不是「值被污染」缺陷 —— 本轮测试只锁「不污染」这一半。
4. 顺带：`webui.refresh_interval` 传浮点 `1.0` 会被静默忽略（`as_i64()` 返回 `None`），WebUI 若提交小数即丢值。宜改为接受整数值的浮点或告警，属行为瑕疵。

## 4. 变异表

执行方式：每条一个 `zsh /tmp/r13_mut.sh <ID>` 命令内闭环 —— `cp` 备份 → python 精确替换（`assert count==1`）→ `cargo test -p nyanyabot --lib <精确模块>` → `cp` 还原 → `cmp` → `shasum`；`trap restore EXIT INT TERM` 兜底。脚本与日志全在 `/tmp`，仓库内零落地。

| ID | 变异内容（被删/取反的守卫） | 结果 | 杀掉数 | 时间窗 |
|---|---|---|---|---|
| M1 | L184 `if rcfg.end_enabled && ...` → `if true && ...` | **KILLED** | 1 / 4（`finish_skips_end_emoji_when_the_end_switch_is_off`） | 02:43:47-02:44:33 |
| M2 | L184 删空白校验 → `if rcfg.end_enabled {` | **KILLED** | 1 / 4（`..._end_emoji_id_is_blank`） | 02:44:48-02:45:40 |
| M3 | L168 `&& !rcfg.start_emoji_id.trim().is_empty()` → `&& true` | **KILLED** | 1 / 4（`finish_skips_the_start_backfill_...`） | 02:45:40-02:46:55 |
| M4a | L151 `tracker.take(trace_id)` → `.expect("mut-unwrap")` 再接 `let Some(..) else` | **COMPILE-FAIL**（`error[E0308] mismatched types`）——变异体本身无效，既不算漏抓也不算通过 | 不适用 | 02:47:03-02:48:03 |
| M4b | L151-L153 整段三行 → `let mut ctx = tracker.take(trace_id).unwrap();` | **KILLED** | 1 / 4（`finish_with_an_unknown_trace_id_never_reaches_the_transport`） | 02:48:51-02:50:13 |
| M5 | L903-L905 `if let Some(interval) = ...as_i64() {..}` → `.and_then(\|v\| v.as_i64()).unwrap_or(0)` | **KILLED** | 1 / 2（`wrong_typed_numeric_patch_keeps_the_previous_value`）；控制组仍 ok | 02:50:28-02:51:22 |
| M6 | L935-L937 `global_sleep_timeout` 同型改造 `.unwrap_or(0) as i32` | **KILLED** | 1 / 2（同一条测试，因该测试在一轮往返里同时断言两个字段） | 02:51:23-02:52:32 |
| M7 | L186 `if ctx.start_sent \|\| handled_flag {` → `if true {` | **SURVIVED**（4 passed） | 0 / 4 | 02:53:49-02:56:52 |

存活分析（M7）：这是**等价变异**，不是断言太弱。到达 L186 必须先通过 L158 的 `if !handled_flag && !ctx.start_sent { return; }`，即能走到 L186 的状态必然满足 `handled_flag == true || ctx.start_sent == true`（De Morgan）。所以 L186 的析取式在该点**恒真**，删除它不改变任何可观测行为——任何测试（包括既有 7 条 finish 测试）都无法区分。它被删了不红，但它本身也不是守卫：L186 读起来像一道安全检查，实际是死逻辑，未来维护者可能据此误判 end 侧还有独立的兜底。建议保留现状但在代码里注明由 L158 保证，或直接把 L186 去掉。本轮只加测试、不改生产码，故仅作记录。

变异覆盖度：4 条 reaction 测试对应 4 个不同守卫（M1/M2/M3/M4b）各 1 杀；2 条 config 测试由 M5/M6 两个守卫各自验证（两条测试共享一个断言体，故 M5 与 M6 杀的是同一条测试，`right_typed_numeric_patch_still_wins` 在两个变异体下均保持 ok，说明变异没有把链路整体打断）。无 cherry-pick：M4a 的无效变异与 M7 的存活都如实列出。

## 5. 我推翻了任务描述里的哪些说法

按任务要求逐条列出，共 5 条，其中 3 条直接推翻了「要锁的后果」或「疑点」的前提。

1. **推翻疑点 6 的核心前提**。「`and_then(\|v\| v.as_i64())` 会把传错类型的值静默变成 0」不成立：`apply_config_patch` 内没有任何 `unwrap_or(0)`，错类型走 `if let` 不绑定，字段**保持旧值**。「0 再被 `ensure_defaults` 改回默认值」只在用户显式传合法非正整数时发生。真实缺陷是「完全无错误反馈」与 `as i32` 截断（§3.5）。
2. **推翻缺口 3 的后果描述**。「若把 `else { return; }` 改成 `.unwrap()`，会打穿整条消息处理链（`dispatch/mod.rs:315`）」两点都不成立：
   - 爆炸半径被隔离：`dispatch()` 在 `dispatch/mod.rs:51-L53` 用 `tokio::spawn` 且直接丢弃 `JoinHandle`，panic 终止于任务边界；`app.rs:255-L258` 的 sink 是同步闭包、只 spawn 不 await，协议读循环看不到该 panic；全仓 `catch_unwind` 只出现在测试里（`onebot/httpwebhook.rs:547`、`protocol/connect/server.rs:751`、`pluginhost/process.rs:2250/2321`），所有 `Cargo.toml` 均无 `panic = "abort"`，故走 unwind、进程不死。真实损失仅限当前这一条事件：L324/L325/L199 三层循环剩余迭代全部丢失，且 `end_trace`（L323）不执行导致 `traces` 记录永久残留（`process.rs:207` 是唯一 remove 处）、triggerlog 少一条落库。
   - 分支不可达：`trace_id` 来自 `dispatch/mod.rs:259` 的 uuid v4（`process.rs:180-L182`，恒非空白，故 `reaction/mod.rs:33` 的空白丢弃不触发）；`begin`（L283）与 `finish_reactions`（L315）同处一个直线循环体，中间 L294-L313 无任何 `return`/`continue`/`?`，`handle` 失败也被 L307-L313 转成值而不上抛；`CommandReactionTracker::take` 全仓生产调用点只有 `reaction/mod.rs:151` 一处，宿主 RPC 侧没有任何会 remove 的方法。所以「插件没 begin / trace 已被别处 take / 多 listener 共用 trace」三种设想场景在生产上都不可达。
   - 结论：守卫仍应保留（防未来的第二个调用方 + 把「重复收尾」变成幂等），我的测试锁的正是这两个真实价值（含「同一条 trace 第二次 finish 后出站数仍为 2」），而不是那条被夸大的后果。
3. **推翻疑点 4C 的影响面**。「记不上但说记住了」若指对客可见的矛盾则不成立：`Recorder::total` 无任何生产读取方，对客数字来自 SQL `COUNT(*)`，两者不会打架。成立的部分只是「丢弃无痕、无 dropped 指标」（§3.3）。
4. **推翻疑点 4B 的定位**。`count_logs` 的 `unwrap_or(0)`（`:441`）吞的是 `COUNT(*)` 的列解码错误，不是 IO/SQL 故障；故障由 `:440` 的 `?` 上抛并在 `:251` 记日志。真正「把故障说成空」的位置是 `:252` 的对外返回形状（§3.2）。
5. **口径修正**：任务把 `L505 / L808 / L880` 称作夹具，实际它们是 `store_with_reaction` 的调用行，定义在 L473-L501；另外 `end_enabled` 硬编码为 `true` 的调用点是 5 处（L505、L808、L880、L916、L951），不是 3 处。行号本身未漂移（因为基线与 HEAD 同树）。

## 6. 验收原文（全部现跑，禁止凭记忆）

按包执行（仓库根 `default-members = ["crates/nyanyabot"]`，但按任务要求显式加 `-p`）。

### 6.1 静态对账：新模块内测试注解数 == `passed`

```
reaction 模块起始行=976  config 模块起始行=1344
=== 新模块内测试注解数（静态）===
reaction finish_guard_tests: 4
config patch_type_guard_tests: 2
```

```
$ cargo test -p nyanyabot --lib reaction::finish_guard_tests
test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 941 filtered out; finished in 0.01s
$ cargo test -p nyanyabot --lib config::patch_type_guard_tests
test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 945 filtered out; finished in 0.01s
```
对账成立：4==4、2==2。

### 6.2 基数三档反证（`--list`）

```
count=4  filter=reaction::finish_guard_tests                      # 自己模块 = N
count=0  filter=reaction::finish_guard_tests::no_such_test_zzq    # 不存在 = 0
count=33 filter=reaction::                                        # 更宽前缀 33 > 4
count=2  filter=config::patch_type_guard_tests                    # 自己模块 = N
count=0  filter=config::patch_type_guard_tests::no_such_test_zzq  # 不存在 = 0
count=24 filter=config::                                          # 更宽前缀 24 > 2
```
三档齐备，对账有效（过滤串若拼错，第 2 档必然为 0 而非假绿）。

### 6.3 连跑 3 次

```
running 6 tests|test result: ok. 6 passed; 0 failed; 0 ignored; 0 measured; 941 filtered out; finished in 0.01s| <run 1>
running 6 tests|test result: ok. 6 passed; 0 failed; 0 ignored; 0 measured; 941 filtered out; finished in 0.01s| <run 2>
running 6 tests|test result: ok. 6 passed; 0 failed; 0 ignored; 0 measured; 941 filtered out; finished in 0.01s| <run 3>
=== 三次 test result 行逐字比对 ===
       3
```
（末行为 6 次运行内 `test result` 行逐字相同的匹配计数 = 3。）三次完全一致，无 flaky。

### 6.4 全量回归（按包）

```
$ cargo test -p nyanyabot --lib
RC=0
test result: ok. 947 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 6.11s
```
947 = 基线 941 + 本人新增 6。失败明细为空。

### 6.5 clippy 与反证

```
$ cargo clippy -p nyanyabot --all-targets -- -D warnings
RC=0
    Finished `dev` profile [target](/../target) in 48.53s
=== 我改的两个文件是否被点名 ===
（空 —— 两个文件均未被 clippy 点名）

$ cargo clippy -p nyanyabot-definitely-not-real --all-targets -- -D warnings
RC=101
error: package ID specification `nyanyabot-definitely-not-real` did not match any packages
```
主命令 `RC=0`，反证非 0，`-D warnings` 下的零告警为真而非过滤假象。

### 6.6 格式化

未跑 `cargo fmt` 全 workspace。先 `rustfmt --edition 2024 --check` 试算：`config/mod.rs` 为 `RC=0`（新增区本就合规，未写入）；`reaction/mod.rs` 仅 1 个 hunk，位于 L1207（本人新增区内，`hunk 数=1`），故只对该文件执行 `rustfmt --edition 2024 crates/nyanyabot/src/reaction/mod.rs`。格式化后复验：

```
RUSTFMT-DONE
REACTION-HEAD-967-STILL-IDENTICAL
RUSTFMT-CLEAN-NOW
```
删除列仍为 0（见 §7），新增行数由 249 变为 245（一条多行 `assert_eq!` 合并为单行）。

## 7. 停手信号

**当前无变异在飞。** 依据：`pgrep -fl "r13_mut|cargo test -p nyanyabot --lib reaction"` 为空输出；7 个变异体（M1、M2、M3、M4a、M4b、M5、M6、M7）全部在各自命令内 `trap` 还原完毕；最后一次 `cargo` 调用（clippy 反证）为只读编译，此后未再触发任何构建。

### 7.1 每个变异体的 RESTORED / cmp 原文

```
RESTORED M1 / CMP-IDENTICAL M1 (还原后与变异前备份逐字节相同) / 6fac780dc0a919ece469559f1e828728c7b546c416d655cda234ca12092b9d81
RESTORED M2 / CMP-IDENTICAL M2 (还原后与变异前备份逐字节相同) / 6fac780dc0a919ece469559f1e828728c7b546c416d655cda234ca12092b9d81
RESTORED M3 / CMP-IDENTICAL M3 (还原后与变异前备份逐字节相同) / 6fac780dc0a919ece469559f1e828728c7b546c416d655cda234ca12092b9d81
RESTORED M4 / CMP-IDENTICAL M4 (还原后与变异前备份逐字节相同) / 6fac780dc0a919ece469559f1e828728c7b546c416d655cda234ca12092b9d81   (M4a 与 M4b 各一次，输出相同)
RESTORED M5 / CMP-IDENTICAL M5 (还原后与变异前备份逐字节相同) / f2a291c49f7ee117008754d80c078fe1a85214ce6eff989432eec26feb978329
RESTORED M6 / CMP-IDENTICAL M6 (还原后与变异前备份逐字节相同) / f2a291c49f7ee117008754d80c078fe1a85214ce6eff989432eec26feb978329
RESTORED M7 / CMP-IDENTICAL M7 (还原后与变异前备份逐字节相同) / 6fac780dc0a919ece469559f1e828728c7b546c416d655cda234ca12092b9d81
```

### 7.2 目标文件 `shasum -a 256` 原文（最终态）

```
$ shasum -a 256 crates/nyanyabot/src/reaction/mod.rs crates/nyanyabot/src/config/mod.rs
13b670a0175a86b5d7510100788f9d9ffa2c5671799a09ffb98ee3de68560498  crates/nyanyabot/src/reaction/mod.rs
f2a291c49f7ee117008754d80c078fe1a85214ce6eff989432eec26feb978329  crates/nyanyabot/src/config/mod.rs
```
（`reaction` 的哈希由变异期的 `6fac780d…` 变为 `13b670a0…`，唯一原因是 §6.6 的 rustfmt；变异还原期间哈希始终稳定。）

`triggerlog/mod.rs` 与 `dispatch/mod.rs` **未修改**（三处疑点全部判为「已覆盖 / 生产缺陷 / 不在本轮下笔」），故无哈希变化、不参与对账。

### 7.3 `git diff --numstat 4fded79` 原文（最终态）

```
396	0	.agents/docs/design-single-plugin-binary-host.md
85	0	crates/nyanyabot/src/config/mod.rs
245	0	crates/nyanyabot/src/reaction/mod.rs

$ git diff --numstat 4fded79 | awk '$2!=0 {print "VIOLATION:",$0; f=1} END {if(!f) print "ALL-DELETIONS-ZERO"}'
ALL-DELETIONS-ZERO
```
删除列三行**均为 0**。第 2、3 行是本人全部代码改动；第 1 行非本人所写（见 §7.4）。本报告自身是未跟踪新文件（交付物 2），故不出现在 `git diff` 中。

逐行自检（独立于 numstat 的第二路证据）：

```
$ head -967 crates/nyanyabot/src/reaction/mod.rs | cmp - /tmp/r13_orig_reaction.rs && echo IDENT
REACTION-HEAD-967-STILL-IDENTICAL     # 基线 967 行前缀逐字节相同（备份哈希 cee4557b09915d3e81ba76b2e01ff84e4d8cfe50e246d7150a741f1f1bd2f901）
$ head -1332 crates/nyanyabot/src/config/mod.rs | cmp - /tmp/r13_orig_config.rs && echo IDENT
CONFIG-HEAD-1332-IDENTICAL            # 基线 1332 行前缀逐字节相同（备份哈希 99d0b40fcc20af3589017f3d330f503619723030086ec89eeed8f85c4f3f64e1）
```

本人未执行任何 git 写操作（无 add / commit / push / stash / checkout / reset / clean）。交卷态 `git status --short`：

```
 M crates/nyanyabot/src/config/mod.rs
 M crates/nyanyabot/src/reaction/mod.rs
?? .agents/docs/testing-round-13-reaction-gaps.md
```
`git diff --cached --numstat` 为空输出，即暂存区干净、本人改动未被暂存、未被提交。

### 7.4 第三方改动时间窗（未碰、未回滚、未归因）

观测事实（按时间顺序，只陈述不推断）：

1. 本人会话开始时 `git status --short` 为**空输出**（工作树干净、无未跟踪文件），`git log --oneline -1 HEAD` 为 `bfde113`。
2. `stat` 显示 `.agents/docs/design-single-plugin-binary-host.md` 的 mtime 为 `2026-12-12T02:28:50`，落在本会话窗口内，非本人所写。
3. 交卷前复查发现 `HEAD` 已从 `bfde113` 移动到 `c96598f docs: 评估「一插件一二进制」合并为单进程能否降低内存占用`；`git show --stat HEAD` 显示该提交**只含 1 个文件**（`.agents/docs/design-single-plugin-binary-host.md`，396 insertions），**不包含**本人的两个源文件，因此本轮 6 条测试仍是未提交的工作区改动，符合「不要 commit」的要求。

本人未打开、未修改、未回滚该文件，也不对其来源作归因（任务描述称并发的插件架构调研代理只读、不写文件、不跑构建，此处仅记录观测到的文件与提交事实，供主控判断是否需要处置）。

### 7.5 磁盘告警

会话开始时卷剩余 21337 MiB，交卷时约 3700 MiB。`target/` 全程保持 11G（含 `incremental` 3.5G），未执行 `cargo clean`、未跑 release、未下载依赖、日志全部写 `/tmp`（`r13_t1.log`、`r13_t2.log`、`r13_full.log`、`r13_clippy.log`、`r13_3runs.txt`、`r13_bk_*.rs`）。卷内可用空间的下降幅度明显大于本仓库 `target` 的增长，疑为 APFS 容器内其它卷共享空间池所致；后续代理在跑 `clippy --all-targets` 前应先确认剩余空间。
