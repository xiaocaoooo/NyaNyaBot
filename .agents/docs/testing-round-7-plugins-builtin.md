# 宿主补测第七轮（四个内置插件 crate）

工作目录：`NyaNyaBot-wt`（worktree，分支 `review-fixes`）
范围：**仅**下列 4 个文件末尾追加 `#[cfg(test)] mod tests { … }`，零生产码改动。

| # | 文件 | 行数 | 基线测数 | 现在 | 新增 | diff（增/删） |
|---|---|---|---|---|---|---|
| 1 | `crates/nyanyabot-plugin-echo/src/main.rs` | 291 | 1 | **12** | **+11** | 244 / 0 |
| 2 | `crates/nyanyabot-plugin-cron/src/main.rs` | 208 | 1 | **13** | **+12** | 230 / 0 |
| 3 | `crates/nyanyabot-plugin-configdump/src/main.rs` | 211 | 1 | **17** | **+16** | 303 / 0 |
| 4 | `crates/nyanyabot-plugin-builtin-status/src/main.rs` | 159 | 1 | **6** | **+5** | 87 / 0 |
| | 合计 | 869 | **4** | **48** | **+44** | **864 / 0** |

未 commit / 未 push；**未改任何 `Cargo.toml`**（`git diff --name-only -- "*Cargo.toml"` 为空）；
未新建 `.rs`；未跑仓库级 `cargo fmt`；未触碰 `crates/nyanyabot/src/**`、
`tests/e2e_full/**`、`nyanyabot-plugin-e2efull`、`nyanyabot-plugin-e2eprobe`、`crates/xtask`、`scripts/*.py`。

### 0.1 落点方式

四个文件原本都只有 `mod descriptor_snapshot_tests`（**不是** `mod tests`），
所以 `mod tests` 这个名字在四处都是空闲的，按派单默认写法直接用 `mod tests`，
不需要上一轮的 `tests_extra`。模块起始行：`echo:294` / `cron:211` / `configdump:214` / `bs:162`。

好处同上一轮：diff 是**纯追加**（删除列 0），基线那条快照测试一字未动，
且 `grep -c "^mod tests {"` 成为第四个独立计数口径（见 §1）。

### 0.2 本轮刻意没做的事（比做了什么更能说明判断）

1. **没有重断 descriptor 里的任何字面量**（`plugin_id` / `pattern` / 命令名 / 版本号）。
   基线的 `descriptor_matches_snapshot` 已经把**整个 descriptor 逐字节**钉在
   `snapshots/descriptor.json` 上，重断只是刷计数。本轮只补快照**覆盖不到**的东西：
   配置解析、分派语义、状态可变性、以及跨表示的一致性（descriptor 声明的默认值 vs 解析器实际产出的默认值）。
2. **没有写「测第三方库行为」的充数测试**。`chrono::Local::now().format("%A")` 产出英文星期名、
   `serde_json` 的键序等，都是库的性质，对生产代码那一行不构成任何约束。
   （这条上一轮 §6-C 已经明确拒绝过一次，本轮同样拒绝。）
3. **删掉了两条写完发现没有牙的测试**。最典型的一条是「`descriptor()` 每次返回新值而非共享状态」：
   trait 签名返回 owned `Descriptor`，任何合法实现都无法让它变红 —— 它是 `assert_eq!` 形状的**空断言**，
   比 `is_ok()` 更隐蔽，因为扫描器不会报它。
4. **没有给 `configdump` 的 `State::default()` 写特征化测试**：`State::default()` 在生产路径上
   一次都没用到（`main.rs:185` 是手工 `State { raw_config: json!({"prefix":"CFG: "}), prefix: "CFG: " }`），
   断它的值等于断一个生产不存在的状态。相关的设计隐患归入 §7-G。

---

## 1. 测数：四口径互校

| 口径 | echo | cron | configdump | builtin-status | 合计 |
|---|---|---|---|---|---|
| ① 执行（`cargo test` 的 `test result`） | 12 | 13 | 17 | 6 | **48** |
| ② 注解（`grep -c '#\[test\]\|#\[tokio::test'`，同式对 HEAD） | 1→12 | 1→13 | 1→17 | 1→6 | 4→48 |
| ③ 函数名（「注解 + 紧随其后的 `fn`」配对，与 HEAD 同名集合取差） | +11 | +12 | +16 | +5 | **+44** |
| ④ 模块名（`grep -c "^mod tests {"`，本轮新增容器数） | 1 | 1 | 1 | 1 | 4 |

①=②③④ 换算一致：`4 (基线) + 44 (新增) = 48`。
口径③沿用了上一轮的教训——**函数名必须与「是否挂测试注解」绑定**，否则统计的是"新增函数"；
本轮我的 4 个模块里另有 8 个无注解辅助 `fn`（`plugin` / `configured` / `snapshot` / `matched` /
`plugin_with_prefix` / `advertised_pattern` / `stored_group`），若按裸 `fn` 差集会虚报到 52。

### 1.1 `scripts/check-test-discipline.py` 的归属澄清（重要）

整树扫描报 **「新增测试 96 个，可疑 0 项，RC=0」**（扫描器已由 `960ea07` 修正正向 `is_empty` 误报后复跑）。

**96 不全是我的**，工作树此刻有 3 个 agent 在并发写：

| 归属 | 新增测试 | 证据 |
|---|---|---|
| 本轮（我） | **44** | 口径③，只扫我名下 4 个文件 |
| `nyanyabot-plugin-e2eprobe` | 20 | `0 → 20`（口径②同式） |
| `nyanyabot-plugin-e2efull` | 32 | 在我 21:38 与 21:42 两次 `git diff --numstat` **之间才出现**（+755 行） |
| 合计 | 96 | 44 + 20 + 32 = 96，与脚本一致 |

`44 + 20 = 64 ≠ 96` 这个对不上是**我发现并发 agent 正在写盘**的线索，不是我的口径错误。
另：修扫描器之前它报的那 1 项可疑（`no_crons_exports_or_dependencies_declared`）**不属本轮**，
我用复刻脚本逻辑只扫自己 4 个文件独立核过：**新增 44、可疑 0**。

---

## 2. `test result` 原文（跑 2 次）

```
$ cargo test -p nyanyabot-plugin-echo -p nyanyabot-plugin-cron \
      -p nyanyabot-plugin-configdump -p nyanyabot-plugin-builtin-status      # 第 1 次，RC=0
nyanyabot_plugin_builtin_status  test result: ok. 6 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.05s
nyanyabot_plugin_configdump      test result: ok. 17 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
nyanyabot_plugin_cron            test result: ok. 13 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.04s
nyanyabot_plugin_echo            test result: ok. 12 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.10s

$ 同上                                                                        # 第 2 次，RC=0
nyanyabot_plugin_builtin_status  test result: ok. 6 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
nyanyabot_plugin_configdump      test result: ok. 17 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
nyanyabot_plugin_cron            test result: ok. 13 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
nyanyabot_plugin_echo            test result: ok. 12 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
```

（`Running unittests` 行按 crate 名做了配对，顺序是 cargo 的输出顺序，不是字母序。）
两轮耗时 0.00–0.10 秒，与"这四个 crate 无任何定时器、无 I/O、无子进程"一致。

---

## 3. `git diff --numstat` 原文

```
$ git diff --numstat -- crates/nyanyabot-plugin-echo crates/nyanyabot-plugin-cron \
      crates/nyanyabot-plugin-configdump crates/nyanyabot-plugin-builtin-status
87	0	crates/nyanyabot-plugin-builtin-status/src/main.rs
303	0	crates/nyanyabot-plugin-configdump/src/main.rs
230	0	crates/nyanyabot-plugin-cron/src/main.rs
244	0	crates/nyanyabot-plugin-echo/src/main.rs
```

**删除列合计 0，新增列合计 864，文件数 4**（口径取自上面这份**字面路径**的输出；
这个数字在收尾时被记错过两次，见 §8.8 与 §8.9 —— 第二次差点让「删除列 0」以一次
**什么都没测**的空输出通过，所以这里把取样写法也一并写明）。

```
$ git diff --name-only -- "*Cargo.toml"      # 空输出：一个 manifest 都没改
$ git ls-files --others --exclude-standard -- "*.rs" | wc -l
0                                            # 零新建文件
```

---

## 4. 门槛命令的实际退出码

一律 `cmd > /tmp/x.log 2>&1; echo $?` 取样，未接到管道后。

| 命令 | 退出码 | 备注 |
|---|---|---|
| `cargo test -p <四 crate>`（第 1 次） | **0** | 48 passed |
| `cargo test -p <四 crate>`（第 2 次） | **0** | 48 passed |
| `cargo clippy -p <四 crate> --all-targets -- -D warnings` | **0** | 日志共 4 行，`^(error\|warning)` 命中 **0** |
| `python3 scripts/verify-prod-untouched.py "$PWD"` | **0** | 原文见下 |
| `git diff --numstat -- <四 crate>` | **0** | 删除列全 0 |
| `rustfmt --edition 2024 --check <我 4 文件>` | **0 / 0 / 0 / 0** | 格式化后复验，见 §4.2 |
| `python3 scripts/check-test-discipline.py HEAD` | **0** | 整树 96 新增 / 可疑 0；我名下 44 / 0 |
| `python3 scripts/check-orphan-rs.py crates/nyanyabot-plugin-<四个 crate 根>` | **0 ×4** | 四次输出均无 `note`/`已跳过`（上一轮 §7.8 的教训） |
| `cargo test -p nyanyabot --test e2e_full` | **0** | 34 passed / 111.64s；轮中已改判为不属本轮，归属与副作用见 §4.3、§4.3.1 |
| `bash scripts/check-orphan-procs.sh` | **0** | `本次新泄漏 0 / 历史存量 1830`（三口径互校，§4.3.1） |

`verify-prod-untouched.py` 原文：

```
NOTE: 以下属测试替身（e2e 探针插件），不计入生产码比对：
      crates/nyanyabot-plugin-e2efull/src/main.rs
OK: 已核对 5 个改动 .rs 文件 —— 剥离 #[cfg(test)] 后生产代码与 HEAD 逐字节一致
```

**这个 `5` 不是笔误，也不能整个算作我的证据**：第 5 个文件是
`crates/nyanyabot-plugin-e2eprobe/src/main.rs`，属**并发的另一个 agent**（派单明确划为我不可触碰的范围）。
我的 4 个文件是它核对集合的**子集**，通过结论对我的 4 个文件成立；
e2eprobe 那一行是**它自己**的证据，由那个 agent 负责。

### 4.1 断言强度

- **零** `is_err()` / `is_ok()`。错误路径一律 `assert_eq!(err, StructuredError::not_found("method is not exported"))`
  ——`StructuredError` 派生了 `PartialEq`，所以能**整值比对（code + message 逐字节）**，
  比 `matches!` 更强：它同时锁住错误码与诊断文案。
- `HandleResult` 只有一个 `handled: bool` 字段（`nyanyabot-proto/src/types.rs:84-99`），
  `ignored()` 与 `default()` **是同一个值**。所以断言一律打在 `outcome.handled` 这个可观察字段上，
  并在注释里明写「不去假装能区分两个构造器」。
  这一条避开了一个必然会写出来的空断言，见 §8.4。
- 无一处固定 `sleep`（这四个 crate 根本没有定时器，见 §4.4）。

### 4.2 rustfmt 的过程说明

先 `--check`：`echo` RC=0（本就干净），`cron`/`configdump`/`bs` RC=1，hunk 数 2/7/2。
**用带自校验的脚本**核对每一处行号都 ≥ 该文件第一个 `#[cfg(test)]` 的行号
（边界 `echo:268` / `cron:189` / `configdump:192` / `bs:136`）：

```
nyanyabot-plugin-echo            首个#[cfg(test)]= 268 hunk数= 0 行号=[] 落在生产区=0
nyanyabot-plugin-cron            首个#[cfg(test)]= 189 hunk数= 2 行号=[393, 404] 落在生产区=0
nyanyabot-plugin-configdump      首个#[cfg(test)]= 192 hunk数= 7 行号=[246, 296, 327, 344, 374, 398, 406] 落在生产区=0
nyanyabot-plugin-builtin-status  首个#[cfg(test)]= 136 hunk数= 2 行号=[177, 209] 落在生产区=0
TOTAL_FMT_HUNKS_IN_PROD_REGION = 0
```

脚本内建 `assert len(parsed) == raw`（解析出的 hunk 数必须等于日志里 `Diff in` 的关键字计数），
这个断言救了我一次，见 §8.3。确认安全后才对**这 4 个文件**单跑 `rustfmt --edition 2024 <file>`
（**不是** `cargo fmt`）。格式化后复验：`verify-prod-untouched.py` 仍 RC=0、numstat 删除列仍全 0、48 全绿、clippy 仍 0。

### 4.3 关于 `scripts/ci-test.sh` 与 `e2e_full`（归属已在轮中变更）

`ci-test.sh` 按派单**没跑**（它会编译他人正在编辑的目标，结果无法归因）。

`cargo test -p nyanyabot --test e2e_full` 是父代理轮中追加的要求，我按规范取样形式
（`> log 2>&1; echo $?`，不接管道）以后台任务发起，**在撤令送达之前已经跑完**：

```
$ cargo test -p nyanyabot --test e2e_full      # RC=0
test result: ok. 34 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 111.64s
```

34 = `grep -c '^test scenario' ` 的实时数（AGENTS.md 明确要求别把场景数写死）。

**归属边界（父代理随后裁定）**：e2e 全量**不属**本轮交付范围，改由
`plugins-e2edoubles-r7` 独家跑一次 —— 因为它改的正是被这套件真实加载的
`e2efull`/`e2eprobe` 替身，34 场景回归是它唯一的防越界证据；两套并发跑会互抢端口与子进程，
把资源竞争误读成产品缺陷。我这边**不再复跑**，证据边界就是
`cargo test -p <四个 crate>`（§2，RC=0）。
上面这行 `34 passed` 只能算**我发起的那一次的历史快照**：它测的是**当时**工作树里
`e2edoubles` 尚未落盘的 `e2efull`，因此**不能**作为它的收口证据引用。

### 4.3.1 这次 e2e 运行的副作用核查（孤儿插件子进程）

父代理指出这套件每跑一轮会留下大量 reparent 到 launchd 的插件子进程
（根因：`host.stop()` 只回收宿主）。我这次运行确实贡献了负载，所以单独核了一次归因，
三口径互校：

| 口径 | 结果 |
|---|---|
| 仓库自带 `bash scripts/check-orphan-procs.sh` | **RC=0**，`本次新泄漏(ppid=1 且 <=15min): 0`，`历史存量 1830` |
| 自算：`ppid=1` 且存活 < 6 分钟（覆盖我 111s 的运行窗口） | **0** |
| 自算：`ppid=1` 且存活 6–15 分钟 | **0** |

结论：**本轮没有新增孤儿**；机器上那 1838 个（RSS 合计 1762 MB）是**历史积压**，
最老的一批存活 3 天（`Sun Dec 6`），早于本次会话，与本轮无关。
另有 8 个进程仍有活父进程（脚本提示"可能是正在跑的测试，别动"）—— 那是并发 agent 的，未处置。

三条口径里第三条本来还想按"最年轻孤儿的年龄"再补一层，
但 macOS 的 `ps` **没有 `etimes` 关键字**（`ps: etimes: keyword not found`），
该口径**大声失败**而不是静默返回 0，因此没有把它误当成一个通过的证据。
**这积压本身仍是一个待处置的环境问题**（不是本轮范围，本轮一行未改）。

### 4.4 虚拟时钟：本轮一次都不需要（派单前提在这四个 crate 不成立）

派单写「`tokio` dev-dependency 已启用 `test-util`」。那是**宿主 crate** 的情况，
这四个插件 crate **连 `[dev-dependencies]` 段都没有**（`grep -n dev-dependencies` 四处均无）。
探针实测（临时测试，编译失败后已回滚到与 HEAD 逐字节一致）：

```
error[E0599]: no method named `start_paused` found for struct `tokio::runtime::Builder`
```

只读交叉验证（父代理验 `4dc4803` 用的同一手法）：

```
$ for c in echo cron configdump builtin-status; do
      cargo tree -e features -p nyanyabot-plugin-$c | grep -c test-util; done
echo 0 / cron 0 / configdump 0 / builtin-status 0
```

**并且这个缺口本轮不构成任何损失**：四个 crate 里定时器调用点为 **0**：

```
$ grep -rn "sleep\|Instant\|SystemTime\|::now()" crates/nyanyabot-plugin-{echo,cron,configdump,builtin-status}/src/main.rs
crates/nyanyabot-plugin-cron/src/main.rs:110:  let now = chrono::Local::now();
```

唯一那一个是 `chrono` 墙钟，**本来就不受 `start_paused` 管**（上一轮已实测确认
「睡可以虚拟，睡多久的计算不能」）。所以：**没有启用 `[dev-dependencies]` 例外，一个 `Cargo.toml` 都没改**——
不是"忍住了没改"，是这轮没有任何一条断言需要推进定时器。派单里"让 spawn 的参与者推进"的写法在这四个 crate 里**没有适用对象**。

---

## 5. 变异测试：证明断言真的有牙（13 个变异体）

上一轮 §7.2 的教训是"自证安全的检查必须先验证它在坏情况下会不会响"。
补测同理：**一条从没见它红过的断言，不知道它锁住了什么**。
做法是逐个把生产逻辑改坏、跑对应测试、看它是否变红，**每步在 `finally` 里还原并校验字节一致**，
锚点出现次数 ≠ 1 时直接判 `INVALID` 而不是当成"通过"。

| # | crate | 改坏的生产逻辑 | 对应测试 | 结果 |
|---|---|---|---|---|
| 1 | echo | 插件自带的回退正则丢掉 `/?`（只改这一份，descriptor 那份不动） | `the_fallback_regex_and_the_advertised_pattern_never_diverge` | **KILLED** |
| 2 | echo | 删掉「空捕获组」过滤 | `an_empty_capture_group_falls_back_to_the_whole_match` | **KILLED** |
| 3 | echo | 未注册 listener 改成上报 `handled()` | `an_unrouted_listener_id_claims_nothing` | **KILLED** |
| 4 | echo | 坏配置改成保留旧值而非重置 | `a_malformed_config_wipes_the_prefix_…` | **KILLED** |
| 5 | echo | `cmd.echo.cfg` 无宿主时改成上报 `handled()` | `the_two_listeners_disagree_about_a_missing_host` | **KILLED** |
| 6 | cron | 群号解析放宽到 `f64`（长数字饱和成 `i64::MAX`） | `a_group_number_too_large_for_i64_keeps_the_previous_group_silently` | **KILLED** |
| 7 | cron | **`if gid == 0` 改成 `if gid == -1`** | `send_time_reports_the_same_result_…` | **SURVIVED（预期）** |
| 8 | configdump | 删掉「空前缀回退默认值」的过滤 | `an_empty_prefix_is_replaced_by_the_default_prefix` | **KILLED** |
| 9 | configdump | 去掉 `null -> {}` 特判 | `a_null_config_is_stored_as_an_empty_object_not_as_null` | **KILLED** |
| 10 | configdump | `caller_plugin_id` 不再原样透传 | `the_snapshot_relays_the_caller_plugin_id_verbatim…` | **KILLED** |
| 11 | configdump | `pretty` 判定放宽成「字段存在即为真」 | `a_string_true_for_pretty_is_not_treated_as_true` | **KILLED** |
| 12 | bs | 无宿主时改成上报 `handled()` | `the_status_command_declines_until_the_host_is_attached` | **KILLED** |
| 13 | bs | 未注册 listener 改成上报 `handled()` | `an_unrouted_listener_id_claims_nothing` | **KILLED** |

```
合计: KILLED=12 SURVIVED=1 INVALID=0
```

**#7 是本轮最有用的一行**，因为它是**故意的**。`cron` 插件的 `send_time` 分支里
`gid == 0`（未配置，提前 return）和 `gid != 0`（已配置，去发消息）两条路径
返回的都是 `HandleResult::default()`（`cron/src/main.rs:108` 与 `:129`），
所以把哨兵值判断整个改坏，**我的 44 条测试一条都不会红**。
这不是我漏写了测试——在该分支没有任何可观察副作用的前提下，**不存在**能杀掉它的测试。
它因此成为 §7-B「需改生产码才可测」的实证，而不是一个待补的 TODO。

---

## 6. 最有价值的断言在锁什么真实故障

按**症状**写，不按断言内容写。

1. **`echo` · `the_fallback_regex_and_the_advertised_pattern_never_diverge`**
   故障症状：**用户发 `/echo 你好` 完全没反应**，日志却显示插件被正常调用了、
   返回也没报错。根因是**同一个正则在同一个文件里写了两遍**——`plugin_descriptor()` 里那条
   （宿主用它判定命令命中并取出 capture）和 `handle_echo` 里 `Regex::new(...)` 硬编码那条
   （插件用它从 `content` 重新取参数）。只改一条，两边就错位：宿主认为命令命中、把消息交给插件，
   插件自己的回退链却取不出文本，于是静默 `ignored()`。
   这条用同一批语料（含 `"/echo "`、`"echo hi\n"`、`"echohi x"` 这些边界）同时喂两边，
   把"两份实现同源"钉成不变量。变异体 #1 实证它会红。

2. **`cron` · `a_string_group_id_becomes_zero_and_configure_still_reports_success`**
   故障症状：**每分钟的定时时间消息从此静默停发**，WebUI 显示配置保存成功，日志里零记录。
   根因是 `configure` 里 `serde_json::from_value(config).unwrap_or_default()`——
   群号被写成字符串 `"123456"`（表单/脚本极易产出）时解析失败，回落值是 `CronConfig::default()`，
   而 `group_id = 0` 恰好是"未配置所以不发"的哨兵值。一个类型笔误因此变成**功能整体消失且报告成功**。
   断言同时钉住两半：`configure` 返回的仍是 `Ok(())`（宿主无从分辨），以及状态确实变成 0。

3. **`cron` · `a_group_number_too_large_for_i64_keeps_the_previous_group_silently`**
   故障症状：用户多打几位群号，机器人回一句「已设置发送时间的群号为: **777**」（旧值），
   用户以为设置成功了，实际什么都没改，而且 `/set_group` 已上报 `handled`，
   没有任何别的插件能再接这条消息。根因是捕获组 `\d+` 不限长度，
   `if let Ok(id) = g.parse::<i64>()` 溢出时**直接跳过赋值**却照常回复。
   这条锁住「溢出必须被丢弃而不是截断成别的合法群号」——截断会更糟：消息被发到一个陌生群。

4. **`configdump` · `the_dump_keeps_keys_the_plugin_does_not_understand`
   + `a_reconfigure_is_visible_in_the_next_snapshot`**
   故障症状：**整个仓库用来验证"配置热更新是否真的生效"的那根探针开始撒谎。**
   `raw_config` 存的是宿主下发的**完整** JSON；若哪天有人改成"只挑认识的字段存"，
   回显里认得的字段照常存在、被丢弃的字段静默消失，e2e 全绿，而热更新链路其实早已断掉。
   后一条锁另一半：同进程内 `Configure` 之后下一次 `invoke` 必须看到新值（否则探针测的是启动快照，不是热更新）。

5. **`configdump` · `the_snapshot_relays_the_caller_plugin_id_verbatim_including_the_empty_one`**
   故障症状：e2e 里"谁调用了这个导出方法"的断言退化成**永远为真的空断言**。
   触发条件是有人给 caller 加一句善意兜底（`if caller.is_empty() { "unknown" }`）——
   那之后插件间调用关系的验证就再也不会失败过，也再也不会证明任何东西。
   断言特意把**空串**也放进遍历样本，因为被"兜底"改坏的正是那一格。

6. **三条一组：`echo` 的 `the_two_listeners_disagree_about_a_missing_host`
   + `bs` 的 `the_status_command_declines_until_the_host_is_attached`
   + `configdump` 的 `only_cmd_cfg_is_claimed_and_it_is_claimed_even_without_a_host`**
   故障症状：**插件冷启动竞态期间，用户发的命令有的一去无回、有的能被别的插件补救，而行为差异无人知道是有意还是手误。**
   同一种"宿主还没 attach"状态下，三个插件给的是**三种答案**：
   `echo` 的 `cmd.echo` 上报 `handled=true`（文本已算出、发送失败被 `let _ =` 吞掉）→ 消息被占住、没人再接；
   `echo` 的 `cmd.echo.cfg` 上报 `false` → 别的插件还能应答；`configdump` 的 `cmd.cfg` 又上报 `true`。
   代码里没有任何注释说明这个取舍。这组测试不下"哪种才对"的结论，只把现状钉住：
   **任何一侧被统一化改动都会变红**，逼改动者显式承认自己改变了对外语义。变异体 #5/#12 实证有效。

7. **`cron` · `the_schema_calls_group_id_required_but_the_parser_does_not`**
   故障症状：schema 声明 `required: ["group_id"]`（宿主/WebUI 按它做校验和表单必填提示），
   插件自己的解析器因为字段带 `#[serde(default)]` 却**接受空配置**。两侧口径本来就是两份独立代码，
   谁被单独"修好"都不会被对方拦住。这条把「声明与实现不一致」写成显式事实——
   解析器开始拒绝、或 schema 去掉 `required`，两个方向都会让它变红。

---

## 7. 需改生产码才可测 / 修的问题（一行未改，只列）

### A. `HostClient` 无法伪造 ⇒ 四个插件的核心行为整体不可测 【本轮最大缺口】

`HostClient` 唯一的构造入口是 `pub async fn connect(addr, token)`
（`nyanyabot-proto/src/host_client.rs:22`），它要一条真实的 tonic gRPC 通道；
而这四个 crate 的依赖里**都没有 `tonic`**（`nyanyabot-proto` 也未 re-export `tonic`），
所以单测里既造不出真宿主、也起不了假宿主。

因此**下列行为一条都断不了**（它们全在 `if let Some(mut host) = self.host…` 的"有宿主"侧）：

- `send_message` 的群/私聊路由与 payload 形状：`echo:219-249`、`cron:141-171`、`bs:90-120`、`configdump:131-159`
- `prefix + text` 的拼接结果：`echo:160`（**插件的全部对外输出就是这个字符串**）
- `configdump` 的 `/cfg` 回显文本与其中 pretty 的大小写敏感判断：`configdump:115-128`
- `echo_cfg` 依赖调用的成功/失败两分支文案：`echo:191-214`
- `bs` 的收/发计数文案与 `get_stats()` 失败传播：`bs:72-78`

失败模式（现状已在生产发生，只是测不到）：机器人把群消息当私聊发、前缀拼接丢失、
依赖调用失败时把错误文案当正常结果回显 —— 全部只能靠 e2e 黑盒兜。
**修法**：给 `HostClient` 开一个测试构造口（`pub fn from_channel(Channel)` 或把宿主面抽成
`trait HostApi { async fn call_onebot(...) }` 让插件持有 `Arc<dyn HostApi>`），
使测试能注入一个"记录调用"的替身。**这是本轮唯一值得动 `nyanyabot-proto` 的缝，
一次开通能覆盖四个插件的全部输出行为**，优先级建议排在下一轮首位。

### B. `cron` 的 `send_time` 两条分支返回值同值 ⇒ 派发与否不可观察【变异体 #7 实证】

```rust
"cron.send_time" => {
    let gid = self.config.read().group_id;
    if gid == 0 { return Ok(HandleResult::default()); }   // cron/src/main.rs:107-109
    …若 host 存在则 call_onebot(…)                          // :116-125
}
Ok(HandleResult::default())                                 // :129 —— 与上面同值
```
把 `gid == 0` 改成 `gid == -1`，**44 条测试全绿**。
失败模式：哨兵值判断被改坏后，未配置群号时插件会每分钟真的去发一次 `send_group_msg`
（错误被 `let _ =` 吞掉，无人察觉）；反向改坏则"已配置却再也不发"。
**修法**：已配置且真的派发过时返回 `HandleResult::handled()`，让"发没发"成为可断言的返回值。

### C. 无时钟抽象 ⇒ 时间相关文案不可确定性测试 —— `cron/src/main.rs:110`

`chrono::Local::now()` 走 `SystemTime`，`start_paused` 管不到它（上一轮已实测确认，本轮复核过：
`test-util` 在这四个 crate 的特征树里出现 **0** 次，见 §4.4）。
所以「当前时间：」「星期X」这两行文案的**内容**不可测，只能测"它没崩"。
附带一条只读观察：`now.format("%A")` 产出**英文**星期名，与硬编码的中文前缀拼起来是
`星期Monday`。这是现状缺陷，但**我没有为它写测试**——因为要断它就得在测试里重抄一遍
`format!` 模板，那是测 chrono 不是测生产码。
**修法**：抽纯函数 `fn format_time_message(at: DateTime<Local>) -> String`，
注入时刻即可断完整文案（顺带才能判断"星期Monday"是不是想要的答案）。

### D. 14 处 `let _ = host…` 把宿主调用错误整个丢弃

`echo:162,182,230,240` / `cron:100,117,152,162` / `configdump:130,141,151` / `bs:71,101,111`。
失败模式：发送失败（群号不存在、机器人被踢、`user_id` 缺失导致 payload 里是 `null`）
**既不上报也不记日志**，而 `HandleResult` 往往仍是 `handled()` ——
用户视角是「机器人读了我的消息，然后什么都不发生」。
这也是 §7-A 里那些行为"即使有宿主替身也难断"的第二层原因：错误路径本身没有出口。
**修法**：至少 `warn!(trace_id, action, %err)`；更好的是把 send 结果纳入 `HandleResult` 或 `report_command_progress`。

### E. `send_message` 在三个 crate 里逐字节重复，第四份内联

`echo/src/main.rs:219-249`、`cron/src/main.rs:141-171`、`builtin-status/src/main.rs:90-120`
**三份 `diff` 完全相同**（已实测 `diff` 无输出）；`configdump/src/main.rs:131-159` 是同一逻辑的内联第四份。
失败模式：任何一处修 bug（比如给 `self_id` 兜底、改用 `message_type == "group"` 之外的判据）
都不会传播到另外三份，而四个插件看起来"都是回声/发送类插件"，没人会怀疑它们不同源。
**修法**：提到 `nyanyabot-proto` 作为共享 helper；配合 §7-A 的替身，一次修复 + 一处可测。

### F. 命令 pattern 的**行为**断言需要 `regex` dev-dependency

只有 `echo` 依赖 `regex`，所以只有它能做"这条正则真的匹配 `/echo hi`、不匹配 `/echo`"的行为断言。
`cron`（`^/?set_group\s+(\d+)$`）、`configdump`（`^/?cfg(?:\s+(pretty))?$`）、
`bs`（`(?i)^nyanya(bot)?$`）都没有 `regex`，它们的 pattern 目前**只有 descriptor 快照锁字面量**，
锁不住语义。失败模式：`bs` 的 pattern 若被改成 `(?i)^nyanya`（丢掉 `$`），
字面量快照会红（好在基线那条挡住了），但若有人**同步更新快照**，
则所有以 `nyanya` 开头的普通聊天都会触发状态回复 —— 只有行为断言拦得住。
**修法**：给这三个 crate 加 `regex` 到 `[dev-dependencies]`（属派单 §2 的例外范围，本轮**未做**）。

### G. `descriptor.config.default` 与运行时初值之间没有任何代码联系

`configdump/src/main.rs:182-188` 在 `main()` 里**手工重写**了一遍初值
（`raw_config: json!({"prefix":"CFG: "}), prefix: "CFG: "`)，而 descriptor 的
`config.default` 是另一处字面量（`:44`），`configure()` 的回落常量是第三处（`:69`）。
三份同值纯靠人维护；`State` 的 `#[derive(Default)]` 给的是 `prefix: ""`，
与三者都不同（好在生产不走它）。
本轮已用 `the_advertised_default_prefix_is_what_an_empty_config_produces` 把 descriptor 声明与
`configure()` 回落值这两端对上（这条**有牙**，改任一端都会红）；
`main()` 里那份手工 seed 仍无法与两端关联断言。
**修法**：`main()` 改为从 `descriptor().config.default` 解析初值，删掉手工字面量。

---

## 8. 我自己被实跑推翻的假设（本轮最重要的一节）

### 8.1 「这四个 crate 需要虚拟时钟」—— 我先假设要、探针实测、发现逻辑本身不涉时、于是不动 manifest

这个改口过程比结论有用，按发生的顺序记：

1. **先假设要**。派单写着「`#[tokio::test(start_paused = true)]` 下让 spawn 的参与者推进是推荐写法；
   `tokio` dev-dependency 已启用 `test-util`」，而其中一个 crate 就叫 `cron`。
   我据此把「要虚拟时钟」当成既有条件，甚至在准备动 `Cargo.toml` 之前先去 `cargo tree` 找它。
2. **探针实测**（不猜）。临时追加一条 `#[tokio::test(start_paused = true)]` 最小测试，
   编译即失败：`E0599: no method named 'start_paused' found for struct tokio::runtime::Builder`。
   随即 `cp` 回滚，让该文件回到与 HEAD 逐字节一致（父代理 21:17 量到的"多一个测试"就是这个瞬时态）。
   再上只读第二口径：`cargo tree -e features -p <crate> | grep -c test-util` 四个 crate **全是 0**，
   且四处**连 `[dev-dependencies]` 段都不存在**。前提证伪。
3. **于是按派单准备走窄例外**（往 `[dev-dependencies]` 加 `test-util`，带 0→1 双计数）。
   动手前先做了一件本该先做的事：**grep 这四个 crate 到底有没有定时器**。
4. **发现自己搞错了需求**。`sleep` / `Instant` / `SystemTime` **0 处**；
   整个范围里唯一的时间调用是 `cron/src/main.rs:110` 的 `chrono::Local::now()`，
   而它走 `SystemTime`，**本来就不受 `start_paused` 管**。
   也就是说：即便 `test-util` 可用，本轮也**没有任何一条断言能用到它**；
   而真正涉时的那一处，加了 dev-dependency 也救不了（归 §7-C）。
5. **于是不动 manifest**。这不是"被约束忍住了"，而是需求在实测中消失了。
   最终 `git diff --name-only -- "*Cargo.toml"` 为空。

→ **校准一**：接到"某写法是推荐做法"的前提时，先问「**这批代码里有它的适用对象吗**」，
再决定要不要为它争取例外。我先接受了前提、再去找证据，顺序反了 ——
第 3 步和第 4 步对调，就能省掉整轮"准备改 manifest"的心智负担。
→ **校准二**：**"名字暗示了职责"不是证据**。crate 叫 `cron` 不等于它做时间运算（同 §8.5）。
→ 附：父代理同步纠正了我另一处措辞错误 —— `tokio` 的 `full` **不包含** `test-util`，
`E0599` 是必然结果，不是"环境或构建配置没传下去"。

### 8.2 `serde_json` 的键序按插入顺序 —— 错，实跑红（本轮唯一一条实跑失败）
我写 `assert_eq!(keys, vec!["caller_plugin_id", "prefix", "config"])`，
用的是 `json!` 里的书写顺序。真实值 `["caller_plugin_id", "config", "prefix"]` ——
`serde_json` 默认 `Map` 是 `BTreeMap`（未开 `preserve_order`），**键是字典序**。
修法不是把期望值改成字典序（那还是断一个偶然性质），而是**把断言从"顺序"上移到"集合"**：
先 `sort_unstable()` 再比，并在注释里写明"顺序不是契约，字段集合 + 无多余字段才是"。
→ **校准**：这跟上一轮 §7.1（以为 `DateTime` 序列化成 `+00:00`，实际是 `Z`）
是同一类错误——**把"我熟悉的序列化格式"当成"这个库的输出格式"**。
凡是断第三方库的确切形状，必须实跑；且当"具体形状"是库的实现细节时，
断言要上移到语义不变量。

### 8.3 我"修正"后的 fmt 定位正则**仍然恒不命中** —— 上一轮 §7.2 的陷阱换了个马甲复现
我知道真实格式不是 `Diff in <路径> at line N:`，于是"改用"了
`^Diff in .+:[0-9]+:[0-9]+:`（以为行号是 `起,止` 两个数字）。
跑出来 **0 命中**，而日志里 `Diff in` 关键字有 7 个。真实格式是
`Diff in <绝对路径>:<单个行号>:`，只有一个数字。
也就是说：如果我这次只信"0 命中"，就会得出"生产区 0 处差异、可以安全格式化"——
**一个无论差异落在哪里都会说"安全"的守卫**。
发现它纯粹因为我把上一轮那条纪律写成了脚本内的
`assert len(parsed) == raw`（解析数必须等于关键字数），它当场炸了。
→ **校准**：教训不能只记"上次那个正则错了"，要记成"任何自证安全的检查都必须和
一个不依赖它实现的独立计数绑在一起"。错误会变，**没有第二口径**这件事不变。

### 8.4 我原打算写一条「区分 `ignored()` 与 `default()`」的测试 —— 读完 types.rs 才知它是空断言
四个插件里两个用 `HandleResult::ignored()`、两个用 `HandleResult::default()`，
看起来像两种语义（"我看过了但不处理" vs "这不该我管"），
我据此规划了一条「未注册 listener 必须返回 `default()` 而非 `ignored()`」的测试。
实际上 `HandleResult` 只有 `handled: bool` 一个字段（`types.rs:84-99`），
`ignored()` 就是 `Self { handled: false }`、`default()` 派生出的也是它，**两者是同一个值**。
那条测试会永远为真。改成断 `outcome.handled` 字段本身，并在注释里明写不去假装能区分构造器。
→ **校准**：**"代码里写了两个不同的名字"不等于"存在两种可观察状态"**。
规划断言时先查类型的字段构成，不要从构造器名字反推语义。
（同一处阅读也让我发现 §7-B 那个"两分支同值"是不可测而非漏测 —— 同一个事实的两面。）

### 8.5 派单说「`cron` 插件的表达式解析」可测 —— 这个 crate 里不存在那部分逻辑
派单 §1 的"价值最高的部分"清单里列了「`cron` 插件的表达式解析」。
实测 `crates/nyanyabot-plugin-cron/Cargo.toml`：依赖是
`nyanyabot-proto / async-trait / parking_lot / serde / serde_json / tokio / tracing / tracing-subscriber / chrono`
—— **没有 `cron` crate**。schedule 字符串 `"0 * * * * *"` 在这个 crate 里只是 descriptor 的一条数据，
真正调 `Schedule::upcoming()` 的是宿主 `crates/nyanyabot/src/cron`（上一轮那 17 条）。
所以本轮 `cron` 插件测的是**群号配置的解析与可变性**，表达式解析一条都没有。
→ **校准**：crate 名不等于职责边界。同名不代表解析住在这里。

### 8.6 纪律脚本报的那 1 项可疑不是我的 —— 以及 96 这个数字暴露了并发写盘
修扫描器之前它报 `no_crons_exports_or_dependencies_declared 只有弱断言×3`。
这个名字**不在我的 44 条里**；它属并发的 `e2eprobe` agent。
我先算了 `44 + 20(e2eprobe) = 64 ≠ 96`，回头再看 `git diff --numstat`，
发现 `crates/nyanyabot-plugin-e2efull/src/main.rs`（+755）
**在我 21:38 与 21:42 两次取数之间才出现** —— 于是差额 32 有了归属，96 也闭合了。
→ **校准**：共享工作树里，**门禁输出的总数是整树的，不是你的成绩单**。
要么把数字切到自己的文件范围（本轮用复刻脚本逻辑做到 44/0），
要么至少用第二个口径把它拆到归属清楚。对不上本身是信息，别顺手四舍五入成"大概是别人的"。

### 8.7 `verify-prod-untouched.py` 报「已核对 5 个文件」而我只改了 4 个
第 5 个是 `nyanyabot-plugin-e2eprobe`，它**不在**脚本的豁免名单里
（只豁免 `crates/nyanyabot-plugin-e2efull/`）。所以那个 RC=0 是"我的 4 个 + 别人的 1 个"的合取。
如果哪天 e2eprobe 真被改了生产码，这个脚本会红，而**报错会算到当前跑脚本的人头上**。
本轮我明确把这一条记成"对我的 4 个文件成立，e2eprobe 那行由它自己的 agent 负责"。
→ **校准**：读门禁结论时，把「它到底核对了哪几个对象」和「它给了什么结论」分开记。
`已核对 N 个` 里那个 `N` 就是对象的口径，值得单独看一眼。

### 8.8 我自己把 `awk` 的文件名写错，两个汇总值打印成空 —— 差点被当成 0
门槛取样命令里我写 `git diff --numstat -- … > /tmp/r7f-num.log` 之后接
`awk '…' /tmp/r7f-num`（漏了 `.log`）。输出是
`awk: can't open file`，两个合计都打印成**空**。
如果我把这段贴进报告表格，"删除列合计"那一格会很自然地被我脑补成 `0`（我心里认定的就是 0），
而实际上那一次**根本没有统计成功**。第二次单独重跑才拿到 `删除列合计=0 新增列合计=864 文件数=4`。
→ **校准**：这是 §8.3 的第三种形态 —— 检查没跑、却交出一个"看起来对"的结论。
区别只在于这次它打印了 `can't open file`（有线索），而 §8.3 那次它打印了 `0 命中`（没线索）。
**凡是被汇总/聚合过的数字，必须同时看到样本数**（这次我加了 `文件数=4` 才敢写进表）。

### 8.9 我把一份**空输出**读成了"删除列全 0" —— 本轮最危险的假绿，发生在最硬的那道门槛上

收尾时我把四个 crate 路径收进变量再取样：

```zsh
MINE="crates/nyanyabot-plugin-echo crates/…-cron crates/…-configdump crates/…-builtin-status"
git diff --numstat -- $MINE > /tmp/r7z-num.log
```

拿到的是：

```
NUMSTAT_RC=0
删除列合计=0 新增列合计=0 文件数=0
```

**`删除列合计=0` 正是这道门槛的通过条件。** 如果我照抄，报告里就会出现一条
「RC=0、删除列 0」的绿勾，而它实际度量的是**零个文件**。

根因：**zsh 不对未加引号的参数展开做分词**（bash 会）。
git 收到的是**一整条**含空格的超长路径，匹配不到任何文件，于是
**正常退出（RC=0）+ 空输出**。`awk` 对空输入求和打印 `0`，
于是"没测"被翻译成"测了、干净"。反证实验：

```
git diff --numstat -- $MINE        → RC=0，输出 0 行      ← 假绿
git diff --numstat -- ${=MINE}     → 输出 2 行（只列了前两个，证明是分词问题）
git diff --numstat -- <四条字面路径> → 输出 4 行，+864 / -0   ← §3 采用的正确口径
```

发现它**不是因为我审查了自己的命令**，而是因为我在同一条命令里顺手跑了第二口径
（复刻 `verify-prod-untouched.py` 的剥离逻辑逐文件比对生产区），
两边一个说"4 个文件都改了、生产区逐字节相同"，一个说"0 个文件改动"，互相矛盾才追下来。

而且这不是本会话第一次踩同一个形状：21:5x 那次 `awk: can't open file /tmp/r7f-num`
（漏了 `.log`）我当成"文件名打错了"修掉，**没往"这个变量到底有没有展开成功"上想** ——
那次 `> /tmp/r7f-num.log` 写进去的其实就已经是空文件了。

→ **校准一**：**RC=0 + 空输出 ≠ 通过**。凡是"对集合做聚合"的检查，
必须把**基数**（`文件数`、`用例数`、`hunk 数`）和结论并排打印 ——
这次我在表里加了 `文件数=` 才让 `0` 显得刺眼；没有那一列，`删除列合计=0` 会毫无可疑之处。
→ **校准二**：共享工作树里的门槛一律用**字面路径**取样，不要用 shell 变量拼参数列表
（zsh 语义与 bash 不同，而这份脚本的既有写法都是 bash 习惯）。
→ **校准三**（本会话第四次同一失效）：§8.3 恒不命中的正则、§8.8 打错的文件名、
派单 §7.8（上一轮）"已跳过却报 OK"、以及这条空 pathspec ——
**全是"检查没跑，却交出通过形态的结论"**。区别只在它有没有留下线索：
`can't open file` 有线索，`0 命中`、`0 个文件` 没有。
所以补一条硬规矩：**没有基数的通过结论不算通过**。

### 8.10 顺带一条：`cargo test` 的 `Running unittests` 顺序不是字母序
四个 crate 的 `test result:` 行按位置 `paste` 到 crate 名上时，
实际顺序是 `builtin-status → configdump → cron → echo`（cargo 自己的输出顺序）。
如果我按"以为是字母序"去配对，`6/17/13/12` 会被贴成 `12/13/17/6`，
每张表都会**归错 crate**，而总数 48 依然对得上 —— 一个只错细节不错总数的错误最难被发现。
报告里的归属表是用 `paste` 从同一份日志的相邻两行配出来的，不是手抄。

---

## 9. 本轮交付清单

- 代码：`echo`（+11）、`cron`（+12）、`configdump`（+16）、`builtin-status`（+5），
  共 **+864 行 / 删除 0 行 / +44 个测试**，全部落在 `#[cfg(test)] mod tests` 内。
- 文档：本文件。
- **未 commit、未 push**；**未改任何 `Cargo.toml`**（派单 §2 的 `[dev-dependencies]` 例外未启用，理由见 §4.4）。
- `crates/nyanyabot` lib 的 839 passed 与本轮无关，未触碰。

### 给收口方的三条提醒

1. **`Cargo.toml` 要单独核**：`verify-prod-untouched.py` 只比对 `*/src/*`，**看不见 manifest**。
   本轮自报零 manifest 改动，交叉证据是 `git diff --name-only -- "*Cargo.toml"` 为空（§3）。
2. **共享工作树的门禁数字要按归属拆开看**：`check-test-discipline.py` 报 96、
   `verify-prod-untouched.py` 报 5 个文件，都包含并发 agent 的成果（§1.1、§8.7）。
3. **建议合轮**：`e2eprobe` 与 `e2efull` 也在被写，`ci-test.sh` 与 `cargo fmt --check`
   应该等三个 agent 的改动都落地后再跑一次，现在跑无法归因。

### 给下一轮的一条建议

本轮 12/13 变异体被杀，唯一存活的那个（§7-B）和 §7-A、§7-D 是**同一条根**：
插件的输出全部经 `HostClient` 离开、错误全部被 `let _ =` 丢弃、返回值只有一个 bool。
**开一个缝就能同时解三处**：给 `nyanyabot-proto` 加可注入的宿主面
（`trait HostApi` 或 `HostClient::from_channel`），使四个插件都能对一个"记录调用的替身"跑单测。
优先级高于给 `cron` 插件加 `Clock`（§7-C 只影响一行文案，§7-A 影响四个插件的全部输出）。
