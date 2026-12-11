# 第五轮（宿主侧称 round-5）铺量收口状态

工作目录 `NyaNyaBot-wt`（分支 `review-fixes`）＋ `../NyanyaBotConnect`（**非 git 仓库**，靠快照校验）。
约束：**零生产码改动**、**不 commit 前须用户过目**、**不 push**。

> 本文只记**我已独立复核过**的事实；两路未交卷的部分明确标「未收口」，不填估计值。
> 上一轮记录见 `testing-round-4-host.md`（宿主 lib 615→735 那一轮）。

## 1. 基线与当前实测

| 侧 | 基线 | 当前实测 | 状态 |
| --- | --- | --- | --- |
| 宿主 `--lib` | 735 | **801** | `host-tests-r5` 收尾中 |
| 宿主 e2e 场景 | 28 | **34 入口** | `e2e-tests-r5` 收尾中 |
| Connect `--lib` / `--bins` | 530 / 0 | **530 / 21** | **已闭环并经我复核** |

计数纪律：**唯一权威是 `cargo test` 的 `test result`**；场景数用
`cargo test -p nyanyabot --test e2e_full -- --list | grep -c ': test$'`。
`grep` 只用于过程估计（本轮之前我因 grep 连错 6 次，见 `testing-round-4-host.md`）。

### 1.1 第六轮追加（我逐文件独立重算，非执行方自报）

```
r5 五文件：httpapi 8→27(+19)  httpwebhook 9→21(+12)  connect/server 10→20(+10)
          satori/api 5→23(+18)  plugin/mod 11→18(+7)                       = +66
r6 三文件：cron/mod 0→17(+17)  stats 1→13(+12)  connect/frame 9→18(+9)     = +38
基线 735 + 66 + 38 = 839 = 当前 crates/nyanyabot/src 注解总数    ✓ 分毫不差
```

- 执行方自报 `cron +16`，实测 **+17**（它少报 1 条）。必须纠正成实测值，否则下一轮
  「静态计数 == `cargo test` 实跑数」这条不变式会莫名其妙对不上。
- `frame.rs` 测试区有 **5 处裸 `is_ok()/is_err()`**，但 `git show HEAD:` 同一段**也是 5** ⇒
  **基线遗留，不是本轮为消 lint 引入**。判据是**看差分不看绝对值**，否则会误打回好交付。
- `HEAD` 仍是 `586ccf3`（我自己的提交），工作区全是未提交 `M`/`??` ⇒ 确认没有执行方擅自 commit。

### 1.2 我自己在这轮踩到的两次测量假象（重要程度不低于上面的数字）

1. **`cd` 进子目录后用仓库相对 pathspec**：`git diff --name-only HEAD -- crates/nyanyabot/src`
   在 `src/` 里跑**返回空**，我差点把"空"读成"没有第四个文件被改"。从仓库根重跑才拿到表。
   ⇒ **失败的测量最危险的地方是它长得像阴性结果**（本会话第 4 次）。
2. **zsh 通配失败会让整条命令不执行**：`ls a.md b*.md` 里 `b*` 无匹配时 zsh 直接报错退出，
   `ls` 对 `a.md` 也没跑，于是"两个都不存在"是假的（实际 e2e 报告早已存在 301/345 行）。
   ⇒ 判断文件存在性用**显式文件名逐个 `[ -f ]`**，不要用通配。

### 1.3 验收判据的一处修正（我自己造的代理指标不合适）

原写「`git diff --numstat` **删除列全 0**」。实测发现 e2e 为了让故障注入分支能编译，必须把
`Json(reply)` 改成 `Json(reply).into_response()`（同闭包两分支返回类型不同），**删除 2 行是必要的**。
⇒ 改为：**生产码零改动由 `verify-prod-untouched.py` 的字节级比对保证**（剥 `#[cfg(test)]` 后与
HEAD 逐字节一致，`REAL_RC=0`，口径比行计数更强：行数为 0 也看不见"行内内容被改"）；
**测试夹具**的删除不禁止，但必须 **书面理由 + 全量连跑 2 次绿**——因为夹具是全场景共用的，
等价性推理不算证据。

## 2. Connect 一路（已闭环）

- 交付：`src/main.rs` 286 → 848 行，新增 `#[cfg(test)] mod tests`（起 L289），**21 条测试**
  全部围绕 `build_downstream`；四口径一致（`test result` / `--list` / `grep` / 快照差值）
- 我的复核：用**修好正则后**的 `scripts/verify-snapshot-untouched.py` 实跑得 `530 → 551`、
  `VERDICT: OK`（RC=0）；并读码确认其最强断言的承重前提 —— `strip_prefix` 在
  `downstream/onebot_multi.rs:232-233`、`TcpStream::connect` 在 `:250`，
  故 `https` 基址调用是**零 socket 的纯字符串失败**，该断言成立
- 证据强度：本轮首次出现**变异验证** —— 16 个回归逐个注入→跑→还原（sha256 复核），
  **16/16 命中**，21 条测试每条都有属它的红；重现原缺陷的那个变异**只打红一条**
- 报告：`NyanyaBotConnect/.agents/docs/testing-round-5-main.md`
- 纪律：未 commit / 未 push / 未加依赖 / 未跑 workspace `cargo fmt` / 未碰孤儿死文件

## 3. 本轮新增或修正的工程约束

| 提交 | 内容 |
| --- | --- |
| `ae8059a` | CI `[4b]` 从 `clippy --lib --tests` 收紧到 `--all-targets`（原口径漏 `[[bin]]`） |
| `b9e1ba0` | 新增 `scripts/check-test-discipline.py`（断言强度与时序反模式，**报告项非硬门槛**） |
| `da6c1b8` | 同上：认 `ensure!` 为断言（否则把含 25 条 `ensure!` 的场景误报成「零断言」） |
| `bcf0bd5` | 修 `verify-snapshot-untouched.py` 计数正则漏算带参 `#[tokio::test(...)]` |
| `6fb197a` | `AGENTS.md` 诚实标注纯格式化检查目前只是本地/pre-push 门槛（CI 浅克隆下会跳过） |

**纪律扫描现状**（`python3 scripts/check-test-discipline.py HEAD`）：新增测试可疑 **0 项**。
它的已知盲区已写进脚本：只扫带测试注解的函数体，**e2e 那种「main.rs 入口 + 无注解场景体」
的结构扫不到**；`#[rstest]` / `#[test_case]` 匹配不到。

**计数对账不变式**（由 `connect-main-r5` 提出，已固化为收口脚本第 ⑫ 步）：
静态 `grep` 注解总数 必须等于 `cargo test` 实跑通过数 —— 两个口径彼此独立，
任何孤儿文件、未参与编译的 `cfg` 门控或谎报漏报都会让两边错开。
我已单独验证该逻辑可用：`src(除 main.rs)=530 == --lib=530`、`main.rs=21 == --bins=21`。

## 4. 未收口（等两路交卷后由我复跑）

`bash /tmp/converge4.sh` 共 12 步，判据：

- 宿主 fmt / `clippy --all-targets -D warnings` / `--lib` / `--tests`
- `scripts/verify-prod-untouched.py` 与 `verify-snapshot-untouched.py` 均 RC=0
- `check-fmt-only-churn.sh HEAD` RC=0、`check-orphan-rs.py` OK、`check-bash-multibyte.py` OK
- e2e 场景数 `--list` **必须等于** `test result` 通过数（把我这几轮的计数错误固化成断言）
- e2e **连跑 2 次** 0 失败、残留进程**净增 0**
- `git diff --numstat` 删除列全为 0
- 收口通过后 commit（**不 push**），再清两侧 `target/`（当前外置盘约 16 Gi 可用）

## 5. 待用户决策（合并清单：单一入口）

按「用户能否自己发现这个故障」排序 —— **越靠前越该先排**，不可观测的故障排查成本最高。

| # | 位置 | 现象 | 备注 |
| --- | --- | --- | --- |
| 1 | `protocol/satori/api.rs:93` | **完全没有超时**（对照 `onebot/httpapi.rs:113` 有）。上游 accept 后不回字节 ⇒ `call` **永久挂起**，症状「发消息毫无反应」且**无任何可观测错误**；附带每次新建 `Client`、零连接复用 | 现在测不了：唯一测法是真造一个永挂调用 |
| 2 | `onebot/httpwebhook.rs:79`、`protocol/connect/server.rs:195` | 非法 `path` 交给 axum `route()` **panic**，panic 点在 `spawn` **之前** ⇒ 一路协议漏斜杠**整个宿主起不来**；两守卫不一致（webhook `trim()`、connect 不 trim）⇒ `path:"  "` 一边回落一边 panic | 现状已锁定；修法属行为变更 |
| 3 | `httpwebhook.rs:82-88`、`server.rs:206-212`，**以及 Connect `src/webui.rs:95`** | bind 失败被吞进 `warn!` 并返回 `Ok(handle)`，实际端口从不回报 ⇒ 端口被占时**无法区分「在监听」与「已静默退出」** | **跨仓库同形态 ⇒ 系统性模式，建议统一修法而非各修一处** |
| 4 | `plugin/mod.rs:74` | `update_descriptor` 不校验 id 一致性 ⇒ `key`/`plugin_id` 错配、三视图互相矛盾、**只有 key 能注销** ⇒「看得见、调不动、删不掉」的泄漏；调用方正是插件自己 | 修法改变插件可见行为 |
| 5 | Connect `main.rs:234-242 / 256-264` | `bail!` 判据两处实现不同，致前一处对 private_api/satori/milky **不可达**（`is_empty()` 已存在却没被用）；`build_downstream` 早于 `key_id_bytes` 校验 ⇒ 日志顺序误导排障 | 纯重构即可测（建议抽 `resolve_self_id`） |
| 6 | Connect `satori.rs:74-79`、`milky.rs:58-64` | `https://` 静默降级成 `ws://`（无端口默认连 **80 明文**），而同文件 `http_post` 硬拒 https ⇒ 同一配置一半硬拒一半降级 | 修需 TLS 后端（`Cargo.toml:41` 未启用）；现状已被两条自述式用例钉住 |
| 7 | 宿主 `GET /api/config` | 登录后回吐**明文 webui 密码**（`config/mod.rs:336` 无 serde 跳过，全仓无脱敏） | 已用「行为锁定」测试钉住；脱敏属 REST shape 变更 |
| 8 | Connect `downstream/satori_translate.rs` | 200 行**永不参与编译**的死文件 | 已用「移走 + 强制重编译零 error」决定性证明 |

**非缺陷、别当 bug 报**：`httpwebhook` 空 `secret` 不校验**是文档明示设计**，且用恒定时间比较防时序侧信道。

**基线遗留弱断言**（改它会产生删除行，本轮按约束未动）：`satori/api.rs:248-249/338`、
httpwebhook 5 处 `check_inbound_token(...).is_err()`。另 Connect `config.rs`/`onebot.rs` 多处
`expect_err("…{id}…")` **不做插值**（花括号是字面量），可机检。

**门禁盲点**：`clippy --all-targets -- -D warnings` **拦不下** `cargo::unused_dependencies`
（cargo 清单级提示，不是 rustc lint）⇒ `axum-extra`/`futures`/`tower-http` 三条未使用依赖长期
无人管。要真拦需 `cargo machete` 一类独立工具。我没擅自删：grep 看不见宏生成的使用，
决定性证据只能是删后能否编译。

## 6. 本轮方法论（写给别人看的）

- **「不可测」是待证伪的假设**：Connect `main.rs` 被我以「`[[bin]]` 盖不到」错排两轮，
  实测 `cargo test --bins` 可跑，该文件因此才有 0→21。写「不可测」必须附一条能证伪它的命令
- **文档写了 ≠ 会被读到**：`rig.rs` 早就警告过 helper 别用 `scenario_` 前缀，我照样数错两次；
  只有机检有效（现已把 `--list == test result` 做成断言）
- **引用了别人的产物，产物变更时引用方有责任重验**：`connect-main-r5` 在我改完脚本后主动重跑并
  确认结论未变
- **提交信息含代码引用时一律用 `git commit -F - <<'MSG'`**：我在同一会话 4 次把反引号写进
  双引号消息被 shell 执行掉，提醒式规矩没用，只有换写法有用

  ---

  ## 结论降级标注（补记于 `24867f6`，非原作者所写）

  本轮关于 Connect「零生产码改动」的结论，其**背书工具** `scripts/verify-snapshot-untouched.py`
  当时存在漏报能力：它按字符配平大括号剥离 `#[cfg(test)]`，当测试块位于生产码之前且内含
  不配平的 `{` 时，会把其后所有生产码一并当作测试吞掉，使两侧生产区同为空串并给出
  `RC=0 生产代码无语义改动`。该缺陷已在 `24867f6` 修复（改为词法状态机）。

  结论**不必撤回**，依据是两条实测：新剥离器对 Connect 全部 21 个真实文件的输出与旧版
  规范化后等价；且 Connect 的 18 个测试块**全部位于文件末尾**，「块后仍有生产码」为 0，
  漏报通道在这批输入上不可达。

  但必须如实降级：**当时那份 pristine 快照已不可复现**（`/tmp/nny-connect-pristine` 被清理，
  且 Connect 目录不是 git 仓库），因此「快照确实 pristine」这一前提无法由工具背书。
  本结论成立依赖的是**代码布局惯例**，不是工具能力。复现方法见
  `tooling-fix-verify-snapshot-untouched.md` §8。
