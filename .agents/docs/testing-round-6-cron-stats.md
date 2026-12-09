# 宿主补测第六轮（cron / stats / connect-frame）

工作目录：`NyaNyaBot-wt`（worktree，分支 `review-fixes`）
范围：**仅**下列 3 个文件追加 `#[cfg(test)]` 测试模块，零生产码改动。

| # | 文件 | 基线测数 | 现在 | 新增 |
|---|---|---|---|---|
| 1 | `crates/nyanyabot/src/cron/mod.rs` | **0** | **17** | **+17** |
| 2 | `crates/nyanyabot/src/stats/mod.rs` | 1 | 13 | +12 |
| 3 | `crates/nyanyabot/src/protocol/connect/frame.rs` | 9 | 18 | +9 |
| | 合计 | **10** | **48** | **+38** |

未 commit / 未 push；未改 `Cargo.toml`；未新建 `.rs`；未跑仓库级 `cargo fmt`；
未触碰 `crates/nyanyabot/tests/e2e_full/**`；未触碰 `scripts/*.py`。

### 0.1 落点方式（与第五轮不同，有意为之）

`stats/mod.rs` 与 `frame.rs` **原本就有** `mod tests`，同名再追加会编译失败。
本轮改为在各文件末尾追加**独立**的 `#[cfg(test)] mod tests_extra { ... }`；
`cron/mod.rs` 原本没有测试模块，因此就是标准的 `mod tests`。

这样做的三个理由：① diff 是**纯追加**，与并发的第五轮改动零重叠；
② 不改动任何既有测试（改一条基线测试就会产生删除行，直接违反门槛）；
③ `mod tests_extra` 成了一个**第三种计数口径**——`grep -c "mod tests_extra"` 可独立复核范围。

---

## 1. 测数：三口径互校，最终以 `cargo test` 为准

- **执行口径**：`cargo test -p nyanyabot --lib` → **801 → 839（+38）**
- **注解口径**：`grep -c '#\[test\]\|#\[tokio::test' <文件>`，与 `git show HEAD:<文件>` 同式对比
  → `0→17` / `1→13` / `9→18` = **+38**
- **函数名口径**：正则把「测试注解 + 紧随其后的 `fn` 名」配成对，再与 `HEAD` 同名集合取差集
  → 17 / 12 / 9 = **+38**

三口径一致（801 + 38 = 839）。

**计数口径本身踩过两个坑，记下来避免别人照抄**：

1. 先用「所有 `fn` 名差集」做第二口径，得 **42**（cron 报 21，实际 17）。
   原因是该正则把测试模块里的 8 个辅助 `fn`（`fixture` / `keys` / `wait_keys` / `desc` / `cron` …）
   也数了进去。**结论：函数名口径必须和「是否挂着测试注解」绑定**，否则它统计的是"新增函数"而不是"新增测试"。
2. `scripts/check-test-discipline.py` 报「新增测试 110 个」，与本文件的 38 不矛盾：
   它统计整个工作树相对 HEAD 的全部新增，含**并发第五轮的 66 个**与 **e2e agent 的 6 个**（38 + 66 + 6 = 110）。
   这是第三个独立侧证，不是口径冲突。

---

## 2. `test result` 原文（跑 2 次）

```
$ cargo test -p nyanyabot --lib            # 第 1 次
test result: ok. 839 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 2.07s

$ cargo test -p nyanyabot --lib            # 第 2 次
test result: ok. 839 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 2.07s
```

自有 3 个模块复跑 5 次（防时序赌运气）：

```
$ cargo test -p nyanyabot --lib --quiet -- cron:: stats:: frame::
run1 rc=0 | test result: ok. 48 passed; 0 failed; ... finished in 0.02s
run2 rc=0 | test result: ok. 48 passed; 0 failed; ... finished in 0.01s
run3 rc=0 | test result: ok. 48 passed; 0 failed; ... finished in 0.01s
run4 rc=0 | test result: ok. 48 passed; 0 failed; ... finished in 0.01s
run5 rc=0 | test result: ok. 48 passed; 0 failed; ... finished in 0.02s
```

48 = 17(cron) + 13(stats) + 18(frame)。**每轮 0.01–0.02 秒**——这本身就是证据：
cron 那批 `start_paused` 测试**没有真的睡过一秒**，虚拟时钟把 `sleep(dur)` 直接推过去了。

---

## 3. `git diff --numstat` 原文

```
685	0	crates/nyanyabot/src/cron/mod.rs
626	0	crates/nyanyabot/src/onebot/httpapi.rs
317	0	crates/nyanyabot/src/onebot/httpwebhook.rs
200	0	crates/nyanyabot/src/plugin/mod.rs
203	0	crates/nyanyabot/src/protocol/connect/frame.rs
301	0	crates/nyanyabot/src/protocol/connect/server.rs
311	0	crates/nyanyabot/src/protocol/satori/api.rs
279	0	crates/nyanyabot/src/stats/mod.rs
```

**删除列全为 0**（8 个文件无一例外）。本轮自有 3 行：`cron 685` / `frame 203` / `stats 279` = **+1167 行、删除 0 行**。

其余 5 行属**并发的第五轮 agent**，数值与 `.agents/docs/testing-round-5-host.md` §3 记录的
`626 / 317 / 200 / 301 / 311` **逐一相同**——即我这半小时没有触碰它们的任何一行（这比"我没动"是更强的证据）。

```
$ git diff --name-status -- crates/nyanyabot/src | 统计
M = 8    A = 0        # 零新建文件
```

---

## 4. 门槛命令的实际退出码

退出码一律 `cmd > /tmp/x.log 2>&1; echo $?` 取，未接到管道后。

| 命令 | 退出码 |
|---|---|
| `cargo test -p nyanyabot --lib`（第 1 次） | **0** |
| `cargo test -p nyanyabot --lib`（第 2 次） | **0** |
| `cargo clippy -p nyanyabot --all-targets -- -D warnings` | **0** |
| `python3 scripts/verify-prod-untouched.py "$PWD"` | **0** |
| `git diff --numstat -- crates/nyanyabot/src` | **0**（删除列全 0） |
| `rustfmt --edition 2024 --check <自有 3 文件>` | **0**（日志 0 行） |
| `python3 scripts/check-test-discipline.py HEAD` | **0**（新增 110，可疑 0） |
| `python3 scripts/check-orphan-rs.py crates/nyanyabot`（**crate 根**） | **0** |

`verify-prod-untouched.py` 原文：

```
OK: 已核对 8 个改动 .rs 文件 —— 剥离 #[cfg(test)] 后生产代码与 HEAD 逐字节一致
```

孤儿检测（从 crate 根跑，见 §7.8 为什么早先那次 `…/src` 的 OK 不算数）：

```
$ python3 scripts/check-orphan-rs.py crates/nyanyabot
OK: crates/nyanyabot 无孤儿 .rs 文件
VERDICT: OK —— 所有 .rs 文件均在编译单元内
```

（顺带一个和第五轮 §4.5 不同的现状：那次被点名的
`scenario_event_routing.rs` / `scenario_host_call_surface.rs` 现在**已经不再报孤儿**，
说明 e2e agent 已在 `main.rs` 里补上了 `mod` 声明。）

clippy 日志里**无任何 `error`**（`grep -c '^error'` = 0），只剩 4 条基线既存的
`cargo::unused_dependencies` 清单级提示（`axum-extra` / `futures` / `tower-http` + webui placeholder），
非 rustc lint，`-D warnings` 不拦，且我没碰 `Cargo.toml`。

### 4.1 关于 clippy 曾经红过 4 处（父代理 19:2x 报警，已修）

落盘后 clippy 曾 `RC=101`，4 处全在我本轮新增的测试里。修法**全部不降低断言强度**：

- `stats/mod.rs:388` `redundant_pattern_matching`：clippy 建议改成 `is_ok()`，那正是禁的弱断言。
  实际改成 `match ... { Ok(reparsed) => assert_eq!(reparsed.to_utc(), snap.start_time), Err(err) => panic!(...) }`
  ——**断言反而更强**：从「能不能解析」升级成「解析回来的时刻必须与本字段相等」（往返保真）。
- `frame.rs` 三处 `useless_vec`：把 `encode_frame(&vec![..])` 的 `vec!` 提到 `let ct = vec![..]` 再传 `&ct`。
  纯构造方式变化，断言一字未改。
  （同形写法共 5 处，clippy 只报 3 处：`MAX_CIPHERTEXT + 1`（64 KiB）与长度来自运行时变量的那两处
  它**主动不报**，因为改成数组会把 64 KB 放到栈上。我一并按 `let` 统一，避免下轮换 clippy 版本又冒出来。）

修后复跑：`CLIPPY_RC=0`、`LIB_RC=0`（839）、`PROD_RC=0`、numstat 删除列仍全 0。

### 4.2 rustfmt 的过程说明（重要）

先 `--check` 得 `RC=1`（24 个 hunk）。**用正确正则核对每一处的行号都落在各文件第一个
`#[cfg(test)]` 之后**（cron 边界 195、hunk 区间 198–833；stats 边界 137、hunk 220/228；
frame 边界 86、hunk 203–370；`TOTAL_FMT_HUNKS_IN_PROD_REGION = 0`），
确认安全后才对**这 3 个文件**单跑 `rustfmt --edition 2024 <file>`（**不是** `cargo fmt`）。
格式化后 `verify-prod-untouched.py` 仍 `RC=0`、numstat 删除列仍全 0、839 全绿、clippy 仍 0。

### 4.3 未跑的门槛：`scripts/ci-test.sh`

**刻意没跑**：它会编译/运行 `tests/e2e_full/**`，那些文件此刻正被另一个 agent 编辑，
结果无法归因到本轮。可归因证据已闭合：生产码与 HEAD 逐字节一致（§4）+
`--all-targets` clippy 干净（它已把 e2e 目标一并编译）+ lib 839 全绿两次 + 自有模块 5/5 复跑全绿。
**建议两个 agent 的改动都落地后再跑一次 `ci-test.sh`。**

---

## 5. 最有价值的断言在锁什么真实故障

按「症状」写，不按「断言内容」写。

1. **`cron` · `unregistering_a_plugin_never_touches_one_whose_id_merely_starts_with_it`**
   故障症状：**在 WebUI 里禁用插件 `a`，插件 `ab` 的定时任务也一起停了**，而且日志里
   没有任何一行指向这次误删——运维只会认为「`ab` 自己坏了」。
   它只在插件 id 存在**前缀关系**时发生，所以插件少的小环境永远测不出来。
   锁的是 `mod.rs:66` 过滤前缀必须带 `\0` 分隔符（写成 `starts_with(plugin_id)` 就红）。

2. **`cron` · `a_stop_racing_the_delayed_start_scan_leaves_no_tasks_behind`**
   故障症状：开机后配置校验失败即关停、或快速重启时，`start()` spawn 出去的扫描**迟到**，
   把 cron 装进一个已经停掉的调度器；此时再没有人会去 abort 它们——
   用户看到的是「**进程还活着、调度器已停，但定时消息照发**」，唯一关掉了它的办法是杀进程。
   锁的是 `mod.rs:52` 那道 `if !*self.running.read() { return; }`。

3. **`cron` · `a_cron_that_can_never_fire_again_ends_its_task` + `..._whose_only_occurrence_is_in_the_past_...` + `an_out_of_range_year_never_builds_a_task_while_a_past_year_does`（三条一组）**
   故障症状：**一次性任务写成带年份的表达式（`... 1 1 * 2024`），日期一过这条 cron 永久静默消失**
   ——WebUI 里那个监听器还在、日志一片祥和、什么都不报。
   三条的分工：前两条钉「任务确实自行退出」，第三条钉**它到底从哪条分支退出**——
   越界年份（2101 > 库上限 2100）停在**解析期**（`mod.rs:109`，任务表里根本没有条目），
   过去年份（2000）能解析、任务被建出来、随后才发现没有 occurrence（`mod.rs:130-131`）。
   没有第三条，前两条会在 cron 库改年份校验后**悄悄退化成对别的分支的空断言**。
   另外前两条都把插件**留在注册表里**并断言 `plugin_ids() == ["p"]`，
   这样 `mod.rs:138`（插件消失→break）就不可能成为退出原因，退出只能来自 L131。

4. **`frame` · `the_last_byte_of_the_body_is_what_makes_a_frame_complete`**
   故障症状：`buf.len() < total` 一旦写成 `<=`，**每条恰好填满一次读取的帧都要多等 1 字节**
   才被交付 → 用户看到「对话的最后一条偶发收不到，必须等下一条消息进来才被带出来」。
   只在帧边界正好对齐读取边界时出现，大帧才明显，几乎不可复现。
   两个方向一起锁：`total-1` 字节 → `None`，`total` 字节 → `Some(consumed == total)`。

5. **`frame` · `a_zero_length_prefix_is_refused_as_undersized_not_as_an_empty_frame`**
   故障症状：若 `len == 0` 被当成一个合法空帧返回，**每次 keepalive 都会让流前进 4 个不属于帧的字节**，
   帧边界从此永久错位——之后每一条消息都是 AEAD tag 校验失败、连接反复重连。
   根因看起来像"加密有问题"，实际是分帧器把一个坏前缀咽了下去。

6. **`stats` · `the_two_send_helpers_differ_by_exactly_the_global_counter`**
   故障症状有两个方向：把 `inc_plugin_sent_only` 也加上全局计数 → **一条经手 N 个插件的消息
   被记成 N+1 次发送**（全局那一次已由 reversews 计过）；反过来把 `inc_sent_by_plugin` 改成只加一格
   → WebUI「已发送」**恒为 0**，运维以为插件根本没工作。

7. **`stats` · `a_snapshot_is_a_read_and_is_not_consumed_by_being_taken`**
   故障症状：WebUI 每 `refresh_interval` 秒拉一次快照，若 `snapshot()` 被改成「取走即清零」
   （`load` → `swap(0)`），面板上的数字会**随刷新次数反复归零**，且不报任何错。
   同时锁「已交出的旧快照是值拷贝」，不被后续递增回头改写。

---

## 6. 需改生产码才能测 / 修的问题（只列，一行未改）

### A. 无将来 occurrence 的 cron **静默 break** —— `cron/mod.rs:130-131`
```rust
let Some(next) = schedule.upcoming(Utc).next() else {
    break;      // 无 warn!、无错误上抛、Scheduler 外部状态也不记录「这条已停」
};
```
已实跑证实**存在**「表达式能解析、但永远没有下一次」：
`0 0 0 31 2 *`（2 月 31 日，cron 0.15 只逐字段校验 1..=31 / 1..=12，不做日期组合校验）与
`0 0 0 1 1 * 2000`（年份在库上界 1970..=2100 内 ⇒ 解析成功，但 occurrence 全在过去）。
失败模式：一次性任务日期一过、或用户写了个不可能的日期，这条 cron **永久静默消失**。
修法：`break` 前 `warn!(plugin_id, cron_id, schedule, "cron has no future occurrence")`，
并在 `Scheduler` 里留一个「已停止的 cron」状态供 WebUI 展示。
（本轮已把「它会退出」锁住，但**静默**这个缺陷本身补测改不了。）

### B. `abort()` 那半段完全不可观察 —— `cron/mod.rs:188-191`、`cron/mod.rs:70-74`
```rust
let tasks = std::mem::take(&mut *self.tasks.write());
for (_, t) in tasks {
    t.handle.abort();          // 删掉这一行，只留 take()，本轮没有任何测试会红
}
```
`JoinHandle` 被 drop **不会**取消任务。失败模式：「WebUI 里关掉某个 cron / 停掉调度器之后，
它照旧按点触发」——`stop()` 与 `unregister_plugin()` 的核心动作恰好就是这一行。
为什么测不到：`CronTask` 交出 `JoinHandle` 之后没有第二个观察者；
而唯一的派发点 `live.handle(...)` 永远到不了——`host.ensure_awake_plugin()` 在
`pluginhost/process.rs:771-787` 对 `running` 表里没条目的插件直接 `bail!("plugin not running")`，
**不拉起子进程**，所以 cron 每次触发都在 `Err` 分支收尾，测试拿不到任何可断言的副作用。
修法：`stop()` / `unregister_plugin()` 返回被摘掉的 `Vec<JoinHandle<()>>`（或 aborted 计数），
让「摘了多少、杀了多少」成为可断言的返回值。

### C. `unwrap_or(1s)` 的真实语义无法构造 —— `cron/mod.rs:133-136`
```rust
let now = Utc::now();
let dur = (next - now).to_std().unwrap_or(std::time::Duration::from_secs(1));
```
**这条要更正派单里的两处描述**（派单第一版说它是「非法/缺失间隔配置回落到 1 秒」，不成立）：
- `to_std()` 只在 `next < now`（chrono `TimeDelta` 为负）时返回 `Err`；
  而 `upcoming()` 返回 `None` 时在 L130 已经 `break`，**根本走不到这一行**；
- 所以真实语义是「**算出来的下次触发时间已经过去了 ⇒ 当作 1 秒后重试**」，
  触发窗口是 L130 内部取时刻与 L133 `Utc::now()` 之间那几微秒的竞态（高频表达式才可能撞上）。

失败模式（若回落到 0）：忙轮询打满一个核。现状是 1 秒，安全。
为什么测不到：`next` 与 `now` 都由**真实墙钟**在循环内部产出，测试既无法注入、也无法观察 `dur`。
修法：把这段抽成纯函数 `fn wait_until(next: DateTime<Utc>, now: DateTime<Utc>) -> Duration`，
即可对「负差值 → 1 秒」「0 差值 → 1 秒」「正常差值 → 原值」三态做零成本断言。
**本轮刻意没写一条"测 chrono 的 `to_std()` 负值行为"的测试来充数**——那只会白拿一个计数，
对生产代码的 `unwrap_or` 一行都不构成约束。

### D. 全模块无可注入时钟 —— `cron/mod.rs`（`Utc::now()` L133、`Schedule::upcoming(Utc)` L130）
`chrono::Utc::now()` 底层是 `SystemTime::now()`，**不受 `start_paused` / `tokio::time::pause()` 影响**
（tokio 的伪时钟只管 tokio 定时器与 `std::time::Instant`）。因此**绝对触发时刻、触发次数、
派发出去的 event 内容**三者在本轮全部不可测——`sleep` 可以虚拟化，`dur` 的计算不能。
这与第五轮「`bind` 失败被 `warn!` 吞掉 ⇒ 真实端口不可观察」是**同一类缺陷：不可观察 = 不可测**。
修法：`Scheduler` 持有一个 `Arc<dyn Clock>`（`fn now(&self) -> DateTime<Utc>`），
或把 `spawn_cron` 的「等到 next」拆成 `fn delay_for(next, now) -> Option<Duration>`。
（附带一条派单事实更正：派单第一版说「`cron` 极可能用 `SystemTime`/`Instant`」——
文件里确实**没有** `SystemTime` / `Instant::now()` / `elapsed()` 任何一处，
但**有** `Utc::now()`，所以两个方向的结论都不成立；见 §7.4。）

### E. `inc_sent_by_plugin("")` 连全局计数一起吞 —— `stats/mod.rs:58-64`
```rust
pub fn inc_sent_by_plugin(&self, plugin_id: &str) {
    if plugin_id.is_empty() { return; }   // ← 在 inc_sent() 之前返回
    self.inc_plugin_sent_only(plugin_id);
    self.inc_sent();
}
```
消息**实际已经发出去了**，但全局 `sent_count` 一格没加。失败模式：宿主内部自发
（无插件来源）的消息走这个入口时，WebUI「已发送」长期偏低甚至为 0。
本轮按现状锁定（`an_empty_plugin_id_counts_as_neither_a_plugin_send_nor_a_global_send`）。
**修不修需产品裁决**：全局 sent 是否应包含"无插件归属"的发送，会改变 WebUI 口径。

### F. `stats` 用两个互不相同的时钟 —— `stats/mod.rs:32-33` 对照 `:45-46` / `:96` / `:108`
`uptime` 由 `std::time::Instant`（单调钟）算，`start_time` 由 `Utc::now()`（墙钟）算。
失败模式：笔记本合盖睡眠 8 小时后，WebUI 上「启动时间」显示 8 小时前、
「运行时长」显示 10 分钟，**两栏自相矛盾**（macOS 的 `Instant` 不含睡眠时间）。
本轮只能各自锁定（`start_time_is_the_construction_instant_serialized_as_text` 锁形状与往返），
两者的一致性**测不了**，因为要么需要真实睡眠 8 小时、要么需要注入时钟。
修法：`uptime` 改由 `Utc::now() - start_wall` 推得，或在 UI 上明确两者语义不同。

### G. `frame.rs` 基线遗留的弱断言（未改，改了就会产生删除行）
- `frame.rs:154-156` `too_short_ciphertext_is_refused`：`is_err()` + `is_ok()` 各一处。
- `frame.rs:161` `too_long_ciphertext_is_refused`：`is_err()`。
- `frame.rs:168,172` `declared_length_out_of_range_is_an_error`：两处 `is_err()`，
  且没区分「小于下界」与「大于上界」这两种完全不同的诊断方向。
本轮新增的 `the_encoding_boundaries_are_the_same_numbers_the_decoder_checks` 与
`an_out_of_range_fails_even_when_no_body_has_arrived` 已在**同一批边界**上钉了确切文案
（`anyhow::bail!` 没有错误变体可 `matches!`，因此用**整条文案逐字节相等**作等价且更强的钉法：
既锁分支、又锁诊断里带上可修的数值），这 5 行现在是冗余的弱断言，
可在「允许改动基线测试」的轮次里删掉。

---

## 7. 我自己被实跑推翻的假设（本轮最重要的一节）

### 7.1 `DateTime<Utc>` 序列化成 `+00:00` —— 错，实跑红
我按 `text.ends_with("+00:00")` 写了断言。实跑失败，真实值是
`2026-12-09T11:16:33.047304Z`：chrono 对 UTC 用 **`Z` 后缀**。
顺着查下去还发现**小数位长度不固定**（取 0/3/6/9 位中最短的可表示形式）——
也就是说我若写成定长断言（`text.len() == 32`），这条测试会**随机红**。
修法不是把 `+00:00` 换成 `Z`（那还是猜下一次形状），而是换成
`DateTime::parse_from_rfc3339(text)` 后**比较还原出来的时刻**——
它同时把断言从"能不能解析"提到"往返是否保真"，也就顺带解决了 §4.1 那条 clippy 告警。
→ **校准**：断言第三方库的确切输出前必须实跑；而且当"具体形状"本身不稳定时，
应该把断言上移到**语义不变量**（可往返、保真）上，而不是去追一个更精确的字面量。

### 7.2 我的「fmt 差异全在测试区」检查是**假绿** —— 差点用它给格式化开绿灯
`rustfmt --check` 报 305 行差异。我用正则 `Diff in (\S+) at line (\d+):` 统计位置，
得到 **0 个 hunk、生产区 0 命中**——一个漂亮的"可以安全格式化"结论。
真实输出格式是 `Diff in <绝对路径>:<行号>:`（**冒号**接行号，没有 ` at line `），
实际有 **24 个 hunk**。也就是说：我那道守卫**恒不命中**，无论差异落在生产区还是测试区，
它都会回我一句"全在测试区内、0 命中"。
发现它只是因为我觉得"305 行差异 = 0 个 hunk"太可疑，去数了日志里 `Diff in` 的出现次数（24）
才对上。修正正则后重算，才是真结论：24 个 hunk 全部 ≥ 各文件第一个 `#[cfg(test)]` 的行号。
→ **校准**：凡是「用来自证安全、结果恰好是 0 / 全通过」的检查，必须先验证**这个检查在
坏情况下会不会响**。一行 `log.count('Diff in')` 就能拆穿它。这条和派单里
「计数必须能被第二个独立口径复现」是同一件事——我的第二个口径这次是日志里的关键字计数，不是正则命中数。

### 7.3 `cargo test --lib cron:: stats:: frame::` 连红 5 次 —— 不是 flaky，是**根本没跑测试**
我照参考报告的写法做"自有模块复跑 5 次"，5 次全 `rc=1`、且 `grep '^test result'` **一行都没有**。
真实原因：`cargo test` 只接受**一个**位置 TESTNAME 参数，多余的要放在 `--` 之后。
所以那 5 次是 5 次用法错误（`error: unexpected argument 'stats::' found`），
**0 条测试结果**——一个非零退出码里不含任何被测信息。
差点把这个当成"我的 cron 测试不稳定"写进报告。
→ **校准**：复跑脚本必须同时校验**退出码**与**输出里真的有 `test result:` 行**；
只看 rc 会把"没跑"读成"跑挂了"或"跑绿了"（用 `&&` 串联时尤其容易反过来误判成绿）。

### 7.4 派单两次关于 cron 时间的说法，**两次都不成立**（我自己核实后推翻）
- 第一版：「`cron` 极可能用 `SystemTime`/`Instant` 做真实时间运算 ⇒ 不能被虚拟时钟化」。
  实跑 `grep`：`SystemTime` / `Instant` / `elapsed()` **各 0 处**，`tokio::time::sleep` 2 处。
  ⇒ "不能虚拟化"是错的：`sleep` 完全可虚拟化，5/5 复跑 0.01 秒就是直接证据。
- 第二版（父代理的纠正）：「没有 `SystemTime` ⇒ **完全**可虚拟时间化」。
  同样错，而且错得更隐蔽：`L130 schedule.upcoming(Utc)` 与 `L133 Utc::now()`
  都是**真实墙钟**（chrono 底层走 `SystemTime::now()`），`dur` 因此不可控。
  正确的切分是：**睡可以虚拟，睡多久的计算不能**（⇒ §6-D）。
- 第二版还附带一个具体测试建议：「构造 `upcoming()` 返回 `None` 的表达式，断言回落值是 1 秒」。
  这条我**没采纳**，因为它不成立：`upcoming()` 为 `None` 时 L131 已经 `break`，
  根本走不到 L136 的 `unwrap_or(1s)`。若照写，会得到一条
  **名字说"锁回落 1 秒"、实际锁的是 break** 的测试——通过得毫无意义。
  `unwrap_or` 的真实触发条件是 `next < now`（负差值），已归入 §6-C。

### 7.5 「`is_finished() == false` 就能证明任务被替换了」—— 单看它证明不了
`registering_the_same_plugin_twice_replaces_...` 我最初打算直接：注册两次 → 断言 `!is_finished()`。
这是空的：**刚 spawn 的新任务也还没被 poll**，`is_finished()` 天然就是 `false`，
所以无论 register 是"替换"还是"键已存在就跳过"，断言都绿。
改成两段式：第一段先让旧任务用**永不满足的表达式**自己跑完（断言 `is_finished() == true`），
第二段换合法表达式重注册，再断言同键上那个句柄 `is_finished() == false`——
此时 `false` 才有区分力（若 register 跳过了替换，留下的仍是那个已 finished 的旧句柄）。
→ **校准**：写"状态变了"的断言前，先问"如果什么都没变，这个断言会不会也成立"。

### 7.6 「`ensure_awake_plugin` 会在单测里拉起插件子进程」—— 担心错了，但差点写成技术债
我一度认为 cron 的触发路径不可测，因为 `host.ensure_awake_plugin()` 可能 spawn 真实插件二进制，
单测里做这件事既慢又不确定。真去读 `pluginhost/process.rs:771-787` 才发现：
`running` 表里没有条目时它 `bail!("plugin not running: {plugin_id}")` **立刻返回 Err，不 spawn**。
所以触发路径在单测里是安全的（只是**不可观察**，见 §6-B）。
如果我当时把这个"觉得会 spawn"的判断直接写进 §5，报告里就会多一条**不存在**的生产缺陷。
→ **校准**：「我担心它很重 / 有副作用」不是证据；要么读那段代码，要么实跑，否则不要写成结论。

### 7.7 顺带一条：cron 库的年份上界是 1970..=2100，**不是**无上限
这决定了「2101」和「2000」是**两条不同分支**：前者解析期就失败（`mod.rs:109`，
连任务都不建），后者解析成功、运行期才发现没有 occurrence（`mod.rs:131`）。
派单提醒我"`2101` 可能是解析期失败"——方向对，但那是**推理**；本轮是靠
`an_out_of_range_year_never_builds_a_task_while_a_past_year_does` **实跑**判定的
（断言的是任务表形状，不是库的错误文案，所以 cron 升版换措辞不会红）。

### 7.8 我调用孤儿检测时传错了路径，拿到一个**不做检查却报 OK** 的绿灯（父代理发现，不是我自己发现的）

我一开始跑的是 `check-orphan-rs.py crates/nyanyabot/src`，输出：

```
note: 提示: …/crates/nyanyabot/src 下没有 Cargo.toml，可能不是 crate 根，已跳过
OK: crates/nyanyabot/src 无孤儿 .rs 文件
VERDICT: OK —— 所有 .rs 文件均在编译单元内
```

`note` 那一句已经明说**它跳过了**——而"已跳过"之后紧跟一个 `OK` + `RC=0`，
等于"我没查，但我判过了"。我把这一条当成一项通过的门槛写进了报告表格。
这是**我**的调用错误（该传 crate 根），但工具的形状也参与了误导：跳过与通过共用退出码 0，
只有 `note` 一行的语气差别。已用 crate 根重跑并在 §4 换上真正的原文（`RC=0`，无 `note`）。

**为什么这条要单列**：它和 §7.2 是同一个失效模式的两种形态——
- §7.2 是**我自己写的**守卫恒不命中，永远回"安全"；
- §7.8 是**别人的工具**在没干活时回"OK"。

两次都是"看起来通过"，而真正的通过需要额外一步确认：**它到底有没有检查过**。
我这轮对 §7.2 做了那一步（去数日志里 `Diff in` 的次数），对 §7.8 没做（`note` 那行就印在
我读了的日志里，我读成了免责声明而不是失败信号）。
→ **校准**：读门禁日志时，`note` / `skipped` / `已跳过` / `0 项` 这类字样必须当作**红灯**处理，
不能当作脚注。凡是输出里出现"跳过"二字，这一项就应当记为**未通过**直到跳过被消除。

---

## 8. 本轮交付清单

- 代码：`cron/mod.rs`（+17，新建立 `mod tests`）、`stats/mod.rs`（+12）、
  `protocol/connect/frame.rs`（+9），共 **+1167 行 / 删除 0 行 / +38 个测试**，
  全部落在 `#[cfg(test)]` 块内。
- 文档：本文件。
- **未 commit、未 push**（按用户要求，所有变更先过目）。

### 给下一轮的两个提醒

1. `cron` 的 §6-B（`abort()` 不可观察）与 §6-D（无可注入时钟）是**姊妹问题**：
   两条都要动 `Scheduler` 的签名才能补测，建议合并成一轮「给 cron 加可测缝」的小改动，
   一次把 `stop()` 返回值 + `Clock` 注入 + `wait_until` 纯函数三个缝一起开。
2. 本轮**没有**触碰基线弱断言（§6-G 那 5 行），因为任何修改都会产生删除行、
   与「删除列必须全 0」的门槛直接冲突。要收掉它们，需要一轮明确允许改基线测试的任务。
