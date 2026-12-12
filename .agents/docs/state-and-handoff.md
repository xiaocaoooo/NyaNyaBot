# 会话状态与交接（铺测试量项目）

本文是当前阶段的唯一交接入口。被打断、换人或换会话时，先读本文再动手。
最后更新：`65c6a50` 推送后（PR #29 已开、其 CI 已 SUCCESS）。

## 一、版本与提交状态

| 项 | 值 |
|---|---|
| 工作树 | `../NyaNyaBot-wt`（分支 `review-fixes`） |
| 本地 HEAD | `65c6a50` |
| 远端 `review-fixes` | **与本地一致**（`git ls-remote` 实测 `65c6a504…`） |
| `origin/main` | `4fded79`；本地**领先 15、落后 0** |
| 开放 PR | **#29**（`MERGEABLE`，GitHub 的「完整测试（格式 / clippy / 单元 + 集成 e2e）」已 `SUCCESS`） |
| spike 分支 | `spike/single-binary-plugin-host` @ `42a7abb`（**已推远端，不应合入主干**） |
| 工作区 | 干净 |

⚠ **本仓库的 `git branch -r` 只列出 `origin/main`**（拉取 refspec 只跟踪主干），所以
`git rev-parse origin/review-fixes` 会得到空值——**这不是"没推上去"的证据**。要确认推送是否
落地，用 `git ls-remote --heads origin | grep <分支>` 或 `gh pr view <N> --json headRefOid`。
我差点因此误报了一次"推送失败"。

已合并进主干的成果（PR #28）：宿主 lib 476 → 941、Connect `NyaNyaBotConnect/src/main.rs` 0 → 21 测、
e2e 34 场景、六个插件 crate 4 → 100 测、两个门禁工具的假绿缺陷修复。
`review-fixes` 上为 **947**（第十三轮 +6），另有 echo 的 `LazyLock` 改动与锚点检查脚本。

## 二、验收工具链现状

### 仓库内脚本
- `scripts/ci-test.sh`：六层全链（第 0 层孤儿 `.rs` → fmt → clippy `-D warnings` → 宿主
  `--workspace` → 3.5 层 e2e 黑盒 → 第 4 层 Connect）。**上次全绿（`65c6a50`）：宿主 1212 +
  Connect 554 = 1766，其中 e2e 黑盒 34 场景全过**；`CI_EXIT=0`、`失败与 error 行数 0`。
  闭环核对：1212 = 上次的 1204 + 8（第十三轮 6 条 + echo 等价测试 2 条）。
  ⚠ 该次 CI 跨两个 HEAD（跑的过程中提交了两次），但增量里 **`.rs` 文件数 = 0**
  （只有文档与 shell/python 脚本），故结论适用于当前 HEAD 的 Rust 代码。
- `scripts/verify-prod-untouched.py`：**已修**（`3674a7f`）。退出码 `0` 通过、`1` 检出生产码改动、
  `2` 无法可靠剥离、`3` 空集 SKIP。**关键：`0` 文件不再算通过。**
- `scripts/verify-snapshot-untouched.py` + `scripts/_rust_lex.py`：**已修**（`24867f6`），
  非 git 的 Connect 快照比对用同一词法状态机；`_rust_lex.py` 是复制件，**不与
  `verify-prod-untouched.py` 共享可变实现**（刻意为之：工具层重复优于共享可变）。
- `scripts/check-test-discipline.py`：**第一个位置参数是 git 基线 REF，不是仓库路径**。
  传错时它会明确报"这通常意味着用法错了"而**不是**假装干净——这条修复已实际救过一次误判。
- `scripts/check-orphan-rs.py`、`scripts/check-bash-multibyte.py`：孤儿文件与 shell 多字节陷阱检查。

### 仓库外收敛脚本（未被版本控制，易丢）
`scripts/converge-host.sh`：宿主收口九道门（**已入仓**，`e11cb87`）。使用方式
`BASE=<固定基线> REPO=<工作树> TARGET_FILES=<目标文件> bash scripts/converge-host.sh`。
它修过的四处同类缺陷（都是"闸门按全仓读数、结论按单轮归因"）：
过滤词从目标文件**自动推导**且退化即 `FATAL`；第⑤/⑥/⑨门区分**目标内 / 目标外**，
不再把并行工作算成本轮违规；基线必须显式指定否则退化成自我比对；必须用 bash 运行
否则 zsh 下分词语义不同会让门槛**静默失效**。

**历史**：这三个脚本原先只存在于仓库外的 `../testkit/`（不在任何 git 仓库内）。
现已**复制**入仓，**原目录 10 个文件全部保留未动**（未做任何删除）。工作树路径写成
`${WT:-默认}` 可覆盖形式，不是硬编码。`scripts/converge-plugins.sh`、`scripts/scan-thin.py`
同样已入仓。
（建议放 `scripts/`，属新增文件）。

## 三、当前待决策事项

**已关闭的两项**（原列于此，避免被重复追问）：磁盘 —— 用户拒绝了协调者清理 `target/` 的请求，
明确"只能清理本会话产生的内容"，此后未再动；可用空间后来自行恢复到约 82 GiB（**非本会话清理**）。
推送与 PR —— 已推 `review-fixes`、已开 **PR #29**（其 CI `SUCCESS`）、spike 分支已推但不应合入。

1. **插件"一插件一二进制"合并**（**数字已更正，需你重新决策**）：
   - **能省内存，且比我先前报的多**：5 插件负载下 25552 → 8608 KB（**省 16.5 MiB**）、
     8 插件 41264 → 9712 KB（**省 30.8 MiB**）。协调者独立复跑 `u2.py` 得出，
     与 spike 报告吻合（它的 69% vs 我的 66.3%）。
   - **原文"天花板 8.8 MB"作废**，错因是负载基线未 `AttachHost`、插件早退。
   - **没有捷径**：曾以为"改 1-2 行 `LazyLock` 可白省 1,894 KB/插件"，**已被单变量 A/B 否证**
     （实测 0-42 KB/插件，小于组内 400 KB 波动）。收益全部来自进程合并本身。
   - **代价**：必须改跨仓共享的 `nyanyabot-proto`（两个工作树共用、无原子回滚）。
   - 协调者建议仍是**不合并**，先修下面两项 —— 但这次是基于正确数字的建议。
2. **`handle()` 无超时**（三处锚点已核实，见 `design-single-plugin-binary-host.md`）：属生产改动。
3. **高优先缺陷 D-2**：`end_trace` 写锁跨 `tokio::spawn`，一次 panic 使 `traces` 永久中毒。
   **口径更新**：同类锁（`std::sync::RwLock` + `.unwrap()`）的中毒行为已在 spike 上**实测复现**；
   但**生产 `end_trace` 路径本身仍未实测触发过**，不要把前者当成后者已发生。
   **顺序硬约束：D-2 未修之前不得讨论插件进程合并。**
4. **崩溃可观测性**：spike 实测证明 `handle()` panic **不会**让插件进程退出、半更新状态**现在也
   驻留内存** ⇒ 现有 `try_wait()` 式的 `Crashed` 观测在 handle 路径上是失效的。要不要补观测缝？
5. **D-3 触发日志盲区**：需先给 `Recorder` 开一条可观察缝（生产改动）才能把"失败被记成成功"
   变成红测试。选项：开缝补测 / 只登记 / 并入高优先缺陷一起修。
6. **milky 与 satori 的四处跨协议分歧**：类型不符 id 哨兵不一致（`0` 对 63 位 FNV 正数）、
   `member_count` 一侧硬编码 0、`sender.role` 空串对 `"member"`、群 `group_id` 来源不同。
   选项：只锁现状 / 只统一 id 哨兵 / 全部统一。
7. ~~`testkit/` 是否纳入版本控制~~ —— **已关闭**：三个脚本已复制入 `scripts/`（`e11cb87`），
   入仓前体检 `bash -n` 与 `py_compile` 均 `RC=0`；原 `../testkit/` 目录未动。
8. **过期注释**：`crates/nyanyabot/src/protocol/milky/translate.rs:2727-2730` 的"字面量里不要放
   不配平花括号"规避警示，其前提已在 `3674a7f` 失效。删除注释属生产文件改动，未获授权前不动。

## 四、本轮新登记、尚未修复的生产缺陷

均为第十三轮实测发现，**按纪律没有为现状写背书测试**：

| 位置 | 问题 | 后果 |
|---|---|---|
| `crates/nyanyabot/src/triggerlog/mod.rs:372` | `duration_ms` 的 `as i32` **回绕**（非饱和） | `2147483648 → -2147483648`、`4294967296 → 0`；入口用墙钟，NTP 回拨即产负值；污染 `:508` 的 `AVG` 与 `:454-460` 的 `ORDER BY`。列在 `:319` 是 `INTEGER`，读回 `:489` 又用 `unwrap_or(0)` 吞列解码错误 |
| `crates/nyanyabot/src/config/mod.rs:936` | 全局休眠超时 `as i32` **环绕** | 传 `4294967338` 静默变 `42` 落盘 |
| `crates/nyanyabot/src/config/mod.rs:911-913` | `chat_log.queue.size` **零校验** | 可写 0 或负数；与 `trigger_log.queue_size`（`:786-789` 有校验）**不对称** |
| `crates/nyanyabot/src/triggerlog/mod.rs:230` | `let _ = tx.try_send(rec)` **静默丢弃** | 零 warn、零 dropped 计数；同函数其余路径都有日志，只有丢数据这条路静默 |

### 上述后果的核实状态（协调者逐条打开源码确认）

- **回绕值确实进入聚合**：`avg_duration_ms` 的 SQL 是
  `COALESCE(AVG(duration_ms), 0)::float8`，**没有任何 `WHERE duration_ms >= 0` 或钳位**，
  故负的 duration_ms 会直接把均值拉低。
- **排序确实受影响**：`let order_col = if q.sort_by == "duration_ms" { "duration_ms" }
  else { "triggered_at" }`，回绕成负值的记录在 `DESC` 下会沉到最后一页，即
  **"最慢的触发"恰好看不见**。顺带排除注入风险：`sort_by` 在 `:71-73` 已被白名单归一化，
  非白名单值一律改写为 `triggered_at`，**这里没有 SQL 注入面**。
- **列解码错误确实被吞**：`:489` 是
  `i64::from(row.try_get::<i32, _>("duration_ms").unwrap_or(0))`，而**相邻五个字段全部用 `?`
  传播错误** —— 唯独这一个字段静默变 0，是不对称写法。
- **需要更正我此前的一处不精确说法**：`triggerlog` 查询失败时**并非无日志**，
  `:251` 有 `warn!(error = %err, "triggerlog count failed")`。准确的表述是
  **日志里有、但对客响应与"确实没有日志"完全同形状**（`return (vec![], 0)`），
  所以问题在**可观测性契约**（API 无法区分"故障"与"空"），不在日志缺失。

另有两处代码卫生问题：`dispatch/mod.rs:282` 注释"no-op unless command_reactions enabled"
与实现不符（`begin` 无条件插入）；`dispatch/mod.rs:252-257` 是空循环死码。

`webui/lib/api/types.ts:131` 的插件状态联合类型缺 `"Unknown"`，而同文件 `:142`、`:187`
都有，后端 `plugins_api.rs:145` 恰以 `"Unknown"` 为默认值——前端三处漂移。

## 五、关于"还要不要继续铺测试"

**结论：只剩定点目标，不该再铺量。**

- **最值钱的一条**：`crates/nyanyabot/src/dispatch/mod.rs:190-194` 的机器人自过滤是**全仓唯一
  防自回环守卫，零断言**。
- `dispatch_inner`（`dispatch/mod.rs:56-326`）整段零测试，但要构造 `Dispatcher` 需 6 个依赖
  含 `PluginHost`，且 `dispatch()` 是 fire-and-forget、断言"未执行"需虚拟时间——**属铺量而非补牙**，
  做之前要先确认磁盘能承受。
- 已被判定**不值得铺**：`xtask`（I/O 构建脚本）、`pluginhost/lazy.rs`、`web/plugins_api.rs`
  （密度已够）、`dedup/mod.rs` 与 `util/overrides.rs`（现有断言真实锁定语义，取证已核对具体测试名）。
- **`handle()` 路径上没有任何超时**（三处锚点均已逐条打开核实，注意它们分属两个仓库）：
  `nyanyabot-proto/src/plugin_runtime.rs:148-167`（`handle` RPC 直接 `await` 插件实现，
  该文件 `timeout` 出现 0 次）、`crates/nyanyabot/src/dispatch/mod.rs:145` 与 `:299`
  （裸 `.await`，该文件 `timeout` 0 次）、`crates/nyanyabot/src/pluginhost/lazy.rs:128`（invoke）
  与 `:146`（handle，该文件内 `timeout` 只有休眠用的 `sleep_timeout_secs`）。
  这是比再加测试更值钱的事，但属生产改动。

## 六、协调者自己的错误记录（防止重犯）

派单依据连续七次出错，错法同源：**拿间接指标当结论**。

1. 读串自己扫描表的四列。
2. 裸词 `grep -rl <mod> tests/` 的命中数 ⇒ 高估覆盖。
3. 字面串 `grep "<mod>::<path>"` 得 0 ⇒ 低估覆盖。
4. 只看 `mod xxx;` 是否私有 ⇒ 忘了它可能是 `pub mod`。
5. 由字段名联想出并不存在的回退链。
6. 由"`tests/` 里关键字命中多"推断协议层被碰过 ⇒ 实际那个集成测试用文件内自造
   `FakeAdapter`，**真实覆盖为零**。
7. **把上一轮另一个 agent 的"后果"结论未经核实抄进派单**（"改成 `unwrap()` 会打穿消息链"，
   实际 `dispatch()` 已 `tokio::spawn` 丢弃 `JoinHandle`，且该分支在生产调用图上不可达）。

由此固定的规矩：

- **计数只能缩小怀疑范围，不能当结论**；覆盖结论必须由读过的具体断言支撑。
- **"后果 / 影响面"这类因果断言与计数同等对待：继承来的必须自己核一遍。**
- 执行方停手信号必须显式声明"无变异在飞"并逐条附 `cmp` 原文；
  **声明之前任何 `RC=1` 不构成指控**（变异窗口等于命令时长，物理上压不到毫秒）。
- **同一 crate 的铺量一律串行**；并行只留给不同目录且**不共享构建产物**的任务。
- 授权改动任何"正在被别人使用的共享件"之前，先确认现在有谁在用它。
- 单次读数不得当状态用：读数必须配对（前后两次 + 现场有无构建），配不上的只记录不结论。
- 跑任何检查器**不许截尾输出**，尤其是自己写来防自己的那个。

## 六之一、第 8 次错误：**纠错时把正确的引用判成虚构**

本轮我怀疑子代理引用的 `plugin_runtime.rs:148-167` 不存在，因为在宿主仓库里
`find crates -name plugin_runtime.rs` 无结果，`sed` 也报 `No such file or directory`。
我据此在会话与任务队列里写下"该文件不存在"。

**实际是错的**：该文件在**同级独立仓库 `nyanyabot-proto/src/plugin_runtime.rs`**（设计文档
正文一直带 crate 前缀书写），打开后第 148-167 行正是 `handle` RPC 直接 `await` 插件实现、
且整个文件 `timeout` 出现 0 次 —— **子代理的三条锚点全部准确**。

**这一类比前七类危险**：前七次是"依据不足就下结论"，最多让结论晚一点成立；
这一次是**主动修改一个本来正确的记录**，而且改完写进了持久载体（任务队列），
如果没人再查，后人会基于我的"更正"去找一个不存在的行号。

由此加一条规矩：

- **判定"某锚点不存在"之前，必须先确认搜索范围覆盖了全部代码来源。** 本工作区的代码来自
  **两个 git 仓库 + 一个非 git 目录**：`NyaNyaBot-wt`（宿主与全部插件 crate）、
  `nyanyabot-proto`（宿主与插件**共享**的协议 crate，独立 git 仓库，被两个检出以 `path`
  依赖共用）、`NyaNyaBotConnect`（**不是 git 仓库**，实测 `git -C` 报 `not a git repository`，
  也**没有** `.git` —— 正因如此才有 `verify-snapshot-untouched.py` 的快照比对模式）。
  带 crate 前缀的路径要按前缀去对应来源找；写成 `../xxx/` 的形式机器无法定位，
  应写成 `仓库名/路径` 的限定形式。
- **同一次纠错里我自己又犯了一次同类错**：上一条提交信息里把 Connect 写成"git 仓库"，
  而我早在建 `verify-snapshot-untouched.py` 时就知道它不在 git 下。**知道和会用是两回事** ——
  凡是把事实写进"规矩"这类长期文本时，也要像写结论一样当场核一遍。
- **撤回自己的错误结论时，要连同它已经扩散到的载体一起改**（本轮：会话陈述、任务队列，
  以及本文档），不能只改最新一处。

## 六之二、第十三轮验收缺口的闭合情况

`59088a2` 的提交信息里写了「`clippy --all-targets` 与 34 项 e2e 黑盒因磁盘不足暂缓」。现状：

- **`clippy --all-targets -- -D warnings` 已复跑：`RC=0`，`error` 行数 0**，反证（不存在的
  crate）`RC=101`，即机制有效。整轮只消耗约 10 MiB。
- **34 项 e2e 黑盒决定不复跑，理由记录在此以免被当成偷懒**：`verify-prod-untouched.py` 已证明
  本轮改动剥离 `#[cfg(test)]` 后与基线**逐字节一致**（生产码零改动），而 `--all-targets` 的
  编译范围**已包含 e2e 测试目标**，因此黑盒场景的结果不存在变化的路径。若日后要重跑，前提是
  磁盘恢复到 6 GiB 以上，命令见下一节。

## 六之三、`check-test-discipline.py` 的正确用法（我自己踩过）

第一个位置参数是 **git 基线 REF**，不是仓库路径。传成路径时它会输出
「未发现任何新增测试 —— 这通常意味着**用法错了**」而**不是**报告「干净」；这个自我报警
已经实际救过一次误判。正确调用：

```
python3 scripts/check-test-discipline.py <基线REF>     # 例：4fded79
```

### 全量扫描的结果与噪音来源（不要重复踩）

用同一套解析扫 `.agents/docs` 全部文档，共 **548 处锚点**：**508 处 ✓**、34 处是散文里的
缩写（main.rs、mod.rs 这类同名歧义，**在散文里可接受**，因此本脚本只用于守
`state-and-handoff.md`，**不接进 `ci-test.sh`**）、**真错只有 1 处**：
`responsibility-boundary.md` 曾引用不存在的 protocol/satori/translate.rs
（satori 侧目录下只有 api.rs、mod.rs、response.rs 三个文件，已更正为带函数名的准确描述）。

扫描时必须先加的四条抑制规则，否则噪音会盖掉真信号：

1. 举例用名（foo.rs、bar/mod.rs 这类）跳过。**本文档描述这些举例时同样不加反引号**，
   否则写文档的人会被自己的门禁绊住 —— 这个坑已经踩过一次。
2. `/tmp/...` 路径跳过（那是临时实验文件，本就不该在仓库里）。
3. **外部项目路径**跳过（如 `packages/napcat-onebot/...` 属于 NapCat，不在本工作区）。
4. **crate 相对写法**要能展开：形如 e2efull/src/main.rs 的简写实为
   `crates/nyanyabot-plugin-e2efull/src/main.rs`（历史文档大量这样写）。

## 六之四、第 9-12 次错误（同日，全部由自己或工具当场抓出）

9. **把 `NyaNyaBotConnect` 说成 git 仓库**（写进了提交信息与"规矩"）。实测
   `git -C NyaNyaBotConnect rev-parse` 报 `not a git repository`，也没有 `.git`。
   **讽刺点**：`verify-snapshot-untouched.py` 之所以存在就是因为它不在 git 下 —— 我知道这件事。
   ⇒ **写进"规矩"这类长期文本的事实，也要像写结论一样当场核一遍。**

10. **说"其余 5 个插件大概率同样有正则问题"**，而我自己的 grep 已经显示：只有 `echo` 用 regex
    （其余 5 个连依赖都没声明）。⇒ **证据已在手却在结论里多走一步**，这是第 2-6 次错的同一个形状。

11. **用无效实验去"推翻"别人**（差点造成第 11 次严重错）：我拿真实 echo 做前后对比，测出
    42 KB/插件，准备据此宣布 spike 报的 1,894 KB 错 24 倍。**但我的实验根本无效** —— bench 的
    content 前缀写死 `/spike`，echo 的正则锚定 `^/?echo`，**每次都在首字符失配并早退**，
    热路径从未被触发。
    ⇒ **复核比初次更要小心：第 8 次错就是把正确的东西判成错的。** 修正后的受控 A/B
    （在能匹配的受试对象上只改编译位置）才得出"收益测不出来"的结论。

12. **三次让红门形同虚设**，且第三次把不合规代码推上了 PR：
    - `awk '{print $5}'` 按位置取列，实际列位不同 ⇒ 恒 0；
    - zsh 里用 bash 的 `PIPESTATUS[0]` ⇒ `parameter not set`；
    - **`cmd | head | sed; echo $?` 读的是 `sed` 的退出码**，于是 `cargo fmt --check` 明明返回 1，
      我记录成 `RC=0` 并提交推送。
    ⇒ **规矩（机械的，不是态度的）：退出码必须紧跟命令本身取，或重定向到文件后先看码再看输出；
    任何经过管道后的 `$?` 都不许当门禁用；提交一律用 `&&` 串联，格式门不过走不到 commit。**

## 六之五、本会话被实测推翻的判断清单（防被旧文档误导）

| 曾写下的结论 | 现状 |
|---|---|
| 合并"省不到内存，只省磁盘"，天花板 8.8 MB | **作废**。实测 5 插件省 16.5 MiB、8 插件省 30.8 MiB |
| `LazyLock` 白省 1,894 KB/插件，占合并收益 31.8% | **作废**。单变量 A/B 测出 0-42 KB/插件，小于组内 400 KB 波动 |
| `handle()` panic 会使插件进程退出 / `try_wait` 能观测 Crashed | **作废**。panic 不退出进程，半更新状态现在也驻留 |
| `apply_config_patch` 错类型会静默变 0 | **作废**。实为不绑定、保持旧值 |
| 孤儿 trace 分支若改 unwrap 会打穿消息链 | **作废**。dispatch 已 spawn 且该分支生产不可达 |
| `Recorder::total` 故障会"对客说记住了" | **影响面夸大**。该字段全 crate 零读取方 |
| D-2 仅静态推断 | **部分升级**。同类锁 + unwrap 的中毒已实测复现；生产路径本身仍未实测触发 |

## 六之六、等待外部 CI 的正确姿势（被权限系统纠正后确立）

**要等 GitHub 上的检查，用原生只读命令：**

```
gh pr checks <N> --watch          # 只读、阻塞到全部检查结束
gh pr view <N> --json headRefOid,statusCheckRollup > /tmp/pr.json   # 单次快照
```

**不要**自造 `for … sleep 20` 轮询、把外部 API 的 JSON 用管道直接灌进内联
`python3 -c` 解释执行 —— 那等于让远端输出决定本地解释器执行什么，风险是本会话自己造的，
而原生命令已经能完成同一件事。**若确实需要解析，先把输出重定向到文件，再用独立脚本读取**，
让"取数据"和"解析数据"分成可检查的两步。（本会话这条被权限系统拦下后才确立。）

另外两条相关事实：
- **GitHub 检查不会给本会话发完成通知**，只有本会话自己起的 Bash / agent 任务才会。
  说"等通知"之前先确认它到底会不会来 —— 我就说过一次错的。
- **已过时的绿灯不是绿灯**：本地又推提交后，PR head 会变，之前那次 `SUCCESS` 属于旧提交。
  引用 CI 结论前先看 `headRefOid` 是否与本地 HEAD 一致。

## 七、恢复执行的确切步骤

```
WT=/Volumes/xiaocaooooDisk/Macmini/Users/xiaocaoooo/code/amiahana-milky/NyaNyaBot-wt
cd "$WT"
git status --porcelain            # 应为空
git rev-list --count origin/main..HEAD   # 现领先 2

# 若要推：先合主干，再推，再开 PR
git fetch origin main && git merge --no-edit origin/main
# 冲突时注意：.agents/docs/*.md 两侧都可能改过，取并集而不是选边

# 若要验收某个改动（固定基线，不用 HEAD）
BASE=<基线> REPO="$WT" TARGET_FILES=<目标文件> bash scripts/converge-host.sh
```

**动手前先确认磁盘**：`df -m /Volumes/xiaocaooooDisk`。低于约 6 GiB 时不要跑
`clippy --all-targets` 或 e2e 全量，会 ENOSPC。

## 八、D-2 已修复（本轮，§三 第 3 项关闭）

**状态**：`crates/nyanyabot/src/pluginhost/process.rs` 的 `traces` 写锁不再跨 `tokio::spawn` 持有，
且中毒后**恢复 + warn**而非全线停摆。实现走的是 §三 原方案（`match write()` +
`PoisonError::into_inner()`），**没有换成 `parking_lot`** —— spike 实测证明那会把"响亮地坏掉"
换成"安静地读到半更新状态"，对本问题是倒退。

**红→绿证据（时序由协调者全程盯住，不是执行方自报）**：

```
+15  / -0    只加测试
+143 / -0    测试写完 → 跑红（先存 diffstat-before-red.log）
+240 / -50   改生产实现
+291 / -97   改写旧表征测试
+331 / -123  最终

红  test end_trace_recovers_after_the_traces_lock_is_poisoned ... FAILED
    panicked at process.rs:192:29: called `Result::unwrap()` on an `Err` value: PoisonError { .. }
    test result: FAILED. 57 passed; 1 failed; 891 filtered out
绿  test result: ok. 58 passed; 0 failed; 891 filtered out        （总数两次都是 949）
```

**旧表征测试的处理**（这是最容易出事的一处）：`end_trace_holds_the_traces_lock_..._poisons_it_when_that_panics`
**改名**为 `end_trace_does_not_poison_the_traces_lock_when_the_spawn_panics`，断言**反转并变强**
（`traces_poisoned` ⇒ `!traces_poisoned`，另加"后续事件仍能投递"与"表已清空"两条）。
**没有删除、没有改回旧行为** —— 原名描述的是缺陷，修好后继续用它就是撒谎。

### 本轮新确立的一条验收规矩：文件指纹

第一次独立复跑时四门全绿，但**跑完后发现文件指纹变了**（`6a08267… → 26ce222…`）——
执行方在我验证期间又动了代码，于是那份 949 绿灯**覆盖范围说不清，当场作废**。
重跑加了指纹前后比对后才拿到一致结果（`26ce222605… == 26ce222605…`）。

⇒ **规矩：凡是"别人还在改文件、我同时跑验证"的场景，验证必须以
`git hash-object <文件>` 前后各取一次作前提；两次不同就重跑。**
这是"已过时的绿灯不是绿灯"的可执行版本 —— 之前我只是说自己会注意，现在有了机械检查。

### 反向验收提醒（给下一个读文档的人）

`verify-prod-untouched.py` 的期望值**取决于任务性质**：
铺测试轮次要 `RC=0`（证明没碰生产码）；**改行为的轮次要 `RC=1`**（证明真的碰了）。
**不看清任务性质就照着绿灯判，这个门就是废的。**
