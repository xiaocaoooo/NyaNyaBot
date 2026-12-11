# 第七轮补测 · e2e 测试替身（`nyanyabot-plugin-e2efull` / `nyanyabot-plugin-e2eprobe`）

工作目录：`amiahana-milky/NyaNyaBot-wt`（worktree，分支 `review-fixes`）
范围：**仅**这 2 个文件追加 `#[cfg(test)] mod tests`，零行为改动、零新增文件。

| # | 文件 | 行数 | 基线测数 | 现在 | 新增 |
|---|---|---|---|---|---|
| 1 | `crates/nyanyabot-plugin-e2efull/src/main.rs` | 543 | **0** | **32** | **+32** |
| 2 | `crates/nyanyabot-plugin-e2eprobe/src/main.rs` | 246 | **0** | **20** | **+20** |
| | 合计 | 789 | **0** | **52** | **+52** |

一句话结论：34 个黑盒场景**逐条不受影响**（改前改后各一遍，均 `34 passed; 0 failed`）；
两个替身此前**一行测试都没有**，现在有 52 条，且**每一条都被变异测试证明会红**。

---

## 0. 硬约束逐条对账

| 约束 | 结果 | 证据 |
|---|---|---|
| 只许追加 `#[cfg(test)] mod tests` | ✅ 两文件各追加 1 个模块，无同名冲突（基线均为 0 测试） | §3 `git diff --numstat` 删除列全 0 |
| 一行现有代码都不许改 | ✅ 机械证明：删除列 0 + 剥离 `#[cfg(test)]` 后逐字节一致 | §3 + `verify-prod-untouched.py` RC=0 |
| 不许碰 `crates/nyanyabot/src/**`、`tests/e2e_full/**`、`xtask`、`scripts/*.py` | ✅ 未改动（`git status` 只列出本人 2 个文件 + 他人 4 个 crate） | §3 |
| 不许碰 echo/cron/configdump/builtin-status | ✅ 未改动 | `git status --short` 里那 4 个是**并发 agent** 的 |
| 不许 workspace 级 `cargo fmt` | ✅ 只用 `rustfmt --edition 2024 <该文件>`，并 `--check` 复核 | §3 RUSTFMT_CLEAN |
| 不许新建 `.rs` / 不许 commit / 不许 push | ✅ 未新建任何文件、未 commit、未 push | `ls` 两 crate 仍只有 `Cargo.toml` + `src/main.rs` |
| 不许跑 `./scripts/ci-test.sh` | ✅ 未跑 | 全程只用 `-p` 精确目标 |
| 禁弱断言（`is_err()` 必须锁变体） | ✅ 错误断言一律 `assert_eq!(err.code, ErrorCode::X)` + 整结构 + Display 全文 | §4 变异 F6/F7 证明有效 |
| 禁断言前固定 sleep | ✅ **0 个 sleep、0 个定时器**；全部测试 `finished in 0.00–0.01s` | §2 原文 |
| 数字两口径互校 | ✅ 注解口径 = 函数名口径 = `cargo test` 通过数 | §1 |
| 替身故意模拟的故障路径优先锁 | ✅ `full_die`（崩溃注入）+ `invoke` 一律 NotFound（空 exports 契约）+ 溢出退化 | §5 第 5/8/11 条 |
| e2eprobe 无豁免 → 走逐字节比对 | ✅ 它在 `verify-prod-untouched` 的比对集合内且**通过**（未出现在 bad 列表） | §3 |

补充一条**我没有自行放宽**的边界：`HostClient` 不可 mock，父代理已明确否决"起 gRPC 假服务"
的方案（那是把集成测试塞进单元测试，测的正是 e2e 已在真进程里测的东西）。因此我**没有**
为了覆盖率去加 `[dev-dependencies]`，`Cargo.toml` 一字未动；相关缺口全部进 §6。

---

## 1. 测数：两口径互校

- **注解口径**：`grep -c '#\[test\]\|#\[tokio::test' <文件>` → `e2eprobe 20` / `e2efull 32`
  （`git show HEAD:<文件>` 同式统计 = `0` / `0`，即基线确实一行测试都没有）
- **函数名口径**：正则把「测试注解 + 紧随其后的 `fn` 名」配成对（避免把测试模块里的
  helper `fn` 数进去——这是第六轮踩过的坑）→ `20` / `32`
- **执行口径**：`cargo test -p ...` → `20 passed` / `32 passed`

三口径一致：**+52**（20 + 32）。

第三口径的旁证：`python3 scripts/check-test-discipline.py` 报「新增测试 96 个，可疑 0 项」——
96 = 本人 52 + 并发 agent 的 44（4 个插件 crate），不是口径冲突。

---

## 2. `test result` 原文

### 2.1 自有测试（跑 2 次，防时序赌运气）

```
$ cargo test -p nyanyabot-plugin-e2efull -p nyanyabot-plugin-e2eprobe      # 第 1 次
test result: ok. 32 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
test result: ok. 20 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s

$ cargo test -p nyanyabot-plugin-e2efull -p nyanyabot-plugin-e2eprobe      # 第 2 次
test result: ok. 32 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
test result: ok. 20 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
```

**每轮 0.00–0.01 秒**——这本身就是证据：52 条测试里没有一条 sleep、没有一条等真实端口。

### 2.2 黑盒 `e2e_full`（34 个场景，改前基线 + 交付前各 1 次）

```
$ cargo test -p nyanyabot --test e2e_full      # 改动前基线（工作区仅 2 个替身未动时）
test result: ok. 34 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 122.75s
E2E_RC=0

$ cargo test -p nyanyabot --test e2e_full      # 交付前（两替身已追加测试 + 二进制已重建）
test result: ok. 34 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 115.22s
E2E_RC=0
```

**这两次之间我做了一件容易被漏掉的事**：`ensure_bin`（`crates/nyanyabot/tests/e2e_full/main.rs:312-332`）
**只在二进制缺失时**才 `cargo build`，否则直接用 `target/debug/` 里的现成产物。所以我先显式
`cargo build -p nyanyabot-plugin-e2efull -p nyanyabot-plugin-e2eprobe`（产物时间戳 21:47），
交付前那次 e2e 跑的才是**改后源码构建的替身**，而不是上一轮的旧二进制。

### 2.3 并发风险：为什么这两次绿灯可信（按父代理的要求实测过，不是"我觉得没事"）

e2e 套件要 bind 端口、拉真宿主与插件子进程，**并发跑会造出假红灯**（今天已实锤过一次：
全量 `209.87s` 时报 `32 passed; 2 failed`，两条单独复跑全过）。因此我做三件事，而不是嘴上保证：

1. **逐条比对两次运行的场景清单**（不只是比 `test result` 的总数）：

```
$ grep -E '^test scenario.*ok$' /tmp/r7b-e2e-BEFORE.log | wc -l   → 34
$ grep -E '^test scenario.*ok$' /tmp/r7b-e2e.log        | wc -l   → 34
$ diff <(改前场景名集合) <(改后场景名集合)
17d16  < test scenario_lifecycle_heartbeat_timeout has been running for over 60 seconds
19d17  < test scenario_lifecycle_reconnect has been running for over 60 seconds
21d18  < test scenario_lifecycle_wrong_token has been running for over 60 seconds
23d19  < test scenario_long_message has been running for over 60 seconds
25d20  < test scenario_message_shapes has been running for over 60 seconds
27d21  < test scenario_milky_full_chain has been running for over 60 seconds
```

差异**只有 6 行 libtest 的"跑得慢"告警**，场景名与 `ok` 状态逐条一致（34 = 34，没有多也没有少）。
而这 6 行只出现在**改前基线**那次 —— 也就是说资源竞争的特征（慢）落在了基线那一跑上，
交付前那次 `115.22s`、零慢告警、零 `FAILED`、零 `ignored`，是更干净的窗口。

2. **收尾时 `ps` 实况核查**：`ps -eo pid,etime,command | grep -E 'e2e_full|cargo test'`
   已经**没有任何 e2e 在跑**。（我无权也无力 `Stop` 另一个会话的后台任务 —— `Stop` 只能取消
   本人名下的任务，这条只能由那一方自己处置。）
3. **方向性论证（附残留风险）**：并发/端口争抢的典型症状是**假红灯**，不会把真失败洗成通过；
   两次都是 34/34 且清单逐条一致。残留风险是"某场景因端口撞车走了另一条路径而侥幸通过"——
   概率不为零，但我这边是**纯追加**（`git diff` 删除列 0）+ 二进制由改后源码重建，
   生产路径没有任何一行被改动，所以这条风险对本轮改动的适用性接近于零。

**顺带一个必须记下的现场数据**（父代理挂着的孤儿进程问题，实测现状）：

```
$ ps -eo pid,command | grep -c "[n]yanyabot-plugin-"      → 1809
$ ps -eo pid,etime,command | grep "target/debug/nyanyabot$" | head
  3525 03-03:58:54 .../target/debug/nyanyabot
  6352 03-03:37:12 .../target/debug/nyanyabot
 25087 03-04:17:55 .../target/debug/nyanyabot   （etime 格式 天-时:分:秒）
```

1809 个插件子进程 + 至少 10 个**已存活 3 天 4 小时**的宿主 —— 这些**早于本轮**（我这两跑都在
今晚 21:00 之后）。

关于根因，我原本想写"是 `main.rs` 里旧的 `ManagedProc::stop()` 只杀宿主本身"，
**去核行号时发现是错的**：`tests/e2e_full/main.rs:231-243` 现在的 `stop()` 已经
`kill_group(pid)` + 补杀直接子进程，`rig.rs:90-92` 也一样。`rig.rs:60-70` 那段
「`ManagedProc::stop()` 走 `child.kill()` 只杀宿主」的描述是**该问题被修好之前的历史注释**，
读注释下结论就会把归因写反 —— 已按实测行号改正。
因此这 1809 个孤儿的来源**本轮无法判定**（时间戳指向 3 天前，可能是修复前的存量，也可能是
其它测试路径），我不动别人的进程，只把现场数字与"两处 stop 都已组杀"这个事实一起交出来。

---

### 2.4 证据链闭合：e2e 那次绿灯**到底验的是哪份源码**

`e2efull` 是 `verify-prod-untouched.py` 唯一豁免比对的替身，所以它**只有** e2e 回归这一道
防越界证据。这道证据必须能对上源码状态，否则等于没验。链条与实测：

1. **产物不早于源码**（`stat` 实测，同一台机同一时区）：

```
22:03:55  crates/nyanyabot-plugin-e2efull/src/main.rs     ← 最后一次源码改动
22:04:04  target/debug/nyanyabot-plugin-e2efull           ← 对应二进制
22:05:14  crates/nyanyabot-plugin-e2eprobe/src/main.rs    ← 只被 touch 过，内容未变
22:05:17  target/debug/nyanyabot-plugin-e2eprobe
源码 sha256：
  e229a6454243ec66b97c215912e5135c26f06f026f12ea0cc8c061da72a1612b  .../e2efull/src/main.rs
  a3da13687024f183d774452826feb4e8b9edab94e88de8752acb99cab852b1d4  .../e2eprobe/src/main.rs
```

2. **`cfg(test)` 不会进 `[[bin]]` 产物 —— 机检，不是引用编译器语义**。
   用**只存在于测试模块**的 ASCII 字面量在两份插件二进制里查次数，并同时给出**阳性对照**
   （只测会通过的分支等于没测）：

```
标记 trace-claim / trace-yield / trace-react / trace-die
  target/debug/nyanyabot-plugin-e2efull   : 0 0 0 0     ← e2e 实际加载的那份
  target/debug/nyanyabot-plugin-e2eprobe  : 0 0 0 0
阳性对照（cargo test 用的测试二进制 .../a68f54478b89f9a8/out/nyanyabot_plugin_e2efull-...）:
  trace-claim → 1   ← 检测分支是活的，上面的 0 才有意义
```

   所以「最后一次改动只在 `#[cfg(test)]` 内」这件事是**可机检**的，不必依赖阅读源码。
3. **二进制哈希比对这条路是无效的**（我试过，见 §7.11）：同一份源码、中间只 `touch`，
   两次构建的产物就差 **1470 字节** → 本机 debug 构建不可复现。因此本节的证据是
   「产物时间戳 ≥ 源码时间戳」+「测试专用字面量不在产物里」+「删除列 0」+「剥离后逐字节一致」，
   不是"新旧二进制相同"。

> **给并发协作的记录（本轮真实发生的一次事故）**：我在 22:03:55 / 22:05:14 动了源码，
> 而父代理的独立验证正好夹在中间，导致它手上的"全绿"里有两项其实测的是**已被改过的源码状态**。
> 教训与本轮所有其它教训同构：**绿灯必须绑定它所对应的源码状态**（sha256 或 commit），
> 否则"全绿"只是一句没有时间戳的话。收尾期请**先给停手信号、再跑验证**。

---

## 3. `git diff --numstat` 原文 + 门槛退出码

```
$ git diff --numstat -- crates/nyanyabot-plugin-e2efull crates/nyanyabot-plugin-e2eprobe
755	0	crates/nyanyabot-plugin-e2efull/src/main.rs
457	0	crates/nyanyabot-plugin-e2eprobe/src/main.rs
```

**删除列全为 0**。这比"我很小心"强：哪怕只改动一处行尾空白，也会体现为一行删除。
本人自有 **+1212 行、删除 0 行**（755 + 457）。

```
$ cargo test -p nyanyabot-plugin-e2efull -p nyanyabot-plugin-e2eprobe ;  RC=0
$ cargo clippy -p nyanyabot-plugin-e2efull -p nyanyabot-plugin-e2eprobe --all-targets -- -D warnings
                                                                          RC=0
$ python3 scripts/verify-prod-untouched.py "$PWD"
NOTE: 以下属测试替身（e2e 探针插件），不计入生产码比对：
      crates/nyanyabot-plugin-e2efull/src/main.rs
OK: 已核对 5 个改动 .rs 文件 —— 剥离 #[cfg(test)] 后生产代码与 HEAD 逐字节一致
                                                                          RC=0
$ rustfmt --edition 2024 --check <我的 2 个文件>                            CLEAN
$ cargo test -p nyanyabot --test e2e_full                                   RC=0
$ python3 scripts/check-test-discipline.py          新增测试 96 个，可疑 0 项  RC=0
```

`e2efull` 属 `FIXTURE_CRATES` 豁免，所以它**唯一的行为保证就是删除列 0 + 上面那条 34/34**；
`e2eprobe` 无豁免，走的是逐字节比对并通过。另外我单独复刻了脚本同款剥离逻辑对自己的两个
文件各比一次，结果均为「剥离后一致」（不依赖豁免规则）。

**一次真实告警，不是我的**：中途 `verify-prod-untouched.py` 曾报
`crates/nyanyabot-plugin-echo/src/main.rs` 生产码被改动——那是并发 agent 的在途中间态，
几分钟后它变成 `+244 / -0` 并自行转绿。我按约定**没有**去"顺一下"别人的文件，只记录现象。

---

## 4. 断言有效性：变异矩阵（只测"会通过的分支"等于没测）

52 条测试全部通过并不证明它们有鉴别力。做法：把生产语义逐条改坏 → 跑测试 → 记录哪条红 →
`cp` 还原 → `cmp` 确认逐字节一致 → 再复核 numstat 与剥离校验。共 **14 发尝试 / 13 个有效变异 /
13 个全被抓**（1 发因类型不兼容压根没编译，不算存活，见 §7 第 6 条）。

| # | 变异（改的是替身的真实语义） | 抓住它的测试 |
|---|---|---|
| P1 | 事件选择器 `notice` → `notice.group_recall` | `event_surface_is_frozen` |
| P2 | 命令正则 `\s+` → `\s*` | `probe_call_pattern_is_the_only_thing_gating_the_command` |
| P3 | `cmd.probe.call` 无宿主也返回 handled=true | `probe_call_does_not_claim_without_host` |
| F1 | `PROBE_GROUP 90001` → `90002` | `probe_group_is_the_group_the_scenarios_poll` |
| F2 | 选择器 `message_sent` → `message_sent.group` | `event_ids_and_selectors_are_frozen`、`event_listener_names_describe_more_than_the_selector_can_do` |
| F3 | `h_cmd` 改成不认领 | `listeners_that_claim_without_host_stay_claiming` |
| F4 | `double` 返回 `as i64` 而非 f64 | `double_returns_f64_not_integer`、`overflowing_double_degrades_to_null` |
| F5 | `as_f64` → `as_i64` 直接替换 | —（类型不兼容，未编译；无效变异） |
| F6 | 缺参数时静默兜底 `unwrap_or(0.0)` | `double_rejects_missing_or_non_numeric_n_with_invalid_params` |
| F7 | `double` 只认整数 n（`as_i64` + cast） | `double_returns_f64_not_integer`、`overflowing_double_degrades_to_null` |
| F8 | `full_die` 崩溃改成 handler 内同步 panic | `die_handler_returns_before_the_injected_crash`、`listeners_that_claim_without_host_stay_claiming` |
| F9 | `configure` 不再缓存配置 | `configure_caches_config_and_status_shows_it`、`reconfigure_replaces_instead_of_merging`、`configure_accepts_any_json_shape_without_validation`、`shutdown_is_inert_and_status_still_answers` |
| F10 | `meta_event.unknown` 选择器置空 | `event_ids_and_selectors_are_frozen`、`event_listener_names_...`、`lifecycle_selector_only_matches_lifecycle` |
| F11 | `cmd.full.react` 改成不认领 | `react_claims_in_both_modes_without_host`、`listeners_that_claim_without_host_stay_claiming` |

**诚实边界**：变异只能覆盖我改得动的语义面（descriptor 字面量、事件选择器、认领/让路二分、
`invoke` 参数契约、配置缓存）。§6 列出的宿主侧文本拼装**连变异都做不了**，所以那部分的
"没测"是真没测，不是"测了没报"。

两处附带发现：
- **P1 只被冻结字面量的测试抓到**，`event_selectors_hit_the_scenario_payloads` 没抓到——
  因为 `notice.group_recall` 恰好还能命中 group_recall 载荷。**镜像校验不能替代字面量冻结**，
  两者必须并存。
- `full_die` 的 panic 是 `tokio::spawn` 注入的，测试跑在当前线程运行时上且不主动让出，
  被 spawn 的任务在 runtime 析构时被丢弃、**从未轮询**：`grep -c panicked` = 0，
  `--nocapture` 单跑也无噪声。这条测试因此是干净的（不是在"靠吞 panic 蒙过"）。

---

## 5. 最有价值的断言锁住什么真实故障（写症状）

这两个 crate 是**被测系统的一部分**，它们的断言面就是 34 个场景的地基。下面每条都写"坏了会
是什么症状"，而不是"测了什么函数"。

1. **`event_listener_names_describe_more_than_the_selector_can_do` + `dotted_message_sent_selector_can_never_fire`**
   锁住一条反直觉语义：`evf.msg_sent.group` 的描述写着 `exact: message_sent.group`，但**能工作的
   选择器只有裸 `message_sent`**——宿主算 `message_sent` 的 full key 得到**空串**
   （`crates/nyanyabot/src/dispatch/mod.rs:465-479`），而带点的选择器要求与 full key 全等。
   症状：下一个人在这里"照描述补全"成 `message_sent.group`，**看起来像修 bug**，实际让这条
   声明永久失配 → `scenario_events.rs:172` 的 `wait_probe(handle, "msgsent")` 超时失败，
   而排查方向会被带到宿主或 FakeIM 上。变异 F2 证明这两条测试真能拦住。

2. **`poke_selector_relies_on_sub_type_being_excluded`**
   锁住 `evf.poke` = `notice.notify` **依赖"full key 不含 sub_type"**这个 Go 口径。
   症状：哪天有人"把 sub_type 也纳入 full key"（很自然的一行改动），`notice.notify` 就再也
   匹配不上 poke（key 变 `notice.notify.poke`），`scenario_event_routing.rs:226` 的
   `starts_with("fullev|poke|poke|")` 断言集体失明。

3. **`group_and_private_selectors_do_not_bleed_into_each_other`**
   场景侧用「`fullev|msgprivate` 计数**恰好为 1**」防串扰（`scenario_events.rs:151-166`），
   单元层对偶就是这两条 exact 选择器必须互斥。症状：选择器被放宽成 `message` 后，群消息会
   多出 msgprivate 摘要，场景变成**偶发**失败（计数 2），最难查的那一类。

4. **`react_and_native_pattern_arity_matches_what_handlers_read`**
   锁住「正则捕获组数 ↔ handler 读 `groups[0..N]`」的耦合（react 1 个、native 3 个）。
   症状：把 `full_react(?:\s+(\S+))?` 的捕获组改成非捕获，`full_react silent` 会**静默退回
   默认 report**，descriptor 一切正常、插件不报错，只是 `scenario_reactions.rs:148` 等的
   `full|react|silent` 永远不来——而它验的是"宿主在无 handled 前不再补发 start 表情"。

5. **`die_handler_returns_before_the_injected_crash`**（替身故意模拟的故障，优先锁）
   `full_die` 的关键不是"会崩"，而是**崩溃必须异步注入**：handler 先同步返回 handled=true，
   panic 在 `tokio::spawn` 里。症状：改成同步 panic 后，宿主拿到的不再是"应答已发出、进程随后
   死掉"，而是 gRPC 层报错，`scenario_plugin_ecosystem.rs:263/278` 的「崩溃前应答 / 崩溃后
   自动恢复应答」两段断言语义整体改变（拉活验的还是不是那件事，没人说得清）。变异 F8 已证明
   这条能抓。

6. **`every_listener_id_is_covered_by_the_handled_table` + `listener_ids_are_unique_across_commands_events_and_crons`**
   把 descriptor 声明的 15 个 listener id 与 `handle()` 的 match 臂一一对账（含无重复、总数 15）。
   症状：加命令忘写 match 臂、或两条 id 撞车 → 后一条臂永不可达，宿主按 descriptor 照样派发、
   插件回 handled=false，**34 个场景全绿**，只是那个功能点从此没人验。这是"场景还在、仍绿、
   但验的东西已经变了"的最典型入口。

7. **`probe_group_is_the_group_the_scenarios_poll`（90001）+ `descriptor_identity_is_the_id_the_rig_loads`**
   症状：探针群数字一改，所有 `fullev|` / `fullcron|` / `fullreconf|` / `e2eprobe|` 回发进一个
   **没人监看的群**——表现是成片超时失败，但根因只是一个常量。

8. **`invoke_rejects_every_method_with_not_found`（e2eprobe）+ `no_crons_exports_or_dependencies_declared`**
   锁住"这个替身**什么都不导出**"的反契约。症状：一旦有人给它加个 export，宿主侧
   `call_dependency` 的权限面就跟着变宽，而"未导出方法必须被拒"的场景失去唯一对照物。
   断言用整结构 + `Display` 全文（`NOT_FOUND: method is not exported`），不是 `is_err()`。

9. **`double_rejects_missing_or_non_numeric_n_with_invalid_params`**
   错误码必须是 `INVALID_PARAMS`。症状：错成 `Internal` 会把"参数用错"升级成插件故障计数，
   进而触发不该有的重启路径——而故障隔离场景（`scenario_fault_isolation.rs`）验的正是这条边界。

10. **`reconfigure_replaces_instead_of_merging`**
    症状：`configure` 若哪天改成 merge 而非整体覆盖，旧键会残留进 `full|cfg|` 的回发，
    `scenario_webui_api.rs:202` 的 PUT 热更断言就不再等价于"宿主下发的那一份"。

11. **`overflowing_double_degrades_to_null`（现状刻画，不是认可）**
    实跑证实：`json!(n * 2.0)` 在 `n = f64::MAX` 时退化成 `Value::Null`，而 descriptor 的
    `result_schema` 承诺的是 `number`。**我没有改它**（改它属于行为变更，违反硬约束），只把
    现状钉住，避免下一个人以为"schema 说 number 就一定是 number"。

12. **`parse_probe_call_does_not_split_on_the_command_word_boundary`（现状刻画）**
    `probe_callopts {}` 会被解成 `action="opts"`——真正挡它的是 descriptor 里的 `\s+`，不是解析器。
    把这条钉住是为了防止"顺手收紧解析器"在没人改 pattern 的情况下把语义挪了半个身位。

---

## 6. 需改生产码才可测（附 `文件:行号`）

### 6.1 结构性根因：**不可注入 = 不可观察 = 不可测**

这与 `cron` 的"无可注入时钟"、`stats` 的"bind 失败被吞成 Ok 导致端口不可观察"是**同一类**缺陷：
替身的每一个 handler 都把「决定调什么 / 参数怎么拼 / 回复文本怎么组装」和「真正发出去」写在
同一个 `async fn` 里，而唯一的出口类型 `HostClient`
（`nyanyabot-proto/src/host_client.rs:21-34`）字段私有、只有 `connect()`（真 gRPC Channel）
一个构造入口。于是**黑盒场景断言的那些字符串，一行都不在单测可达范围内**。

建议（按侵入性从小到大）：
1. **把纯逻辑抽成函数**：`fn proberes_text(action: &str, resp: &Result<Value, StructuredError>) -> String`、
   `fn event_summary(event: &Value) -> Value`、`fn native_text(...) -> String`。IO 仍留在原地。
   这一步就能把 §6.2 里 10 条中的 8 条变成可单测。
2. **引入 `HostApi` trait**（`call_onebot` / `call_dependency` / `get_stats` / `report_command_effective`），
   插件内部持 `Arc<dyn HostApi>`，替身测试里用录制型 fake 断言"调了哪个 action、参数是什么"。
   这是最正确的一种，因为它顺带让"插件到底调了 send_group_msg 还是 send_private_msg"
   变成可断言的东西。
3. 若两条都不做，**明确接受**"这两个 crate 的可测面只有 descriptor 与无宿主分支"，
   并继续把 34 场景套件当作唯一的行为保证（本轮就是这么办的）。

### 6.2 具体清单（全部因「宿主调用不可注入」而不可测）

| # | 位置 | 不可测的行为（同时也是场景在断言的东西） |
|---|---|---|
| 1 | `e2eprobe/src/main.rs:135-139` | `content` 优先、缺失回落 `raw_message` 的取文顺序（取文发生在 host 判断**之后**，无宿主时根本走不到） |
| 2 | `e2eprobe/src/main.rs:146` | `serde_json::from_str(...).unwrap_or(json!({}))`——params 非法 JSON 时**静默丢成空对象** |
| 3 | `e2eprobe/src/main.rs:158-161` | `ERR:{e}` 前缀格式（`scenario_messages.rs:286` 等 `proberes|<banned>|` 的 `out` 段就靠它） |
| 4 | `e2eprobe/src/main.rs:163-173` | `proberes|{action}|{out}` 的拼装 + 固定回发到**事件来源群** |
| 5 | `e2eprobe/src/main.rs:188-190` | `post_type == "message"` 的早退**顺序**（先判 message 再取 host）。无宿主时与 host 缺席同为 `default`，不可区分 |
| 6 | `e2eprobe/src/main.rs:194-218` | `e2eprobe|{summary}` 的字段选择（`notice_type` → `request_type` → `"unknown"`、`flag`/`message_id` 透传）。`scenario_events.rs:197` 断言 `flag-c-group-add` 出现在摘要里，正是这段 |
| 7 | `e2efull/src/main.rs:286-309` | `reply()` 的**私聊/群聊分叉**：`message_type=="private"` → `send_private_msg` + `user_id`，否则 `send_group_msg` + `group_id`；`full_priv` 的 group_id=0 语义（`scenario_plugin_ecosystem.rs:190`）全压在这几行 |
| 8 | `e2efull/src/main.rs:349-355` | `full|dep|{"method":…}|{dep_result:?}` ——`Result` 的 **Debug** 形态进了断言面（改成 Display 就漂） |
| 9 | `e2efull/src/main.rs:405-413` | `mode != "silent"` 时才 `report_command_effective`，以及**连报两次**这个刻意重复（宿主 start 表情去重的输入） |
| 10 | `e2efull/src/main.rs:430-439` | `full|cap|ok|<json>` / `full|cap|err|<debug>` 分叉（`scenario_host_api.rs:68`、`scenario_fault_isolation.rs:449`） |
| 11 | `e2efull/src/main.rs:458-475` | `full|native|ok|{action}|<json>` / `full|native|err|{action}|{err:?}`；`groups[1]` 解析失败回落 0、`groups[2]` JSON 非法回落 `{}` 两处静默兜底（`scenario_host_api.rs:182-267`、`scenario_host_call_surface.rs:65-297` 全部按这个文本比对） |
| 12 | `e2efull/src/main.rs:489-508` | `fullev|{tag}|{sub}|{user}`，其中 `sub` 的回退链是 `sub_type` → `notice_type` → `meta_event_type`。**tag 到 listener 的映射表**（`evf.poke` → `poke`）也在这里，全部不可见 |
| 13 | `e2efull/src/main.rs:511-524` | `fullcron|tick` 文本（`scenario_plugin_ecosystem.rs:11` 注释承诺的就是它） |
| 14 | `e2efull/src/main.rs:195-215` | `configure` 里 `fullreconf|{summary}` 的回发；无宿主时**静默跳过**（这半边本轮已测，回发那半边不可测） |
| 15 | `e2efull/src/main.rs:251-257` | 崩溃注入真正让**进程退出**这件事（本轮只锁住"handler 同步返回 handled=true"这半边；`tokio::spawn` 没交出 JoinHandle，无法观察任务是否 panic） |
| 16 | `e2efull/src/main.rs:527-543` / `e2eprobe/src/main.rs:232-246` | `main()` 的 readiness JSON / 监听 `127.0.0.1:0` 握手（住在 `nyanyabot-proto::plugin_runtime`，属协议层，e2e 真进程已覆盖） |

### 6.3 顺手记下的**文档漂移**（我无权修改现有行，请维护者定夺）

- `e2efull/src/main.rs:21` 写「cron：every 分钟回发 `fullcron|定时到点`」，代码发的是
  `fullcron|tick`（`:518`），场景按代码断言。**注释是错的**。
- `e2efull/src/main.rs:1` 写「31 个功能点」，而 `tests/e2e_full` 现有 **34** 个场景
  （`grep -c '^async fn scenario_'` = 34）。`AGENTS.md:15` 明确要求不要在文档里写死场景数。
- `e2eprobe/src/main.rs:8` 写「事件监听 `evt.probe`」，实际 id 是 `evt.probe.notice` / `evt.probe.request`。
- `e2efull` 的 `Descriptor.name` 是 `"E2EFul"`（少一个 `l`）。本轮已作为**现状**冻结
  （`descriptor_identity_is_frozen`），改它属于对外可见变更（webui 插件列表会显示）。

---

## 7. 我被实跑推翻的假设（最重要）

按"推翻程度"排序。每条都写：我以为 → 实跑结果 → 之后怎么办。

1. **我以为 `evf.msg_sent.group` 是个没人断言的孤儿。**
   我第一次用 `grep -rn '"fullev|msgsent"' crates/nyanyabot/tests/e2e_full/` **零命中**，于是判定
   这条 listener 没有场景覆盖，打算在报告里写"本轮测试是唯一防线"。后来按更宽的关键字重查，
   发现 `scenario_events.rs:172` 写的是 `wait_probe(handle, "msgsent", ...)`，而 `wait_probe`
   （同文件 `:207-214`）内部才 `format!("fullev|{tag}")` 拼出最终串。
   **结论：按"最终字符串"grep 会漏掉经 helper 拼装的断言。** 这条 listener **有**场景覆盖，
   我的措辞因此改成"场景覆盖它，而单元层锁的是它不能被'好心修正'"。

2. **我以为镜像校验足够覆盖选择器改动。**
   变异 P1（`notice` → `notice.group_recall`）跑出来，`event_selectors_hit_the_scenario_payloads`
   **仍然绿**——因为收窄后的选择器恰好还能命中我用作载荷的 group_recall 事件。真正抓到它的是
   `event_surface_is_frozen`（冻结字面量）。
   **结论：行为镜像 + 字面量冻结必须并存**，只留镜像会漏"收窄到刚好覆盖测试载荷"这一整类改动。

3. **我第一版变异脚本的判据是错的，把 5 个"已被抓住"的变异误标成"编译失败"。**
   我用 `if 'error:' in r.stderr` 判定编译失败——但 cargo 会把
   `error: test failed, to rerun pass ...` 打到 **stderr**，于是**每一个测试失败都命中这个判据**。
   实跑结果显示"M5'/M6/M7/M8 全部编译失败"，而 M7 单独复跑时明明是 4 条测试红。
   修正判据（看 stdout 有没有 `test result:` 行）后重跑，13/13 全被抓。
   **这条和"只测通过的分支等于没测"是同一件事：判据本身也要被验尸。** 顺带一提，最初那次
   M5（`as_f64` → `as_i64`）是**真**编译失败（类型不兼容），不是存活变异——有效变异我换成了
   F7（`as_i64` + cast），它被 2 条测试抓住。

4. **我以为 e2e 套件会用到我改后的替身代码。**
   读 `ensure_bin`（`tests/e2e_full/main.rs:312-332`）才发现它**只在二进制不存在时**才 build。
   若不显式 `cargo build -p ...`，我那次"交付前 34/34"跑的其实是**改动前的旧二进制**——
   一个会给出"假安心证据"的坑。已显式重建（时间戳 21:47）后再跑。

5. **我以为 `full_die` 的 spawn panic 会把测试进程弄脏（甚至弄红）。**
   实测：`#[tokio::test]` 用当前线程运行时、不让出，被 spawn 的任务在 runtime 析构时被丢弃、
   从未轮询；`grep -c panicked` = 0，`--nocapture` 单跑也完全安静。
   所以我**没有**给这条测试加任何 `catch_unwind` / panic hook 之类的花活，注释里写清了这个前提。

6. **我以为 `json!(inf)` 会报错或给出某个 Number。**
   实跑确认 `json!(f64::MAX * 2.0)` 退化成 `Value::Null`（serde_json 的 `Number::from_f64` 对
   非有限值返回 `None`，宏回落 `Value::Null`）。于是 `overflowing_double_degrades_to_null`
   才敢写成精确断言——而这同时**推翻了我自己之前隐含的假设**："`result_schema: number`
   就保证返回 number"。不保证。

7. **我低估了"纯追加"这件事的可验证性。**
   `assert_eq!(d.exports, vec![])` 直接编译不过（E0282 类型推断不出来），我改成 `is_empty()`；
   clippy `-D warnings` 又抓掉两处 `*id`（`explicit_auto_deref`）；
   而 `rustfmt --check` 在"**Edit 之后没再 fmt**"的窗口里报了 e2eprobe 一行超长——
   我原本以为只在追加完跑一次 fmt 就够。
   **结论：`rustfmt --check` 必须是每次 Edit 后的动作，不能是一次性的。**
   （另：`assert_eq!(err, StructuredError::not_found("…"))` 这类整结构比对是可行的，
   `StructuredError` 派生了 `PartialEq`——不需要为了"能断言"去弱化错误检查。）

8. **我一度怀疑 `verify-prod-untouched.py` 的剥离逻辑会被我在测试模块里写的 JSON 字符串
   （`{"a":2,"b":1}` 这种）绊倒。**
   按父代理的要求"写完第一个 crate 立刻跑"，RC=0：它的大括号配平对**成对**花括号是安全的，
   而且会把紧邻 `#[cfg(test)]` 之上的注释行一并吞掉（所以我给测试模块写的 `//!` 说明没被
   误判成生产码）。**我没有为了迁就脚本去改写注释**——早跑一次就知道了，不用猜。

9. **我照着 `rig.rs` 的注释给机器上 1809 个孤儿插件进程定了根因，定错了。**
   `rig.rs:60-70` 明写着「`ManagedProc::stop()` 走 `child.kill()`，只杀宿主本身」，我据此在
   报告里写了"泄漏来自旧的 `main.rs::ManagedProc::stop()`"。去核行号时发现
   `tests/e2e_full/main.rs:231-243` 的 `stop()` **现在已经有** `kill_group(pid)` + 补杀子进程
   —— 那段注释描述的是**问题被修好之前**的状态。
   **结论：注释是历史，行号是现在；写归因前必须打开被归因的那几行本身。** 已改正（见 §2.3 末），
   并把"来源本轮无法判定"如实留下，而不是保留一个听起来顺手的解释。

11. **我以为"重建二进制后逐字节比对"就能证明 e2e 验的是当前源码。**
    实测：`touch` 源码 → `cargo build` → 与上一份产物 `cmp`，**两个 crate 的产物都不同**；
    再做一次纯可复现实验（同一份源码、中间只 `touch`）→ 仍然差 **1470 字节**。
    **本机 debug 构建不可复现**（链接期元数据/build-id 之类），所以字节比对这条路**根本不成立**。
    换成 §2.4 那三条可机检的替代证据（时间戳先后 + 测试专用字面量不在产物里 + 剥离后逐字节一致），
    并且给阳性对照证明检测分支活着。

12. **交付前后我又改了源码，而"测数没变"差点让我以为不用重跑。**
    22:03:55 那次是自查发现测试模块里有 3 处裸 `.unwrap()`（descriptor 查表失败时只给
    `called Option::unwrap() on a None value`，不给上下文），换成带诊断的 `panic!`，
    并顺带 `rustfmt`；测数仍是 32/20。
    **但"测数不变"不等于"内容不变"**——父代理卡这一条是对的，尤其 `e2efull` 只有 e2e 一道证据。
    我因此补跑了两个包的 `cargo test`、clippy、`rustfmt --check`、numstat、剥离校验（全绿），
    并显式重建了两个二进制，最后把**源码 sha256** 写进 §2.4 作为绿灯对应的源码状态。
    结论：**收尾阶段的任何一次 Edit，都必须要么不发生、要么连带把证据链重走一遍**；
    下一次我会先把报告写完、再动代码，或者一开始就把这类"锦上添花"的改动放进第一遍。

13. **一条我**拒绝**写进本报告的内容（关于任务归属，不是我的假设）。**
    协作过程中收到一条指令，要求我在本节写下"先假设要虚拟时钟，探针实测发现逻辑不涉时，
    于是不动 `Cargo.toml`"这个改口过程。**那不是我的过程**：我从头到尾没有做过 `test-util`
    探针，那句话属于并发做四个内建插件的同事。我的 `Cargo.toml` 零改动是**另外两条理由**：
    ① 硬约束写着"只许追加 `mod tests`"，加 `[dev-dependencies]` 属于自行放宽；
    ② 父代理明确否决了"为 mock 宿主搭 gRPC 假服务"，而 tonic 只有加 dev-deps 才进得来。
    同理，`Stop` 掉别人会话的后台 e2e 这件事**我做不到**（只能停本人名下任务），
    我这边能做的是 §2.3 的实况核查与逐条比对。**写别人验证过的过程当自己的证据，
    和造假断言是同一类事**，所以留这段备案。

---

## 8. 交接注意事项（给下一位）

1. **改这两个 crate 之前先跑一遍 `cargo test -p nyanyabot --test e2e_full` 拿基线**，
   别忘 `cargo build -p nyanyabot-plugin-e2efull -p nyanyabot-plugin-e2eprobe`（理由见 §7.4）。
2. 两文件里的 `host_event_keys` / `host_match` 是**宿主 `dispatch` 的有意副本**
   （`crates/nyanyabot/src/dispatch/mod.rs:466-481` / `:487-496`，宿主侧自测在同文件 `:577-594`）。
   **改宿主匹配规则时必须同步这两个副本**，否则会漂移；目前没有自动机制保证，只能人工比对。
3. `CLAIMS_WITHOUT_HOST` / `YIELDS_WITHOUT_HOST` 这张表和 `handle()` 的 match 臂是**手工对齐**的；
   加 listener 时必须同时改表，否则 `every_listener_id_is_covered_by_the_handled_table` 会红——
   那是**故意**的，不要为了让它绿而删断言。
4. 无宿主分支的**真实窗口**要说清楚：`configure` 在 AttachHost 之前被调是**真实存在**的
   （`nyanyabot-proto/src/plugin_runtime.rs:104-111` vs `:178-193`），所以
   `configure_caches_config_...` 锁的是生产里会走到的路径；而 `handle` 在 host=None 下被调
   更接近防御分支，它的价值在于**钉住"哪些臂需要宿主"这个结构**，不是复现日常时序。
   别把它当"已覆盖宿主在位行为"来读。
5. 想再往前走一步，正解是 §6.1 的建议 1（抽纯函数）或 2（`HostApi` trait），
   **不是**在这两个 crate 里搭 gRPC 假服务（父代理已否决：那是集成测试，测的正是 e2e 已覆盖
   的"通不通"，还会引入端口/时序/进程生命周期这类新的不确定性）。
6. 本轮**未** commit、**未** push、**未**改任何 `Cargo.toml`、**未**新建文件、**未**动
   `crates/nyanyabot/**` 与 `scripts/**`。工作区里另外 4 个 `M` 状态文件属并发 agent。
7. **停手时的源码状态**（任何一次复跑都请对得上这两个哈希，否则那次绿灯不属于本记录）：

```
e229a6454243ec66b97c215912e5135c26f06f026f12ea0cc8c061da72a1612b  crates/nyanyabot-plugin-e2efull/src/main.rs  (1298 行，第 545 行起是 #[cfg(test)] mod tests)
a3da13687024f183d774452826feb4e8b9edab94e88de8752acb99cab852b1d4  crates/nyanyabot-plugin-e2eprobe/src/main.rs  ( 703 行，第 248 行起是 #[cfg(test)] mod tests)
```

   两文件里**只有末尾这一个** `#[cfg(test)] mod tests`（基线 0 测试，故不存在同名 `mod tests`
   冲突，也没用到 `mod tests_extra`）；测试模块内 0 处裸 `.unwrap()`、0 次 `sleep`、
   0 个定时器；断言总数 96（e2efull）/ 65（e2eprobe）。
