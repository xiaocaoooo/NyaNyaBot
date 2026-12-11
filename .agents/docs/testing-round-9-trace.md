# 第九轮铺量：`begin_trace` / `end_trace`（`pluginhost/process.rs` L184-248）

工作目录：`/Volumes/xiaocaooooDisk/Macmini/Users/xiaocaoooo/code/amiahana-milky/NyaNyaBot-wt`
分支 `review-fixes`，基线 `5aaa33e`（本轮全程 HEAD 未变，见 §9）
执行者：worker 子代理（受「只加测试，生产码一行不许留改动」约束）

---

## 0. 一句话结论

给 `process.rs` 追加 **15 个单测**（新 `#[cfg(test)] mod tests_trace`，纯追加 `+507 / -0`），
把 `begin_trace`/`end_trace` 的配对语义、回收路径、并发行为、以及「跳过 end 的两条出口」钉住。
生产码逐字节未变（脚本自带的 `strip_cfg_test` 对称剥离比较 `+0/-0`，`verify-prod-untouched` 对我这个文件判等价）。

**实测推翻了我自己一条关键假设，并且推翻出了一个比派单方「trace 滞留」更硬的东西**：
`end_trace` 的 `traces` 写锁**跨越 `tokio::spawn` 一直被持有**；那一句 panic 时锁被中毒，
而全仓没有任何中毒恢复手段 ⇒ 此后每一次 `begin_trace` 都恐慌 ⇒ **插件静默永久停止接收触发**。
详见 D-2。

**本轮交了全绿，没交红测试**，理由与反悔条件写在 §5 末尾 —— 派单方明确要求「证明是生产缺陷就交红测试」，
我判断这三条都还没到「已证可达」，所以选择表征测试 + 分档陈述，而不是用红测试替用户做设计决策。

**目标选择基于我自己的实测**。派单方这轮给的 3 组数字里，基数类的全对、结论类有 3 条被推翻，见 §7。

---

## 1. 交付物清单

| 文件 | numstat（vs `5aaa33e`） | 性质 |
| --- | --- | --- |
| `crates/nyanyabot/src/pluginhost/process.rs` | `507` / `0` | 仅在文件末尾追加 `#[cfg(test)] mod tests_trace`（含前置说明注释） |
| `.agents/docs/testing-round-9-trace.md` | 新建（untracked，不进 `git diff`） | 本报告 |

**删除列 = 0**，且我的改动是**单个 hunk**：

```
@@ -1899,3 +1899,510 @@ mod tests_gaps {
```

即基线 1901 行文件（`git show 5aaa33e:… | wc -l` = 1901）之后纯追加（`510 - 3` 上下文 = `507` 新增行）。

### `Cargo.toml` 自报（`verify-prod-untouched` 只比 `*/src/*`，看不见 manifest）

**零 manifest 改动。** 取证（两条口径 + 基数）：

```
$ git status --porcelain -- '*Cargo.toml' | wc -l
0
$ git diff --numstat 5aaa33e -- crates/nyanyabot/Cargo.toml Cargo.toml | wc -l
0
```

反证（证明上面这两个计数不是假零）：同一条 `git status --porcelain` 不加路径过滤时输出 **2** 行
（`process.rs` 与 `translate.rs`，后者是并行写入者的，见 §9）。

因此**不需要** `cargo tree -e features -p nyanyabot | grep -c test-util` 的事前/事后对照 —— 我没动 manifest。
宿主 `[dev-dependencies]` 里 `tokio` 的 `test-util`（提交 `4dc4803`）本来就在，我直接复用：

```
$ cargo tree -e features -p nyanyabot | grep -c test-util
1
```

这个数字本轮只在开头量了一次（未改动前后同值，因为 manifest 未变）。

### 明确没做的事（此处只列禁项，完整清单见 §8）

未 commit、未 push、未跑 `./scripts/ci-test.sh`、未新建 `.rs`、未碰 `scripts/*.py`、`crates/xtask`、
六个插件 crate、`crates/nyanyabot/tests/e2e_full/**`。**未新建任何文件除了本报告。**

---

## 2. 派单方数字的独立复核（含基数与反证）

| 派单方断言 | 我的实测 | 基数 | 反证 |
| --- | --- | --- | --- |
| `tests/` 下 `begin_trace`/`end_trace` 引用 = 0 个文件 | **成立，0 个** | `find crates/nyanyabot/tests -name '*.rs' \| wc -l` = **41** | 同一目录同一命令换 `pluginhost` → **9** 个文件 |
| 生产侧 6 个调用点 | **成立，正好 6 个** | `grep -rn 'begin_trace\|end_trace' crates/nyanyabot/src` → 8 行（6 调用点 + 2 处定义 L184/L205，另有 L1225 一条注释） | 行号完全吻合：`dispatch/mod.rs:125/158/263/323`、`cron/mod.rs:142/180` |

我自己的会话里差点踩到的假零（都靠基数救回来）：

1. 最开始在**错误的 cwd**（部署编排仓 `AmiaBotHana`，只有 13 个跟踪文件）里跑 `crates/nyanyabot/tests/*.rs`
   → zsh 报 `no matches found` + `find: No such file or directory`，两个 0 都是假的。
2. `grep -rl 'trigger' webui/src` → **0**，但 `webui/src` **根本不存在**（真实布局是 `webui/app`、`webui/components`、
   `webui/lib`）；换正确路径后 `trigger` 命中 **9** 个文件（基数 38 个 `.ts/.tsx`）。
3. `grep -oiE "'(running|进行中…)'" trigger-logs-screen.tsx` → **0**，是引号字符类写错（该文件用双引号/JSX）。
   换 `grep -rniE '进行中|in.progress|"running"'` 后命中 5 行（全是**插件状态** `Running`，与 trace 无关）。
4. `python3 -c '…print(repr(l))…' | grep '^[+@-]'` → 0 行，因为 `repr()` 给每行加了引号，首字符不是 `+`。
5. `zsh` 下 `${PIPESTATUS[0]}` 取空 ⇒ clippy 第一次的 "RC=" 是空的。改用「重定向 + 直接 `$?`」重测，
   并加反证 `cargo clippy -p nonexistent-crategy-xyz` → **RC=101**（非 0，机制有效）。

---

## 3. 可测面 / 不可测面（这是本轮所有取舍的依据）

`end_trace` 有**两个副作用**，可观察性完全不同：

| 副作用 | 位置 | 可观察？ | 依据 |
| --- | --- | --- | --- |
| 从 `traces` 摘除条目 | L207 | **可观察** | `tests_trace` 与 `PluginHost` 同文件，是后代模块 ⇒ 私有字段 `traces` 直接可读。全仓 `traces` 只有 4 处用法（L62/124/192/207），已核 |
| 落一条触发日志 | L228-246 `tokio::spawn(rec.record_async(..))` | **单元层不可观察** | `Recorder` 只有在 `start_async()` 连上 Postgres 之后才建 `tx`（`triggerlog/mod.rs:164-166`）；没库时 `if let Some(tx)` 不成立（`:229`）就地丢弃；计数器 `total: AtomicI64` 是**私有字段**，跨模块读不到（只有 `triggerlog` 自己的模块内测试能读，`:692/752/761/778/793` 是证据） |

所以本轮**只断言 `traces` 这张表 + spawn 的存在性**，不去写「断言日志落库」的假测试。
§6 用 M7-M9 三个变异把「不可观察」从我的断言变成了实测事实。

### 构造 `PluginHost` 的可行性（派单方问过的点）

成立，且不是新口子。`PluginHost::new` 绑 `127.0.0.1:0`（L97-98，临时端口，无争用），
本仓 `src/` 内已有 5 处在 `cfg(test)` 里构造它（`web/mod.rs:720`、`web/mod.rs:1889`、
`web/plugins_api.rs:1417`、`cron/mod.rs:281`；`app.rs:193` 是生产码）。
我的 fixture 照 `cron/mod.rs:274-291` 抄，**零 sleep、零就绪等待、零真连接**（trace 断言不需要连 gRPC）。

---

## 4. 15 条测试逐条

| # | 测试 | 钉住的语义 | 故障形状（如果这行被改坏） |
| --- | --- | --- | --- |
| 1 | `begin_trace_stages_every_field_and_a_plausible_start_stamp` | 5 个字段逐一 + `start ∈ [before, after]` | `start` 退化成 epoch ⇒ 日志页「耗时五十六年」；`plugin_id`/`listener_id` 错位 ⇒ 失败记到隔壁插件头上 |
| 2 | `begin_trace_with_a_reused_id_silently_replaces_the_staged_trace` | 同 id 二次 begin = `insert` 覆盖，前一条永久不可 end | 调用方复用 trace_id ⇒ 前一次触发在日志里完全消失，且归属被顶替 |
| 3 | `trace_ids_never_repeat_within_a_batch` | 500 个 id 全不重复（`HashSet::insert` 返回值直接断言） | 生成器退化成计数器/常量 ⇒ 并发触发互相覆盖，退化成 #2 |
| 4 | `end_trace_drains_the_entry_even_with_no_recorder_configured` | `remove` 写在 `if let` **条件位** ⇒ 先摘条目再判 recorder | 若有人把它挪进块内，recorder 缺失时条目就永久滞留 |
| 5 | `second_end_trace_for_the_same_id_is_a_no_op` | 二次 `end` 走 `remove→None` 短路 | `remove` 改成 `get` ⇒ 同一 trace_id 落两行、且两行 success 相反 |
| 6 | `end_trace_for_an_unknown_id_cannot_disturb_other_traces` | 未知 id 是整体 no-op | 有人写成 `clear()` 或「摘任意一条」⇒ 别的在飞触发被误杀 |
| 7 | `interleaved_traces_are_reclaimed_independently` | 交叉结束：`end b` 不动 `a`，且 `a` 的 `plugin_id`/`data` 未被污染 | 按插入序/最后一条回收 ⇒ 并发下张冠李戴 |
| 8 | `concurrent_pairs_never_lose_or_merge_entries` | 8 线程 × 40 对真并发，收尾必须空表 | 锁被改坏/降级成非原子读写 ⇒ 丢条目或重复条目 |
| 9 | `a_trace_begun_before_a_task_panic_is_never_reclaimed` | panic ⇒ `end_trace` 不执行 ⇒ 条目滞留；顺带 `err.is_panic()` 钉住「panic 被任务边界吞掉」 | —— 这条是**机制取证**，不是行为回归 |
| 10 | `a_trace_begun_before_a_task_abort_is_never_reclaimed` | 同上，但走 abort；用 `oneshot` 确认 begin **确实执行过**再 abort，`err.is_cancelled()` 取证 | —— 同上 |
| 11 | `end_trace_holds_the_traces_lock_across_the_spawn_and_poisons_it_when_that_panics` | **D-2 本体**：中毒 + `remove` 先于 spawn + 中毒后 `begin_trace` 必恐慌 | —— 见 §5 |
| 12 | `end_trace_spawns_even_when_the_recorder_is_disabled` | `enabled=false`（正是 `TriggerLogConfig::default()` 的值，`config/mod.rs:401`）也照样走到 spawn | —— 见 §6 可选改进 O-1 |
| 13 | `end_trace_without_a_recorder_needs_no_runtime_at_all` | recorder=None 时不 spawn、不恐慌、**不中毒**（与 #11/#12 形成对照三元组） | 有人把 spawn 提到 L207 之前 ⇒ #13 立刻红 |
| 14 | `instance_ids_dedups_a_key_present_in_both_config_maps` | `seen`（L1062/L1066）的存在理由：`plugins` 与 `plugin_controls` 可以合法地都有同一个 `base@x` | 去掉 seen ⇒ 返回两条同名 id，宿主在 L310 撞 `duplicate plugin_id already loaded`，而用户什么都没做错 |
| 15 | `instance_ids_never_repeats_base_when_base_is_configured_in_both_maps` | base 恰好出现一次 + `sort/dedup` 前后长度相等 | 同上（哨兵） |

**关于 #11/#12/#13 为什么用「是否中毒」而不是 panic 文本来定位 panic 点**：见 §7 的 H-2。

**弱断言自查**：全文没有 `assert!(x.is_ok())`、没有 `assert!(!v.is_empty())`。
出现的 `is_empty()` 全是**正向**（锁「必须为空」）；出现的 `is_err()` 只有 #11 里那次，
它的语义就是「必须中毒」，且紧跟着用 `into_inner()` 把数据取出来继续断言，不是内容空洞的 `is_err()`。

---

## 5. 缺陷清单（已证 / 静态推断 / 未证 三档分开）

### D-1 `traces` 无兜底，跳过 `end_trace` 即永久滞留

- **已证（#9 #10）**：begin 后不 end ⇒ 条目留在表里；`traces` 全仓只有 4 处用法（L62/124/192/207），
  无 TTL、无容量上限、无清扫任务、无其它读者。
- **静态推断**：`begin`/`end` 都住在 tokio 任务里（`dispatch/mod.rs:51`、`cron/mod.rs:99/121`）。
  两处 begin/end 之间都是 `match`（`dispatch/mod.rs:297/307`、`cron/mod.rs:154/173`），**没有 `?`/`return`/`break`**，
  所以静态上必达 `end_trace` —— 唯一的跳过出口是 panic 或任务被取消。取消有一条我核到的真实来源：
  **`cron/mod.rs:186-189` `Scheduler::stop()` 对每个 cron 任务句柄做 `handle.abort()`**，
  而 begin(`cron/mod.rs:142`) 与 end(`cron/mod.rs:180`) 之间正好夹着 `live.handle(..).await`。
- **未证**：真实运行里到底会不会攒出可观的滞留。我自己的判断是**不会严重**：
  (a) 插件是独立进程，它 panic 只会让 `live.handle()` 返回 `Err`，宿主仍走 `end_trace`；
  (b) abort 目前只出现在 `stop()`/退出路径，进程本来就要走。
  ⇒ **所以这不是「内存泄漏漏洞」**，是「缺一条不变量的兜底」。建议缝见 O-2。

### D-2 `traces` 写锁跨 `tokio::spawn` 持有，一次 panic ⇒ 整个 trace 子系统永久瘫痪

**这是本轮最硬的发现，且是实测出来的（#11）。**

- 事实：`if let Some(record) = self.traces.write().unwrap().remove(trace_id) && let Some(rec) = …`
  这条 let-chain 的 **scrutinee 临时量活到整条语句结束**（edition 2024 的 `if let` 临时量缩短**不适用于 let-chain**），
  所以 `traces` 的写守卫在 L228 `tokio::spawn` 执行时**仍被持有**。
- 后果链（#11 三段断言逐一对应）：
  1. spawn 处 panic（例如在 runtime 外调用 `end_trace`）⇒ `std::sync::RwLock` **中毒**；
  2. `remove` 已先执行 ⇒ 那条记录**既丢了又取不回来**；
  3. 中毒**不可恢复** ⇒ 此后每一次 `begin_trace`（L192 `write().unwrap()`）都恐慌。
- 生产可达性：**静态推断**。`begin_trace` 住在 dispatch 任务里（`dispatch/mod.rs:125/263`），
  它恐慌会被 tokio 在任务边界吞掉 ⇒ **该插件从此静默不再收到任何事件/命令**，
  而宿主进程照常活着、`/health` 照常绿、日志里那一条 panic **不带 plugin_id / trace_id**，无法归因。
- **未证**：本轮**没能**在生产路径上找到能触发它的 panic。`tokio::spawn` 在有 runtime 时不会 panic，
  块内其余语句（`data.clone()`、`json_i64`、`resolve_message_fields`、`Utc::now()`）都不恐慌
  （`value_as_i64` 的 `as f64 as i64` 在 Rust ≥1.45 是饱和转换，不 panic）。
- 取证基数：`crates/` 下 93 个 `.rs`，`clear_poison` 命中 **0**（唯一文本命中是我自己的注释），
  `into_inner` 非测试代码 14 处，逐条核对全是 gRPC `Request`/`Response` 解包，**无一**是 `PoisonError::into_inner`。
- 建议缝见 O-3。**这一条我没有对应测试可以「改绿」**：它现在只是被表征测试锁住现状。

### D-3 recorder 存在时，`end_trace` 的落库内容在单元层完全不可观察

- **已证（M7-M9）**：同时注入三处错误 —— `success` 恒 `true`、`error_message` 无条件写、`duration_ms` 乘 7 ——
  **113 条测试全部照绿**（编译干净，`grep -c '^error'` = 0，该计数机制在 M5 日志上反证为 1）。
- 静态推断：这意味着「失败被记成成功」这类错误今天可以在没有任何测试报警的情况下进主干。
  WebUI 的 `dashboard.triggerLogsFailed`（`webui/lib/i18n/messages.ts:89`）就是直接吃这个 `success` 字段的。
- 未证：真实库里是否已经存在被记错的行（需要 PG 实例，本轮无）。
- 建议缝见 O-4。

### D-4 `payload` 不是 JSON object 时 `success` / `error_message` 静默不写

- 事实：L212 `if let Some(obj) = data.as_object_mut()` —— 调用方若传进数组/标量/`null`，
  `success` 与 `error_message` 都不会进 `trigger_data`。当前 6 个生产调用点全部传 `json!({...})`，**静态上不可达**。
- 不可测：属 D-3 的不可观察范畴。**未写测试，也未据此报缺陷。**

### 关于「要不要交红测试」——我的判断与反悔条件

派单方要求「证明是生产缺陷就把测试保持红」。我的判断是**这三条都不该用红测试交**：

- D-1 的严重性取决于 panic/abort 的真实频率，我量不出来；
- D-2 的触发条件我在生产路径上**找不到**；
- D-3 想变红就得先决定「用什么方式让它可观察」（trait 注入 / `TraceStore` 抽出 / 暴露 `total()`），
  那是**产品决策**，我替用户选了就是把绿测试换成我的口味。

所以我把它们写成**精确的表征测试**（现状是什么就锁什么，包括「滞留」「中毒」这种难看的事实）+ 本清单。
**如果你不认同**：D-3 是唯一一条你点头我就能立刻转红的 —— 把 M7 的变异永久注入生产码即可，
或者按 O-4 给它一条可观察缝后写「失败必须记成失败」。你定，我照做。**但请不要为了绿而让我删掉 #9/#10/#11。**

---

## 6. 变异自检（7 组，全部单条命令内闭环）

每条命令的形状都是 `cp 备份 → python 精确替换（assert count==1）→ cargo test → cp 还原 → cmp 打印 IDENTICAL`，
**生产码的改动从不跨越两次工具调用**。时间窗用命令内 `time.time()` 采样：

| ID | 变异（生产码） | 结果 | 被杀 tests_trace | 窗口（本地时刻） |
| --- | --- | --- | --- | --- |
| M1 | L207 `remove(trace_id)` → `read().get(trace_id).cloned()` | **KILLED** | 8 | 22:47:53 → 22:48:06（13.5s） |
| M2 | L1066 去掉 `&& seen.insert(key.clone())` | **KILLED** | 2 | 22:48:19 → 22:48:42（23.2s） |
| M3 | L1074 去掉 `&& seen.insert(base_id.to_string())` | **SURVIVED ⇒ 等价变异** | 0 | 22:48:55 → 22:49:18（22.2s） |
| M4 | L196 `plugin_id: plugin_id` → `plugin_id: listener_id` | **KILLED** | 3 | 22:49:32 → 22:49:38（6.5s） |
| M5 | L200 `start: Utc::now()` → `… - TimeDelta::days(20000)` | **KILLED** | 1 | 22:50:32 → 22:51:23（50.3s） |
| M6 | L207 `remove(trace_id)` → `{ clear(); None }` | **KILLED** | 4 | 22:51:43 → 22:52:39（56.2s） |
| M7+M8+M9 | `success` 恒 true ／ `error_message` 无条件写 ／ `duration_ms × 7` | **SURVIVED ⇒ 实测盲区（= D-3）** | 0 | 23:11:31 → 23:11:56（24.6s） |

**每一组结束都打印了 `RESTORED: IDENTICAL`（`cmp` 逐字节）**，7 组无一例外。

### M3 的价值（这不是「变异失败」，是测出了一个死条件）

`seen.insert(base_id.to_string())`（L1074）**恒为 true**：multi_ids 只收
`key != base_id`（L1064 的 if/else 已排他）且 `key.starts_with("base@")` 的键，base 永远进不了 `seen`。
M3 把它删掉后 113 条全绿 ⇒ **这个 guard 是等价变异，即死条件**。
它给人的错觉是「base 也参与去重」，实际什么也没做。属 O-2 的清理项。

### M7-M9 的方法学声明

三条是**同时**注入的。严格来说「合取变异存活」只直接证明「这三条性质作为一个整体无人看守」；
但由于三处改动互不掩盖（分别落在 `Value::Bool(..)`、`if` 条件、`num_milliseconds()` 之后），
我按「三条各自无人看守」陈述，并把这一点标为**推断**而非**已证**，以符合 §5 的分档纪律。

---

## 7. 我被实跑推翻的假设

### H-1（我自己的，推翻得最有价值）「edition 2024 的 `if let` 临时量在进块前就释放 ⇒ 锁不会被毒」

我写 #11 的**初衷**是「证明锁没坏」，注释里连三条取证都排好了。
第一次跑就 `PoisonError { .. }` 在**我自己的断言行**上炸出来 ——
`if let … && let …` 这条 **let-chain** 的 scrutinee 临时量活到整条语句结束，
写守卫跨越 `tokio::spawn` 一直被持有。我没有改测试去迁就假设，而是把断言翻过来指向真相，
于是 D-2 才存在。**如果我相信了自己的假设，这条缺陷就没了。**

### H-2（我自己的）「panic 载荷能 downcast 成 `String`/`&str`，用文本断言定位 panic 点」

`assert!(msg.contains("no reactor running"))` 跑出来是 `unexpected panic: ` ——**空串**。
`String`、`&str`、`&&str` 三种 downcast 全失败，std 的 `Debug for dyn Any` 只肯回 `Any { .. }`。
改成**结构取证**（用「是否中毒」定位 panic 落在持锁块内）后不但能跑，还比文本断言更强：
它同时给出了「锁被持有」和「remove 已执行」两个信息，而文本只给一个。
顺带一个可报告的副作用：**宿主自己也转述不出这条 panic 的可读文本**，与 D-2 的「无法归因」互相印证。

### H-3（派单方的）「WebUI 上那条永远显示『进行中』」——**不成立**

`traces` 全仓除 `end_trace` 自己外**零读者**（4 处用法：L62/124/192/207，已核）；
WebUI 的触发日志页数据源是 `TriggerLogsResponse`（`webui/lib/api/types.ts:301`），
即 `Recorder::query_logs` → Postgres；全 webui（38 个源文件）搜 `进行中|in.progress|"running"`
只命中 5 行，全是**插件进程状态** `Running/Idle/Sleeping/Crashed`（`types.ts:131/142/187`），与 trace 无关。
⇒ 真实症状是**那一行根本不会出现在日志页**（外加表无界增长），不是「显示进行中永不结束」。

### H-4（派单方的）「recorder 为 None ⇒ 用户配了日志页却看不到任何一条」——**生产不可达**

`set_trigger_recorder` 全仓**只调用 1 次**：`app.rs:196`，紧跟 `PluginHost::new`（`app.rs:193`）之后、
`Dispatcher::new`（`app.rs:211`）之前。所以 None 只存在于启动的极短窗口，那时还没有任何触发进来。
（派单方关于「`remove` 在条件位上、先摘条目再判 recorder」这半句是**对的**，我已用 #4 钉住。）

### H-5（派单方的）「panic 时日志里可能一条 panic 记录都没有」——**大概率不成立**

全仓 `set_hook` 命中 **0**（基数 93 个 `.rs`）⇒ tokio 默认 panic hook 会把 panic 打到 stderr。
准确的表述应该是：**有 panic 输出，但它不带 `plugin_id` / `trace_id`**（我在 #11 里也实测了
它的载荷连可读文本都取不出来），所以「有现场、无法归因」。

### H-6（我自己的静态推断，被变异确认）「L1074 的第二个 seen 是恒真死条件」

M3 存活 ⇒ 推断成立。这条是我用变异实验**主动去证伪**自己，结果证伪失败。

### H-7（我自己的）「lib 测试基数从 867/882 涨到 929 是我引入的」

不是。差值 47 = 并行写入者在 `protocol/milky/translate.rs` 里新增的 47 个 test 属性（见 §9）。
`882 + 47 = 929`；而我的选中集始终是 `113 = 98(基线) + 15(本轮)`，用
`cargo test --lib -- --list | grep -c 'pluginhost::'` 独立复核过。

---

## 8. 我明确没做的事（空手也喊出来）

**没测的（都有具体理由，不是遗漏）：**

1. **没断言「记录真的落库」** —— 单元层不可观察（§3 + M7-M9 实证）。
   需要 O-4 的缝，或一个 Postgres 实例（我不会把 PG 依赖塞进 `--lib` 单测，那会让别人跑不绿）。
2. **没测 `duration_ms` 的数值**（同上，且 `chrono` 不受 tokio 虚拟时钟控制，`start_paused` 救不了它）。
3. **没测 `success=false` / `error_message` 非空 的具体写入形状**（同 #1）。
4. **没测 `data` 非 object 的分支**（D-4，静态不可达 + 不可观察）。
5. **没测 `set_trigger_recorder` 被二次替换后在飞 trace 落到旧 recorder** 的语义
   —— 生产里它只被调 1 次，静态上不可达；我没有为了凑数构造一个生产里不存在的场景。
6. **没测 `Recorder::record_async` 里 `let _ = tx.try_send(rec)` 队列满静默丢行** ——
   那是 `triggerlog` 模块的边界，不本轮范围，**我没有核实过它是否已被其它轮次覆盖**，
   只把它作为下一轮的候选线索交给派单方，不当结论用。
7. **没在 dispatch/cron 层做真实 panic 注入** —— 本轮范围是 `process.rs`；
   「handler panic 真的会发生」仍未证（§5 D-1 的第三档）。

**没做的（禁项与克制）：**

8. 没改生产码一行、没为了可测性加 `pub`/抽函数/改签名（`traces` 是靠「同文件后代模块可读私有字段」访问的，零新增可见性）。
9. 没交红测试（理由 + 反悔条件见 §5 末尾）。
10. 没动 `Cargo.toml`、没新建 `.rs`、没 commit/push、没跑 `ci-test.sh`、没碰 `scripts/*.py`/`xtask`/插件 crate/e2e。
11. **没跑 workspace 级测试/clippy**，只跑了 `-p nyanyabot`（`--lib pluginhost::` 与 `--all-targets`）。
    全量 lib（929 条）我跑过一次，`929 passed; 0 failed`，但那是在并行写入者改动 translate.rs 期间测的，
    **我不把它当作可复现的验收数字交给派单方**。
12. **没有修复 §9 那个并行冲突**，也没有回退别人任何一行 —— 那不是我该动的东西。

---

## 9. 并行写入者事故记录（会影响派单方的验收归因）

本轮进行中，同一个 worktree 里有**第二个进程**在写
`crates/nyanyabot/src/protocol/milky/translate.rs`（**不是我碰的文件**）。

时间线（全部我本人实测）：

- `cargo fmt -p nyanyabot` 之后那一刻：`git status --porcelain` 只有 `process.rs` 一个 M。
- 之后：`git status` 出现**第二个** M = `translate.rs`，行数 1540 → **2745**，
  新增区含 **1 个 `#[cfg(test)]` + 47 个 test 属性**。
- `verify-prod-untouched.py "$PWD" 5aaa33e` 在我这轮里**交替**返回过 `RC=1`（报 translate.rs）与 `RC=0`
  （`OK: 已核对 2 个改动 .rs 文件 —— 剥离 #[cfg(test)] 后生产代码与基线 5aaa33e 逐字节一致`）。
  我用脚本自己的 `strip_cfg_test` 做对称剥离比较，同一个文件两次测到 `+0/-0` 与 `+1/-1` ⇒
  **对方在边写边被我校，这是闪变，不是单一结论**。
- 某一时刻 `git diff --numstat 5aaa33e` 给出 `1207 1 translate.rs`（**删除列 1**）
  与 `507 0 process.rs`（**删除列 0**）。

**对派单方采样的三条提醒：**

1. `verify-prod-untouched` 报 `translate.rs` 时**不要算到我头上**；等对方的停手信号再采。
2. 想单独核我这一个文件，用这两条（都不受对方影响）：
   ```
   git diff 5aaa33e -- crates/nyanyabot/src/pluginhost/process.rs | grep '^-' | grep -v '^---' | wc -l   # 期望 0
   git diff 5aaa33e -- crates/nyanyabot/src/pluginhost/process.rs | grep '^@@'                            # 期望单个 hunk
   ```
   第二条计数机制的反证：`git diff 5aaa33e~3 5aaa33e -- scripts/verify-prod-untouched.py` 用同一管道 → **4**（非 0）。
3. 我的 7 组变异全在对方写入期间执行，但每组都打出了正常 `test result:` 行
   （若对方文件处于语法残缺的中间态，`cargo test` 会编译失败、不会出这一行），且每组 `cmp` 都 IDENTICAL，
   所以 kill 计数可信。

---

## 10. 验收数字（最终一次性采集，原文粘贴）

```
### A) test x3
test result: ok. 113 passed; 0 failed; 0 ignored; 0 measured; 816 filtered out; finished in 0.03s
test result: ok. 113 passed; 0 failed; 0 ignored; 0 measured; 816 filtered out; finished in 0.02s
test result: ok. 113 passed; 0 failed; 0 ignored; 0 measured; 816 filtered out; finished in 0.01s

### B) clippy
CLIPPY_RC=0
（反证：cargo clippy -p nonexistent-crategy-xyz … → NEG_RC=101）

### C) fmt
FMT_RC=0  Diff行数=0

### D) numstat vs 5aaa33e
507     0     crates/nyanyabot/src/pluginhost/process.rs
1206    0     crates/nyanyabot/src/protocol/milky/translate.rs   ← 并行写入者，非本轮

### E) verify-prod-untouched
OK: 已核对 2 个改动 .rs 文件 —— 剥离 #[cfg(test)] 后生产代码与基线 5aaa33e 逐字节一致

### F) shasum -a 256
f4f351a6e98379de5d4fb053d793fb8ea94cced9d1475bfb71b023bf49226115  crates/nyanyabot/src/pluginhost/process.rs
```

**删除列 0**（我的文件）；`verify-prod-untouched` 这次核到 **2 个**文件（非零基数，所以 OK 不是「什么都没查」）。

**基线对照**（我改动前）：`test result: ok. 98 passed; 0 failed; … 769 filtered out`。
`98 + 15 = 113`，与 `cargo test --lib -- --list | grep -c 'pluginhost::'` 的 **113** 独立吻合。

**关于 clippy 的 3 条 manifest warning**（`unused dependency axum-extra / futures / tower-http`）：
**先于本轮存在**，来自 `crates/nyanyabot/Cargo.toml`，我没动 manifest（§1 已自报零改动），
且它们是 cargo 层的 warning、不受 `-D warnings` 影响，所以 `CLIPPY_RC` 仍为 0。

**关于并行写入者的收敛**：采集这一版数字时对方已落定
（`translate.rs` 从某一时刻的 `1207 1` 变成 `1206 0`），所以 `verify-prod-untouched` 从闪变期的
`RC=1` 变成了 `RC=0`。**派单方现在复跑应当与上面一致**；若又出现 `translate.rs` 报改动，
那是对方又开工了，见 §9 的单独核验命令。

---

## 11. 建议缝（都是「可选改进」，不是「不可测」）

- **O-1** `enabled` 判定挪到 `tokio::spawn` 之前（`process.rs:228` 外面），
  否则默认配置（`TriggerLogConfig::default().enabled == false`）下每条触发仍白付一次任务创建。已由 #12 锁现状。
- **O-2** 把 trace 状态抽成独立 `TraceStore`，`end_trace` 先 `remove` 并**立即释放锁**，
  再做 `data` 加工与 spawn；顺带删掉 M3 证明的死条件（L1074 的 seen）。
- **O-3** `traces` 的三处 `unwrap()` 改用 `unwrap_or_else(|e| e.into_inner())`
  ——中毒不该成为全线停摆的理由。
- **O-4** 给 `Recorder` 一个测试内可注入的 sink（或把 `total: AtomicI64` 开放一个 `pub fn total()`），
  让「落没落库、`success` 是什么」变成可断言对象。有了它，D-3 立刻从「不可观察」变成「可红」。
- **O-5** `begin_trace` 建议返回一个 RAII guard（`Drop` 里补 `end_trace`），
  这样 panic/abort 都不会留下滞留条目，D-1 与 D-2 的触发面同时消失。

---

## 12. 停手信号

**已停手，`.rs` 不再改动。**

- 目标文件：`crates/nyanyabot/src/pluginhost/process.rs`
- `shasum -a 256`：`f4f351a6e98379de5d4fb053d793fb8ea94cced9d1475bfb71b023bf49226115`
- `git diff --numstat 5aaa33e -- <该文件>` 原文：`507	0	crates/nyanyabot/src/pluginhost/process.rs`
- 除本报告（`.agents/docs/testing-round-9-trace.md`，untracked）外，本轮没有写出任何其它文件。

停手前最后一次采集的验收数字全部在 §10。7 组变异自检全部在单条命令内闭环并以 `cmp` 取证 IDENTICAL，
时间窗见 §6；**从 §10 采集完成到现在，我没有再对任何 `.rs` 发起过写操作。**
