# 会话状态与交接（铺测试量项目）

本文是当前阶段的唯一交接入口。被打断、换人或换会话时，先读本文再动手。
最后更新：`59088a2` 提交后。

## 一、版本与提交状态

| 项 | 值 |
|---|---|
| 工作树 | `../NyaNyaBot-wt`（分支 `review-fixes`） |
| 本地 HEAD | `59088a2`（第十三轮测试） |
| 上一个提交 | `c96598f`（插件单二进制合并方案调研） |
| `origin/main` | `4fded79`（PR #28 的合并提交） |
| 本地相对 `origin/main` | **领先 2、落后 1**（落后的是 GitHub 生成的 merge commit） |
| 工作区 | 干净 |

**推远端前必须先 `git merge origin/main`**（把 `4fded79` 收进来），否则 PR 会显示 out-of-date。

已合并进主干的成果（PR #28）：宿主 lib 476 → 941、Connect `NyaNyaBotConnect/src/main.rs` 0 → 21 测、e2e 34 场景、
六个插件 crate 4 → 100 测、两个门禁工具的假绿缺陷修复。`59088a2` 之后为 947。

## 二、验收工具链现状

### 仓库内脚本
- `scripts/ci-test.sh`：六层全链（第 0 层孤儿 `.rs` → fmt → clippy `-D warnings` → 宿主
  `--workspace` → 3.5 层 e2e 黑盒 → 第 4 层 Connect）。上次全绿：宿主 1204 + Connect 554 = 1758。
- `scripts/verify-prod-untouched.py`：**已修**（`3674a7f`）。退出码 `0` 通过、`1` 检出生产码改动、
  `2` 无法可靠剥离、`3` 空集 SKIP。**关键：`0` 文件不再算通过。**
- `scripts/verify-snapshot-untouched.py` + `scripts/_rust_lex.py`：**已修**（`24867f6`），
  非 git 的 Connect 快照比对用同一词法状态机；`_rust_lex.py` 是复制件，**不与
  `verify-prod-untouched.py` 共享可变实现**（刻意为之：工具层重复优于共享可变）。
- `scripts/check-test-discipline.py`：**第一个位置参数是 git 基线 REF，不是仓库路径**。
  传错时它会明确报"这通常意味着用法错了"而**不是**假装干净——这条修复已实际救过一次误判。
- `scripts/check-orphan-rs.py`、`scripts/check-bash-multibyte.py`：孤儿文件与 shell 多字节陷阱检查。

### 仓库外收敛脚本（未被版本控制，易丢）
`../testkit/converge-host.sh`：宿主收口九道门。使用方式
`BASE=<固定基线> REPO=<工作树> TARGET_FILES=<目标文件> bash ../testkit/converge-host.sh`。
它修过的四处同类缺陷（都是"闸门按全仓读数、结论按单轮归因"）：
过滤词从目标文件**自动推导**且退化即 `FATAL`；第⑤/⑥/⑨门区分**目标内 / 目标外**，
不再把并行工作算成本轮违规。

**注意**：`../testkit/` 不在任何 git 仓库内。若要长期保住在，需授权把它纳入仓库
（建议放 `scripts/`，属新增文件）。

## 三、等用户决策的事项（均未开工）

1. **磁盘**：`/Volumes/xiaocaooooDisk` 仅剩约 3.5 GiB；`target/debug/incremental` 单独占 3.5 GiB。
   清它即可恢复，属删除操作，未获授权前不动。
2. **推远端 + 开新 PR**：本地领先 2 个提交未推。全局规矩是未明确说明不 push。
3. **插件"一插件一二进制"合并**：结论与三个选项见 `design-single-plugin-binary-host.md`。
   协调者推荐 **A**（放弃合并，改做 `handle()` 超时与 D-2 写锁中毒修复）。
4. **D-3 触发日志盲区**：需先给 `Recorder` 开一条可观察缝（生产改动）才能把"失败被记成成功"
   变成红测试。选项：开缝补测 / 只登记 / 并入高优先缺陷一起修。
5. **milky 与 satori 的四处跨协议分歧**：类型不符 id 哨兵不一致（`0` 对 63 位 FNV 正数）、
   `member_count` 一侧硬编码 0、`sender.role` 空串对 `"member"`、群 `group_id` 来源不同。
   选项：只锁现状 / 只统一 id 哨兵 / 全部统一。
6. **高优先缺陷 D-2**：`end_trace` 写锁跨 `tokio::spawn`，一次 panic 使 `traces` 永久中毒，
   此后所有 `begin_trace` 静默失败。机制已证，生产触发为静态推断，真实发生未证。
   **顺序硬约束：D-2 未修之前不得讨论插件进程合并**（单进程模型会把影响面放大到全部插件）。
7. **过期注释**：`crates/nyanyabot/src/protocol/milky/translate.rs:2727-2730` 的"字面量里不要放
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
BASE=<基线> REPO="$WT" TARGET_FILES=<目标文件> bash ../testkit/converge-host.sh
```

**动手前先确认磁盘**：`df -m /Volumes/xiaocaooooDisk`。低于约 6 GiB 时不要跑
`clippy --all-targets` 或 e2e 全量，会 ENOSPC。
